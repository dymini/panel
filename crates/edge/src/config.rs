use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use base64::Engine;
use dymini_panel_core::{EdgeConfig, TlsMode, TRAEFIK_CERT_DIR};
use http::header::HeaderValue;
use http::uri::Authority;
use http::Uri;
use rustc_hash::FxHashMap;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::server::{
    ClientHello, ProducesTickets, ResolvesServerCert, ServerSessionMemoryCache,
    StoresServerSessions,
};
use rustls::sign::CertifiedKey;
use rustls::{crypto::CryptoProvider, ServerConfig};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::parse_x509_certificate;

use crate::dns::UpstreamTarget;
use crate::metrics::{EdgeMetrics, HostMetrics};
use crate::ratelimit::CompiledRule;

#[derive(Clone)]
pub struct GateTarget {
    pub upstream: UpstreamTarget,
    pub uri: Uri,
}

impl GateTarget {
    pub fn deep_clone(&self) -> Self {
        Self {
            upstream: self.upstream.deep_clone(),
            uri: self.uri.to_string().parse().expect("validated gate URI"),
        }
    }
}

pub struct Snapshot {
    pub hosts: FxHashMap<Arc<str>, HostRoutes>,
    pub tls: Arc<ServerConfig>,
    pub gate: Option<GateTarget>,
    pub rate_limits: Arc<[CompiledRule]>,
    pub acme_hosts: FxHashMap<String, Option<i64>>,
    pub missing_tls: Vec<String>,
}

impl Snapshot {
    /// Build a worker-private copy of this snapshot whose per-request `Arc`,
    /// `HeaderValue`, and `Authority` buffers are freshly allocated so workers
    /// never contend on shared reference-count cache lines across CPU cores.
    pub fn clone_for_worker(&self) -> Self {
        let mut hosts = FxHashMap::with_capacity_and_hasher(self.hosts.len(), Default::default());
        for host in self.hosts.values() {
            let host_name: Arc<str> = Arc::from(host.host_name.as_ref());
            let host_header = HeaderValue::from_bytes(host.host_header.as_bytes())
                .expect("validated host header");
            let https_routes = host
                .https_routes
                .iter()
                .map(|r| Arc::new(r.deep_clone()))
                .collect();
            let http_routes = host
                .http_routes
                .iter()
                .map(|r| Arc::new(r.deep_clone()))
                .collect();
            hosts.insert(
                host_name.clone(),
                HostRoutes {
                    host_name,
                    host_header,
                    metrics: host.metrics.clone(),
                    paths: Vec::new(),
                    handoff: None,
                    https_routes,
                    http_routes,
                    tunnel: host.tunnel,
                },
            );
        }
        Self {
            hosts,
            tls: self.tls.clone(),
            gate: self.gate.as_ref().map(GateTarget::deep_clone),
            rate_limits: self.rate_limits.clone(),
            acme_hosts: FxHashMap::default(),
            missing_tls: Vec::new(),
        }
    }
}

pub struct HostRoutes {
    pub host_name: Arc<str>,
    pub host_header: HeaderValue,
    pub metrics: Arc<HostMetrics>,
    pub paths: Vec<Route>,
    pub handoff: Option<Route>,
    pub https_routes: Vec<Arc<Route>>,
    pub http_routes: Vec<Arc<Route>>,
    pub tunnel: bool,
}

impl HostRoutes {
    fn new(host_name: Arc<str>, host_header: HeaderValue, metrics: Arc<HostMetrics>) -> Self {
        Self {
            host_name,
            host_header,
            metrics,
            paths: Vec::new(),
            handoff: None,
            https_routes: Vec::new(),
            http_routes: Vec::new(),
            tunnel: false,
        }
    }
}

#[derive(Clone)]
pub struct Route {
    pub prefix: Box<str>,
    pub upstream: Authority,
    pub target: UpstreamTarget,
    pub tls: TlsMode,
    pub redirect: bool,
    /// Whether this route participates in in-process rate limiting (false for panel/portal).
    pub apply_rate_limits: bool,
    /// Whether Dymini Panel Access HTTP forward-auth is required for this route.
    pub access_gate: bool,
    /// Pre-validated Access bypass path prefixes for zero-hop short-circuiting.
    pub access_bypass_paths: Arc<[String]>,
    pub basic_auth: Option<(Arc<str>, Arc<str>)>,
}

impl Route {
    pub fn deep_clone(&self) -> Self {
        Self {
            prefix: self.prefix.clone(),
            upstream: self
                .upstream
                .as_str()
                .parse()
                .expect("validated upstream authority"),
            target: self.target.deep_clone(),
            tls: self.tls,
            redirect: self.redirect,
            apply_rate_limits: self.apply_rate_limits,
            access_gate: self.access_gate,
            access_bypass_paths: Arc::from(self.access_bypass_paths.to_vec()),
            basic_auth: self
                .basic_auth
                .as_ref()
                .map(|(u, h)| (Arc::from(u.as_ref()), Arc::from(h.as_ref()))),
        }
    }
}

#[derive(Clone)]
pub struct CertificateSources {
    pub custom_dir: PathBuf,
    pub legacy_acme: Option<PathBuf>,
    pub edge_acme: Option<PathBuf>,
    pub provider: Arc<CryptoProvider>,
    pub tunnel_cert: Arc<CertifiedKey>,
    /// Preserved across snapshot reloads so TLS 1.3/1.2 session tickets remain valid.
    pub ticketer: Arc<dyn ProducesTickets>,
    /// Preserved across snapshot reloads for stateful TLS session resumption.
    pub session_storage: Arc<dyn StoresServerSessions>,
    /// Shared lock-free metrics registry so per-host counters survive reloads.
    pub metrics: Arc<EdgeMetrics>,
}

impl CertificateSources {
    pub fn new(
        custom_dir: PathBuf,
        legacy_acme: Option<PathBuf>,
        edge_acme: Option<PathBuf>,
        provider: Arc<CryptoProvider>,
        metrics: Arc<EdgeMetrics>,
    ) -> Result<Self> {
        let tunnel_cert = tunnel_certificate(&provider)?;
        let ticketer = rustls::crypto::aws_lc_rs::Ticketer::new()
            .context("initialize TLS session ticketer")?;
        let session_storage = ServerSessionMemoryCache::new(8192);
        Ok(Self {
            custom_dir,
            legacy_acme,
            edge_acme,
            provider,
            tunnel_cert,
            ticketer,
            session_storage,
            metrics,
        })
    }
}

impl Snapshot {
    pub fn load(bytes: &[u8], sources: &CertificateSources) -> Result<Self> {
        let provider = &sources.provider;
        let config: EdgeConfig =
            serde_json::from_slice(bytes).context("parse edge configuration")?;
        config.validate()?;
        let tunnel_hosts: HashSet<_> = config.tunnel_hosts.iter().map(String::as_str).collect();
        let empty_bypass: Arc<[String]> = Arc::from([]);
        let rate_limits: Arc<[CompiledRule]> = config
            .rate_limits
            .iter()
            .map(CompiledRule::compile)
            .collect::<Vec<_>>()
            .into();
        let mut hosts: FxHashMap<Arc<str>, HostRoutes> = FxHashMap::default();
        for route in config.routes {
            let lower: Arc<str> = Arc::from(route.host.to_ascii_lowercase());
            let host = hosts.entry(lower.clone()).or_insert_with(|| {
                let header = HeaderValue::from_str(&lower).expect("validated host header");
                let host_metrics = sources.metrics.host_handle(&lower);
                HostRoutes::new(lower, header, host_metrics)
            });
            host.tunnel = tunnel_hosts.contains(route.host.as_str());
            if route.access_handoff && host.handoff.is_none() {
                let gate = config.gate.as_ref().expect("validated gate");
                let target = UpstreamTarget::new(&gate.panel_container, gate.panel_port)?;
                host.handoff = Some(Route {
                    prefix: "/_dymini_panel".into(),
                    upstream: target.authority_string().parse()?,
                    target,
                    tls: route.tls,
                    redirect: route.https_redirect,
                    apply_rate_limits: false,
                    access_gate: false,
                    access_bypass_paths: empty_bypass.clone(),
                    basic_auth: None,
                });
            }
            let target = UpstreamTarget::new(&route.container, route.port)?;
            let access_gate = route.access_required.unwrap_or(route.gate);
            let bypass: Arc<[String]> = if route.access_bypass_paths.is_empty() {
                empty_bypass.clone()
            } else {
                route.access_bypass_paths.into()
            };
            host.paths.push(Route {
                prefix: route.path_prefix.into_boxed_str(),
                upstream: target.authority_string().parse()?,
                target,
                tls: route.tls,
                redirect: route.https_redirect,
                apply_rate_limits: route.gate,
                access_gate,
                access_bypass_paths: bypass,
                basic_auth: route
                    .basic_auth_user
                    .zip(route.basic_auth_hash)
                    .map(|(u, h)| (Arc::from(u), Arc::from(h))),
            });
        }
        for host in hosts.values_mut() {
            host.paths
                .sort_by_key(|route| std::cmp::Reverse(route.prefix.len()));
            // Pre-build protocol-specific ordered route slices (handoff first) so
            // request dispatch performs a tight prefix scan with zero TLS-mode branches.
            for route in host.handoff.iter().chain(&host.paths) {
                let shared = Arc::new(route.clone());
                if host.tunnel || route.tls != TlsMode::None {
                    host.https_routes.push(shared.clone());
                }
                if !host.tunnel && (route.tls == TlsMode::None || route.redirect) {
                    host.http_routes.push(shared);
                }
            }
        }

        let mut certificates = match sources.legacy_acme.as_deref() {
            Some(path) => legacy_certificates(path, provider)?,
            None => FxHashMap::default(),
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
        let mut custom = FxHashMap::default();
        for material in config.certificates {
            let chain = fs::read(certificate_path(&sources.custom_dir, &material.cert_file))
                .with_context(|| format!("read certificate {}", material.cert_file))?;
            let key = fs::read(certificate_path(&sources.custom_dir, &material.key_file))
                .with_context(|| format!("read private key {}", material.key_file))?;
            insert_certificate(&mut custom, &chain, &key, provider)?;
        }
        let mut selected: FxHashMap<Arc<str>, Arc<CertifiedKey>> = FxHashMap::default();
        let mut acme_hosts = FxHashMap::default();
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
                acme_hosts.insert(name.to_string(), expiry);
            }
            if let Some(key) = certificate {
                selected.insert(name.clone(), key.clone());
            } else if host.tunnel {
                selected.insert(name.clone(), sources.tunnel_cert.clone());
            } else {
                missing_tls.push(name.to_string());
            }
        }
        missing_tls.sort_unstable();
        let resolver = Certificates(selected);
        let mut tls = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        tls.ticketer = sources.ticketer.clone();
        tls.session_storage = sources.session_storage.clone();
        tls.ignore_client_order = true;
        let gate = config
            .gate
            .map(|gate| -> Result<GateTarget> {
                let upstream = UpstreamTarget::new(&gate.panel_container, gate.panel_port)?;
                let uri = format!("/api/v1/edge/gate?k={}", gate.secret).parse::<Uri>()?;
                Ok(GateTarget { upstream, uri })
            })
            .transpose()?;
        Ok(Self {
            hosts,
            tls: Arc::new(tls),
            gate,
            rate_limits,
            acme_hosts,
            missing_tls,
        })
    }
}

fn matching_certificate<'a>(
    certificates: &'a FxHashMap<String, Arc<CertifiedKey>>,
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
) -> Result<FxHashMap<String, Arc<CertifiedKey>>> {
    let bytes = fs::read(path).context("read Traefik ACME storage")?;
    let mut certificates = FxHashMap::default();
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
    certificates: &mut FxHashMap<String, Arc<CertifiedKey>>,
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
    let signing_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let cert =
        rcgen::CertificateParams::new(vec!["dymini-edge".into()])?.self_signed(&signing_key)?;
    let key = PrivateKeyDer::try_from(signing_key.serialize_der()).map_err(anyhow::Error::msg)?;
    Ok(Arc::new(CertifiedKey::from_der(
        vec![cert.der().clone()],
        key,
        provider,
    )?))
}

#[derive(Debug)]
struct Certificates(FxHashMap<Arc<str>, Arc<CertifiedKey>>);

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name()?;
        if let Some(found) = self.0.get(name) {
            return Some(found.clone());
        }
        // Zero-allocation ASCII lowercase fallback on stack.
        let bytes = name.as_bytes();
        if bytes.len() <= 253 {
            let mut buf = [0u8; 253];
            for (dst, &src) in buf.iter_mut().zip(bytes) {
                *dst = src.to_ascii_lowercase();
            }
            if let Ok(lower) = std::str::from_utf8(&buf[..bytes.len()]) {
                return self.0.get(lower).cloned();
            }
        }
        None
    }
}
