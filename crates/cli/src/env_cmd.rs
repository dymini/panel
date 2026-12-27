//! `dymini-panel env`: safe environment variable management (never prints secret values).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::PathBuf;

use anyhow::{bail, Context as _};
use serde_json::{json, Value};

use crate::{project, resolve, Api, OutputFormat};

pub const HELP: &str = "\
Usage:
  dymini-panel env list   [<service>] [--build-secret] [--keys-only] [--json] [-f FILE]
  dymini-panel env set    [<service>] <KEY=VALUE | KEY> [--stdin] [--build-secret] [--json] [-f FILE]
  dymini-panel env unset  [<service>] <KEY> [--json] [-f FILE]
  dymini-panel env diff   [<service>] --example <PATH> [--build-secret] [--fail-on-missing] [--json] [-f FILE]
  dymini-panel env verify [<service>] <KEY> [--stdin] [--build-secret] [--json] [-f FILE]

Manage environment variables safely without printing secret values.
- `env list` shows only key names, set/empty status, value length, and updated timestamp.
- `env set` upserts a single key (never overwrites other variables). Pass `--stdin` (or just KEY with piped stdin) to keep secrets out of shell history and argv.
- `env diff --example .env.example` reports keys missing or empty on the server before deploying.";

/// Parse a `.env` / `.env.example` file into `key -> has_non_empty_default`.
pub fn parse_env_example(text: &str) -> BTreeMap<String, bool> {
    let mut keys = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let val = v.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val.split(" #").next().unwrap_or(val).trim()
        };
        keys.insert(key.to_owned(), !unquoted.is_empty());
    }
    keys
}

/// Compute `(missing, empty, ok, extra)` comparing expected example keys against saved `(key, length)`.
pub fn diff_env_keys(
    expected: &BTreeMap<String, bool>,
    present: &BTreeMap<String, i64>,
) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
    let expected_set: BTreeSet<&str> = expected.keys().map(String::as_str).collect();
    let mut missing = Vec::new();
    let mut empty = Vec::new();
    let mut ok = Vec::new();
    for key in &expected_set {
        match present.get(*key) {
            None => missing.push((*key).to_owned()),
            Some(0) => empty.push((*key).to_owned()),
            Some(_) => ok.push((*key).to_owned()),
        }
    }
    let extra: Vec<String> = present
        .keys()
        .filter(|k| !expected_set.contains(k.as_str()))
        .cloned()
        .collect();
    (missing, empty, ok, extra)
}

fn read_stdin_secret() -> anyhow::Result<String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("read value from stdin")?;
    Ok(buf
        .strip_suffix("\r\n")
        .or_else(|| buf.strip_suffix('\n'))
        .unwrap_or(&buf)
        .to_owned())
}

pub(crate) async fn run(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut args = args.into_iter();
    let sub = args.next();
    let rest: Vec<String> = args.collect();
    if matches!(sub.as_deref(), None | Some("--help" | "-h" | "help"))
        || rest.iter().any(|a| a == "--help" || a == "-h")
    {
        writeln!(out, "{HELP}")?;
        return Ok(());
    }
    match sub.as_deref() {
        Some("list" | "ls") => list(api, rest, format, out).await,
        Some("set") => set(api, rest, format, out).await,
        Some("unset" | "rm" | "delete") => unset(api, rest, format, out).await,
        Some("diff") => diff(api, rest, format, out).await,
        Some("verify") => verify(api, rest, format, out).await,
        Some(other) => bail!("unknown env command '{other}'; see dymini-panel env --help"),
        None => {
            writeln!(out, "{HELP}")?;
            Ok(())
        }
    }
}

fn resolve_service_spec(
    service_arg: Option<String>,
    file_path: Option<&PathBuf>,
    format: OutputFormat,
) -> anyhow::Result<String> {
    let loaded = project::load_optional(file_path.map(PathBuf::as_path))?;
    if let Some((path, _)) = &loaded {
        if project::is_legacy_file(path) && !format.is_json() {
            eprintln!(
                "Note: using legacy {} (consider renaming to dymini-panel.toml).",
                path.display()
            );
        }
    }
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    service_arg
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service))
        .context("specify <service> or set `service = \"...\"` in dymini-panel.toml")
}

async fn list(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut service_spec = None;
    let mut file_path = None;
    let mut build_secret = false;
    let mut keys_only = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--build-secret" => build_secret = true,
            "--keys-only" => keys_only = true,
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if service_spec.is_none() => service_spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    let spec = resolve_service_spec(service_spec, file_path.as_ref(), format)?;
    let service = resolve(api, &spec).await?;
    let raw = api
        .get(&format!("/api/v1/services/{}/env", service.id), &[])
        .await?;
    let rows: Vec<Value> = raw
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["is_build_secret"].as_bool().unwrap_or(false) == build_secret)
        .collect();

    if format.is_json() {
        if keys_only {
            let keys: Vec<&str> = rows.iter().filter_map(|r| r["key"].as_str()).collect();
            writeln!(out, "{}", serde_json::to_string_pretty(&keys)?)?;
        } else {
            let enriched: Vec<Value> = rows
                .iter()
                .map(|r| {
                    let len = r["length"].as_i64().unwrap_or(0);
                    json!({
                        "key": r["key"],
                        "status": if len > 0 { "set" } else { "empty" },
                        "length": len,
                        "is_build_secret": r["is_build_secret"],
                        "updated_at": r["updated_at"],
                    })
                })
                .collect();
            writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&json!({
                    "service": service.path(),
                    "service_id": service.id,
                    "build_secret": build_secret,
                    "variables": enriched,
                }))?
            )?;
        }
        return Ok(());
    }

    if keys_only {
        for r in &rows {
            if let Some(k) = r["key"].as_str() {
                writeln!(out, "{k}")?;
            }
        }
        return Ok(());
    }

    if rows.is_empty() {
        writeln!(out, "No environment variables set for {}.", service.path())?;
        return Ok(());
    }
    let width = rows
        .iter()
        .filter_map(|r| r["key"].as_str().map(str::len))
        .max()
        .unwrap_or(3)
        .max(3);
    writeln!(
        out,
        "{:<width$}  {:<7}  {:>6}  UPDATED",
        "KEY", "STATUS", "LENGTH"
    )?;
    for r in &rows {
        let key = r["key"].as_str().unwrap_or("?");
        let len = r["length"].as_i64().unwrap_or(0);
        let status = if len > 0 { "set" } else { "empty" };
        let updated = r["updated_at"].as_str().unwrap_or("-");
        writeln!(out, "{key:<width$}  {status:<7}  {len:>6}  {updated}")?;
    }
    Ok(())
}

async fn set(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut positionals: Vec<String> = Vec::new();
    let mut service_spec = None;
    let mut file_path = None;
    let mut build_secret = false;
    let mut use_stdin = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--build-secret" => build_secret = true,
            "--stdin" => use_stdin = true,
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other => positionals.push(other.to_owned()),
        }
    }

    let (svc_opt, kv_arg) = match (service_spec, positionals.as_slice()) {
        (Some(s), [kv]) => (Some(s), kv.clone()),
        (None, [kv]) => (None, kv.clone()),
        (None, [s, kv]) => (Some(s.clone()), kv.clone()),
        _ => bail!("usage: dymini-panel env set [<service>] <KEY=VALUE | KEY --stdin>"),
    };

    let (key, value) = if let Some((k, v)) = kv_arg.split_once('=') {
        if use_stdin {
            bail!("do not combine KEY=VALUE with --stdin; pass just KEY --stdin");
        }
        (k.trim().to_owned(), v.to_owned())
    } else {
        let v = read_stdin_secret()?;
        (kv_arg.trim().to_owned(), v)
    };
    if key.is_empty() {
        bail!("environment variable key cannot be empty");
    }

    let spec = resolve_service_spec(svc_opt, file_path.as_ref(), format)?;
    let service = resolve(api, &spec).await?;
    let len = value.chars().count();
    api.call(
        reqwest::Method::PUT,
        &format!("/api/v1/services/{}/env", service.id),
        &[],
        Some(json!({
            "key": key,
            "value": value,
            "is_build_secret": build_secret,
        })),
    )
    .await?;

    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "key": key,
                "length": len,
                "is_build_secret": build_secret,
                "updated": true,
            }))?
        )?;
    } else {
        writeln!(
            out,
            "Set {key} on {} ({len} chars; value not printed). Redeploy or restart to apply.",
            service.path()
        )?;
    }
    Ok(())
}

async fn unset(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut positionals: Vec<String> = Vec::new();
    let mut service_spec = None;
    let mut file_path = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other => positionals.push(other.to_owned()),
        }
    }
    let (svc_opt, key) = match (service_spec, positionals.as_slice()) {
        (Some(s), [k]) => (Some(s), k.clone()),
        (None, [k]) => (None, k.clone()),
        (None, [s, k]) => (Some(s.clone()), k.clone()),
        _ => bail!("usage: dymini-panel env unset [<service>] <KEY>"),
    };
    let spec = resolve_service_spec(svc_opt, file_path.as_ref(), format)?;
    let service = resolve(api, &spec).await?;
    api.delete(&format!("/api/v1/services/{}/env/{key}", service.id), &[])
        .await?;
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "key": key,
                "removed": true,
            }))?
        )?;
    } else {
        writeln!(out, "Removed {key} from {}.", service.path())?;
    }
    Ok(())
}

async fn diff(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut service_spec = None;
    let mut file_path = None;
    let mut example_path = None;
    let mut build_secret = false;
    let mut fail_on_missing = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--example" | "-e" => {
                example_path = Some(PathBuf::from(
                    iter.next().context("--example needs a path")?,
                ))
            }
            "--build-secret" => build_secret = true,
            "--fail-on-missing" => fail_on_missing = true,
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if service_spec.is_none() => service_spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    let example =
        example_path.context("usage: dymini-panel env diff [<service>] --example <PATH>")?;
    let text =
        std::fs::read_to_string(&example).with_context(|| format!("read {}", example.display()))?;
    let expected = parse_env_example(&text);

    let spec = resolve_service_spec(service_spec, file_path.as_ref(), format)?;
    let service = resolve(api, &spec).await?;
    let raw = api
        .get(&format!("/api/v1/services/{}/env", service.id), &[])
        .await?;
    let mut present = BTreeMap::new();
    for r in raw.as_array().into_iter().flatten() {
        if r["is_build_secret"].as_bool().unwrap_or(false) == build_secret {
            if let Some(k) = r["key"].as_str() {
                present.insert(k.to_owned(), r["length"].as_i64().unwrap_or(0));
            }
        }
    }
    let (missing, empty, ok, extra) = diff_env_keys(&expected, &present);

    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "example": example.display().to_string(),
                "missing": missing,
                "empty": empty,
                "ok": ok,
                "extra": extra,
            }))?
        )?;
    } else {
        writeln!(
            out,
            "Env diff for {} against {}:",
            service.path(),
            example.display()
        )?;
        if missing.is_empty() && empty.is_empty() {
            writeln!(out, "  All {} expected key(s) are set.", ok.len())?;
        } else {
            if !missing.is_empty() {
                writeln!(out, "  Missing ({}): {}", missing.len(), missing.join(", "))?;
            }
            if !empty.is_empty() {
                writeln!(out, "  Empty ({}):   {}", empty.len(), empty.join(", "))?;
            }
            if !ok.is_empty() {
                writeln!(out, "  OK ({}):      {}", ok.len(), ok.join(", "))?;
            }
        }
        if !extra.is_empty() {
            writeln!(out, "  Extra ({}):   {}", extra.len(), extra.join(", "))?;
        }
    }

    if fail_on_missing && !missing.is_empty() {
        bail!(
            "{} expected env key(s) missing on {}: {}",
            missing.len(),
            service.path(),
            missing.join(", ")
        );
    }
    Ok(())
}

async fn verify(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut positionals: Vec<String> = Vec::new();
    let mut service_spec = None;
    let mut file_path = None;
    let mut build_secret = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--build-secret" => build_secret = true,
            "--stdin" => {}
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other => positionals.push(other.to_owned()),
        }
    }
    let (svc_opt, key) = match (service_spec, positionals.as_slice()) {
        (Some(s), [k]) => (Some(s), k.clone()),
        (None, [k]) => (None, k.clone()),
        (None, [s, k]) => (Some(s.clone()), k.clone()),
        _ => bail!("usage: dymini-panel env verify [<service>] <KEY> [--stdin]"),
    };
    let value = read_stdin_secret()?;
    let spec = resolve_service_spec(svc_opt, file_path.as_ref(), format)?;
    let service = resolve(api, &spec).await?;
    let res = api
        .post(
            &format!("/api/v1/services/{}/env/{key}/verify", service.id),
            json!({ "value": value, "is_build_secret": build_secret }),
        )
        .await?;
    let matches = res["matches"].as_bool().unwrap_or(false);
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "key": key,
                "matches": matches,
            }))?
        )?;
    } else if matches {
        writeln!(out, "{key} matches the saved value on {}.", service.path())?;
    } else {
        writeln!(
            out,
            "{key} does NOT match the saved value on {}.",
            service.path()
        )?;
    }
    if !matches {
        bail!("env value mismatch for {key}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_example_and_computes_diff() {
        let example = "# comment\nDATABASE_URL=postgres://localhost/db\nexport DAYTONA_API_KEY=\nEMPTY_OPT=\"\"\nPORT=8080 # inline\n";
        let parsed = parse_env_example(example);
        assert_eq!(parsed.get("DATABASE_URL"), Some(&true));
        assert_eq!(parsed.get("DAYTONA_API_KEY"), Some(&false));
        assert_eq!(parsed.get("EMPTY_OPT"), Some(&false));
        assert_eq!(parsed.get("PORT"), Some(&true));

        let present = BTreeMap::from([
            ("DATABASE_URL".to_owned(), 32),
            ("PORT".to_owned(), 0),
            ("RUST_LOG".to_owned(), 4),
        ]);
        let (missing, empty, ok, extra) = diff_env_keys(&parsed, &present);
        assert_eq!(missing, vec!["DAYTONA_API_KEY", "EMPTY_OPT"]);
        assert_eq!(empty, vec!["PORT"]);
        assert_eq!(ok, vec!["DATABASE_URL"]);
        assert_eq!(extra, vec!["RUST_LOG"]);
    }
}
