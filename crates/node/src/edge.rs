//! An independent Docker job owns the transition, including recovery if the
//! panel or its agent disconnects while the public ports are being handed over.

use std::collections::HashMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use base64::Engine;
use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, ContainerStateStatusEnum, EndpointSettings,
    HostConfig, NetworkConnectRequest, NetworkingConfig, PortBinding, RestartPolicy,
    RestartPolicyNameEnum,
};
use bollard::query_parameters::CreateContainerOptionsBuilder;
use dymini_panel_core::{
    validate_pinned_image, EdgeConfig, EdgeEngine, EdgePhase, EdgeReport, EdgeStatus, EdgeSwitch,
    Error, NodeDriver, EDGE_CONTAINER, EDGE_ROUTES_FILE, PROXY_CPU_SHARES, PROXY_NETWORK,
    TRAEFIK_CONTAINER,
};

use crate::LocalDriver;

const SWITCHER: &str = "dymini-edge-switch";
const CANDIDATE: &str = "dymini-edge-probe";
const ROOT: &str = "/var/lib/dymini-panel";
const REPORT: &str = "edge/switch.json";
const EDGE_UID: u32 = 10001;
const HTTP: u16 = 80;
const HTTPS: u16 = 443;

pub async fn status(driver: &LocalDriver) -> Result<EdgeStatus, Error> {
    let traefik = running(driver, TRAEFIK_CONTAINER).await?;
    let edge = running(driver, EDGE_CONTAINER).await?;
    Ok(EdgeStatus {
        engine: match (traefik, edge) {
            (true, false) => Some(EdgeEngine::Traefik),
            (false, true) => Some(EdgeEngine::DyminiEdge),
            _ => None,
        },
        switching: inspect(driver, SWITCHER)
            .await?
            .and_then(|node| node.state)
            .is_some_and(|state| {
                matches!(
                    state.status,
                    Some(
                        ContainerStateStatusEnum::CREATED
                            | ContainerStateStatusEnum::RUNNING
                            | ContainerStateStatusEnum::RESTARTING
                    )
                )
            }),
        report: match std::fs::read(driver.root.join(REPORT)) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(LocalDriver::node)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(LocalDriver::node(error)),
        },
    })
}

pub async fn launch(driver: &LocalDriver, request: &EdgeSwitch) -> Result<(), Error> {
    validate_pinned_image(&request.image)?;
    let request_json = serde_json::to_string(request).map_err(LocalDriver::node)?;
    if let Some(existing) = inspect(driver, SWITCHER).await? {
        let state = existing.state.and_then(|state| state.status);
        if state == Some(ContainerStateStatusEnum::CREATED)
            && existing
                .config
                .and_then(|config| config.cmd)
                .as_ref()
                .and_then(|args| args.get(1))
                == Some(&request_json)
        {
            return driver.start_container(SWITCHER).await;
        }
        if matches!(
            state,
            Some(
                ContainerStateStatusEnum::CREATED
                    | ContainerStateStatusEnum::RUNNING
                    | ContainerStateStatusEnum::RESTARTING
            )
        ) {
            return Err(Error::Node("an edge switch is already running".into()));
        }
        driver.remove_container(SWITCHER, false).await?;
    }
    if driver
        .docker()?
        .inspect_image(&request.image)
        .await
        .is_err()
    {
        driver.pull_image(&request.image, None).await?;
    }
    let socket = driver
        .socket
        .as_deref()
        .unwrap_or(Path::new("/var/run/docker.sock"));
    let id = create(
        driver,
        SWITCHER,
        ContainerCreateBody {
            image: Some(request.image.clone()),
            user: Some("0:0".into()),
            cmd: Some(vec![
                "--switch-job".into(),
                request_json,
                "--node-data".into(),
                driver.root.to_string_lossy().into_owned(),
            ]),
            host_config: Some(HostConfig {
                binds: Some(vec![
                    format!("{}:/var/run/docker.sock", socket.display()),
                    format!("{}:{ROOT}", driver.root.display()),
                ]),
                network_mode: Some("host".into()),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::ON_FAILURE),
                    maximum_retry_count: Some(3),
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    driver.start_container(&id).await
}

/// Entrypoint run by the detached switch container. Its mounted data directory
/// has the same files as the host, and the candidate bind mounts use host paths.
pub async fn run(
    driver: &LocalDriver,
    host_data: &Path,
    request: &EdgeSwitch,
) -> Result<(), Error> {
    validate_pinned_image(&request.image)?;
    let old = request.engine.other().container();
    let new = request.engine.container();
    let previous = status(driver).await?;
    if previous.report.as_ref().is_some_and(|report| {
        report.requested == request.engine && report.phase == EdgePhase::Switching
    }) {
        restore(driver, old, new).await?;
        return report(
            driver,
            request,
            EdgePhase::RolledBack,
            "Recovered the previous proxy after the switch job restarted.",
        );
    }
    report(
        driver,
        request,
        EdgePhase::Validating,
        "Checking the proxy and its routes.",
    )?;
    if previous.engine == Some(request.engine) {
        return report(
            driver,
            request,
            EdgePhase::Complete,
            "The requested proxy is already active.",
        );
    }
    if previous.engine != Some(request.engine.other()) {
        return report(
            driver,
            request,
            EdgePhase::Failed,
            "The previous proxy is unavailable or both proxies are running.",
        );
    }
    if let Err(error) = prepare(driver, host_data, request).await {
        return report(driver, request, EdgePhase::Failed, &error.to_string());
    }

    report(
        driver,
        request,
        EdgePhase::Switching,
        "Handing traffic to the requested proxy.",
    )?;
    let switched = async {
        driver.stop_container(old, 2).await?;
        driver.start_container(new).await?;
        check(driver, new, true).await
    }
    .await;
    if let Err(error) = switched {
        restore(driver, old, new).await?;
        return report(
            driver,
            request,
            EdgePhase::RolledBack,
            &format!("The previous proxy was restored. {error}"),
        );
    }
    report(
        driver,
        request,
        EdgePhase::Complete,
        "The requested proxy is serving traffic.",
    )
}

async fn prepare(
    driver: &LocalDriver,
    host_data: &Path,
    request: &EdgeSwitch,
) -> Result<(), Error> {
    let traefik = inspect(driver, TRAEFIK_CONTAINER)
        .await?
        .ok_or_else(|| Error::Node("Traefik is unavailable for rollback".into()))?;
    if request.engine == EdgeEngine::Traefik {
        return export_edge_certificates(driver);
    }
    let routes = load_routes(driver)?;
    routes.validate()?;

    let bindings = public_bindings(&traefik)?;
    let network = traefik
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .ok_or_else(|| Error::Node("Traefik has no Docker networks".into()))?;
    if !network.contains_key(PROXY_NETWORK) {
        return Err(Error::Node(
            "Traefik is not attached to the Panel proxy network".into(),
        ));
    }

    stage_certificates(driver)?;
    remove_if_present(driver, CANDIDATE).await?;
    if running(driver, EDGE_CONTAINER).await? {
        return Err(Error::Node("Dymini Edge is already running".into()));
    }
    remove_if_present(driver, EDGE_CONTAINER).await?;
    let email = legacy_email(driver)?;
    let candidate = create_edge(
        driver,
        host_data,
        &request.image,
        CANDIDATE,
        HashMap::new(),
        false,
        email.as_deref(),
    )
    .await?;
    let validation = async {
        driver.start_container(&candidate).await?;
        check(driver, CANDIDATE, false).await
    }
    .await;
    remove_if_present(driver, CANDIDATE).await?;
    validation?;

    let edge = create_edge(
        driver,
        host_data,
        &request.image,
        EDGE_CONTAINER,
        bindings,
        true,
        email.as_deref(),
    )
    .await?;
    for network_name in network.keys().filter(|name| name.as_str() != PROXY_NETWORK) {
        driver
            .docker()?
            .connect_network(
                network_name,
                NetworkConnectRequest {
                    container: edge.clone(),
                    endpoint_config: Some(EndpointSettings {
                        aliases: Some(vec![TRAEFIK_CONTAINER.into(), "rudder-traefik".into()]),
                        ..Default::default()
                    }),
                },
            )
            .await
            .map_err(LocalDriver::node)?;
    }
    Ok(())
}

async fn create_edge(
    driver: &LocalDriver,
    host_data: &Path,
    image: &str,
    name: &str,
    bindings: HashMap<String, Option<Vec<PortBinding>>>,
    production: bool,
    email: Option<&str>,
) -> Result<String, Error> {
    let mut command = vec![
        "--config".into(),
        format!("{ROOT}/{EDGE_ROUTES_FILE}"),
        "--http".into(),
        format!("0.0.0.0:{HTTP}"),
        "--https".into(),
        format!("0.0.0.0:{HTTPS}"),
        "--certificate-dir".into(),
        format!("{ROOT}/traefik/certs"),
        "--legacy-acme".into(),
        format!("{ROOT}/edge/imported-acme.json"),
    ];
    if production {
        command.extend(["--acme-state-dir".into(), format!("{ROOT}/edge/acme")]);
        if let Some(email) = email {
            command.extend(["--acme-email".into(), email.into()]);
        }
    } else {
        command.extend(["--require-certificates".into(), "--check-upstreams".into()]);
    }
    let aliases = production.then(|| vec![TRAEFIK_CONTAINER.into(), "rudder-traefik".into()]);
    create(
        driver,
        name,
        ContainerCreateBody {
            image: Some(image.into()),
            cmd: Some(command),
            exposed_ports: Some(vec!["80/tcp".into(), "443/tcp".into()]),
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    PROXY_NETWORK.into(),
                    EndpointSettings {
                        aliases,
                        ..Default::default()
                    },
                )])),
            }),
            host_config: Some(HostConfig {
                binds: Some(vec![
                    format!("{}:{ROOT}/edge:ro", host_data.join("edge").display()),
                    format!(
                        "{}:{ROOT}/edge/acme:rw",
                        host_data.join("edge/acme").display()
                    ),
                    format!(
                        "{}:{ROOT}/traefik/certs:ro",
                        host_data.join("traefik/certs").display()
                    ),
                ]),
                network_mode: Some(PROXY_NETWORK.into()),
                port_bindings: Some(bindings),
                cpu_shares: production.then_some(PROXY_CPU_SHARES),
                memory_reservation: production.then_some(64 * 1024 * 1024),
                restart_policy: Some(RestartPolicy {
                    name: Some(if production {
                        RestartPolicyNameEnum::UNLESS_STOPPED
                    } else {
                        RestartPolicyNameEnum::NO
                    }),
                    maximum_retry_count: None,
                }),
                readonly_rootfs: Some(true),
                cap_drop: Some(vec!["ALL".into()]),
                security_opt: Some(vec!["no-new-privileges".into()]),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
}

async fn check(driver: &LocalDriver, container: &str, published: bool) -> Result<(), Error> {
    let mut last_problem = format!("{container} did not open its HTTP and HTTPS listeners");
    let ready = async {
        loop {
            if !running(driver, container).await? {
                let detail = if container == CANDIDATE {
                    driver
                        .container_logs(container, 4)
                        .await
                        .ok()
                        .and_then(|output| {
                            output
                                .lines()
                                .find(|line| line.starts_with("Error:"))
                                .map(str::to_owned)
                        })
                } else {
                    None
                };
                return Err(Error::Node(detail.unwrap_or_else(|| {
                    format!("{container} exited before it was ready")
                })));
            }
            if driver.tcp_ready(container, HTTP).await?
                && driver.tcp_ready(container, HTTPS).await?
            {
                match check_traffic(driver, container, published).await {
                    Ok(()) => return Ok(()),
                    Err(error) => last_problem = error.to_string(),
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    match tokio::time::timeout(Duration::from_secs(12), ready).await {
        Ok(result) => result,
        Err(_) => Err(Error::Node(last_problem)),
    }
}

async fn check_traffic(
    driver: &LocalDriver,
    container: &str,
    published: bool,
) -> Result<(), Error> {
    let node = inspect(driver, container)
        .await?
        .ok_or_else(|| Error::Node(format!("{container} disappeared while probing it")))?;
    if published {
        let published_ports = node
            .network_settings
            .and_then(|settings| settings.ports)
            .unwrap_or_default();
        for entries in published_ports.values().flatten() {
            for entry in entries {
                let (Some(ip), Some(port)) = (entry.host_ip.as_deref(), entry.host_port.as_deref())
                else {
                    continue;
                };
                let address = probe_ip(ip)?;
                tokio::net::TcpStream::connect((
                    address,
                    port.parse::<u16>().map_err(LocalDriver::node)?,
                ))
                .await
                .map_err(LocalDriver::node)?;
            }
        }
    }
    let config = load_routes(driver)?;
    if let Some(route) = config
        .routes
        .into_iter()
        .find(|route| route.name == "panel")
    {
        let ip = driver
            .container_ipv4(container)
            .await?
            .ok_or_else(|| Error::Node("proxy has no IPv4 address".into()))?;
        let tunnel = config.tunnel_hosts.contains(&route.host);
        let port = if tunnel || route.tls != dymini_panel_core::TlsMode::None {
            HTTPS
        } else {
            HTTP
        };
        let url = format!(
            "{}://{}/api/health",
            if port == HTTPS { "https" } else { "http" },
            route.host
        );
        let response = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(true)
            .resolve(
                &route.host,
                (ip.parse::<IpAddr>().map_err(LocalDriver::node)?, port).into(),
            )
            .build()
            .map_err(LocalDriver::node)?
            .get(url)
            .send()
            .await
            .map_err(LocalDriver::node)?;
        if !response.status().is_success() {
            return Err(Error::Node(format!(
                "Panel health through proxy returned {}",
                response.status()
            )));
        }
    }
    Ok(())
}

fn probe_ip(binding: &str) -> Result<IpAddr, Error> {
    match binding {
        "" | "0.0.0.0" => Ok(std::net::Ipv4Addr::LOCALHOST.into()),
        "::" => Ok(std::net::Ipv6Addr::LOCALHOST.into()),
        ip => ip.parse().map_err(LocalDriver::node),
    }
}

async fn restore(driver: &LocalDriver, old: &str, new: &str) -> Result<(), Error> {
    if running(driver, new).await? {
        driver.stop_container(new, 1).await?;
    }
    if !running(driver, old).await? {
        driver.start_container(old).await?;
    }
    check(driver, old, true).await
}

fn load_routes(driver: &LocalDriver) -> Result<EdgeConfig, Error> {
    let bytes = std::fs::read(driver.root.join(EDGE_ROUTES_FILE)).map_err(LocalDriver::node)?;
    serde_json::from_slice(&bytes).map_err(LocalDriver::node)
}

fn stage_certificates(driver: &LocalDriver) -> Result<(), Error> {
    let directory = driver.root.join("edge/acme");
    std::fs::create_dir_all(&directory).map_err(LocalDriver::node)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{chown, PermissionsExt};
        chown(&directory, Some(EDGE_UID), Some(EDGE_UID)).map_err(LocalDriver::node)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .map_err(LocalDriver::node)?;
    }
    let legacy = legacy_store(driver)?;
    let sanitized = serde_json::json!({"letsencrypt": {
        "Certificates": legacy.pointer("/letsencrypt/Certificates"),
    }});
    let bytes = serde_json::to_vec(&sanitized).map_err(LocalDriver::node)?;
    write_file(
        &driver.root.join("edge/imported-acme.json"),
        &bytes,
        Some(EDGE_UID),
    )
}

fn export_edge_certificates(driver: &LocalDriver) -> Result<(), Error> {
    let mut store = legacy_store(driver)?;
    if store.is_null() {
        store = serde_json::json!({});
    }
    let resolver = store
        .as_object_mut()
        .ok_or_else(|| Error::Node("invalid Traefik ACME store".into()))?
        .entry("letsencrypt")
        .or_insert_with(|| serde_json::json!({}));
    let certificates = resolver
        .as_object_mut()
        .ok_or_else(|| Error::Node("invalid Traefik ACME resolver".into()))?
        .entry("Certificates")
        .or_insert_with(|| serde_json::json!([]));
    if certificates.is_null() {
        *certificates = serde_json::json!([]);
    }
    let certificates = certificates
        .as_array_mut()
        .ok_or_else(|| Error::Node("invalid Traefik ACME certificates".into()))?;
    let config = load_routes(driver)?;
    config.validate()?;
    let mut changed = false;
    for route in &config.routes {
        if route.tls != dymini_panel_core::TlsMode::LetsEncrypt
            || config.tunnel_hosts.contains(&route.host)
        {
            continue;
        }
        let host = route.host.to_ascii_lowercase();
        let pem = match std::fs::read_to_string(
            driver.root.join("edge/acme").join(format!("{host}.pem")),
        ) {
            Ok(pem) => pem,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(LocalDriver::node(error)),
        };
        let key_start = pem.find("-----BEGIN PRIVATE KEY-----").ok_or_else(|| {
            Error::Node("Edge ACME certificate does not contain a private key".into())
        })?;
        let (chain, key) = pem.split_at(key_start);
        let encode = base64::engine::general_purpose::STANDARD;
        certificates.retain(|certificate| {
            certificate
                .pointer("/domain/main")
                .and_then(|name| name.as_str())
                != Some(&host)
        });
        certificates.push(serde_json::json!({
            "domain": {"main": host},
            "certificate": encode.encode(chain),
            "key": encode.encode(key),
            "Store": "default",
        }));
        changed = true;
    }
    if changed {
        let bytes = serde_json::to_vec(&store).map_err(LocalDriver::node)?;
        write_file(&driver.root.join("traefik/acme.json"), &bytes, None)?;
    }
    Ok(())
}

fn legacy_store(driver: &LocalDriver) -> Result<serde_json::Value, Error> {
    let path = driver.root.join("traefik/acme.json");
    match std::fs::read(path) {
        Ok(bytes) if !bytes.is_empty() => serde_json::from_slice(&bytes).map_err(LocalDriver::node),
        Ok(_) => Ok(serde_json::Value::Null),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Value::Null),
        Err(error) => Err(LocalDriver::node(error)),
    }
}

fn legacy_email(driver: &LocalDriver) -> Result<Option<String>, Error> {
    Ok(legacy_store(driver)?
        .pointer("/letsencrypt/Account/Email")
        .and_then(|v| v.as_str())
        .map(str::to_owned))
}

fn public_bindings(
    info: &ContainerInspectResponse,
) -> Result<HashMap<String, Option<Vec<PortBinding>>>, Error> {
    let bindings = info
        .host_config
        .as_ref()
        .and_then(|host| host.port_bindings.clone())
        .unwrap_or_default();
    if bindings
        .keys()
        .any(|port| !matches!(port.as_str(), "80/tcp" | "443/tcp"))
    {
        return Err(Error::Node(
            "custom Traefik port mappings are not managed by Dymini Edge".into(),
        ));
    }
    Ok(bindings)
}

fn report(
    driver: &LocalDriver,
    request: &EdgeSwitch,
    phase: EdgePhase,
    message: &str,
) -> Result<(), Error> {
    let report = EdgeReport {
        requested: request.engine,
        phase,
        message: message.into(),
    };
    let bytes = serde_json::to_vec(&report).map_err(LocalDriver::node)?;
    write_file(&driver.root.join(REPORT), &bytes, Some(EDGE_UID))
}

fn write_file(path: &Path, bytes: &[u8], owner: Option<u32>) -> Result<(), Error> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("edge data parent"))
        .map_err(LocalDriver::node)?;
    file.write_all(bytes).map_err(LocalDriver::node)?;
    file.as_file().sync_all().map_err(LocalDriver::node)?;
    #[cfg(unix)]
    if let Some(owner) = owner {
        std::os::unix::fs::chown(file.path(), Some(owner), Some(owner))
            .map_err(LocalDriver::node)?;
    }
    file.persist(path).map_err(LocalDriver::node)?;
    std::fs::File::open(path.parent().expect("edge data parent"))
        .and_then(|directory| directory.sync_all())
        .map_err(LocalDriver::node)?;
    Ok(())
}

async fn running(driver: &LocalDriver, name: &str) -> Result<bool, Error> {
    Ok(inspect(driver, name)
        .await?
        .and_then(|info| info.state)
        .and_then(|state| state.running)
        .unwrap_or(false))
}

async fn remove_if_present(driver: &LocalDriver, name: &str) -> Result<(), Error> {
    if inspect(driver, name).await?.is_some() {
        driver.remove_container(name, true).await?;
    }
    Ok(())
}

async fn inspect(
    driver: &LocalDriver,
    name: &str,
) -> Result<Option<ContainerInspectResponse>, Error> {
    match driver.docker()?.inspect_container(name, None).await {
        Ok(info) => Ok(Some(info)),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(None),
        Err(error) => Err(LocalDriver::node(error)),
    }
}

async fn create(
    driver: &LocalDriver,
    name: &str,
    body: ContainerCreateBody,
) -> Result<String, Error> {
    let options = CreateContainerOptionsBuilder::default().name(name).build();
    let created = driver
        .docker()?
        .create_container(Some(options), body)
        .await
        .map_err(LocalDriver::node)?;
    Ok(created.id)
}
