use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::http::Uri;
use base64::Engine;
use dymini_panel_core::{EdgeConfig, TlsMode, TRAEFIK_CERT_DIR};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{crypto::CryptoProvider, ServerConfig};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::parse_x509_certificate;

pub struct Snapshot {
    pub hosts: HashMap<String, HostRoutes>,
    pub tls: Arc<ServerConfig>,
    pub gate: Option<Uri>,
    pub acme_hosts: HashMap<String, Option<i64>>,
    pub missing_tls: Vec<String>,
}

#[derive(Default)]
pub struct HostRoutes {
    pub paths: Vec<Route>,
    pub handoff: Option<Route>,
    pub tunnel: bool,
}

pub struct Route {
    pub prefix: String,
    pub upstream: axum::http::uri::Authority,
    pub tls: TlsMode,
    pub redirect: bool,
    pub gate: bool,
    pub basic_auth: Option<(String, String)>,
}

#[derive(Clone)]
pub struct CertificateSources {
    pub custom_dir: PathBuf,
    pub legacy_acme: Option<PathBuf>,
    pub edge_acme: Option<PathBuf>,
    pub provider: Arc<CryptoProvider>,
    pub tunnel_cert: Arc<CertifiedKey>,
}

impl Snapshot {
    pub fn load(bytes: &[u8], sources: &CertificateSources) -> Result<Self> {
        let provider = &sources.provider;
        let config: EdgeConfig =
            serde_json::from_slice(bytes).context("parse edge configuration")?;
        config.validate()?;
        let tunnel_hosts: HashSet<_> = config.tunnel_hosts.iter().map(String::as_str).collect();
        let mut hosts: HashMap<String, HostRoutes> = HashMap::new();
        for route in config.routes {
            let host = hosts.entry(route.host.to_ascii_lowercase()).or_default();
            host.tunnel = tunnel_hosts.contains(route.host.as_str());
            if route.access_handoff && host.handoff.is_none() {
                let gate = config.gate.as_ref().expect("validated gate");
                host.handoff = Some(Route {
                    prefix: "/_dymini_panel".into(),
                    upstream: format!("{}:{}", gate.panel_container, gate.panel_port).parse()?,
                    tls: route.tls,
                    redirect: route.https_redirect,
                    gate: false,
                    basic_auth: None,
                });
            }
            host.paths.push(Route {
                prefix: route.path_prefix,
                upstream: format!("{}:{}", route.container, route.port).parse()?,
                tls: route.tls,
                redirect: route.https_redirect,
                gate: route.gate,
                basic_auth: route.basic_auth_user.zip(route.basic_auth_hash),
            });
        }
        for host in hosts.values_mut() {
            host.paths
                .sort_by_key(|route| std::cmp::Reverse(route.prefix.len()));
        }

        let mut certificates = match sources.legacy_acme.as_deref() {
            Some(path) => legacy_certificates(path, provider)?,
            None => HashMap::new(),
        };
        if let Some(directory) = &sources.edge_acme {
            for host in hosts.keys() {
                match fs::read(directory.join(format!("{host}.pem"))) {
                    Ok(pem) => insert_certificate(&mut certificates, &pem, &pem, provider)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("read Edge ACME certificate"),
                }
            }
        }
        let mut custom = HashMap::new();
        for material in config.certificates {
            let chain = fs::read(certificate_path(&sources.custom_dir, &material.cert_file))
                .with_context(|| format!("read certificate {}", material.cert_file))?;
            let key = fs::read(certificate_path(&sources.custom_dir, &material.key_file))
                .with_context(|| format!("read private key {}", material.key_file))?;
            insert_certificate(&mut custom, &chain, &key, provider)?;
        }
        let mut selected = HashMap::new();
        let mut acme_hosts = HashMap::new();
        let mut missing_tls = Vec::new();
        for (name, host) in &hosts {
            let mut modes = host.paths.iter().map(|route| route.tls);
            if !host.tunnel && !modes.clone().any(|mode| mode != TlsMode::None) {
                continue;
            }
            let supplied = matching_certificate(&custom, name);
            let managed = matching_certificate(&certificates, name);
            let certificate = supplied.or(managed);
            if !host.tunnel && supplied.is_none() && modes.any(|mode| mode == TlsMode::LetsEncrypt)
            {
                let expiry = certificate.and_then(|key| {
                    let (_, leaf) = parse_x509_certificate(key.cert.first()?).ok()?;
                    Some(leaf.validity().not_after.timestamp())
                });
                acme_hosts.insert(name.clone(), expiry);
            }
            if let Some(key) = certificate {
                selected.insert(name.clone(), key.clone());
            } else if host.tunnel {
                selected.insert(name.clone(), sources.tunnel_cert.clone());
            } else {
                missing_tls.push(name.clone());
            }
        }
        missing_tls.sort_unstable();
        let resolver = Certificates(selected);
        let mut tls = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let gate = config
            .gate
            .map(|gate| {
                format!(
                    "http://{}:{}/api/v1/edge/gate?k={}",
                    gate.panel_container, gate.panel_port, gate.secret
                )
                .parse::<Uri>()
            })
            .transpose()?;
        Ok(Self {
            hosts,
            tls: Arc::new(tls),
            gate,
            acme_hosts,
            missing_tls,
        })
    }
}

fn matching_certificate<'a>(
    certificates: &'a HashMap<String, Arc<CertifiedKey>>,
    name: &str,
) -> Option<&'a Arc<CertifiedKey>> {
    certificates.get(name).or_else(|| {
        let (_, suffix) = name.split_once('.')?;
        certificates.get(&format!("*.{suffix}"))
    })
}

fn certificate_path(directory: &Path, configured: &str) -> std::path::PathBuf {
    directory.join(
        configured
            .strip_prefix(TRAEFIK_CERT_DIR)
            .expect("validated certificate path")
            .trim_start_matches('/'),
    )
}

fn legacy_certificates(
    path: &Path,
    provider: &CryptoProvider,
) -> Result<HashMap<String, Arc<CertifiedKey>>> {
    let bytes = fs::read(path).context("read Traefik ACME storage")?;
    let mut certificates = HashMap::new();
    if bytes.is_empty() {
        return Ok(certificates);
    }
    // Ignore the Traefik account key. Only the issued certificates are needed
    // for cutover. Edge stores its own ACME account in a different directory.
    let document: serde_json::Value =
        serde_json::from_slice(&bytes).context("parse Traefik ACME storage")?;
    if let Some(entries) = document
        .pointer("/letsencrypt/Certificates")
        .and_then(|node| node.as_array())
    {
        for entry in entries {
            let decode = |field: &str| {
                let value = entry[field].as_str().unwrap_or_default();
                base64::engine::general_purpose::STANDARD.decode(value)
            };
            let chain = decode("certificate")?;
            let key = decode("key")?;
            if !chain.is_empty() && !key.is_empty() {
                insert_certificate(&mut certificates, &chain, &key, provider)?;
            }
        }
    }
    Ok(certificates)
}

fn insert_certificate(
    certificates: &mut HashMap<String, Arc<CertifiedKey>>,
    pem: &[u8],
    key: &[u8],
    provider: &CryptoProvider,
) -> Result<()> {
    let chain = CertificateDer::pem_slice_iter(pem).collect::<Result<Vec<_>, _>>()?;
    let leaf = chain.first().context("certificate chain is empty")?;
    let (_, leaf) =
        parse_x509_certificate(leaf).map_err(|_| anyhow::anyhow!("invalid leaf certificate"))?;
    if !leaf.validity().is_valid() {
        return Ok(());
    }
    let mut names = Vec::new();
    if let Some(san) = leaf.subject_alternative_name()? {
        for entry in &san.value.general_names {
            if let GeneralName::DNSName(name) = entry {
                names.push(name.to_ascii_lowercase());
            }
        }
    }
    let key = PrivateKeyDer::from_pem_slice(key).context("parse certificate private key")?;
    let key = Arc::new(CertifiedKey::from_der(chain, key, provider)?);
    for name in names {
        certificates.insert(name, key.clone());
    }
    Ok(())
}

pub fn tunnel_certificate(provider: &CryptoProvider) -> Result<Arc<CertifiedKey>> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["dymini-edge".into()])?;
    let key = PrivateKeyDer::try_from(signing_key.serialize_der()).map_err(anyhow::Error::msg)?;
    Ok(Arc::new(CertifiedKey::from_der(
        vec![cert.der().clone()],
        key,
        provider,
    )?))
}

#[derive(Debug)]
struct Certificates(HashMap<String, Arc<CertifiedKey>>);

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name()?;
        self.0
            .get(name)
            .cloned()
            .or_else(|| self.0.get(&name.to_ascii_lowercase()).cloned())
    }
}
