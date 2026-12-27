//! `dymini-panel inspect <service>`: unified pre-deploy overview in one command.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Context as _};
use serde_json::{json, Value};

use crate::{project, resolve, Api, OutputFormat, Service};

pub const HELP: &str = "\
Usage: dymini-panel inspect [<service>] [--json] [-f FILE]

Show a unified summary of a service: running image tag & digest, latest deployment,
domains/TLS/health URL, compose containers, redacted env keys, and warnings.";

/// Fetch unified inspection data from `GET /api/v1/services/{id}/inspect`, falling back
/// to composing older endpoints when connected to a pre-0.33 panel server.
pub(crate) async fn fetch(api: &Api, service: &Service) -> anyhow::Result<Value> {
    match api
        .get(&format!("/api/v1/services/{}/inspect", service.id), &[])
        .await
    {
        Ok(value) => Ok(value),
        Err(err)
            if err.to_string().contains("(404") || err.to_string().contains("404 Not Found") =>
        {
            fetch_fallback(api, service).await
        }
        Err(err) => Err(err),
    }
}

async fn fetch_fallback(api: &Api, service: &Service) -> anyhow::Result<Value> {
    let detail = api
        .get(&format!("/api/v1/services/{}", service.id), &[])
        .await
        .unwrap_or(Value::Null);
    let env = api
        .get(&format!("/api/v1/services/{}/env", service.id), &[])
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut env_keys = Vec::new();
    let mut empty_env_keys = Vec::new();
    for row in &env {
        if row["is_build_secret"].as_bool().unwrap_or(false) {
            continue;
        }
        if let Some(k) = row["key"].as_str() {
            env_keys.push(k.to_owned());
            if row["length"].as_i64().unwrap_or(0) == 0 {
                empty_env_keys.push(k.to_owned());
            }
        }
    }
    let deployments = api
        .get(&format!("/api/v1/services/{}/deployments", service.id), &[])
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let last_deployment = deployments.first().cloned().unwrap_or(Value::Null);
    let stack = if service.kind == "compose" {
        api.get(&format!("/api/v1/services/{}/stack", service.id), &[])
            .await
            .ok()
    } else {
        None
    };
    let containers = stack
        .as_ref()
        .and_then(|s| s["services"].as_array().cloned())
        .unwrap_or_default();
    let missing_vars = stack
        .as_ref()
        .and_then(|s| s["missing_variables"].as_array().cloned())
        .unwrap_or_default();
    let warnings = stack
        .as_ref()
        .and_then(|s| s["warnings"].as_array().cloned())
        .unwrap_or_default();
    let current_image = detail["current_image"]
        .as_str()
        .or_else(|| detail["spec"]["image"].as_str())
        .or_else(|| last_deployment["image_ref"].as_str())
        .map(str::to_owned);
    let current_image_tag = current_image.as_deref().map(|img| {
        let without_digest = img.split('@').next().unwrap_or(img);
        match without_digest.rsplit_once(':') {
            Some((prefix, tag)) if !tag.contains('/') && !prefix.is_empty() => tag.to_owned(),
            _ => without_digest.to_owned(),
        }
    });
    Ok(json!({
        "id": service.id,
        "name": service.name,
        "path": service.path(),
        "kind": service.kind,
        "status": service.status,
        "project_name": service.project_name,
        "environment_name": service.environment_name,
        "current_image": current_image,
        "current_image_tag": current_image_tag,
        "current_digest": detail["current_digest"],
        "domains": [],
        "containers": containers,
        "env_count": env_keys.len(),
        "env_keys": env_keys,
        "empty_env_keys": empty_env_keys,
        "missing_compose_variables": missing_vars,
        "warnings": warnings,
        "last_deployment": last_deployment,
        "recent_deployments": deployments.into_iter().take(5).collect::<Vec<_>>(),
    }))
}

pub(crate) async fn run(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut spec = None;
    let mut file_path = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                writeln!(out, "{HELP}")?;
                return Ok(());
            }
            "--service" | "-s" => spec = Some(iter.next().context("--service needs a value")?),
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if spec.is_none() => spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    let loaded = project::load_optional(file_path.as_deref())?;
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let spec = spec
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service))
        .context("specify <service> or set `service = \"...\"` in dymini-panel.toml")?;
    let service = resolve(api, &spec).await?;
    let info = fetch(api, &service).await?;
    if format.is_json() {
        writeln!(out, "{}", serde_json::to_string_pretty(&info)?)?;
        return Ok(());
    }
    print_human(&info, out)
}

pub(crate) fn print_human(info: &Value, out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "{} ({}, {})",
        info["path"].as_str().unwrap_or("?"),
        info["kind"].as_str().unwrap_or("?"),
        info["status"].as_str().unwrap_or("?")
    )?;
    writeln!(out, "  ID:          {}", info["id"].as_str().unwrap_or("?"))?;
    if let Some(srv) = info["server_name"].as_str() {
        writeln!(
            out,
            "  Server:      {srv} ({})",
            info["server_status"].as_str().unwrap_or("?")
        )?;
    }
    if let Some(img) = info["current_image"].as_str() {
        writeln!(out, "  Image:       {img}")?;
    }
    if let Some(tag) = info["current_image_tag"].as_str() {
        writeln!(out, "  Tag:         {tag}")?;
    }
    if let Some(digest) = info["current_digest"].as_str() {
        writeln!(out, "  Digest:      {digest}")?;
    }
    if let Some(dep) = info.get("last_deployment").filter(|v| !v.is_null()) {
        writeln!(
            out,
            "  Last deploy: {} ({}) at {}",
            dep["status"].as_str().unwrap_or("?"),
            dep["trigger"].as_str().unwrap_or("?"),
            dep["finished_at"]
                .as_str()
                .or_else(|| dep["created_at"].as_str())
                .unwrap_or("-")
        )?;
        if let Some(err) = dep["error"].as_str().filter(|s| !s.is_empty()) {
            writeln!(out, "  Deploy err:  {err}")?;
        }
    }
    let domains = info["domains"].as_array().cloned().unwrap_or_default();
    if !domains.is_empty() {
        writeln!(out, "\nDomains:")?;
        for d in domains {
            writeln!(
                out,
                "  {}{}  [ssl={}, routing={}]  health: {}",
                d["host"].as_str().unwrap_or("?"),
                d["path_prefix"].as_str().unwrap_or("/"),
                d["ssl_mode"].as_str().unwrap_or("?"),
                d["routing_mode"].as_str().unwrap_or("?"),
                d["health_url"].as_str().unwrap_or("-")
            )?;
        }
    }
    let containers = info["containers"].as_array().cloned().unwrap_or_default();
    if !containers.is_empty() {
        writeln!(out, "\nContainers:")?;
        for c in containers {
            let state = match c["running"].as_bool() {
                Some(true) => "running",
                Some(false) => "stopped",
                None => "unknown",
            };
            let routed = if c["routed"].as_bool() == Some(true) {
                " [routed]"
            } else {
                ""
            };
            writeln!(
                out,
                "  {:<16} {:<8} {}{routed}",
                c["name"].as_str().unwrap_or("?"),
                state,
                c["image"].as_str().unwrap_or("-")
            )?;
        }
    }
    let env_count = info["env_count"].as_u64().unwrap_or(0);
    let env_keys: Vec<&str> = info["env_keys"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let empty_keys: Vec<&str> = info["empty_env_keys"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    writeln!(
        out,
        "\nEnvironment: {env_count} variable(s) (redacted){}",
        if env_keys.is_empty() {
            String::new()
        } else {
            format!(": {}", env_keys.join(", "))
        }
    )?;
    if !empty_keys.is_empty() {
        writeln!(out, "  Empty: {}", empty_keys.join(", "))?;
    }
    let missing: Vec<&str> = info["missing_compose_variables"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !missing.is_empty() {
        writeln!(out, "  Missing compose vars: {}", missing.join(", "))?;
    }
    let warnings: Vec<&str> = info["warnings"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !warnings.is_empty() {
        writeln!(out, "\nWarnings:")?;
        for w in warnings {
            writeln!(out, "  ! {w}")?;
        }
    }
    Ok(())
}
