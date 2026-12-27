//! Rewrite a user's compose file so it runs under a Dymini Panel project name and
//! routed services join the shared proxy network.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

use crate::{validate_name, Error, PROXY_NETWORK};

/// Largest compose file accepted, in bytes.
pub const MAX_COMPOSE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackService {
    pub name: String,
    /// Container name Traefik routes to on the proxy network.
    pub container: String,
    pub image: Option<String>,
    /// The service has a `build:` section, so deploying builds it from source.
    pub build: bool,
    pub routed: bool,
}

#[derive(Debug, Clone)]
pub struct StackPlan {
    pub yaml: String,
    pub services: Vec<StackService>,
    pub warnings: Vec<String>,
}

/// Runtime resource names retained by a database after it leaves the stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedComposeDatabase {
    pub component: String,
    /// Compose resource key to the existing name on the Docker host.
    pub networks: BTreeMap<String, String>,
    pub volumes: BTreeMap<String, String>,
}

/// Remove adopted components from the source used to generate Compose plans.
/// The old Compose project still contains the adopted containers, so the
/// caller must also disable orphan cleanup when running the rewritten file.
pub fn detach_compose_databases(
    source: &str,
    detached: &[DetachedComposeDatabase],
) -> Result<String, Error> {
    let mut doc: Value = serde_yaml_ng::from_str(source)
        .map_err(|error| Error::Validation(format!("compose file is not valid YAML: {error}")))?;
    doc.apply_merge()
        .map_err(|error| Error::Validation(format!("compose merge keys: {error}")))?;
    let root = doc
        .as_mapping_mut()
        .ok_or_else(|| Error::Validation("compose file must be a mapping".into()))?;
    if root.contains_key("include") {
        return Err(Error::Validation(
            "Database extraction needs a Compose file with all services declared directly.".into(),
        ));
    }
    let services = root
        .get_mut("services")
        .and_then(Value::as_mapping_mut)
        .ok_or_else(|| Error::Validation("compose file has no services".into()))?;
    for database in detached {
        if let Some(Value::Mapping(service)) = services.get(database.component.as_str()) {
            if service.contains_key("volumes_from")
                || ["network_mode", "ipc", "pid", "uts"]
                    .into_iter()
                    .any(|field| {
                        service
                            .get(field)
                            .and_then(Value::as_str)
                            .is_some_and(|mode| {
                                mode.starts_with("service:") || mode.starts_with("container:")
                            })
                    })
            {
                return Err(Error::Validation(format!(
                    "Database '{}' depends on the runtime of another container.",
                    database.component
                )));
            }
        }
        services.remove(database.component.as_str());
    }
    if services.is_empty() {
        return Err(Error::Validation(
            "The source stack must have at least one remaining service.".into(),
        ));
    }
    for (name, spec) in services {
        let name = name.as_str().unwrap_or_default();
        let Some(service) = spec.as_mapping_mut() else {
            return Err(Error::Validation(format!(
                "service '{name}' must be a mapping"
            )));
        };
        if service.contains_key("extends") {
            return Err(Error::Validation(
                "Database extraction needs remaining Compose services declared without extends."
                    .into(),
            ));
        }
        for database in detached {
            remove_detached_dependency(name, service, &database.component)?;
        }
    }
    for database in detached {
        externalize_resources(root, "networks", &database.networks)?;
        externalize_resources(root, "volumes", &database.volumes)?;
    }
    serde_yaml_ng::to_string(&doc)
        .map_err(|error| Error::Validation(format!("could not write compose file: {error}")))
}

fn remove_detached_dependency(
    name: &str,
    service: &mut Mapping,
    component: &str,
) -> Result<(), Error> {
    for field in ["network_mode", "ipc", "pid", "uts"] {
        if service
            .get(field)
            .and_then(Value::as_str)
            .and_then(|mode| mode.strip_prefix("service:"))
            == Some(component)
        {
            return Err(Error::Validation(format!(
                "Compose service '{name}' shares '{field}' with database '{component}'."
            )));
        }
    }
    for field in ["links", "volumes_from"] {
        if service
            .get(field)
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|entry| entry.split(':').next() == Some(component))
        {
            return Err(Error::Validation(format!(
                "Compose service '{name}' references database '{component}' in '{field}'."
            )));
        }
    }
    if let Some(dependencies) = service.get_mut("depends_on") {
        let empty = match dependencies {
            Value::Sequence(items) => {
                items.retain(|item| item.as_str() != Some(component));
                items.is_empty()
            }
            Value::Mapping(items) => {
                items.remove(component);
                items.is_empty()
            }
            _ => {
                return Err(Error::Validation(format!(
                    "Invalid depends_on for '{name}'."
                )))
            }
        };
        if empty {
            service.remove("depends_on");
        }
    }
    Ok(())
}

fn externalize_resources(
    root: &mut Mapping,
    category: &str,
    names: &BTreeMap<String, String>,
) -> Result<(), Error> {
    if names.is_empty() {
        return Ok(());
    }
    let value = root.entry(key(category)).or_insert(Value::Null);
    if value.is_null() {
        *value = Value::Mapping(Mapping::new());
    }
    let resources = value
        .as_mapping_mut()
        .ok_or_else(|| Error::Validation(format!("top-level {category} must be a mapping")))?;
    for (resource, actual_name) in names {
        let definition = Mapping::from_iter([
            (key("name"), key(&actual_name.replace('$', "$$"))),
            (key("external"), Value::Bool(true)),
        ]);
        resources.insert(key(resource), Value::Mapping(definition));
    }
    Ok(())
}

fn key(name: &str) -> Value {
    Value::String(name.to_owned())
}

/// Compose service names: letters, digits, `.`, `_`, `-`, starting with a letter or digit.
pub fn validate_compose_service(name: &str) -> Result<(), Error> {
    let valid = !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(Error::Validation(format!(
            "Compose service name '{name}' must be 1 to 63 ASCII letters, digits, dots, underscores, or hyphens, starting with a letter or digit."
        )))
    }
}

/// Parse and rewrite `source`:
///
/// - top-level `name` becomes `project`;
/// - `container_name` values gain the `project-` prefix;
/// - every service gets `dymini-panel.*` labels;
/// - services in `routed` join the external `dymini-panel-proxy` network;
/// - when `isolate` is set, published host ports become container-only
///   `expose` entries so another app can listen on the same port.
///
/// Routing itself is written by the panel to Traefik's file provider and
/// targets [`StackService::container`].
pub fn transform_compose(
    project: &str,
    source: &str,
    routed: &[&str],
    isolate: bool,
) -> Result<StackPlan, Error> {
    validate_name(project)?;
    if source.len() > MAX_COMPOSE_BYTES {
        return Err(Error::Validation(
            "compose file is larger than 256 KiB".into(),
        ));
    }
    let mut doc: Value = serde_yaml_ng::from_str(source)
        .map_err(|error| Error::Validation(format!("compose file is not valid YAML: {error}")))?;
    doc.apply_merge()
        .map_err(|error| Error::Validation(format!("compose merge keys: {error}")))?;
    let root = doc
        .as_mapping_mut()
        .ok_or_else(|| Error::Validation("compose file must be a mapping".into()))?;
    let mut warnings = Vec::new();
    if let Some(Value::String(name)) = root.get("name") {
        if name != project {
            warnings.push(format!(
                "top-level name '{name}' is replaced by '{project}'"
            ));
        }
    }
    root.remove("version");
    root.insert(key("name"), key(project));

    for name in routed {
        validate_compose_service(name)?;
    }
    let services = root
        .get_mut("services")
        .and_then(Value::as_mapping_mut)
        .filter(|services| !services.is_empty())
        .ok_or_else(|| Error::Validation("compose file has no services".into()))?;
    let mut out = Vec::new();
    for (service_key, body) in services.iter_mut() {
        let name = service_key
            .as_str()
            .ok_or_else(|| Error::Validation("service names must be strings".into()))?
            .to_owned();
        validate_compose_service(&name)?;
        let service = body
            .as_mapping_mut()
            .ok_or_else(|| Error::Validation(format!("service '{name}' must be a mapping")))?;
        let is_routed = routed.contains(&name.as_str());
        let container = match service.get("container_name") {
            Some(Value::String(custom)) => {
                validate_compose_service(custom)?;
                let prefixed = if custom.starts_with(&format!("{project}-")) {
                    custom.clone()
                } else {
                    format!("{project}-{custom}")
                };
                service.insert(key("container_name"), key(&prefixed));
                prefixed
            }
            Some(_) => {
                return Err(Error::Validation(format!(
                    "service '{name}' has a non-string container_name"
                )))
            }
            None => format!("{project}-{name}-1"),
        };
        if isolate {
            unpublish_ports(service, &name, &mut warnings)?;
        }
        if is_routed {
            if let Some(mode) = service.get("network_mode").and_then(Value::as_str) {
                return Err(Error::Validation(format!(
                    "service '{name}' uses network_mode '{mode}' and cannot be routed by Traefik"
                )));
            }
            attach_proxy_network(service, &name)?;
            if !isolate && service.contains_key("ports") {
                warnings.push(format!(
                    "service '{name}' publishes host ports; Traefik reaches it on {PROXY_NETWORK}, so they are usually unnecessary"
                ));
            }
            let replicas = service
                .get("deploy")
                .and_then(|deploy| deploy.get("replicas"))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            if replicas > 1 {
                warnings.push(format!(
                    "service '{name}' has {replicas} replicas; Traefik routes to the first one"
                ));
            }
        }
        add_labels(service, project, &name)?;
        if !service.contains_key("oom_score_adj") {
            // Under memory pressure the kernel kills stack containers before the panel.
            service.insert(
                key("oom_score_adj"),
                Value::Number(crate::WORKLOAD_OOM_SCORE_ADJ.into()),
            );
        }
        out.push(StackService {
            image: service
                .get("image")
                .and_then(Value::as_str)
                .map(str::to_owned),
            build: service.contains_key("build"),
            name,
            container,
            routed: is_routed,
        });
    }
    for name in routed {
        if !out.iter().any(|service| service.name == *name) {
            return Err(Error::Validation(format!(
                "domain targets service '{name}', which is not in the compose file"
            )));
        }
    }
    if out.iter().any(|service| service.routed) {
        let networks = root
            .entry(key("networks"))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if networks.is_null() {
            *networks = Value::Mapping(Mapping::new());
        }
        let networks = networks
            .as_mapping_mut()
            .ok_or_else(|| Error::Validation("top-level networks must be a mapping".into()))?;
        let mut proxy = Mapping::new();
        proxy.insert(key("name"), key(PROXY_NETWORK));
        proxy.insert(key("external"), Value::Bool(true));
        networks.insert(key(PROXY_NETWORK), Value::Mapping(proxy));
    }
    let yaml = serde_yaml_ng::to_string(&doc)
        .map_err(|error| Error::Validation(format!("could not write compose file: {error}")))?;
    Ok(StackPlan {
        yaml,
        services: out,
        warnings,
    })
}

/// Turn `ports` into `expose` so Docker does not bind a host port.
fn unpublish_ports(
    service: &mut Mapping,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    let Some(ports) = service.remove("ports") else {
        return Ok(());
    };
    let mut exposed = Vec::new();
    match ports {
        Value::Sequence(items) => {
            for item in items {
                match item {
                    Value::String(spec) => {
                        if let Some(token) = container_port_token(&spec) {
                            exposed.push(key(&token));
                        }
                    }
                    Value::Mapping(map) => {
                        let target = map.get("target").and_then(port_text).ok_or_else(|| {
                            Error::Validation(format!(
                                "service '{name}' has a port without a target"
                            ))
                        })?;
                        let protocol = map.get("protocol").and_then(Value::as_str).unwrap_or("tcp");
                        if protocol != "tcp" && protocol != "udp" {
                            return Err(Error::Validation(format!(
                                "service '{name}' has an unsupported port protocol"
                            )));
                        }
                        let token = if protocol == "tcp" {
                            target
                        } else {
                            format!("{target}/{protocol}")
                        };
                        exposed.push(key(&token));
                    }
                    _ => {
                        return Err(Error::Validation(format!(
                            "service '{name}' has an invalid port"
                        )))
                    }
                }
            }
        }
        _ => {
            return Err(Error::Validation(format!(
                "service '{name}' ports must be a list"
            )))
        }
    }
    if !exposed.is_empty() {
        match service.get_mut("expose") {
            Some(Value::Sequence(existing)) => existing.extend(exposed),
            _ => {
                service.insert(key("expose"), Value::Sequence(exposed));
            }
        }
    }
    warnings.push(format!(
        "service '{name}' is not published on the host; reach it through a domain on {PROXY_NETWORK}"
    ));
    Ok(())
}

fn port_text(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => number.as_u64().map(|port| port.to_string()),
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

/// Container port from compose short syntax: `80`, `8080:80`, `127.0.0.1:8080:80/tcp`.
fn container_port_token(spec: &str) -> Option<String> {
    let spec = spec.trim();
    let (main, protocol) = spec.split_once('/').unwrap_or((spec, "tcp"));
    if protocol != "tcp" && protocol != "udp" {
        return None;
    }
    let port = match main.split(':').collect::<Vec<_>>().as_slice() {
        [only] => *only,
        [_, port] => *port,
        [_, _, port] => *port,
        _ => return None,
    };
    let number: u32 = port.parse().ok()?;
    if !(1..=65535).contains(&number) {
        return None;
    }
    if protocol == "tcp" {
        Some(port.to_owned())
    } else {
        Some(format!("{port}/{protocol}"))
    }
}

fn attach_proxy_network(service: &mut Mapping, name: &str) -> Result<(), Error> {
    let proxy = key(PROXY_NETWORK);
    match service.get_mut("networks") {
        None | Some(Value::Null) => {
            service.insert(
                key("networks"),
                Value::Sequence(vec![key("default"), proxy]),
            );
        }
        Some(Value::Sequence(list)) => {
            if !list.contains(&proxy) {
                list.push(proxy);
            }
        }
        Some(Value::Mapping(map)) => {
            if !map.contains_key(&proxy) {
                map.insert(proxy, Value::Null);
            }
        }
        Some(_) => {
            return Err(Error::Validation(format!(
                "service '{name}' has an invalid networks value"
            )))
        }
    }
    Ok(())
}

fn add_labels(service: &mut Mapping, project: &str, name: &str) -> Result<(), Error> {
    let mut labels = match service.remove("labels") {
        None | Some(Value::Null) => Mapping::new(),
        Some(Value::Mapping(map)) => map,
        Some(Value::Sequence(list)) => {
            let mut map = Mapping::new();
            for item in list {
                let text = item.as_str().ok_or_else(|| {
                    Error::Validation(format!("service '{name}' has a non-string label"))
                })?;
                let (label, value) = text.split_once('=').unwrap_or((text, ""));
                map.insert(key(label), key(value));
            }
            map
        }
        Some(_) => {
            return Err(Error::Validation(format!(
                "service '{name}' has invalid labels"
            )))
        }
    };
    labels.insert(key("dymini-panel.managed"), key("true"));
    labels.insert(key("dymini-panel.project"), key(project));
    labels.insert(key("dymini-panel.service"), key(name));
    service.insert(key("labels"), Value::Mapping(labels));
    Ok(())
}

/// A variable a compose file reads with `${NAME}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableRef {
    pub name: String,
    /// Every use has a fallback (`${NAME:-x}`), so the stack runs without a value.
    pub has_default: bool,
    /// Some use is `${NAME?error}` or `${NAME:?error}`: compose refuses to start without it.
    pub required: bool,
}

/// Variables referenced as `${NAME}`, `${NAME:-default}`, or `${NAME?err}`, in order of first use.
pub fn compose_variable_refs(source: &str) -> Vec<VariableRef> {
    let mut found: Vec<VariableRef> = Vec::new();
    let bytes = source.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'$' && bytes[index + 1] == b'$' {
            index += 2;
            continue;
        }
        if bytes[index] == b'$' && bytes[index + 1] == b'{' {
            let start = index + 2;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                let name = &source[start..end];
                let rest = &source[end..];
                let default = rest.starts_with(":-") || rest.starts_with('-');
                let required = rest.starts_with(":?") || rest.starts_with('?');
                match found.iter_mut().find(|existing| existing.name == name) {
                    Some(existing) => {
                        existing.has_default &= default;
                        existing.required |= required;
                    }
                    None => found.push(VariableRef {
                        name: name.to_owned(),
                        has_default: default,
                        required,
                    }),
                }
            }
            index = end;
            continue;
        }
        index += 1;
    }
    found
}

/// Names referenced as `${NAME}`, `${NAME:-default}`, or `${NAME?err}`, in order of first use.
pub fn compose_variables(source: &str) -> Vec<String> {
    compose_variable_refs(source)
        .into_iter()
        .map(|variable| variable.name)
        .collect()
}

fn is_dot_env_path(path: &str) -> bool {
    let trimmed = path.trim();
    matches!(trimmed, ".env" | "./.env")
}

/// Returns `true` when any service in the Compose file loads `.env` directly via `env_file`.
pub fn compose_uses_dot_env_file(source: &str) -> bool {
    let Ok(doc) = serde_yaml_ng::from_str::<Value>(source) else {
        return false;
    };
    let Some(services) = doc.get("services").and_then(Value::as_mapping) else {
        return false;
    };
    for (_name, service) in services {
        let Some(env_file) = service.get("env_file") else {
            continue;
        };
        match env_file {
            Value::String(s) if is_dot_env_path(s) => return true,
            Value::Sequence(items) => {
                for item in items {
                    match item {
                        Value::String(s) if is_dot_env_path(s) => return true,
                        Value::Mapping(m) => {
                            if m.get("path")
                                .and_then(Value::as_str)
                                .is_some_and(is_dot_env_path)
                            {
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Value::Mapping(m) => {
                if m.get("path")
                    .and_then(Value::as_str)
                    .is_some_and(is_dot_env_path)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Insert `KEY: "${KEY}"` (mapping form) or `KEY=${KEY}` (list form) into `services.<service_name>.environment`.
/// Idempotent: if `KEY` is already declared on that service, returns the YAML unchanged.
pub fn attach_compose_env_var(
    source: &str,
    service_name: &str,
    key: &str,
) -> Result<String, Error> {
    crate::validate_env_key(key)?;
    let mut doc: Value = serde_yaml_ng::from_str(source)
        .map_err(|error| Error::Validation(format!("compose file is not valid YAML: {error}")))?;
    let services = doc
        .get_mut("services")
        .and_then(Value::as_mapping_mut)
        .ok_or_else(|| Error::Validation("compose file has no services section".into()))?;
    let service = services
        .get_mut(service_name)
        .and_then(Value::as_mapping_mut)
        .ok_or_else(|| {
            Error::Validation(format!("compose service '{service_name}' was not found"))
        })?;
    let placeholder = format!("${{{key}}}");
    match service.get_mut("environment") {
        Some(Value::Mapping(map)) => {
            if map.contains_key(key) {
                return Ok(source.to_owned());
            }
            map.insert(Value::String(key.to_owned()), Value::String(placeholder));
        }
        Some(Value::Sequence(list)) => {
            let prefix = format!("{key}=");
            let already = list.iter().any(|item| {
                item.as_str()
                    .is_some_and(|s| s == key || s.starts_with(&prefix))
            });
            if already {
                return Ok(source.to_owned());
            }
            list.push(Value::String(format!("{key}={placeholder}")));
        }
        None | Some(Value::Null) => {
            let mut map = serde_yaml_ng::Mapping::new();
            map.insert(Value::String(key.to_owned()), Value::String(placeholder));
            service.insert(Value::String("environment".to_owned()), Value::Mapping(map));
        }
        _ => {
            return Err(Error::Validation(format!(
                "service '{service_name}' has an unsupported environment format"
            )));
        }
    }
    serde_yaml_ng::to_string(&doc)
        .map_err(|error| Error::Validation(format!("could not render compose YAML: {error}")))
}

#[derive(Default)]
pub struct ComposePostgresDefaults {
    pub database: Option<String>,
    pub username: Option<String>,
}

/// Read the declared PostgreSQL login hints from normalized Compose YAML.
pub fn compose_postgres_defaults(
    yaml: &str,
) -> std::collections::HashMap<String, ComposePostgresDefaults> {
    let Ok(doc) = serde_yaml_ng::from_str::<Value>(yaml) else {
        return Default::default();
    };
    doc.get("services")
        .and_then(Value::as_mapping)
        .into_iter()
        .flatten()
        .filter_map(|(name, service)| {
            let defaults = ComposePostgresDefaults {
                database: compose_env_value(service, "POSTGRES_DB"),
                username: compose_env_value(service, "POSTGRES_USER"),
            };
            Some((name.as_str()?.to_owned(), defaults))
        })
        .collect()
}

/// Read a literal environment entry from a Compose service's mapping or list form.
fn compose_env_value(service: &Value, name: &str) -> Option<String> {
    let environment = service.get("environment")?;
    let value = match environment {
        Value::Mapping(entries) => match entries.get(name)? {
            Value::String(value) => value.clone(),
            Value::Number(value) => value.to_string(),
            _ => return None,
        },
        Value::Sequence(entries) => {
            entries
                .iter()
                .rev()
                .filter_map(Value::as_str)
                .find_map(|entry| {
                    let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
                    (key == name).then(|| value.to_owned())
                })?
        }
        _ => return None,
    };
    (!value.is_empty() && !value.contains('$')).then_some(value)
}

/// Render a `.env` file. Values are single-quoted so compose does not interpolate them.
pub fn render_env_file(vars: &[(String, String)]) -> Result<String, Error> {
    let mut out = String::new();
    for (name, value) in vars {
        crate::validate_env_key(name)?;
        if value.contains('\n') || value.contains('\r') {
            return Err(Error::Validation(format!(
                "{name} contains a newline, which .env files cannot hold"
            )));
        }
        out.push_str(name);
        out.push('=');
        if value.contains('\'') {
            out.push('"');
            for ch in value.chars() {
                if matches!(ch, '"' | '\\' | '$') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push('\'');
            out.push_str(value);
            out.push('\'');
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_database_keeps_docker_resources_external_and_other_dependencies() {
        let source = r#"
services:
  app:
    image: blog:latest
    depends_on:
      db: {condition: service_healthy}
      worker: {condition: service_started}
    environment:
      DATABASE_HOST: db
  worker:
    image: blog-worker:latest
    depends_on: [db]
  db:
    image: postgres:16
    volumes: [data:/var/lib/postgresql/data]
volumes:
  data: {name: database-data}
  other: {}
"#;
        let detached = [DetachedComposeDatabase {
            component: "db".into(),
            networks: [("default".into(), "blog_default".into())].into(),
            volumes: [("data".into(), "database-data".into())].into(),
        }];
        let rewritten = detach_compose_databases(source, &detached).unwrap();
        let yaml: Value = serde_yaml_ng::from_str(&rewritten).unwrap();
        assert!(yaml["services"]["db"].is_null());
        assert_eq!(
            yaml["services"]["app"]["environment"]["DATABASE_HOST"],
            "db"
        );
        assert!(yaml["services"]["app"]["depends_on"]["db"].is_null());
        assert_eq!(
            yaml["services"]["app"]["depends_on"]["worker"]["condition"],
            "service_started"
        );
        assert!(yaml["services"]["worker"]["depends_on"].is_null());
        assert_eq!(yaml["networks"]["default"]["name"], "blog_default");
        assert_eq!(yaml["networks"]["default"]["external"], true);
        assert_eq!(yaml["volumes"]["data"]["external"], true);
        assert_eq!(yaml["volumes"]["data"]["name"], "database-data");
        assert_eq!(yaml["volumes"]["other"], Value::Mapping(Mapping::new()));
        assert_eq!(
            detach_compose_databases(&rewritten, &detached).unwrap(),
            rewritten
        );
    }

    #[test]
    fn detached_database_rejects_compose_namespace_dependencies() {
        let source =
            "services:\n  app:\n    network_mode: service:db\n  db:\n    image: postgres:16\n";
        let detached = [DetachedComposeDatabase {
            component: "db".into(),
            networks: BTreeMap::new(),
            volumes: BTreeMap::new(),
        }];
        let error = detach_compose_databases(source, &detached).unwrap_err();
        assert!(error.to_string().contains("shares 'network_mode'"));
    }

    const SAMPLE: &str = r#"
version: "3.8"
name: something-else
x-common: &common
  restart: unless-stopped
services:
  web:
    <<: *common
    image: nginx:1.27
    ports: ["8080:80"]
    labels:
      - "com.example=1"
  db:
    image: postgres:16
    container_name: pg
    environment:
      POSTGRES_PASSWORD: ${DB_PASSWORD:?set it}
    volumes:
      - data:/var/lib/postgresql/data
volumes:
  data: {}
"#;

    #[test]
    fn routed_services_join_the_proxy_network_with_labels_and_prefixes() {
        let plan = transform_compose("blog-1a2b3c", SAMPLE, &["web"], false).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&plan.yaml).unwrap();
        assert_eq!(doc["name"], "blog-1a2b3c");
        assert!(doc.get("version").is_none());
        let web = &doc["services"]["web"];
        assert_eq!(web["restart"], "unless-stopped");
        assert_eq!(
            web["networks"],
            Value::Sequence(vec![key("default"), key("dymini-panel-proxy")])
        );
        assert_eq!(web["labels"]["com.example"], "1");
        assert_eq!(web["oom_score_adj"], crate::WORKLOAD_OOM_SCORE_ADJ);
        assert_eq!(web["labels"]["dymini-panel.project"], "blog-1a2b3c");
        let db = &doc["services"]["db"];
        assert_eq!(db["container_name"], "blog-1a2b3c-pg");
        assert!(
            db.get("networks").is_none(),
            "unrouted services stay private"
        );
        assert_eq!(doc["networks"]["dymini-panel-proxy"]["external"], true);
        assert_eq!(
            doc["networks"]["dymini-panel-proxy"]["name"],
            "dymini-panel-proxy"
        );
        let web_service = plan.services.iter().find(|s| s.name == "web").unwrap();
        assert_eq!(web_service.container, "blog-1a2b3c-web-1");
        assert!(web_service.routed);
        let db_service = plan.services.iter().find(|s| s.name == "db").unwrap();
        assert_eq!(db_service.container, "blog-1a2b3c-pg");
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("publishes host ports")));
        assert!(plan.warnings.iter().any(|w| w.contains("something-else")));
        assert!(plan.yaml.contains("${DB_PASSWORD:?set it}"));
    }

    #[test]
    fn unrouted_stacks_do_not_touch_networks_and_maps_are_extended() {
        let plan = transform_compose("app", "services:\n  a:\n    image: x\n", &[], false).unwrap();
        assert!(!plan.yaml.contains("dymini-panel-proxy"));
        let mapped =
            "services:\n  a:\n    image: x\n    networks:\n      back: {}\nnetworks:\n  back: {}\n";
        let plan = transform_compose("app", mapped, &["a"], false).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&plan.yaml).unwrap();
        assert!(doc["services"]["a"]["networks"]
            .as_mapping()
            .unwrap()
            .contains_key("dymini-panel-proxy"));
        assert!(doc["networks"].as_mapping().unwrap().contains_key("back"));
    }

    #[test]
    fn rejects_invalid_input() {
        assert!(transform_compose("Bad", SAMPLE, &[], false).is_err());
        assert!(transform_compose("app", "- a\n- b\n", &[], false).is_err());
        assert!(transform_compose("app", "services: {}\n", &[], false).is_err());
        assert!(transform_compose("app", "services:\n  a: [1]\n", &[], false).is_err());
        assert!(transform_compose("app", SAMPLE, &["missing"], false).is_err());
        let host = "services:\n  a:\n    image: x\n    network_mode: host\n";
        assert!(transform_compose("app", host, &["a"], false).is_err());
        assert!(transform_compose("app", host, &[], false).is_ok());
        assert!(
            transform_compose("app", "services:\n  'a b':\n    image: x\n", &[], false).is_err()
        );
        assert!(transform_compose("app", ": : :", &[], false).is_err());
        let big = format!(
            "services:\n  a:\n    image: x\n# {}\n",
            "x".repeat(MAX_COMPOSE_BYTES)
        );
        assert!(transform_compose("app", &big, &[], false).is_err());
    }

    #[test]
    fn isolation_removes_host_ports_and_keeps_the_container_port() {
        let plan = transform_compose("blog-1a2b3c", SAMPLE, &["web"], true).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&plan.yaml).unwrap();
        let web = &doc["services"]["web"];
        assert!(web.get("ports").is_none());
        assert_eq!(web["expose"], Value::Sequence(vec![key("80")]));
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.contains("not published on the host")));
        assert!(!plan
            .warnings
            .iter()
            .any(|warning| warning.contains("publishes host ports")));
    }

    #[test]
    fn keeps_an_oom_score_the_file_sets() {
        let source = "services:\n  a:\n    image: x\n    oom_score_adj: -100\n  b:\n    image: y\n";
        let plan = transform_compose("app", source, &[], false).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&plan.yaml).unwrap();
        assert_eq!(doc["services"]["a"]["oom_score_adj"], -100);
        assert_eq!(
            doc["services"]["b"]["oom_score_adj"],
            crate::WORKLOAD_OOM_SCORE_ADJ
        );
    }

    #[test]
    fn postgres_defaults_use_literal_environment_entries() {
        let defaults = compose_postgres_defaults(
            r#"
services:
  mapped:
    environment:
      POSTGRES_DB: application
      POSTGRES_USER: ${DB_USER}
  listed:
    environment:
      - POSTGRES_DB
      - POSTGRES_USER=owner
"#,
        );
        assert_eq!(defaults["mapped"].database.as_deref(), Some("application"));
        assert_eq!(defaults["mapped"].username, None);
        assert_eq!(defaults["listed"].database, None);
        assert_eq!(defaults["listed"].username.as_deref(), Some("owner"));
    }

    #[test]
    fn finds_variables_and_renders_env_files() {
        assert_eq!(
            compose_variables("a: ${A}\nb: ${B:-x} $${NOT} ${A} ${C?e}"),
            vec!["A", "B", "C"]
        );
        let refs = compose_variable_refs("a: ${A} ${A:-x}\nb: ${B:-x} ${B-y}\nc: ${C:?need}");
        assert_eq!(
            refs,
            vec![
                VariableRef {
                    name: "A".into(),
                    has_default: false,
                    required: false
                },
                VariableRef {
                    name: "B".into(),
                    has_default: true,
                    required: false
                },
                VariableRef {
                    name: "C".into(),
                    has_default: false,
                    required: true
                },
            ]
        );
        let env = render_env_file(&[
            ("A".into(), "plain $value".into()),
            ("B".into(), "it's".into()),
        ])
        .unwrap();
        assert_eq!(env, "A='plain $value'\nB=\"it's\"\n");
        assert!(render_env_file(&[("A".into(), "x\ny".into())]).is_err());
        assert!(render_env_file(&[("1A".into(), "x".into())]).is_err());
    }

    #[test]
    fn detects_dot_env_file_and_attaches_env_var_idempotently() {
        let with_env_file = "services:\n  api:\n    image: app\n    env_file:\n      - ./.env\n";
        assert!(compose_uses_dot_env_file(with_env_file));
        let with_map = "services:\n  api:\n    image: app\n    env_file:\n      - path: .env\n        required: false\n";
        assert!(compose_uses_dot_env_file(with_map));
        let without_env_file =
            "services:\n  api:\n    image: app\n    environment:\n      PORT: \"8080\"\n";
        assert!(!compose_uses_dot_env_file(without_env_file));

        let updated = attach_compose_env_var(without_env_file, "api", "DAYTONA_API_KEY").unwrap();
        assert!(
            compose_variables(&updated).contains(&"DAYTONA_API_KEY".to_owned()),
            "{updated}"
        );
        // Idempotent when already declared.
        let again = attach_compose_env_var(&updated, "api", "DAYTONA_API_KEY").unwrap();
        assert_eq!(again, updated);

        let list_yaml = "services:\n  api:\n    image: app\n    environment:\n      - PORT=8080\n";
        let list_updated = attach_compose_env_var(list_yaml, "api", "OPENROUTER_API_KEY").unwrap();
        assert!(
            list_updated.contains("OPENROUTER_API_KEY=${OPENROUTER_API_KEY}"),
            "{list_updated}"
        );
        assert!(compose_variables(&list_updated).contains(&"OPENROUTER_API_KEY".to_owned()));

        let bare_yaml = "services:\n  api:\n    image: app\n";
        let bare_updated = attach_compose_env_var(bare_yaml, "api", "FOO").unwrap();
        assert!(compose_variables(&bare_updated).contains(&"FOO".to_owned()));
        assert!(attach_compose_env_var(bare_yaml, "missing", "FOO").is_err());
        assert!(attach_compose_env_var(bare_yaml, "api", "bad-key").is_err());
    }
}
