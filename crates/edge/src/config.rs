use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::http::Uri;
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

impl Snapshot {
    pub fn load(
        bytes: &[u8],
        certificate_dir: &Path,
        provider: Arc<CryptoProvider>,
        tunnel_cert: Arc<CertifiedKey>,
    ) -> Result<Self> {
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

        let mut certificates = HashMap::new();
        for material in config.certificates {
            let chain = read_chain(&certificate_path(certificate_dir, &material.cert_file))?;
            let (_, leaf) = parse_x509_certificate(&chain[0])
                .map_err(|_| anyhow::anyhow!("invalid leaf certificate"))?;
            if !leaf.validity().is_valid() {
                continue;
            }
            let mut names = Vec::new();
            if let Some(san) = leaf.subject_alternative_name()? {
                for entry in &san.value.general_names {
                    if let GeneralName::DNSName(name) = entry {
                        names.push(name.to_ascii_lowercase());
                    }
                }
            }
            let key_path = certificate_path(certificate_dir, &material.key_file);
            let private_key = PrivateKeyDer::from_pem_file(&key_path)
                .with_context(|| format!("read private key {}", key_path.display()))?;
            let key = Arc::new(CertifiedKey::from_der(chain, private_key, &provider)?);
            for name in names {
                certificates.insert(name, key.clone());
            }
        }
        let resolver = Certificates(
            hosts
                .iter()
                .filter_map(|(name, host)| {
                    if !host.tunnel && !host.paths.iter().any(|route| route.tls != TlsMode::None) {
                        return None;
                    }
                    let certificate = certificates.get(name).or_else(|| {
                        let (_, suffix) = name.split_once('.')?;
                        certificates.get(&format!("*.{suffix}"))
                    });
                    let certificate =
                        certificate.or_else(|| host.tunnel.then_some(&tunnel_cert))?;
                    Some((name.clone(), certificate.clone()))
                })
                .collect(),
        );
        let mut tls = ServerConfig::builder_with_provider(provider)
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
        })
    }
}

fn certificate_path(directory: &Path, configured: &str) -> std::path::PathBuf {
    directory.join(
        configured
            .strip_prefix(TRAEFIK_CERT_DIR)
            .expect("validated certificate path")
            .trim_start_matches('/'),
    )
}

fn read_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let pem = fs::read(path).with_context(|| format!("read certificate {}", path.display()))?;
    let chain = CertificateDer::pem_slice_iter(&pem).collect::<Result<Vec<_>, _>>()?;
    anyhow::ensure!(!chain.is_empty(), "certificate chain is empty");
    Ok(chain)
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
