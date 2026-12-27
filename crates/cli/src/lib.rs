//! Dymini Panel command line client.
//!
//! API commands authenticate with a scoped API token (`Authorization: Bearer`).
//! `dymini-panel login` supports three sign-in methods:
//! 1. API key (`DYMINI_PANEL_TOKEN` or stdin)
//! 2. Browser callback (`dymini-panel login --url <url> --browser`)
//! 3. 8-character alphanumeric Device Code (`dymini-panel login --url <url> --device`)

pub mod config;
pub mod decrypt;
pub mod env_cmd;
pub mod image;
pub mod inspect;
pub mod project;
pub mod skills;
pub mod update;
mod upload;
#[cfg(test)]
mod upload_tests;

/// Output formatting mode controlled globally by `--json` or `--format table|json|jsonl`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
    Jsonl,
}

impl OutputFormat {
    pub fn is_json(self) -> bool {
        matches!(self, Self::Json | Self::Jsonl)
    }

    fn parse(value: &str) -> anyhow::Result<Self> {
        match value {
            "table" | "text" | "human" => Ok(Self::Table),
            "json" => Ok(Self::Json),
            "jsonl" | "ndjson" => Ok(Self::Jsonl),
            other => bail!("unknown --format '{other}'; use table, json, or jsonl"),
        }
    }
}

/// Extract global `--json` / `--format` flags from anywhere in `args`.
fn extract_output_format(args: Vec<String>) -> anyhow::Result<(OutputFormat, Vec<String>)> {
    let mut format = OutputFormat::Table;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => format = OutputFormat::Json,
            "--format" => {
                let value = iter
                    .next()
                    .context("--format needs table, json, or jsonl")?;
                format = OutputFormat::parse(&value)?;
            }
            other if other.starts_with("--format=") => {
                let value = other.trim_start_matches("--format=");
                format = OutputFormat::parse(value)?;
            }
            _ => rest.push(arg),
        }
    }
    Ok((format, rest))
}

fn load_project_config(
    file_path: Option<&Path>,
    format: OutputFormat,
) -> anyhow::Result<Option<(PathBuf, project::ProjectConfig)>> {
    let loaded = project::load_optional(file_path)?;
    if let Some((path, _)) = &loaded {
        if project::is_legacy_file(path) && !format.is_json() {
            eprintln!(
                "Note: using legacy {} (consider renaming to dymini-panel.toml).",
                path.display()
            );
        }
    }
    Ok(loaded)
}

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

pub const HELP: &str = "\
Usage:
  dymini-panel login --url <panel URL> [--browser | --device]             sign in with API token, browser, or 8-char device code
  dymini-panel logout                                                     forget the saved token
  dymini-panel init [<service>] [--file dymini-panel.toml]                create a dymini-panel.toml project config
  dymini-panel build [<service>] [--tag TAG] [--platform P] [--no-cache] [--progress M] [--checks-cwd DIR] [--skip-checks]
  dymini-panel push [TAG] [--service S] [--deploy] [--wait-health] [--rollback-on-fail] [--dry-run]
  dymini-panel deploy [<service>] [--image TAG] [--build] [--wait-health] [--rollback-on-fail] [--dry-run]
  dymini-panel rollback [<service>] [TAG] [--wait-health]                 roll back to a previous image tag or deployment
  dymini-panel restart [<service>] [--wait-health]                        restart a service
  dymini-panel inspect [<service>]                                        unified overview (image, domains, containers, redacted env)
  dymini-panel env list|set|unset|diff|verify [<service>] ...             manage env vars safely without printing secrets
  dymini-panel images [<service>] [list | prune --keep N | rollback TAG | remove TAG [--r2-only]]
  dymini-panel status [--check]                                           Dymini Panel Image setup, bucket check, push and build statistics
  dymini-panel whoami                                                     show the panel, account, and role this CLI is signed in to
  dymini-panel services                                                   list services
  dymini-panel logs <service> [-f] [-n LINES] [--container C] [--since-deploy] [--exclude-health|--all] [--since T] [--level L] [--source S] [--grep TEXT]
  dymini-panel cache purge <service> (--all | --path P... | --prefix P) [--domain ID]
  dymini-panel backup decrypt [--in FILE] [--out FILE]                    (passphrase from DYMINI_PANEL_BACKUP_PASSPHRASE)
  dymini-panel docs search <words...> [--limit N] | read <guide> | list   search or read the documentation of your panel
  dymini-panel skills install|list|remove|print [--agent A] [--project]   teach AI coding agents about Dymini Panel
  dymini-panel update [--check] [--repo OWNER/REPO]                       update dymini-panel CLI natively from GitHub releases
  dymini-panel --version

Global flags:
  --json                                                                  emit structured JSON output (supported by read & write commands)
  --format table|json|jsonl                                               choose output format (jsonl streams log entries one per line)

<service> is a service id, its name, project/name, or project/environment/name.
Config auto-detection checks dymini-panel.toml first, then legacy rudder.toml.
Create or revoke tokens under Account > API tokens; deploy, push, and purge need the write scope.";

/// Where the CLI reads its settings from; `main` fills it from the environment.
pub struct Context {
    pub config_path: PathBuf,
    pub url: Option<String>,
    pub token: Option<String>,
    /// Reads a token when `DYMINI_PANEL_TOKEN` is not set (stdin in the binary).
    pub read_token: Box<dyn Fn() -> std::io::Result<String> + Send + Sync>,
    /// Poll interval for `deploy`, `login --device`, and `logs -f`.
    pub poll: Duration,
}

impl Context {
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Self {
            config_path: config::default_path(),
            url: var("DYMINI_PANEL_URL"),
            token: var("DYMINI_PANEL_TOKEN"),
            read_token: Box::new(|| {
                use std::io::{BufRead, IsTerminal};
                if std::io::stdin().is_terminal() {
                    eprint!("API token: ");
                }
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                Ok(line.trim().to_owned())
            }),
            poll: Duration::from_secs(2),
        }
    }
}

pub async fn run(
    args: Vec<String>,
    ctx: &Context,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let (format, args) = extract_output_format(args)?;
    let mut args = args.into_iter();
    match args.next().as_deref() {
        None | Some("--help" | "-h" | "help") => {
            writeln!(out, "dymini-panel {}\n\n{HELP}", dymini_panel_core::VERSION)?;
            Ok(())
        }
        Some("--version" | "-V") => {
            if format.is_json() {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "product": dymini_panel_core::PRODUCT,
                        "version": dymini_panel_core::VERSION,
                    }))?
                )?;
            } else {
                writeln!(out, "dymini-panel {}", dymini_panel_core::VERSION)?;
            }
            Ok(())
        }
        Some("backup") => match args.next().as_deref() {
            Some("decrypt") => {
                let rest: Vec<String> = args.collect();
                if rest.iter().any(|a| a == "--help" || a == "-h") {
                    writeln!(
                        out,
                        "Usage: dymini-panel backup decrypt [--in FILE] [--out FILE]\n\nDecrypt a client-side encrypted Dymini Panel backup archive.\nSet DYMINI_PANEL_BACKUP_PASSPHRASE in the environment (or enter it on stdin when --in is used)."
                    )?;
                    return Ok(());
                }
                decrypt::run(decrypt::parse(rest.into_iter())?)
            }
            Some("--help" | "-h") => {
                writeln!(
                    out,
                    "Usage: dymini-panel backup decrypt [--in FILE] [--out FILE]"
                )?;
                Ok(())
            }
            _ => bail!("usage: dymini-panel backup decrypt [--in FILE] [--out FILE]"),
        },
        Some("login") => login(args.collect(), ctx, out).await,
        Some("logout") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(
                    out,
                    "Usage: dymini-panel logout\n\nRemove the saved panel URL and API token from {}.",
                    ctx.config_path.display()
                )?;
                return Ok(());
            }
            match std::fs::remove_file(&ctx.config_path) {
                Ok(()) => writeln!(out, "Removed {}", ctx.config_path.display())?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    writeln!(out, "Not logged in")?
                }
                Err(error) => return Err(error.into()),
            }
            Ok(())
        }
        Some("init") => init_project(args.collect(), out),
        Some("build") => build_cmd(args.collect(), ctx, format, out).await,
        Some("push") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                print_push_help(out)?;
                return Ok(());
            }
            push_cmd(&Api::from_context(ctx)?, rest, ctx, format, out).await
        }
        Some("images") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                print_images_help(out)?;
                return Ok(());
            }
            images_cmd(&Api::from_context(ctx)?, rest, ctx, format, out).await
        }
        Some("env") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() || rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(out, "{}", env_cmd::HELP)?;
                return Ok(());
            }
            env_cmd::run(&Api::from_context(ctx)?, rest, format, out).await
        }
        Some("inspect" | "service") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(out, "{}", inspect::HELP)?;
                return Ok(());
            }
            inspect::run(&Api::from_context(ctx)?, rest, format, out).await
        }
        Some("rollback") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                print_rollback_help(out)?;
                return Ok(());
            }
            rollback_cmd(&Api::from_context(ctx)?, rest, ctx, format, out).await
        }
        Some("restart") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                print_restart_help(out)?;
                return Ok(());
            }
            restart_cmd(&Api::from_context(ctx)?, rest, ctx, format, out).await
        }
        Some("skills") => skills::run(args.collect(), &skills::Env::from_env(), out),
        Some("docs") => {
            let rest: Vec<String> = args.collect();
            if rest.is_empty() || rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(out, "{DOCS_HELP}")?;
                return Ok(());
            }
            docs_cmd(&Api::from_context(ctx)?, rest, format, out).await
        }
        Some("update" | "self-update") => update::run(args.collect(), out).await,
        Some("services") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(
                    out,
                    "Usage: dymini-panel services [--json]\n\nList all services across projects and environments."
                )?;
                return Ok(());
            }
            services(&Api::from_context(ctx)?, format, out).await
        }
        Some("whoami") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(out, "Usage: dymini-panel whoami [--json]\n\nShow the panel URL, user email, and role for the active CLI session.")?;
                return Ok(());
            }
            whoami(&Api::from_context(ctx)?, format, out).await
        }
        Some("status") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                writeln!(out, "Usage: dymini-panel status [--check] [--json]\n\nShow Dymini Panel Image store configuration, R2 version counts, push/build statistics, and signed-in clients.\nPass --check to run a live write/read/delete probe against the R2 bucket.")?;
                return Ok(());
            }
            status(&Api::from_context(ctx)?, rest, format, out).await
        }
        Some("deploy") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                print_deploy_help(out)?;
                return Ok(());
            }
            deploy(&Api::from_context(ctx)?, rest, ctx, format, out).await
        }
        Some("logs") => {
            let rest: Vec<String> = args.collect();
            if rest.iter().any(|a| a == "--help" || a == "-h") {
                print_logs_help(out)?;
                return Ok(());
            }
            logs(&Api::from_context(ctx)?, rest, ctx, format, out).await
        }
        Some("cache") => match args.next().as_deref() {
            Some("purge") => {
                let rest: Vec<String> = args.collect();
                if rest.iter().any(|a| a == "--help" || a == "-h") {
                    writeln!(out, "Usage: dymini-panel cache purge <service> (--all | --path P... | --prefix P) [--domain ID] [--json]")?;
                    return Ok(());
                }
                purge(&Api::from_context(ctx)?, rest, format, out).await
            }
            _ => bail!(
                "usage: dymini-panel cache purge <service> (--all | --path P... | --prefix P)"
            ),
        },
        Some(other) => bail!("unknown command '{other}'; see dymini-panel --help"),
    }
}

const DOCS_HELP: &str = "Usage:
  dymini-panel docs search <words...> [--limit N]   search the documentation of your panel
  dymini-panel docs read <guide>                    print one guide as Markdown (names come from list or search)
  dymini-panel docs list                            list the guides

The documentation is served by your own panel, so it matches the version you run.";

async fn docs_cmd(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut args = args.into_iter();
    match args.next().as_deref() {
        Some("search") => {
            let mut words: Vec<String> = Vec::new();
            let mut limit = 5usize;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--limit" | "-n" => {
                        limit = args
                            .next()
                            .context("--limit needs a number")?
                            .parse()
                            .context("--limit must be a number")?;
                    }
                    _ => words.push(arg),
                }
            }
            let query = words.join(" ");
            if query.trim().is_empty() {
                bail!("usage: dymini-panel docs search <words...> [--limit N]");
            }
            let found = api
                .get(
                    "/api/v1/docs/search",
                    &[("q", query.clone()), ("limit", limit.to_string())],
                )
                .await?;
            if format.is_json() {
                writeln!(out, "{}", serde_json::to_string_pretty(&found)?)?;
                return Ok(());
            }
            let results = found["results"].as_array().cloned().unwrap_or_default();
            if results.is_empty() {
                writeln!(
                    out,
                    "No guide matches '{query}'. Try other words or `dymini-panel docs list`."
                )?;
                return Ok(());
            }
            for (index, hit) in results.iter().enumerate() {
                writeln!(
                    out,
                    "{}. {} > {}   (dymini-panel docs read {})
   {}",
                    index + 1,
                    hit["title"].as_str().unwrap_or(""),
                    hit["section"].as_str().unwrap_or(""),
                    hit["name"].as_str().unwrap_or(""),
                    hit["snippet"].as_str().unwrap_or("")
                )?;
            }
            Ok(())
        }
        Some("read") => {
            let name = args
                .next()
                .context("usage: dymini-panel docs read <guide>")?;
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("'{name}' is not a guide name; see dymini-panel docs list");
            }
            let page = api.get(&format!("/api/v1/docs/{name}"), &[]).await?;
            if format.is_json() {
                writeln!(out, "{}", serde_json::to_string_pretty(&page)?)?;
            } else {
                writeln!(out, "{}", page["content"].as_str().unwrap_or(""))?;
            }
            Ok(())
        }
        Some("list") => {
            let list = api.get("/api/v1/docs", &[]).await?;
            if format.is_json() {
                writeln!(out, "{}", serde_json::to_string_pretty(&list)?)?;
                return Ok(());
            }
            for guide in list.as_array().into_iter().flatten() {
                writeln!(
                    out,
                    "{:<20} {}",
                    guide["name"].as_str().unwrap_or(""),
                    guide["title"].as_str().unwrap_or("")
                )?;
            }
            Ok(())
        }
        _ => bail!("usage: dymini-panel docs search <words...> | read <guide> | list"),
    }
}

fn print_build_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage: dymini-panel build [<service>] [options]

Run local CI checks, build the Docker image with BuildKit, auto-inject GIT_SHA and BUILD_TIME,
and save a compressed archive to the local Dymini Panel Image store (~/.config/dymini-panel/images/).

Checks working directory:
  `checks` run in `checks_cwd` if set, otherwise in the directory containing dymini-panel.toml
  (or legacy rudder.toml) — NOT inside `context` — so monorepo checks like `cargo test` work.

Git SHA detection:
  Checks `context` first, then falls back to the directory containing dymini-panel.toml.

Options:
  -s, --service <SERVICE>     Target service (id, name, project/name, or project/env/name)
  -t, --tag <TAG>             Image tag (default: YYYYMMDD-HHMMSS-<short-git-sha>)
      --dockerfile <PATH>     Dockerfile path (default: from dymini-panel.toml or Dockerfile)
      --context <DIR>         Build context directory (default: from dymini-panel.toml or .)
      --checks-cwd <DIR>      Directory to run `checks` in (default: config file directory)
      --platform <PLATFORM>   Target platform, e.g. linux/amd64 or linux/arm64
      --no-cache              Do not use Docker layer cache when building
      --progress <MODE>       Build output: auto, plain, tty, summary, or quiet (summary/quiet print last 80 lines on failure)
      --build-arg <KEY=VAL>   Additional Docker build-arg (repeatable; GIT_SHA & BUILD_TIME are passed automatically)
      --check <CMD>           Local check command to run before building (repeatable)
      --skip-checks           Skip local CI checks configured in dymini-panel.toml
      --local-keep <N>        Number of local image archives to retain
      --json                  Print structured build result JSON
  -f, --file <PATH>           Path to project config file (default: auto-detect dymini-panel.toml, then rudder.toml)
  -h, --help                  Print this help message"
    )?;
    Ok(())
}

fn print_push_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage: dymini-panel push [TAG] [options]

Upload a locally built image archive to the Dymini Panel Image store (Cloudflare R2) via the panel.
Verifies the SHA-256 digest on upload and skips uploading if the exact tag + digest is already in R2.

Options:
  -s, --service <SERVICE>     Target service (default: from dymini-panel.toml)
  -t, --tag <TAG>             Tag to push (default: most recently built local image)
      --deploy                Deploy the image immediately after upload completes
      --no-deploy             Store the image in R2 without deploying, even if auto-deploy is enabled
      --no-wait               Return as soon as the deployment is queued
      --timeout <SECONDS>     Maximum time to wait for deployment completion (default: 1800)
      --wait-health           After deploy succeeds, poll the health URL until HTTP 2xx
      --health-url <URL>      Explicit health check URL (auto-discovered from domains if omitted)
      --health-timeout <SECS> Max seconds to wait for --wait-health (default: 60)
      --rollback-on-fail      Roll back to the previous image tag if deploy or health check fails
      --dry-run               Show what would be pushed/deployed without uploading or deploying
      --example <PATH>        Check missing env keys against this .env.example during --dry-run
      --chunk-size-mb <N>     Upload parts in decimal MB (1-95, default: 50)
      --r2-keep <N>           Retain the newest N versions in R2 (never prunes the deployed image)
      --json                  Print structured JSON result
  -f, --file <PATH>           Path to project config file (default: auto-detect dymini-panel.toml, then rudder.toml)
  -h, --help                  Print this help message"
    )?;
    Ok(())
}

fn print_deploy_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage: dymini-panel deploy [<service>] [options]

Deploy a service from Cloudflare R2, a container registry image, a Git build, or a compose stack.

Options:
      --image <TAG|IMAGE>     Tag in R2 (or full registry image reference) to deploy
      --build                 Run `dymini-panel build` + `dymini-panel push --deploy` in one step
      --no-build              Skip building locally even if `deploy_build = true` in dymini-panel.toml
      --skip-checks           Skip local CI checks when --build is active
      --checks-cwd <DIR>      Directory to run `checks` in when --build is active
      --platform <PLATFORM>   Target platform when --build is active (e.g. linux/amd64)
      --no-cache              Disable Docker cache when --build is active
      --progress <MODE>       Build output (auto, plain, tty, summary, quiet) when --build is active
      --build-arg <KEY=VAL>   Pass extra --build-arg when --build is active (repeatable)
      --no-wait               Return as soon as the deployment is queued
      --timeout <SECONDS>     Maximum time to wait for deployment completion (default: 1800)
      --wait-health           After deploy succeeds, poll the health URL until HTTP 2xx
      --health-url <URL>      Explicit health check URL (auto-discovered from domains if omitted)
      --health-timeout <SECS> Max seconds to wait for --wait-health (default: 60)
      --rollback-on-fail      Automatically roll back to the previous image tag if deploy or health check fails
      --dry-run               Show diff (old tag -> new tag, database containers, missing env keys) without deploying
      --example <PATH>        Compare env keys against this .env.example during --dry-run
      --json                  Print structured JSON result
  -f, --file <PATH>           Path to project config file (default: auto-detect dymini-panel.toml, then rudder.toml)
  -h, --help                  Print this help message"
    )?;
    Ok(())
}

fn print_rollback_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage: dymini-panel rollback [<service>] [TAG] [options]

Roll back a service to a previous R2/local image tag or succeeded deployment.
When TAG is omitted, automatically chooses the previous version before the currently running one.

Options:
      --wait-health           After rollback succeeds, poll the health URL until HTTP 2xx
      --health-url <URL>      Explicit health check URL (auto-discovered from domains if omitted)
      --health-timeout <SECS> Max seconds to wait for --wait-health (default: 60)
      --no-wait               Return as soon as the rollback deployment is queued
      --timeout <SECONDS>     Maximum time to wait for rollback completion (default: 1800)
      --json                  Print structured JSON result
  -f, --file <PATH>           Path to project config file (default: auto-detect dymini-panel.toml, then rudder.toml)
  -h, --help                  Print this help message"
    )?;
    Ok(())
}

fn print_restart_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage: dymini-panel restart [<service>] [options]

Restart a service container or compose stack.

Options:
      --wait-health           After restart completes, poll the health URL until HTTP 2xx
      --health-url <URL>      Explicit health check URL (auto-discovered from domains if omitted)
      --health-timeout <SECS> Max seconds to wait for --wait-health (default: 60)
      --json                  Print structured JSON result
  -f, --file <PATH>           Path to project config file (default: auto-detect dymini-panel.toml, then rudder.toml)
  -h, --help                  Print this help message"
    )?;
    Ok(())
}

fn print_logs_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage: dymini-panel logs <service> [options]

Read recent container, proxy, or panel logs for a service.
By default, noisy 2xx proxy access logs for /health, /healthz, /ready, and /live are hidden
(unless --all or --source proxy is specified).

Options:
  -f, --follow                Stream new log lines continuously
  -n, --lines <LINES>         Number of recent lines (1-1000, default: 100)
      --container <NAME>      Filter by compose service name (e.g. api, db) or container name/ID prefix
      --since <WHEN>          Relative duration (30s, 15m, 2h, 7d) or RFC 3339 timestamp
      --since-deploy          Only show logs since the latest deployment started
      --exclude-health        Hide 2xx proxy healthcheck access logs (default on)
      --all                   Show all log lines including 2xx proxy healthcheck access logs
      --level <LEVELS>        Comma-separated levels: trace, debug, info, warn, error
      --source <SOURCE>       Log source: app, panel, proxy, cache, agent, system
      --grep <TEXT>           Case-insensitive substring search
      --json                  Print log entries as a JSON array
      --format jsonl          Print one JSON log entry per line (works with -f)
  -h, --help                  Print this help message

Examples:
  dymini-panel logs my-app/prod/api --since-deploy --container api
  dymini-panel logs my-app/prod/api -n 50 --level error,warn --source app
  dymini-panel logs my-app/prod/api --all --format jsonl"
    )?;
    Ok(())
}

fn print_images_help(out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    writeln!(
        out,
        "\
Usage:
  dymini-panel images [<service>] [list]
  dymini-panel images [<service>] prune --keep <N>
  dymini-panel images [<service>] rollback <TAG>
  dymini-panel images [<service>] remove <TAG> [--r2-only]

Manage local and Cloudflare R2 image versions for a service."
    )?;
    Ok(())
}

fn build_http_client(timeout: Duration) -> anyhow::Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        let url = attempt.url();
        let host = url.host_str().unwrap_or_default();
        if attempt.previous().first().is_some_and(|from| {
            from.path().contains("/blobs/uploads/") && from.origin() != url.origin()
        }) || url.path().starts_with("/cdn-cgi/access/login")
            || host.ends_with(".cloudflareaccess.com")
        {
            attempt.stop()
        } else if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    });
    Ok(reqwest::Client::builder()
        .user_agent(format!("dymini-panel-cli/{}", dymini_panel_core::VERSION))
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .redirect(policy)
        .build()?)
}

fn apply_cf_access_headers(mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    if let (Ok(id), Ok(secret)) = (
        std::env::var("CF_ACCESS_CLIENT_ID"),
        std::env::var("CF_ACCESS_CLIENT_SECRET"),
    ) {
        if !id.is_empty() && !secret.is_empty() {
            req = req
                .header("CF-Access-Client-Id", id)
                .header("CF-Access-Client-Secret", secret);
        }
    }
    req
}

fn is_cloudflare_access_interception(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    bytes: &[u8],
) -> bool {
    let location = headers
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let www_auth = headers
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let body_preview = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    let _ = status;

    location.contains("/cdn-cgi/access/login")
        || location.contains("cloudflareaccess.com")
        || www_auth.contains("Cloudflare-Access")
        || (content_type.contains("text/html") && body_preview.contains("cloudflareaccess.com"))
}

fn check_cloudflare_access_interception(
    base: &str,
    path: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    bytes: &[u8],
) -> anyhow::Result<()> {
    if is_cloudflare_access_interception(status, headers, bytes) {
        let location = headers
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        bail!(
            "Cloudflare Access intercepted `{base}{path}` ({status} -> {location}).\n\
             Ensure 'Let AI agents and API clients through' is enabled under Security -> Cloudflare in the panel, or set `CF_ACCESS_CLIENT_ID` and `CF_ACCESS_CLIENT_SECRET`."
        );
    }
    Ok(())
}

struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
    use_mcp_prefix: std::sync::atomic::AtomicBool,
}

impl Api {
    fn new(base: &str, token: &str) -> anyhow::Result<Self> {
        if !token.starts_with("rdr_") {
            bail!("that is not a Dymini Panel API token (they start with rdr_)");
        }
        Ok(Self {
            http: build_http_client(Duration::from_secs(900))?,
            base: config::normalize_url(base)?,
            token: token.to_owned(),
            use_mcp_prefix: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn from_context(ctx: &Context) -> anyhow::Result<Self> {
        let saved = config::load(&ctx.config_path)?;
        let url = ctx
            .url
            .clone()
            .or_else(|| saved.as_ref().map(|s| s.url.clone()))
            .ok_or_else(|| anyhow!("not logged in; run `dymini-panel login --url <panel URL>`"))?;
        let token = ctx
            .token
            .clone()
            .or_else(|| saved.map(|s| s.token))
            .ok_or_else(|| {
                anyhow!("no API token; run `dymini-panel login` or set DYMINI_PANEL_TOKEN")
            })?;
        Self::new(&url, &token)
    }

    fn effective_path(&self, path: &str) -> String {
        if self.use_mcp_prefix.load(Ordering::Relaxed) && path.starts_with("/api/v1") {
            format!("/mcp{path}")
        } else {
            path.to_owned()
        }
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> anyhow::Result<url::Url> {
        let eff = self.effective_path(path);
        let mut url = url::Url::parse(&format!("{}{eff}", self.base))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> anyhow::Result<Value> {
        for pass in 0..2 {
            let url = self.url(path, query)?;
            let mut request = apply_cf_access_headers(
                self.http
                    .request(method.clone(), url)
                    .bearer_auth(&self.token),
            );
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = request
                .send()
                .await
                .with_context(|| format!("{method} {}{path}", self.base))?;
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await?;

            if pass == 0
                && !self.use_mcp_prefix.load(Ordering::Relaxed)
                && path.starts_with("/api/v1")
                && is_cloudflare_access_interception(status, &headers, &bytes)
            {
                self.use_mcp_prefix.store(true, Ordering::Relaxed);
                continue;
            }
            check_cloudflare_access_interception(&self.base, path, status, &headers, &bytes)?;

            if status.is_redirection() {
                let loc = headers
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("?");
                bail!(
                    "unexpected HTTP redirect ({status} -> {loc}) from {}{path}; check the panel URL",
                    self.base
                );
            }

            let value: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) if bytes.is_empty() => Value::Null,
                Err(_) if status.is_success() => {
                    let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]);
                    if self.use_mcp_prefix.load(Ordering::Relaxed)
                        && preview.contains("<!doctype html")
                    {
                        bail!(
                            "Cloudflare Access intercepted `{}{path}`, and the panel at {} is running an older Dymini Panel server version that does not yet route CLI calls through `/mcp/api/v1`.\n\
                             Update the Dymini Panel server (System -> Updates), or set `CF_ACCESS_CLIENT_ID` and `CF_ACCESS_CLIENT_SECRET`.",
                            self.base,
                            self.base
                        );
                    }
                    bail!(
                        "expected JSON from {}{path} ({status}), but received non-JSON response: {}",
                        self.base,
                        preview.trim()
                    );
                }
                Err(_) => Value::Null,
            };
            if status.is_success() {
                return Ok(value);
            }
            let message = value["error"]["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_owned());
            match status.as_u16() {
                401 => bail!("the panel rejected the token: {message}"),
                403 => bail!("not allowed: {message}"),
                _ => bail!("{message} ({status})"),
            }
        }
        unreachable!()
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> anyhow::Result<Value> {
        self.call(reqwest::Method::GET, path, query, None).await
    }

    async fn delete(&self, path: &str, query: &[(&str, String)]) -> anyhow::Result<Value> {
        self.call(reqwest::Method::DELETE, path, query, None).await
    }

    async fn post(&self, path: &str, body: Value) -> anyhow::Result<Value> {
        self.call(reqwest::Method::POST, path, &[], Some(body))
            .await
    }

    async fn post_stream(
        &self,
        path: &str,
        query: &[(&str, String)],
        file_path: &Path,
        out: &mut (dyn Write + Send),
    ) -> anyhow::Result<Value> {
        let total_bytes = std::fs::metadata(file_path)
            .with_context(|| format!("stat {}", file_path.display()))?
            .len();
        if total_bytes > 95_000_000 {
            bail!("archive changed during push, retry to use chunked uploads");
        }
        let max_attempts = 4u32;

        for attempt in 1..=max_attempts {
            if attempt > 1 {
                let backoff = Duration::from_millis(500 << (attempt - 2));
                writeln!(
                    out,
                    "==> Retrying upload (attempt {attempt}/{max_attempts}) after {:.1}s...",
                    backoff.as_secs_f64()
                )?;
                out.flush()?;
                tokio::time::sleep(backoff).await;
            }

            let url = self.url(path, query)?;
            let file = tokio::fs::File::open(file_path)
                .await
                .with_context(|| format!("open {}", file_path.display()))?;
            let uploaded = Arc::new(AtomicU64::new(0));
            let reader = ProgressFile {
                inner: file,
                uploaded: Arc::clone(&uploaded),
            };
            let stream = ReaderStream::new(reader);
            let body = reqwest::Body::wrap_stream(stream);
            let request = apply_cf_access_headers(
                self.http
                    .post(url)
                    .bearer_auth(&self.token)
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .header(reqwest::header::CONTENT_LENGTH, total_bytes),
            )
            .body(body);

            let send_res = request.send().await;
            let sent_bytes = uploaded.load(Ordering::Relaxed);
            if total_bytes > 0 && sent_bytes > 0 {
                let pct = ((sent_bytes as f64 / total_bytes as f64) * 100.0).min(100.0);
                writeln!(
                    out,
                    "==> Uploaded {pct:.0}% ({} / {})",
                    image::format_bytes(sent_bytes),
                    image::format_bytes(total_bytes)
                )?;
                out.flush()?;
            }

            let response = match send_res {
                Ok(resp) => resp,
                Err(err)
                    if attempt < max_attempts
                        && (err.is_connect()
                            || err.is_timeout()
                            || err.is_request()
                            || err.is_body()) =>
                {
                    writeln!(out, "==> Upload interrupted ({err}); will retry...")?;
                    continue;
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("POST {}{path}", self.base));
                }
            };

            let status = response.status();
            let headers = response.headers().clone();
            let bytes = response.bytes().await?;
            if !self.use_mcp_prefix.load(Ordering::Relaxed)
                && path.starts_with("/api/v1")
                && is_cloudflare_access_interception(status, &headers, &bytes)
            {
                self.use_mcp_prefix.store(true, Ordering::Relaxed);
                continue;
            }
            check_cloudflare_access_interception(&self.base, path, status, &headers, &bytes)?;

            if status.is_server_error() && attempt < max_attempts {
                writeln!(out, "==> Server returned transient {status}; will retry...")?;
                continue;
            }

            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            if status.is_success() {
                return Ok(value);
            }
            let message = value["error"]["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_owned());
            match status.as_u16() {
                401 => bail!("the panel rejected the token: {message}"),
                403 => bail!("not allowed: {message}"),
                _ => bail!("{message} ({status})"),
            }
        }
        bail!("upload failed after {max_attempts} attempts")
    }
}

struct ProgressFile {
    inner: tokio::fs::File,
    uploaded: Arc<AtomicU64>,
}

impl tokio::io::AsyncRead for ProgressFile {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &poll {
            let delta = buf.filled().len().saturating_sub(before);
            if delta > 0 {
                self.uploaded.fetch_add(delta as u64, Ordering::Relaxed);
            }
        }
        poll
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginMode {
    ApiKey,
    Browser,
    DeviceCode,
}

async fn login(
    args: Vec<String>,
    ctx: &Context,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut url = ctx.url.clone();
    let mut mode = LoginMode::ApiKey;
    let mut client_name = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                writeln!(
                    out,
                    "\
Usage: dymini-panel login --url <panel URL> [--browser | --device] [--name <client-name>]

Sign in to a Dymini Panel and save the API token to {}.

Modes:
  (default)     Read an API token (`rdr_...`) from DYMINI_PANEL_TOKEN or stdin
  --browser     Open your browser and receive the token via a localhost callback
  --device      Print an 8-character device code to approve in the panel

Options:
  --url <URL>   Panel base URL (e.g. https://dymini-panel.example.com)
  --name <NAME> Client label shown under Dymini Panel Image > Signed-in clients",
                    ctx.config_path.display()
                )?;
                return Ok(());
            }
            "--url" => url = Some(args.next().context("--url needs a value")?),
            "--browser" => mode = LoginMode::Browser,
            "--device" => mode = LoginMode::DeviceCode,
            "--name" => client_name = Some(args.next().context("--name needs a value")?),
            "--token" => bail!(
                "pass the token in DYMINI_PANEL_TOKEN or on stdin, not as an argument, so it stays out of shell history and ps"
            ),
            other => bail!("unknown option {other}"),
        }
    }
    let raw_url = url
        .or_else(|| config::load(&ctx.config_path).ok().flatten().map(|s| s.url))
        .context("usage: dymini-panel login --url <panel URL> [--browser | --device]")?;
    let base = config::normalize_url(&raw_url)?;

    let token = match mode {
        LoginMode::ApiKey => match &ctx.token {
            Some(token) => token.clone(),
            None => (ctx.read_token)()?,
        },
        LoginMode::Browser => login_via_browser(&base, client_name.as_deref(), ctx, out).await?,
        LoginMode::DeviceCode => login_via_device(&base, client_name.as_deref(), ctx, out).await?,
    };

    let api = Api::new(&base, token.trim())?;
    let me = api.get("/api/v1/me", &[]).await?;
    let email = me["user"]["email"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "panel at {} did not return a user profile from /api/v1/me; check the panel URL and Cloudflare Access settings",
                api.base
            )
        })?;
    let role = me["user"]["role"].as_str().unwrap_or("member");
    config::save(
        &ctx.config_path,
        &config::Saved {
            url: api.base.clone(),
            token: api.token.clone(),
        },
    )?;
    writeln!(
        out,
        "Logged in to {} as {email} ({role}). Saved to {}",
        api.base,
        ctx.config_path.display()
    )?;
    Ok(())
}

/// Start a CLI auth session (`device_code` or `browser`), automatically falling back to
/// `/mcp/api/v1/cli/auth/start` when Cloudflare Access intercepts `/api/v1/cli/auth/start`.
async fn start_cli_auth_request(
    http: &reqwest::Client,
    base: &str,
    payload: Value,
    label: &str,
) -> anyhow::Result<(Value, bool)> {
    for use_mcp in [false, true] {
        let path = if use_mcp {
            "/mcp/api/v1/cli/auth/start"
        } else {
            "/api/v1/cli/auth/start"
        };
        let resp = apply_cf_access_headers(http.post(format!("{base}{path}")).json(&payload))
            .send()
            .await
            .with_context(|| format!("start {label} login"))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await?;
        if !use_mcp && is_cloudflare_access_interception(status, &headers, &bytes) {
            continue;
        }
        check_cloudflare_access_interception(base, path, status, &headers, &bytes)?;
        if !status.is_success() {
            bail!("could not start {label} login ({status})");
        }
        let started: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(err) => {
                let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]);
                if use_mcp && preview.contains("<!doctype html") {
                    bail!(
                        "Cloudflare Access intercepted `/api/v1/cli/auth/start` on {base}, and the panel server is running an older version that does not yet route CLI login through `/mcp/api/v1`.\n\
                         Update the Dymini Panel server (System -> Updates), or set `CF_ACCESS_CLIENT_ID` and `CF_ACCESS_CLIENT_SECRET`."
                    );
                }
                return Err(err).with_context(|| format!("parse {label} login start response"));
            }
        };
        return Ok((started, use_mcp));
    }
    unreachable!()
}

async fn login_via_device(
    base: &str,
    client_name: Option<&str>,
    ctx: &Context,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<String> {
    let http = build_http_client(Duration::from_secs(30))?;
    let (started, use_mcp) = start_cli_auth_request(
        &http,
        base,
        json!({
            "method": "device_code",
            "client_name": client_name.unwrap_or("dymini-panel-cli"),
        }),
        "device-code",
    )
    .await?;
    let request_id = started["request_id"]
        .as_str()
        .context("missing request_id")?
        .to_owned();
    let poll_secret = started["poll_secret"]
        .as_str()
        .context("missing poll_secret")?
        .to_owned();
    let device_code = started["device_code"]
        .as_str()
        .context("missing device_code")?
        .to_owned();
    let verification_path = started["verification_path"]
        .as_str()
        .unwrap_or("/tokens?device=1");
    let verify_url = format!("{base}{verification_path}");

    writeln!(
        out,
        "Open this URL in your browser to authorize dymini-panel CLI:\n  {verify_url}\n\nEnter 8-character device code: {device_code}\nWaiting for approval..."
    )?;
    out.flush()?;

    poll_for_cli_token(&http, base, &request_id, &poll_secret, use_mcp, ctx.poll).await
}

async fn login_via_browser(
    base: &str,
    client_name: Option<&str>,
    ctx: &Context,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind local callback listener")?;
    let port = listener.local_addr()?.port();
    let callback_url = format!("http://127.0.0.1:{port}/callback");

    let http = build_http_client(Duration::from_secs(30))?;
    let (started, use_mcp) = start_cli_auth_request(
        &http,
        base,
        json!({
            "method": "browser",
            "client_name": client_name.unwrap_or("dymini-panel-cli"),
            "callback_url": callback_url,
        }),
        "browser",
    )
    .await?;
    let request_id = started["request_id"]
        .as_str()
        .context("missing request_id")?
        .to_owned();
    let poll_secret = started["poll_secret"]
        .as_str()
        .context("missing poll_secret")?
        .to_owned();
    let verification_path = started["verification_path"].as_str().unwrap_or("/tokens");
    let authorize_url = format!("{base}{verification_path}");

    writeln!(
        out,
        "Open this URL in your browser to authorize dymini-panel CLI:\n  {authorize_url}\nCallback listener: {callback_url}"
    )?;
    out.flush()?;

    if std::env::var("DYMINI_PANEL_NO_BROWSER").as_deref() != Ok("1") {
        let _ = open_browser(&authorize_url);
    }

    let callback_fut = accept_browser_callback(listener);
    let poll_fut = poll_for_cli_token(&http, base, &request_id, &poll_secret, use_mcp, ctx.poll);

    tokio::select! {
        res = callback_fut => {
            if let Ok(token) = res {
                return Ok(token);
            }
            poll_for_cli_token(&http, base, &request_id, &poll_secret, use_mcp, ctx.poll).await
        }
        res = poll_fut => res,
    }
}

async fn accept_browser_callback(listener: tokio::net::TcpListener) -> anyhow::Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await?;
        let req_text = String::from_utf8_lossy(&buf[..n]);
        let first_line = req_text.lines().next().unwrap_or_default();
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
        if let Ok(parsed) = url::Url::parse(&format!("http://127.0.0.1{path}")) {
            if let Some((_, token)) = parsed.query_pairs().find(|(k, _)| k == "token") {
                let body = "<html><body style=\"font-family:sans-serif;padding:2rem\"><h2>Dymini Panel CLI authorized</h2><p>You can close this window and return to your terminal.</p></body></html>";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
                return Ok(token.into_owned());
            }
        }
        let reply = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(reply.as_bytes()).await;
    }
}

async fn poll_for_cli_token(
    http: &reqwest::Client,
    base: &str,
    request_id: &str,
    poll_secret: &str,
    use_mcp: bool,
    interval: Duration,
) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    let poll_path = if use_mcp {
        "/mcp/api/v1/cli/auth/poll"
    } else {
        "/api/v1/cli/auth/poll"
    };
    loop {
        tokio::time::sleep(interval).await;
        let resp = apply_cf_access_headers(http.post(format!("{base}{poll_path}")).json(&json!({
            "request_id": request_id,
            "poll_secret": poll_secret,
        })))
        .send()
        .await?;
        if !resp.status().is_success() {
            bail!("CLI login poll failed ({})", resp.status());
        }
        let body: Value = resp.json().await?;
        match body["status"].as_str().unwrap_or("pending") {
            "approved" => {
                let token = body["token"]
                    .as_str()
                    .context("approved response missing token")?;
                return Ok(token.to_owned());
            }
            "expired" => bail!("CLI login request expired before it was approved"),
            "consumed" => bail!("CLI login token was already consumed"),
            _ => {}
        }
        if tokio::time::Instant::now() > deadline {
            bail!("timed out waiting for CLI login approval");
        }
    }
}

fn open_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn()?;
    }
    Ok(())
}

fn init_project(args: Vec<String>, out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    let mut service = None;
    let mut file = PathBuf::from(project::DEFAULT_FILE);
    let mut force = false;
    let mut r2_keep = Some(10u32);
    let mut local_keep = Some(20u32);
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                writeln!(
                    out,
                    "Usage: dymini-panel init [<service>] [--file dymini-panel.toml] [--r2-keep N] [--local-keep N] [--force]"
                )?;
                return Ok(());
            }
            "--file" | "-f" => {
                file = PathBuf::from(iter.next().context("--file needs a path")?);
            }
            "--force" => force = true,
            "--service" | "-s" => service = Some(iter.next().context("--service needs a name")?),
            "--r2-keep" => {
                r2_keep = Some(iter.next().context("--r2-keep needs a count")?.parse()?);
            }
            "--local-keep" => {
                local_keep = Some(iter.next().context("--local-keep needs a count")?.parse()?);
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if service.is_none() => service = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    if file.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite it",
            file.display()
        );
    }
    let cfg = project::ProjectConfig {
        service: service.unwrap_or_else(|| "my-project/prod/web".into()),
        dockerfile: "Dockerfile".into(),
        context: ".".into(),
        platform: None,
        checks: Vec::new(),
        checks_cwd: None,
        build_args: BTreeMap::new(),
        r2_keep_count: r2_keep,
        local_keep_count: local_keep,
        deploy_build: false,
    };
    std::fs::write(&file, cfg.render_toml())
        .with_context(|| format!("write {}", file.display()))?;
    writeln!(
        out,
        "Created {} for service '{}'",
        file.display(),
        cfg.service
    )?;
    Ok(())
}

pub fn parse_build_arg_kv(raw: &str) -> anyhow::Result<(String, String)> {
    let Some((k, v)) = raw.split_once('=') else {
        bail!("--build-arg '{raw}' must be in KEY=VALUE format");
    };
    let key = k.trim();
    if key.is_empty() {
        bail!("--build-arg '{raw}' has an empty key");
    }
    Ok((key.to_owned(), v.to_owned()))
}

/// Best-effort lookup of the currently deployed image tag for `service_spec` so local pruning
/// never deletes the active image. Returns `None` when offline or not signed in.
async fn fetch_deployed_tag_best_effort(ctx: &Context, service_spec: &str) -> Option<String> {
    let api = Api::from_context(ctx).ok()?;
    let service = resolve(&api, service_spec).await.ok()?;
    let detail = api
        .get(&format!("/api/v1/services/{}", service.id), &[])
        .await
        .ok()?;
    let current = detail["current_image"]
        .as_str()
        .or_else(|| detail["spec"]["image"].as_str())?
        .trim();
    if current.is_empty() {
        return None;
    }
    Some(
        current
            .rsplit_once(':')
            .map(|(_, tag)| tag)
            .unwrap_or(current)
            .to_owned(),
    )
}

async fn build_cmd(
    args: Vec<String>,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut service = None;
    let mut tag = None;
    let mut dockerfile = None;
    let mut context_dir = None;
    let mut checks_cwd = None;
    let mut platform = None;
    let mut no_cache = false;
    let mut progress = None;
    let mut cli_build_args = BTreeMap::new();
    let mut checks = Vec::new();
    let mut skip_checks = false;
    let mut local_keep = None;
    let mut file_path = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print_build_help(out)?;
                return Ok(());
            }
            "--service" | "-s" => service = Some(iter.next().context("--service needs a value")?),
            "--tag" | "-t" => tag = Some(iter.next().context("--tag needs a value")?),
            "--dockerfile" => dockerfile = Some(iter.next().context("--dockerfile needs a path")?),
            "--context" => context_dir = Some(iter.next().context("--context needs a path")?),
            "--checks-cwd" => checks_cwd = Some(iter.next().context("--checks-cwd needs a path")?),
            "--platform" => platform = Some(iter.next().context("--platform needs a value")?),
            "--no-cache" => no_cache = true,
            "--progress" => progress = Some(iter.next().context("--progress needs a mode")?),
            "--build-arg" => {
                let raw = iter.next().context("--build-arg needs KEY=VALUE")?;
                let (k, v) = parse_build_arg_kv(&raw)?;
                cli_build_args.insert(k, v);
            }
            "--check" => checks.push(iter.next().context("--check needs a command")?),
            "--skip-checks" | "--no-checks" | "--no-check" => skip_checks = true,
            "--local-keep" => {
                local_keep = Some(
                    iter.next()
                        .context("--local-keep needs a count")?
                        .parse()
                        .context("--local-keep needs a number")?,
                )
            }
            default_flag if default_flag.starts_with("--progress=") => {
                progress = Some(default_flag.trim_start_matches("--progress=").to_owned());
            }
            default_flag if default_flag.starts_with("--platform=") => {
                platform = Some(default_flag.trim_start_matches("--platform=").to_owned());
            }
            default_flag if default_flag.starts_with("--checks-cwd=") => {
                checks_cwd = Some(default_flag.trim_start_matches("--checks-cwd=").to_owned());
            }
            default_flag if default_flag.starts_with("--build-arg=") => {
                let raw = default_flag.trim_start_matches("--build-arg=");
                let (k, v) = parse_build_arg_kv(raw)?;
                cli_build_args.insert(k, v);
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if service.is_none() => service = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }

    let loaded = load_project_config(file_path.as_deref(), format)?;
    let config_file_path = loaded.as_ref().map(|(p, _)| p.clone());
    let config_dir = project::config_base_dir(config_file_path.as_deref());
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let service = service
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service.clone()))
        .context("specify a <service> or set `service = \"...\"` in dymini-panel.toml")?;
    let dockerfile = dockerfile.unwrap_or_else(|| cfg.dockerfile.clone());
    let context_path = PathBuf::from(context_dir.unwrap_or_else(|| cfg.context.clone()));
    let checks_workdir = checks_cwd
        .or(cfg.checks_cwd)
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir.clone());
    let effective_platform = platform.or(cfg.platform);
    let mut merged_build_args = cfg.build_args;
    for (k, v) in cli_build_args {
        merged_build_args.insert(k, v);
    }
    let effective_checks = if checks.is_empty() {
        cfg.checks
    } else {
        checks
    };
    let effective_keep = local_keep.or(cfg.local_keep_count);
    let (git_sha, _) = image::detect_git_sha_with_fallback(&context_path, &config_dir);
    let tag = tag.unwrap_or_else(|| image::default_tag(git_sha.as_deref()));
    let protected_tag = if effective_keep.is_some() {
        fetch_deployed_tag_best_effort(ctx, &service).await
    } else {
        None
    };

    let images_root = config::images_dir(&ctx.config_path);
    let effective_progress = if format.is_json() {
        Some("quiet")
    } else {
        progress.as_deref()
    };
    let mut sink: Vec<u8> = Vec::new();
    let build_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };
    let (record, pruned) = image::build_and_store_local(
        &image::BuildParams {
            images_root: &images_root,
            service: &service,
            tag: &tag,
            dockerfile: &dockerfile,
            context_dir: &context_path,
            config_dir: &config_dir,
            checks_cwd: &checks_workdir,
            checks: &effective_checks,
            skip_checks,
            local_keep_count: effective_keep,
            platform: effective_platform.as_deref(),
            no_cache,
            progress: effective_progress,
            build_args: &merged_build_args,
            protected_tag: protected_tag.as_deref(),
        },
        build_out,
    )?;
    if format.is_json() {
        let dest_path = image::archive_path(&images_root, &record.service, &record);
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": record.service,
                "tag": record.tag,
                "image_ref": record.image_ref,
                "git_sha": record.git_sha,
                "image_id": record.image_id,
                "platform": record.platform,
                "size_bytes": record.size_bytes,
                "sha256": record.sha256,
                "archive_path": dest_path.display().to_string(),
                "config_file": config_file_path.as_ref().map(|p| p.display().to_string()),
                "pruned_tags": pruned,
                "created_at": record.created_at,
            }))?
        )?;
    }
    Ok(())
}

async fn push_cmd(
    api: &Api,
    args: Vec<String>,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let started = Instant::now();
    let mut chunk_bytes = 50_000_000;
    let mut tag = None;
    let mut service_spec = None;
    let mut deploy_now = None;
    let mut r2_keep = None;
    let mut file_path = None;
    let mut wait = true;
    let mut timeout = Duration::from_secs(1800);
    let mut wait_health = false;
    let mut health_url = None;
    let mut health_timeout = Duration::from_secs(60);
    let mut rollback_on_fail = false;
    let mut dry_run = false;
    let mut example_path = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print_push_help(out)?;
                return Ok(());
            }
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--tag" | "-t" => tag = Some(iter.next().context("--tag needs a value")?),
            "--deploy" => deploy_now = Some(true),
            "--no-deploy" => deploy_now = Some(false),
            "--no-wait" => wait = false,
            "--wait-health" => wait_health = true,
            "--health-url" => health_url = Some(iter.next().context("--health-url needs a URL")?),
            "--health-timeout" => {
                health_timeout = Duration::from_secs(
                    iter.next()
                        .context("--health-timeout needs seconds")?
                        .parse()
                        .context("--health-timeout needs seconds")?,
                )
            }
            "--rollback-on-fail" => rollback_on_fail = true,
            "--dry-run" => dry_run = true,
            "--example" => {
                example_path = Some(PathBuf::from(
                    iter.next().context("--example needs a path")?,
                ))
            }
            "--timeout" => {
                timeout = Duration::from_secs(
                    iter.next()
                        .context("--timeout needs seconds")?
                        .parse()
                        .context("--timeout needs seconds")?,
                )
            }
            "--chunk-size-mb" => {
                chunk_bytes =
                    upload::chunk_bytes(&iter.next().context("--chunk-size-mb needs a value")?)?;
            }
            "--r2-keep" => {
                r2_keep = Some(
                    iter.next()
                        .context("--r2-keep needs a count")?
                        .parse::<u32>()
                        .context("--r2-keep needs a positive number")?,
                )
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if tag.is_none() => tag = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }

    let loaded = load_project_config(file_path.as_deref(), format)?;
    let config_file_path = loaded.as_ref().map(|(p, _)| p.clone());
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let service_spec = service_spec
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service.clone()))
        .context("specify --service <service> or set `service = \"...\"` in dymini-panel.toml")?;
    let r2_keep = r2_keep.or(cfg.r2_keep_count);

    let service = resolve(api, &service_spec).await?;
    let images_root = config::images_dir(&ctx.config_path);
    let mut local_records = image::load_local_images(&images_root, &service_spec)?;
    if local_records.is_empty() {
        local_records = image::load_local_images(&images_root, &service.path())?;
    }
    if local_records.is_empty() {
        local_records = image::load_local_images(&images_root, &service.name)?;
    }
    if local_records.is_empty() {
        bail!(
            "no local built images found for '{}'; run `dymini-panel build` first",
            service.path()
        );
    }

    let record = match tag.as_deref() {
        Some(requested) => local_records
            .into_iter()
            .find(|r| r.tag == requested)
            .ok_or_else(|| {
                anyhow!(
                    "local image tag '{requested}' not found for {}; see `dymini-panel images {}`",
                    service.path(),
                    service.path()
                )
            })?,
        None => local_records.into_iter().next().unwrap(),
    };

    if dry_run {
        return run_dry_run_plan(
            api,
            &service,
            Some(&record.tag),
            example_path.as_deref(),
            config_file_path.as_deref(),
            format,
            out,
        )
        .await;
    }

    let archive = image::archive_path(&images_root, &record.service, &record);
    if !archive.exists() {
        bail!("local archive file is missing: {}", archive.display());
    }

    let previous_tag = if rollback_on_fail && deploy_now == Some(true) {
        previous_running_tag(api, &service).await
    } else {
        None
    };

    let health_opts = HealthOptions {
        wait_health,
        url: health_url,
        timeout: health_timeout,
        rollback_on_fail,
        previous_tag,
    };

    let mut sink: Vec<u8> = Vec::new();
    let msg_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };

    // Check if the exact tag + SHA-256 is already present in R2 to skip redundant uploads.
    let existing_in_r2 = api
        .get(&format!("/api/v1/services/{}/images", service.id), &[])
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .find(|row| {
            row["tag"].as_str() == Some(record.tag.as_str())
                && row["sha256"].as_str() == Some(record.sha256.as_str())
                && row["r2_present"].as_bool() == Some(true)
        });

    if existing_in_r2.is_some() {
        writeln!(
            msg_out,
            "==> Archive {} (tag {}, sha256 {}) is already present in Cloudflare R2; skipping upload.",
            record.image_ref,
            record.tag,
            &record.sha256[..12]
        )?;
        writeln!(
            msg_out,
            "Pushed {} (tag {}) to Cloudflare R2 [sha256: {}] (cached)",
            service.path(),
            record.tag,
            &record.sha256[..12]
        )?;
        if deploy_now == Some(true) {
            writeln!(
                msg_out,
                "Deploying {} from Cloudflare R2 ({})",
                service.path(),
                record.tag
            )?;
            let done = api
                .post(
                    &format!("/api/v1/services/{}/images/deploy", service.id),
                    json!({ "tag": record.tag }),
                )
                .await?;
            let dep_res = wait_for_deployment_with_health(
                api,
                &service,
                &done,
                wait,
                timeout,
                &health_opts,
                ctx,
                msg_out,
            )
            .await;
            if format.is_json() {
                let (dep_val, health_val) = dep_res?;
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "service": service.path(),
                        "service_id": service.id,
                        "tag": record.tag,
                        "sha256": record.sha256,
                        "size_bytes": record.size_bytes,
                        "cached": true,
                        "deployed": true,
                        "deployment": dep_val,
                        "health": health_val,
                    }))?
                )?;
                return Ok(());
            }
            return dep_res.map(|_| ());
        }
        if format.is_json() {
            writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&json!({
                    "service": service.path(),
                    "service_id": service.id,
                    "tag": record.tag,
                    "sha256": record.sha256,
                    "size_bytes": record.size_bytes,
                    "cached": true,
                    "deployed": false,
                }))?
            )?;
        } else {
            writeln!(
                out,
                "Image {} is stored in R2 (auto-deploy is off; run `dymini-panel deploy {}` when ready).",
                record.tag,
                service.path()
            )?;
        }
        return Ok(());
    }

    writeln!(
        msg_out,
        "==> Pushing {} (tag {}, {} / {} bytes) to Cloudflare R2 via {}...",
        record.image_ref,
        record.tag,
        image::format_bytes(record.size_bytes),
        record.size_bytes,
        api.base
    )?;

    let mut query = vec![
        ("tag", record.tag.clone()),
        ("image_ref", record.image_ref.clone()),
        ("compression", record.compression.clone()),
        ("expected_sha256", record.sha256.clone()),
    ];
    if let Some(sha) = &record.git_sha {
        query.push(("git_sha", sha.clone()));
    }
    if let Some(d) = deploy_now {
        query.push(("deploy", d.to_string()));
    }
    if let Some(keep) = r2_keep {
        query.push(("r2_keep_count", keep.to_string()));
    }

    let resp = upload::push(api, &service.id, &query, &archive, chunk_bytes, msg_out)
        .await
        .with_context(|| format!("push blob {} (sha256:{})", record.image_ref, record.sha256))?;

    let elapsed = started.elapsed();
    writeln!(
        msg_out,
        "Pushed {} (tag {}) to Cloudflare R2 [sha256: {}]",
        service.path(),
        record.tag,
        &record.sha256[..12]
    )?;
    writeln!(msg_out, "  Service:     {}", service.path())?;
    writeln!(msg_out, "  Image:       {}", record.image_ref)?;
    writeln!(msg_out, "  Tag:         {}", record.tag)?;
    writeln!(
        msg_out,
        "  Size:        {} ({} bytes)",
        image::format_bytes(record.size_bytes),
        record.size_bytes
    )?;
    writeln!(
        msg_out,
        "  Digest:      sha256:{} (verified by panel)",
        record.sha256
    )?;
    writeln!(msg_out, "  Duration:    {:.1}s", elapsed.as_secs_f64())?;
    writeln!(
        msg_out,
        "  Dashboard:   {}/services/{}",
        api.base, service.id
    )?;

    let pruned_tags: Vec<String> = resp["pruned_tags"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if !pruned_tags.is_empty() {
        writeln!(
            msg_out,
            "Pruned old versions from R2 (still kept locally): {}",
            pruned_tags.join(", ")
        )?;
    }

    if resp["deployed"].as_bool() == Some(true) {
        if let Some(dep) = resp.get("deployment") {
            let (dep_val, health_val) = wait_for_deployment_with_health(
                api,
                &service,
                dep,
                wait,
                timeout,
                &health_opts,
                ctx,
                msg_out,
            )
            .await?;
            if format.is_json() {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "service": service.path(),
                        "service_id": service.id,
                        "tag": record.tag,
                        "sha256": record.sha256,
                        "size_bytes": record.size_bytes,
                        "duration_secs": elapsed.as_secs_f64(),
                        "cached": false,
                        "pruned_tags": pruned_tags,
                        "deployed": true,
                        "deployment": dep_val,
                        "health": health_val,
                    }))?
                )?;
            }
            return Ok(());
        }
    } else if let Some(err) = resp["deploy_error"].as_str() {
        bail!("image stored in R2, but deployment failed: {err}");
    } else if !format.is_json() {
        writeln!(
            out,
            "Image {} is stored in R2 (auto-deploy is off; run `dymini-panel deploy {}` when ready).",
            record.tag,
            service.path()
        )?;
    }
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "tag": record.tag,
                "sha256": record.sha256,
                "size_bytes": record.size_bytes,
                "duration_secs": elapsed.as_secs_f64(),
                "cached": false,
                "pruned_tags": pruned_tags,
                "deployed": false,
            }))?
        )?;
    }
    Ok(())
}

async fn images_cmd(
    api: &Api,
    args: Vec<String>,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut subcmd = "list".to_owned();
    let mut service_spec = None;
    let mut target_tag = None;
    let mut keep_count: Option<u32> = None;
    let mut r2_only = false;
    let mut file_path = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "list" | "prune" | "rollback" | "remove" => subcmd = arg,
            "--r2-only" => r2_only = true,
            "--service" | "-s" => {
                service_spec = Some(iter.next().context("--service needs a value")?)
            }
            "--keep" => {
                keep_count = Some(
                    iter.next()
                        .context("--keep needs a count")?
                        .parse()
                        .context("--keep needs a positive number")?,
                )
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other => {
                if (subcmd == "rollback" || subcmd == "remove") && target_tag.is_none() {
                    target_tag = Some(other.to_owned());
                } else if service_spec.is_none() {
                    service_spec = Some(other.to_owned());
                } else if target_tag.is_none() {
                    target_tag = Some(other.to_owned());
                } else {
                    bail!("unexpected argument {other}");
                }
            }
        }
    }

    let loaded = load_project_config(file_path.as_deref(), format)?;
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let service_spec = service_spec
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service.clone()))
        .context("specify <service> or set `service = \"...\"` in dymini-panel.toml")?;
    let service = resolve(api, &service_spec).await?;
    let images_root = config::images_dir(&ctx.config_path);

    match subcmd.as_str() {
        "prune" => {
            let keep = keep_count
                .or(cfg.local_keep_count)
                .context("specify --keep <N> or set local_keep_count in dymini-panel.toml")?;
            let protected_tag = fetch_deployed_tag_best_effort(ctx, &service_spec).await;
            let mut removed = image::prune_local_store(
                &images_root,
                &service_spec,
                keep,
                protected_tag.as_deref(),
            )?;
            if removed.is_empty() {
                removed = image::prune_local_store(
                    &images_root,
                    &service.path(),
                    keep,
                    protected_tag.as_deref(),
                )?;
            }
            if format.is_json() {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "service": service.path(),
                        "pruned": removed,
                        "count": removed.len(),
                    }))?
                )?;
            } else {
                writeln!(
                    out,
                    "Pruned {} local image archive(s) for {}",
                    removed.len(),
                    service.path()
                )?;
            }
            Ok(())
        }
        "remove" => {
            let tag = target_tag
                .context("usage: dymini-panel images <service> remove <tag> [--r2-only]")?;
            let remote = api
                .get(&format!("/api/v1/services/{}/images", service.id), &[])
                .await?;
            let id = remote
                .as_array()
                .and_then(|list| {
                    list.iter()
                        .find(|r| r["tag"].as_str() == Some(tag.as_str()))
                })
                .and_then(|r| r["id"].as_str())
                .map(str::to_owned)
                .with_context(|| format!("no version '{tag}' on record for {}", service.path()))?;
            let query = if r2_only {
                vec![("r2_only", "true".to_owned())]
            } else {
                Vec::new()
            };
            api.delete(
                &format!("/api/v1/services/{}/images/{id}", service.id),
                &query,
            )
            .await?;
            if format.is_json() {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "service": service.path(),
                        "tag": tag,
                        "r2_only": r2_only,
                        "removed": true,
                    }))?
                )?;
            } else if r2_only {
                writeln!(
                    out,
                    "Freed {tag} from Cloudflare R2 (history kept; local copy untouched)"
                )?;
            } else {
                writeln!(
                    out,
                    "Removed {tag} from Cloudflare R2 and the version history"
                )?;
            }
            Ok(())
        }
        "rollback" => {
            let tag = target_tag.context("usage: dymini-panel images <service> rollback <tag>")?;
            deploy_or_repush_r2_image(
                api,
                &service,
                &service_spec,
                Some(&tag),
                WaitOptions {
                    wait: true,
                    timeout: Duration::from_secs(1800),
                },
                &HealthOptions::default(),
                ctx,
                format,
                out,
            )
            .await
        }
        _ => {
            let remote_val = api
                .get(&format!("/api/v1/services/{}/images", service.id), &[])
                .await?;
            let remote_list = remote_val.as_array().cloned().unwrap_or_default();
            let mut local_list = image::load_local_images(&images_root, &service_spec)?;
            if local_list.is_empty() {
                local_list = image::load_local_images(&images_root, &service.path())?;
            }

            let mut seen = BTreeSet::new();
            let mut tags = Vec::new();
            for r in &remote_list {
                if let Some(t) = r["tag"].as_str() {
                    if seen.insert(t.to_owned()) {
                        tags.push(t.to_owned());
                    }
                }
            }
            for l in &local_list {
                if seen.insert(l.tag.clone()) {
                    tags.push(l.tag.clone());
                }
            }

            if format.is_json() {
                let items: Vec<Value> = tags
                    .iter()
                    .map(|t| {
                        let r_row = remote_list.iter().find(|r| r["tag"].as_str() == Some(t));
                        let l_row = local_list.iter().find(|l| &l.tag == t);
                        let r2_present = r_row
                            .and_then(|r| r["r2_present"].as_bool())
                            .unwrap_or(false);
                        let local_present = l_row.is_some();
                        json!({
                            "tag": t,
                            "sha256": l_row.map(|l| l.sha256.as_str()).or_else(|| r_row.and_then(|r| r["sha256"].as_str())),
                            "size_bytes": l_row.map(|l| l.size_bytes).or_else(|| r_row.and_then(|r| r["size_bytes"].as_u64())).unwrap_or(0),
                            "local_present": local_present,
                            "r2_present": r2_present,
                            "git_sha": l_row.and_then(|l| l.git_sha.as_deref()).or_else(|| r_row.and_then(|r| r["git_sha"].as_str())),
                            "created_at": r_row.and_then(|r| r["created_at"].as_str()).map(str::to_owned).or_else(|| l_row.map(|l| l.created_at.to_rfc3339())),
                        })
                    })
                    .collect();
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "service": service.path(),
                        "service_id": service.id,
                        "images": items,
                    }))?
                )?;
                return Ok(());
            }

            writeln!(
                out,
                "{:<24}  {:<12}  {:<10}  {:<12}",
                "TAG", "SHA256", "SIZE", "STORAGE"
            )?;
            for t in tags {
                let r_row = remote_list.iter().find(|r| r["tag"].as_str() == Some(&t));
                let l_row = local_list.iter().find(|l| l.tag == t);
                let r2_present = r_row
                    .and_then(|r| r["r2_present"].as_bool())
                    .unwrap_or(false);
                let local_present = l_row.is_some();
                let storage = match (local_present, r2_present) {
                    (true, true) => "local + R2",
                    (true, false) => "local only",
                    (false, true) => "R2 only",
                    (false, false) => "pruned",
                };
                let sha = l_row
                    .map(|l| l.sha256.as_str())
                    .or_else(|| r_row.and_then(|r| r["sha256"].as_str()))
                    .unwrap_or("-");
                let sha_short = sha.get(..12).unwrap_or(sha);
                let size = l_row
                    .map(|l| l.size_bytes)
                    .or_else(|| r_row.and_then(|r| r["size_bytes"].as_u64()))
                    .unwrap_or(0);
                writeln!(
                    out,
                    "{:<24}  {:<12}  {:<10}  {:<12}",
                    t, sha_short, size, storage
                )?;
            }
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct WaitOptions {
    wait: bool,
    timeout: Duration,
}

#[derive(Clone, Debug)]
struct HealthOptions {
    wait_health: bool,
    url: Option<String>,
    timeout: Duration,
    rollback_on_fail: bool,
    previous_tag: Option<String>,
}

impl Default for HealthOptions {
    fn default() -> Self {
        Self {
            wait_health: false,
            url: None,
            timeout: Duration::from_secs(60),
            rollback_on_fail: false,
            previous_tag: None,
        }
    }
}

async fn previous_running_tag(api: &Api, service: &Service) -> Option<String> {
    let info = inspect::fetch(api, service).await.ok()?;
    info["current_image_tag"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn discover_health_url(api: &Api, service: &Service) -> Option<String> {
    let info = inspect::fetch(api, service).await.ok()?;
    info["domains"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|d| d["health_url"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn poll_health_url(
    url: &str,
    timeout: Duration,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut attempts = 0u32;
    let mut last_error: String;
    writeln!(
        out,
        "==> Waiting for health check at {url} (timeout {}s)...",
        timeout.as_secs()
    )?;
    out.flush()?;
    loop {
        attempts += 1;
        let started = Instant::now();
        match client.get(url).send().await {
            Ok(resp) => {
                let status = resp.status();
                let latency_ms = started.elapsed().as_millis() as u64;
                if status.is_success() {
                    writeln!(
                        out,
                        "Health check OK: {url} -> HTTP {} ({latency_ms} ms, attempt {attempts})",
                        status.as_u16()
                    )?;
                    return Ok(json!({
                        "url": url,
                        "ok": true,
                        "status": status.as_u16(),
                        "latency_ms": latency_ms,
                        "attempts": attempts,
                    }));
                }
                last_error = format!("HTTP {}", status.as_u16());
            }
            Err(err) => {
                last_error = err.to_string();
            }
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "health check failed at {url} after {}s ({attempts} attempts; last: {last_error})",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn run_dry_run_plan(
    api: &Api,
    service: &Service,
    target_tag: Option<&str>,
    example_path: Option<&Path>,
    config_file: Option<&Path>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let info = inspect::fetch(api, service).await?;
    let current_tag = info["current_image_tag"].as_str().map(str::to_owned);
    let containers = info["containers"].as_array().cloned().unwrap_or_default();
    let db_containers: Vec<String> = containers
        .iter()
        .filter(|c| {
            let name = c["name"].as_str().unwrap_or_default().to_ascii_lowercase();
            let img = c["image"].as_str().unwrap_or_default().to_ascii_lowercase();
            ["postgres", "mysql", "mariadb", "redis", "mongo", "db"]
                .iter()
                .any(|kw| name == *kw || name.contains(kw) || img.contains(kw))
        })
        .filter_map(|c| c["name"].as_str().map(str::to_owned))
        .collect();
    let missing_compose_vars: Vec<String> = info["missing_compose_variables"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let mut env_missing = Vec::new();
    let mut env_empty = Vec::new();
    let mut checked_example = None;
    let candidate_example = example_path.map(Path::to_path_buf).or_else(|| {
        let dir = project::config_base_dir(config_file);
        let p = dir.join(".env.example");
        p.is_file().then_some(p)
    });
    if let Some(ex) = candidate_example {
        if let Ok(text) = std::fs::read_to_string(&ex) {
            checked_example = Some(ex.display().to_string());
            let expected = env_cmd::parse_env_example(&text);
            let env_raw = api
                .get(&format!("/api/v1/services/{}/env", service.id), &[])
                .await
                .unwrap_or(Value::Null);
            let mut present = BTreeMap::new();
            for row in env_raw.as_array().into_iter().flatten() {
                if !row["is_build_secret"].as_bool().unwrap_or(false) {
                    if let Some(k) = row["key"].as_str() {
                        present.insert(k.to_owned(), row["length"].as_i64().unwrap_or(0));
                    }
                }
            }
            let (m, e, _, _) = env_cmd::diff_env_keys(&expected, &present);
            env_missing = m;
            env_empty = e;
        }
    }

    let plan = json!({
        "dry_run": true,
        "service": service.path(),
        "service_id": service.id,
        "kind": service.kind,
        "current_tag": current_tag,
        "target_tag": target_tag.unwrap_or("latest"),
        "touches_database_containers": !db_containers.is_empty(),
        "database_containers": db_containers,
        "missing_compose_variables": missing_compose_vars,
        "env_example": checked_example,
        "missing_env_keys": env_missing,
        "empty_env_keys": env_empty,
        "domains": info["domains"],
    });

    if format.is_json() {
        writeln!(out, "{}", serde_json::to_string_pretty(&plan)?)?;
        return Ok(());
    }

    writeln!(
        out,
        "Dry run plan for {} (no changes applied):",
        service.path()
    )?;
    writeln!(
        out,
        "  Image tag:   {} -> {}",
        current_tag.as_deref().unwrap_or("<none>"),
        target_tag.unwrap_or("latest")
    )?;
    if !db_containers.is_empty() {
        writeln!(
            out,
            "  Database:    stack includes database container(s): {}",
            db_containers.join(", ")
        )?;
    } else {
        writeln!(out, "  Database:    no database containers detected")?;
    }
    if !missing_compose_vars.is_empty() {
        writeln!(
            out,
            "  WARNING:     missing compose variables: {}",
            missing_compose_vars.join(", ")
        )?;
    }
    if let Some(ex) = checked_example {
        if env_missing.is_empty() && env_empty.is_empty() {
            writeln!(out, "  Env check:   all keys from {ex} are set")?;
        } else {
            if !env_missing.is_empty() {
                writeln!(
                    out,
                    "  WARNING:     missing env keys (vs {ex}): {}",
                    env_missing.join(", ")
                )?;
            }
            if !env_empty.is_empty() {
                writeln!(
                    out,
                    "  WARNING:     empty env keys (vs {ex}): {}",
                    env_empty.join(", ")
                )?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn deploy_or_repush_r2_image(
    api: &Api,
    service: &Service,
    service_spec: &str,
    tag: Option<&str>,
    wait_opts: WaitOptions,
    health_opts: &HealthOptions,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let remote_val = api
        .get(&format!("/api/v1/services/{}/images", service.id), &[])
        .await?;
    let remote_list = remote_val.as_array().cloned().unwrap_or_default();

    if let Some(requested_tag) = tag {
        let r_row = remote_list
            .iter()
            .find(|r| r["tag"].as_str() == Some(requested_tag));
        let needs_repush = match r_row {
            Some(row) => row["r2_present"].as_bool() != Some(true),
            None => true,
        };
        if needs_repush {
            let images_root = config::images_dir(&ctx.config_path);
            let local_has = image::load_local_images(&images_root, service_spec)?
                .iter()
                .any(|l| l.tag == requested_tag)
                || image::load_local_images(&images_root, &service.path())?
                    .iter()
                    .any(|l| l.tag == requested_tag);
            if local_has {
                if !format.is_json() {
                    writeln!(
                        out,
                        "Tag '{requested_tag}' is not currently in R2; re-uploading from local store..."
                    )?;
                }
                let mut push_args = vec![
                    requested_tag.to_owned(),
                    "--service".into(),
                    service_spec.to_owned(),
                    "--deploy".into(),
                    "--timeout".into(),
                    wait_opts.timeout.as_secs().to_string(),
                ];
                if !wait_opts.wait {
                    push_args.push("--no-wait".into());
                }
                if health_opts.wait_health {
                    push_args.push("--wait-health".into());
                    push_args.push("--health-timeout".into());
                    push_args.push(health_opts.timeout.as_secs().to_string());
                    if let Some(u) = &health_opts.url {
                        push_args.push("--health-url".into());
                        push_args.push(u.clone());
                    }
                }
                if health_opts.rollback_on_fail {
                    push_args.push("--rollback-on-fail".into());
                }
                return push_cmd(api, push_args, ctx, format, out).await;
            }
        }
    }

    let mut sink = Vec::new();
    let msg_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };
    writeln!(
        msg_out,
        "Deploying {} from Cloudflare R2 ({})",
        service.path(),
        tag.unwrap_or("latest")
    )?;
    let done = api
        .post(
            &format!("/api/v1/services/{}/images/deploy", service.id),
            json!({ "tag": tag }),
        )
        .await?;
    let (dep_val, health_val) = wait_for_deployment_with_health(
        api,
        service,
        &done,
        wait_opts.wait,
        wait_opts.timeout,
        health_opts,
        ctx,
        msg_out,
    )
    .await?;
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "tag": tag,
                "deployment": dep_val,
                "health": health_val,
            }))?
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
struct Service {
    id: String,
    name: String,
    kind: String,
    status: String,
    project_name: String,
    environment_name: String,
}

impl Service {
    fn path(&self) -> String {
        format!(
            "{}/{}/{}",
            self.project_name, self.environment_name, self.name
        )
    }
}

async fn list_services(api: &Api) -> anyhow::Result<Vec<Service>> {
    Ok(serde_json::from_value(
        api.get("/api/v1/services", &[]).await?,
    )?)
}

async fn services(
    api: &Api,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let raw = api.get("/api/v1/services", &[]).await?;
    if format.is_json() {
        writeln!(out, "{}", serde_json::to_string_pretty(&raw)?)?;
        return Ok(());
    }
    let list: Vec<Service> = serde_json::from_value(raw)?;
    let width = list
        .iter()
        .map(|s| s.path().len())
        .max()
        .unwrap_or(4)
        .max(4);
    writeln!(
        out,
        "{:<36}  {:<width$}  {:<11}  STATUS",
        "ID", "NAME", "KIND"
    )?;
    for service in list {
        writeln!(
            out,
            "{:<36}  {:<width$}  {:<11}  {}",
            service.id,
            service.path(),
            service.kind,
            service.status
        )?;
    }
    Ok(())
}

async fn whoami(
    api: &Api,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let me = api.get("/api/v1/me", &[]).await?;
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "panel": api.base,
                "email": me["user"]["email"],
                "role": me["user"]["role"],
                "display_name": me["user"]["display_name"],
                "user": me["user"],
            }))?
        )?;
        return Ok(());
    }
    writeln!(out, "Panel:   {}", api.base)?;
    writeln!(
        out,
        "Account: {} ({})",
        me["user"]["email"].as_str().unwrap_or("?"),
        me["user"]["role"].as_str().unwrap_or("?")
    )?;
    Ok(())
}

fn human_bytes(bytes: i64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", bytes.max(0))
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

/// `dymini-panel status [--check] [--json]`: the same facts as the panel's Dymini Panel Image page.
async fn status(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut check = false;
    for arg in args {
        match arg.as_str() {
            "--check" => check = true,
            other => bail!("unknown option {other}; usage: dymini-panel status [--check]"),
        }
    }
    let overview = api.get("/api/v1/image-store/overview", &[]).await?;
    let check_result = if check && !overview["destination"].is_null() {
        Some(api.post("/api/v1/image-store/test", json!({})).await?)
    } else {
        None
    };
    if format.is_json() {
        let mut out_val = overview.clone();
        if let Some(probe) = check_result {
            out_val["connection_check"] = probe;
        }
        out_val["panel"] = json!(api.base);
        writeln!(out, "{}", serde_json::to_string_pretty(&out_val)?)?;
        return Ok(());
    }
    writeln!(out, "Dymini Panel Image on {}", api.base)?;
    match overview["destination"]["name"].as_str() {
        Some(name) => writeln!(
            out,
            "  Bucket:      {name} ({})",
            overview["destination"]["bucket"].as_str().unwrap_or("?")
        )?,
        None => writeln!(
            out,
            "  Bucket:      not set (panel: S3 > Dymini Panel Image > Setup)"
        )?,
    }
    if check {
        match check_result {
            None => writeln!(out, "  Connection:  skipped, no bucket")?,
            Some(probe) if probe["ok"].as_bool() == Some(true) => {
                writeln!(out, "  Connection:  ok (write, read, delete)")?
            }
            Some(probe) => writeln!(
                out,
                "  Connection:  FAILING: {}",
                probe["message"].as_str().unwrap_or("unknown error")
            )?,
        }
    }
    let n = |v: &Value| v.as_i64().unwrap_or(0);
    let totals = &overview["totals"];
    writeln!(
        out,
        "  Versions:    {} on record, {} on R2 ({}), {} pruned",
        n(&totals["images"]),
        n(&totals["r2_images"]),
        human_bytes(n(&totals["r2_bytes"])),
        n(&totals["pruned_images"])
    )?;
    writeln!(
        out,
        "  Pushes:      {} in 24h, {} in 7d, {} in 30d",
        n(&totals["pushes_24h"]),
        n(&totals["pushes_7d"]),
        n(&totals["pushes_30d"])
    )?;
    let builds = &overview["builds"];
    writeln!(
        out,
        "  Builds 30d:  {} ({} ok, {} failed); {} running, {} queued; {} image deploys",
        n(&builds["builds_30d"]),
        n(&builds["succeeded_30d"]),
        n(&builds["failed_30d"]),
        n(&builds["running"]),
        n(&builds["queued"]),
        n(&builds["image_deploys_30d"])
    )?;
    writeln!(out, "\nSetup:")?;
    for step in overview["setup"].as_array().into_iter().flatten() {
        let mark = match step["state"].as_str() {
            Some("ok") => "[x]",
            Some("optional") => "[-]",
            _ => "[ ]",
        };
        writeln!(
            out,
            "  {mark} {:<12} {}",
            step["key"].as_str().unwrap_or("?"),
            step["detail"].as_str().unwrap_or("")
        )?;
    }
    let services = overview["services"].as_array().cloned().unwrap_or_default();
    if !services.is_empty() {
        writeln!(out, "\nServices:")?;
        for svc in services {
            writeln!(
                out,
                "  {:<40} {:>3} versions  {:>10}  latest {}  {}",
                svc["path"].as_str().unwrap_or("?"),
                n(&svc["images"]),
                human_bytes(n(&svc["r2_bytes"])),
                svc["last_tag"].as_str().unwrap_or("-"),
                if svc["auto_deploy"].as_bool() == Some(true) {
                    "deploys on push"
                } else {
                    "notify only"
                }
            )?;
        }
    }
    let clients = overview["clients"].as_array().map_or(0, Vec::len);
    writeln!(out, "\nSigned-in clients: {clients}")?;
    Ok(())
}

/// Find a service by id, name, `project/name`, or `project/environment/name`.
async fn resolve(api: &Api, spec: &str) -> anyhow::Result<Service> {
    let list = list_services(api).await?;
    let parts: Vec<&str> = spec.split('/').collect();
    let matches: Vec<&Service> = list
        .iter()
        .filter(|s| match parts.as_slice() {
            [one] => s.id == *one || s.name == *one,
            [project, name] => s.project_name == *project && s.name == *name,
            [project, env, name] => {
                s.project_name == *project && s.environment_name == *env && s.name == *name
            }
            _ => false,
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no service matches '{spec}'; see `dymini-panel services`"),
        many => bail!(
            "'{spec}' matches {} services ({}); use project/environment/name or the id",
            many.len(),
            many.iter().map(|s| s.path()).collect::<Vec<_>>().join(", ")
        ),
    }
}

async fn deploy(
    api: &Api,
    args: Vec<String>,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut spec = None;
    let mut image = None;
    let mut build_flag = None;
    let mut skip_checks = false;
    let mut checks_cwd = None;
    let mut platform = None;
    let mut no_cache = false;
    let mut progress = None;
    let mut cli_build_args = BTreeMap::new();
    let mut file_path = None;
    let mut wait = true;
    let mut timeout = Duration::from_secs(1800);
    let mut wait_health = false;
    let mut health_url = None;
    let mut health_timeout = Duration::from_secs(60);
    let mut rollback_on_fail = false;
    let mut dry_run = false;
    let mut example_path = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--image" => image = Some(args.next().context("--image needs a value")?),
            "--build" => build_flag = Some(true),
            "--no-build" => build_flag = Some(false),
            "--skip-checks" | "--no-checks" | "--no-check" => skip_checks = true,
            "--checks-cwd" => checks_cwd = Some(args.next().context("--checks-cwd needs a path")?),
            "--platform" => platform = Some(args.next().context("--platform needs a value")?),
            "--no-cache" => no_cache = true,
            "--progress" => progress = Some(args.next().context("--progress needs a mode")?),
            "--build-arg" => {
                let raw = args.next().context("--build-arg needs KEY=VALUE")?;
                let (k, v) = parse_build_arg_kv(&raw)?;
                cli_build_args.insert(k, v);
            }
            default_flag if default_flag.starts_with("--progress=") => {
                progress = Some(default_flag.trim_start_matches("--progress=").to_owned());
            }
            default_flag if default_flag.starts_with("--platform=") => {
                platform = Some(default_flag.trim_start_matches("--platform=").to_owned());
            }
            default_flag if default_flag.starts_with("--checks-cwd=") => {
                checks_cwd = Some(default_flag.trim_start_matches("--checks-cwd=").to_owned());
            }
            default_flag if default_flag.starts_with("--build-arg=") => {
                let raw = default_flag.trim_start_matches("--build-arg=");
                let (k, v) = parse_build_arg_kv(raw)?;
                cli_build_args.insert(k, v);
            }
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(args.next().context("--file needs a path")?))
            }
            "--no-wait" => wait = false,
            "--wait-health" => wait_health = true,
            "--health-url" => health_url = Some(args.next().context("--health-url needs a URL")?),
            "--health-timeout" => {
                health_timeout = Duration::from_secs(
                    args.next()
                        .context("--health-timeout needs seconds")?
                        .parse()
                        .context("--health-timeout needs seconds")?,
                )
            }
            "--rollback-on-fail" => rollback_on_fail = true,
            "--dry-run" => dry_run = true,
            "--example" => {
                example_path = Some(PathBuf::from(
                    args.next().context("--example needs a path")?,
                ))
            }
            "--timeout" => {
                timeout = Duration::from_secs(
                    args.next()
                        .context("--timeout needs seconds")?
                        .parse()
                        .context("--timeout needs seconds")?,
                )
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if spec.is_none() => spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }

    let loaded = load_project_config(file_path.as_deref(), format)?;
    let config_file_path = loaded.as_ref().map(|(p, _)| p.clone());
    let config_dir = project::config_base_dir(config_file_path.as_deref());
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let spec = spec
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service.clone()))
        .context("usage: dymini-panel deploy <service> [--image IMAGE] [--build]")?;

    if dry_run {
        let service = resolve(api, &spec).await?;
        return run_dry_run_plan(
            api,
            &service,
            image.as_deref(),
            example_path.as_deref(),
            config_file_path.as_deref(),
            format,
            out,
        )
        .await;
    }

    let should_build = build_flag.unwrap_or(cfg.deploy_build);

    if should_build {
        let context_path = PathBuf::from(&cfg.context);
        let checks_workdir = checks_cwd
            .or(cfg.checks_cwd)
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir.clone());
        let (git_sha, _) = image::detect_git_sha_with_fallback(&context_path, &config_dir);
        let tag = image.unwrap_or_else(|| image::default_tag(git_sha.as_deref()));
        let effective_platform = platform.or(cfg.platform);
        let mut merged_build_args = cfg.build_args;
        for (k, v) in cli_build_args {
            merged_build_args.insert(k, v);
        }
        let protected_tag = fetch_deployed_tag_best_effort(ctx, &spec).await;
        let images_root = config::images_dir(&ctx.config_path);
        let mut sink = Vec::new();
        let build_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };
        let effective_progress = if format.is_json() {
            Some("quiet")
        } else {
            progress.as_deref()
        };
        let (record, _) = image::build_and_store_local(
            &image::BuildParams {
                images_root: &images_root,
                service: &spec,
                tag: &tag,
                dockerfile: &cfg.dockerfile,
                context_dir: &context_path,
                config_dir: &config_dir,
                checks_cwd: &checks_workdir,
                checks: &cfg.checks,
                skip_checks,
                local_keep_count: cfg.local_keep_count,
                platform: effective_platform.as_deref(),
                no_cache,
                progress: effective_progress,
                build_args: &merged_build_args,
                protected_tag: protected_tag.as_deref(),
            },
            build_out,
        )?;
        let mut push_args = vec![
            record.tag,
            "--service".into(),
            spec,
            "--deploy".into(),
            "--timeout".into(),
            timeout.as_secs().to_string(),
        ];
        if !wait {
            push_args.push("--no-wait".into());
        }
        if wait_health {
            push_args.push("--wait-health".into());
            push_args.push("--health-timeout".into());
            push_args.push(health_timeout.as_secs().to_string());
            if let Some(u) = health_url {
                push_args.push("--health-url".into());
                push_args.push(u);
            }
        }
        if rollback_on_fail {
            push_args.push("--rollback-on-fail".into());
        }
        if let Some(keep) = cfg.r2_keep_count {
            push_args.push("--r2-keep".into());
            push_args.push(keep.to_string());
        }
        return push_cmd(api, push_args, ctx, format, out).await;
    }

    let service = resolve(api, &spec).await?;
    let id = &service.id;
    let previous_tag = if rollback_on_fail {
        previous_running_tag(api, &service).await
    } else {
        None
    };
    let health_opts = HealthOptions {
        wait_health,
        url: health_url,
        timeout: health_timeout,
        rollback_on_fail,
        previous_tag,
    };

    let deployment = match service.kind.as_str() {
        "compose" => {
            let r2_images = api
                .get(&format!("/api/v1/services/{id}/images"), &[])
                .await
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let has_r2 = !r2_images.is_empty();
            if image.is_some() || has_r2 {
                let tag_arg = image
                    .as_deref()
                    .map(|img| img.rsplit_once(':').map_or(img, |(_, tag)| tag));
                return deploy_or_repush_r2_image(
                    api,
                    &service,
                    &spec,
                    tag_arg,
                    WaitOptions { wait, timeout },
                    &health_opts,
                    ctx,
                    format,
                    out,
                )
                .await;
            }
            if !format.is_json() {
                writeln!(out, "Starting stack {}", service.path())?;
            }
            api.post(&format!("/api/v1/services/{id}/stack/up"), json!({}))
                .await?["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        }
        "application" => {
            let r2_images = api
                .get(&format!("/api/v1/services/{id}/images"), &[])
                .await
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let has_r2 = !r2_images.is_empty();
            let image_looks_like_tag = image
                .as_deref()
                .is_some_and(|img| !img.contains('/') && !img.contains(':'));
            if has_r2 && (image.is_none() || image_looks_like_tag) {
                return deploy_or_repush_r2_image(
                    api,
                    &service,
                    &spec,
                    image.as_deref(),
                    WaitOptions { wait, timeout },
                    &health_opts,
                    ctx,
                    format,
                    out,
                )
                .await;
            }

            let detail = api.get(&format!("/api/v1/services/{id}"), &[]).await?;
            let from_git = image.is_none() && detail["spec"]["git"]["repo"].is_string();
            if from_git {
                if !format.is_json() {
                    writeln!(
                        out,
                        "Building {} from {}",
                        service.path(),
                        detail["spec"]["git"]["repo"].as_str().unwrap_or_default()
                    )?;
                }
                api.post(&format!("/api/v1/services/{id}/build"), json!({}))
                    .await?["deployment_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            } else {
                let mut sink = Vec::new();
                let msg_out: &mut (dyn Write + Send) =
                    if format.is_json() { &mut sink } else { out };
                writeln!(
                    msg_out,
                    "Deploying {} ({})",
                    service.path(),
                    image
                        .as_deref()
                        .or(detail["spec"]["image"].as_str())
                        .unwrap_or("current image")
                )?;
                let done = api
                    .post(
                        &format!("/api/v1/services/{id}/deploy"),
                        json!({ "image": image }),
                    )
                    .await?;
                let (dep_val, health_val) = wait_for_deployment_with_health(
                    api,
                    &service,
                    &done,
                    wait,
                    timeout,
                    &health_opts,
                    ctx,
                    msg_out,
                )
                .await?;
                if format.is_json() {
                    writeln!(
                        out,
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "service": service.path(),
                            "service_id": service.id,
                            "deployment": dep_val,
                            "health": health_val,
                        }))?
                    )?;
                }
                return Ok(());
            }
        }
        other => bail!(
            "{} is a {other} service; deploy applies to applications and compose stacks",
            service.path()
        ),
    };
    let mut sink = Vec::new();
    let msg_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };
    let (dep_val, health_val) = wait_for_deployment_with_health(
        api,
        &service,
        &json!({ "id": deployment, "status": "running" }),
        wait,
        timeout,
        &health_opts,
        ctx,
        msg_out,
    )
    .await?;
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "deployment": dep_val,
                "health": health_val,
            }))?
        )?;
    }
    Ok(())
}

async fn rollback_cmd(
    api: &Api,
    args: Vec<String>,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut spec = None;
    let mut tag = None;
    let mut file_path = None;
    let mut wait = true;
    let mut timeout = Duration::from_secs(1800);
    let mut wait_health = false;
    let mut health_url = None;
    let mut health_timeout = Duration::from_secs(60);
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            "--no-wait" => wait = false,
            "--wait-health" => wait_health = true,
            "--health-url" => health_url = Some(iter.next().context("--health-url needs a URL")?),
            "--health-timeout" => {
                health_timeout = Duration::from_secs(
                    iter.next()
                        .context("--health-timeout needs seconds")?
                        .parse()
                        .context("--health-timeout needs seconds")?,
                )
            }
            "--timeout" => {
                timeout = Duration::from_secs(
                    iter.next()
                        .context("--timeout needs seconds")?
                        .parse()
                        .context("--timeout needs seconds")?,
                )
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if spec.is_none() => spec = Some(other.to_owned()),
            other if tag.is_none() => tag = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }

    let loaded = load_project_config(file_path.as_deref(), format)?;
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let service_spec = match (&spec, cfg.service.is_empty()) {
        (Some(s), _) => s.clone(),
        (None, false) => cfg.service.clone(),
        (None, true) => {
            bail!("usage: dymini-panel rollback <service> [TAG] (or set `service` in dymini-panel.toml)")
        }
    };
    let service = resolve(api, &service_spec).await?;
    let health_opts = HealthOptions {
        wait_health,
        url: health_url,
        timeout: health_timeout,
        rollback_on_fail: false,
        previous_tag: None,
    };

    // If TAG is given, deploy that tag directly. Otherwise pick the previous R2/local image version or succeeded deployment.
    let target_tag = match tag {
        Some(t) => Some(t),
        None => {
            let current = previous_running_tag(api, &service).await;
            let remote = api
                .get(&format!("/api/v1/services/{}/images", service.id), &[])
                .await
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            remote
                .iter()
                .filter_map(|r| r["tag"].as_str())
                .find(|t| current.as_deref() != Some(*t))
                .map(str::to_owned)
        }
    };

    if let Some(t) = target_tag {
        return deploy_or_repush_r2_image(
            api,
            &service,
            &service_spec,
            Some(&t),
            WaitOptions { wait, timeout },
            &health_opts,
            ctx,
            format,
            out,
        )
        .await;
    }

    // Fall back to deployment history rollback (for registry/Git services).
    let deps = api
        .get(&format!("/api/v1/services/{}/deployments", service.id), &[])
        .await?
        .as_array()
        .cloned()
        .unwrap_or_default();
    let prev_id = deps
        .iter()
        .filter(|d| d["status"].as_str() == Some("succeeded"))
        .nth(1)
        .and_then(|d| d["id"].as_str())
        .map(str::to_owned)
        .context("no previous image tag or succeeded deployment found to roll back to")?;
    let mut sink = Vec::new();
    let msg_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };
    writeln!(
        msg_out,
        "Rolling back {} to deployment {prev_id}",
        service.path()
    )?;
    let done = api
        .post(
            &format!("/api/v1/services/{}/rollback", service.id),
            json!({ "deployment_id": prev_id }),
        )
        .await?;
    let (dep_val, health_val) = wait_for_deployment_with_health(
        api,
        &service,
        &done,
        wait,
        timeout,
        &health_opts,
        ctx,
        msg_out,
    )
    .await?;
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "deployment": dep_val,
                "health": health_val,
            }))?
        )?;
    }
    Ok(())
}

async fn restart_cmd(
    api: &Api,
    args: Vec<String>,
    _ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut spec = None;
    let mut file_path = None;
    let mut wait_health = false;
    let mut health_url = None;
    let mut health_timeout = Duration::from_secs(60);
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--file" | "-f" => {
                file_path = Some(PathBuf::from(iter.next().context("--file needs a path")?))
            }
            "--wait-health" => wait_health = true,
            "--health-url" => health_url = Some(iter.next().context("--health-url needs a URL")?),
            "--health-timeout" => {
                health_timeout = Duration::from_secs(
                    iter.next()
                        .context("--health-timeout needs seconds")?
                        .parse()
                        .context("--health-timeout needs seconds")?,
                )
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if spec.is_none() => spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    let loaded = load_project_config(file_path.as_deref(), format)?;
    let cfg = loaded.map(|(_, c)| c).unwrap_or_default();
    let spec = spec
        .or_else(|| (!cfg.service.is_empty()).then_some(cfg.service))
        .context("usage: dymini-panel restart <service> (or set `service` in dymini-panel.toml)")?;
    let service = resolve(api, &spec).await?;
    let mut sink = Vec::new();
    let msg_out: &mut (dyn Write + Send) = if format.is_json() { &mut sink } else { out };
    let res = api
        .post(
            &format!("/api/v1/services/{}/restart", service.id),
            json!({}),
        )
        .await?;
    writeln!(msg_out, "Restarted {}.", service.path())?;
    let health = if wait_health {
        let url = match health_url {
            Some(u) => Some(u),
            None => discover_health_url(api, &service).await,
        };
        if let Some(u) = url {
            Some(poll_health_url(&u, health_timeout, msg_out).await?)
        } else {
            None
        }
    } else {
        None
    };
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "result": res,
                "health": health,
            }))?
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_deployment_with_health(
    api: &Api,
    service: &Service,
    initial: &Value,
    wait: bool,
    timeout: Duration,
    health_opts: &HealthOptions,
    ctx: &Context,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<(Value, Option<Value>)> {
    let dep_res = wait_for_deployment(api, &service.id, initial, wait, timeout, ctx, out).await;
    let dep_val = match dep_res {
        Ok(v) => v,
        Err(err) => {
            if health_opts.rollback_on_fail {
                if let Some(prev) = &health_opts.previous_tag {
                    writeln!(
                        out,
                        "==> Deployment failed ({err}); rolling back {} to '{prev}'...",
                        service.path()
                    )?;
                    let _ = api
                        .post(
                            &format!("/api/v1/services/{}/images/deploy", service.id),
                            json!({ "tag": prev }),
                        )
                        .await;
                    bail!("deployment failed and rollback to '{prev}' was triggered: {err}");
                }
            }
            return Err(err);
        }
    };

    if !wait || !health_opts.wait_health {
        return Ok((dep_val, None));
    }

    let url = match &health_opts.url {
        Some(u) => Some(u.clone()),
        None => discover_health_url(api, service).await,
    };
    let Some(url) = url else {
        writeln!(
            out,
            "==> No domain health URL discovered for {}; skipping --wait-health (pass --health-url <URL>).",
            service.path()
        )?;
        return Ok((dep_val, None));
    };

    match poll_health_url(&url, health_opts.timeout, out).await {
        Ok(health_val) => Ok((dep_val, Some(health_val))),
        Err(err) => {
            if health_opts.rollback_on_fail {
                if let Some(prev) = &health_opts.previous_tag {
                    writeln!(
                        out,
                        "==> Health check failed ({err}); rolling back {} to '{prev}'...",
                        service.path()
                    )?;
                    if let Ok(rb) = api
                        .post(
                            &format!("/api/v1/services/{}/images/deploy", service.id),
                            json!({ "tag": prev }),
                        )
                        .await
                    {
                        let _ = wait_for_deployment(api, &service.id, &rb, true, timeout, ctx, out)
                            .await;
                    }
                    bail!("health check failed and rolled back to '{prev}': {err}");
                }
            }
            Err(err)
        }
    }
}

async fn wait_for_deployment(
    api: &Api,
    service_id: &str,
    initial: &Value,
    wait: bool,
    timeout: Duration,
    ctx: &Context,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<Value> {
    let status = initial["status"].as_str().unwrap_or("unknown");
    let finished = initial["finished_at"].is_string()
        || matches!(status, "succeeded" | "failed" | "cancelled");
    if finished {
        report(initial, &mut 0, out)?;
        return Ok(initial.clone());
    }
    let deployment = initial["id"]
        .as_str()
        .or_else(|| initial["deployment_id"].as_str())
        .unwrap_or_default()
        .to_owned();
    if deployment.is_empty() {
        report(initial, &mut 0, out)?;
        return Ok(initial.clone());
    }
    if !wait {
        writeln!(out, "Queued deployment {deployment}")?;
        return Ok(initial.clone());
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut printed = 0;
    print_new_logs(initial, &mut printed, out)?;
    loop {
        let list = api
            .get(&format!("/api/v1/services/{service_id}/deployments"), &[])
            .await?;
        if let Some(current) = list
            .as_array()
            .and_then(|items| items.iter().find(|d| d["id"] == deployment.as_str()))
        {
            let cur_status = current["status"].as_str().unwrap_or("unknown");
            if current["finished_at"].is_string()
                || matches!(cur_status, "succeeded" | "failed" | "cancelled")
            {
                report(current, &mut printed, out)?;
                return Ok(current.clone());
            }
            print_new_logs(current, &mut printed, out)?;
        }
        if tokio::time::Instant::now() > deadline {
            bail!(
                "deployment {deployment} is still running after {}s",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(ctx.poll).await;
    }
}

fn print_new_logs(
    deployment: &Value,
    printed: &mut usize,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let logs = deployment["logs"].as_str().unwrap_or_default();
    if let Some(new) = logs.get(*printed..) {
        out.write_all(new.as_bytes())?;
        if !new.is_empty() && !new.ends_with('\n') {
            writeln!(out)?;
        }
    }
    *printed = logs.len();
    Ok(())
}

fn report(
    deployment: &Value,
    printed: &mut usize,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    print_new_logs(deployment, printed, out)?;
    let status = deployment["status"].as_str().unwrap_or("unknown");
    if status == "succeeded" {
        writeln!(
            out,
            "Deployment {} succeeded{}",
            deployment["id"].as_str().unwrap_or_default(),
            deployment["image_ref"]
                .as_str()
                .map(|image| format!(" ({image})"))
                .unwrap_or_default()
        )?;
        return Ok(());
    }
    bail!(
        "deployment {} {status}{}",
        deployment["id"].as_str().unwrap_or_default(),
        deployment["error"]
            .as_str()
            .map(|error| format!(": {error}"))
            .unwrap_or_default()
    )
}

/// `15m`, `2h`, `7d`, `30s`, or an RFC 3339 time.
fn parse_since(value: &str) -> anyhow::Result<String> {
    if chrono::DateTime::parse_from_rfc3339(value).is_ok() {
        return Ok(value.to_owned());
    }
    let (number, unit) = value.split_at(value.len().saturating_sub(1));
    let amount: i64 = number.parse().with_context(|| {
        format!("--since '{value}' is not like 15m, 2h, 7d, or an RFC 3339 time")
    })?;
    let seconds = match unit {
        "s" => amount,
        "m" => amount * 60,
        "h" => amount * 3600,
        "d" => amount * 86_400,
        _ => bail!("--since '{value}' is not like 15m, 2h, 7d, or an RFC 3339 time"),
    };
    Ok((chrono::Utc::now() - chrono::Duration::seconds(seconds)).to_rfc3339())
}

fn is_healthcheck_entry(entry: &Value) -> bool {
    if entry["source"].as_str() != Some("proxy") {
        return false;
    }
    let msg = entry["message"].as_str().unwrap_or_default();
    if let Some(status) = entry["http_status"].as_i64() {
        if !(200..300).contains(&status) {
            return false;
        }
    } else if !msg.contains("→ 200") && !msg.contains("-> 200") {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    [
        "/health", "/healthz", "/ready", "/readyz", "/live", "/livez",
    ]
    .iter()
    .any(|p| {
        lower.contains(&format!("{p} "))
            || lower.contains(&format!("{p}?"))
            || lower.contains(&format!("{p} →"))
            || lower.contains(&format!("{p} ->"))
            || lower.ends_with(p)
    })
}

fn entry_matches_container(entry: &Value, target: &str) -> bool {
    let fields = &entry["fields"];
    fields["compose_service"].as_str() == Some(target)
        || fields["container"].as_str() == Some(target)
        || fields["container_id"]
            .as_str()
            .is_some_and(|id| id.starts_with(target))
}

async fn latest_deploy_timestamp(api: &Api, service_id: &str) -> Option<String> {
    let list = api
        .get(&format!("/api/v1/services/{service_id}/deployments"), &[])
        .await
        .ok()?;
    let first = list.as_array()?.first()?;
    first["started_at"]
        .as_str()
        .or_else(|| first["created_at"].as_str())
        .map(str::to_owned)
}

async fn logs(
    api: &Api,
    args: Vec<String>,
    ctx: &Context,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut spec = None;
    let mut follow = false;
    let mut lines: usize = 100;
    let mut filters: Vec<(&str, String)> = Vec::new();
    let mut container: Option<String> = None;
    let mut since_deploy = false;
    let mut show_all = false;
    let mut exclude_health_explicit = false;
    let mut explicit_source: Option<String> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-f" | "--follow" => follow = true,
            "-n" | "--lines" => {
                lines = value("-n")?.parse().context("-n needs a number")?;
                if !(1..=1000).contains(&lines) {
                    bail!("-n must be between 1 and 1000");
                }
            }
            "--since" => filters.push(("since", parse_since(&value("--since")?)?)),
            "--since-deploy" => since_deploy = true,
            "--container" => {
                let c = value("--container")?;
                filters.push(("container", c.clone()));
                container = Some(c);
            }
            "--exclude-health" => exclude_health_explicit = true,
            "--all" => show_all = true,
            "--level" => filters.push(("level", value("--level")?)),
            "--source" => {
                let s = value("--source")?;
                explicit_source = Some(s.clone());
                filters.push(("source", s));
            }
            "--grep" => filters.push(("q", value("--grep")?)),
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if spec.is_none() => spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    let spec = spec.context("usage: dymini-panel logs <service> [-f] [-n LINES]")?;
    let service = resolve(api, &spec).await?;

    let exclude_health =
        exclude_health_explicit || (!show_all && explicit_source.as_deref() != Some("proxy"));

    let mut query = filters.clone();
    query.push(("service_id", service.id.clone()));
    query.push(("limit", lines.to_string()));
    if since_deploy {
        if let Some(ts) = latest_deploy_timestamp(api, &service.id).await {
            query.push(("since", ts));
        }
        query.push(("since_deploy", "true".to_owned()));
    }
    if exclude_health {
        query.push(("exclude_health", "true".to_owned()));
    }

    let page = api.get("/api/v1/logs", &query).await?;
    let mut entries: Vec<Value> = page["entries"].as_array().cloned().unwrap_or_default();
    entries.reverse();

    // Also apply container/health filters client-side for compatibility with pre-0.33 servers.
    let mut hidden_health = 0usize;
    let visible: Vec<Value> = entries
        .into_iter()
        .filter(|e| {
            if let Some(c) = &container {
                if !entry_matches_container(e, c) {
                    return false;
                }
            }
            if exclude_health && is_healthcheck_entry(e) {
                hidden_health += 1;
                return false;
            }
            true
        })
        .collect();

    let mut last_id = 0;
    let mut last_time = None;
    if format == OutputFormat::Json && !follow {
        writeln!(out, "{}", serde_json::to_string_pretty(&visible)?)?;
        return Ok(());
    }
    for entry in &visible {
        if format == OutputFormat::Jsonl || (format == OutputFormat::Json && follow) {
            writeln!(out, "{}", serde_json::to_string(entry)?)?;
        } else {
            print_entry(entry, out)?;
        }
        last_id = last_id.max(entry["id"].as_i64().unwrap_or(0));
        last_time = entry["logged_at"].as_str().map(str::to_owned);
    }
    if !follow {
        if hidden_health > 0 && !format.is_json() {
            writeln!(
                out,
                "({hidden_health} healthcheck access line(s) hidden; pass --all to show)"
            )?;
        }
        return Ok(());
    }
    out.flush()?;
    loop {
        tokio::time::sleep(ctx.poll).await;
        let mut query: Vec<(&str, String)> = filters
            .iter()
            .filter(|(key, _)| *key != "since")
            .cloned()
            .collect();
        query.push(("service_id", service.id.clone()));
        query.push(("limit", "1000".into()));
        if exclude_health {
            query.push(("exclude_health", "true".to_owned()));
        }
        if let Some(time) = &last_time {
            query.push(("since", time.clone()));
        }
        let page = api.get("/api/v1/logs", &query).await?;
        let mut fresh: Vec<Value> = page["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry["id"].as_i64().unwrap_or(0) > last_id)
            .filter(|e| {
                container
                    .as_deref()
                    .is_none_or(|c| entry_matches_container(e, c))
            })
            .filter(|e| !exclude_health || !is_healthcheck_entry(e))
            .collect();
        fresh.reverse();
        for entry in &fresh {
            if format.is_json() {
                writeln!(out, "{}", serde_json::to_string(entry)?)?;
            } else {
                print_entry(entry, out)?;
            }
            last_id = last_id.max(entry["id"].as_i64().unwrap_or(0));
            last_time = entry["logged_at"].as_str().map(str::to_owned);
        }
        out.flush()?;
    }
}

fn print_entry(entry: &Value, out: &mut (dyn Write + Send)) -> anyhow::Result<()> {
    let source = entry["source"].as_str().unwrap_or_default();
    let label = match entry["fields"]["compose_service"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        Some(svc) if source == "app" => format!("{source}:{svc}"),
        _ => source.to_owned(),
    };
    writeln!(
        out,
        "{} {:<5} [{label}] {}",
        entry["logged_at"].as_str().unwrap_or_default(),
        entry["level"].as_str().unwrap_or_default().to_uppercase(),
        entry["message"].as_str().unwrap_or_default()
    )?;
    Ok(())
}

async fn purge(
    api: &Api,
    args: Vec<String>,
    format: OutputFormat,
    out: &mut (dyn Write + Send),
) -> anyhow::Result<()> {
    let mut spec = None;
    let mut all = false;
    let mut paths = Vec::new();
    let mut prefix = None;
    let mut domain = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--all" => all = true,
            "--path" => paths.push(args.next().context("--path needs a value")?),
            "--prefix" => prefix = Some(args.next().context("--prefix needs a value")?),
            "--domain" => domain = Some(args.next().context("--domain needs a domain id")?),
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other if spec.is_none() => spec = Some(other.to_owned()),
            other => bail!("unexpected argument {other}"),
        }
    }
    let spec = spec
        .context("usage: dymini-panel cache purge <service> (--all | --path P... | --prefix P)")?;
    if !all && paths.is_empty() && prefix.is_none() {
        bail!("say what to purge: --all, --path P (repeatable), or --prefix P");
    }
    let service = resolve(api, &spec).await?;
    let result = api
        .post(
            &format!("/api/v1/services/{}/cache/purge", service.id),
            json!({
                "all": all,
                "paths": if paths.is_empty() { None } else { Some(paths) },
                "prefix": prefix,
                "domain_id": domain,
            }),
        )
        .await?;
    if format.is_json() {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&json!({
                "service": service.path(),
                "service_id": service.id,
                "removed": result["removed"].as_u64().unwrap_or(0),
            }))?
        )?;
    } else {
        writeln!(
            out,
            "Purged {} cached objects for {}",
            result["removed"].as_u64().unwrap_or(0),
            service.path()
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_accepts_durations_and_timestamps() {
        assert_eq!(
            parse_since("2026-10-11T10:00:00Z").unwrap(),
            "2026-10-11T10:00:00Z"
        );
        let fifteen = chrono::DateTime::parse_from_rfc3339(&parse_since("15m").unwrap()).unwrap();
        let ago = chrono::Utc::now().signed_duration_since(fifteen);
        assert!((899..=901).contains(&ago.num_seconds()), "{ago:?}");
        assert!(parse_since("15").is_err());
        assert!(parse_since("tomorrow").is_err());
        assert!(parse_since("5w").is_err());
    }

    #[test]
    fn tokens_must_look_like_dymini_panel_tokens() {
        assert!(Api::new("http://127.0.0.1:3000", "rdr_abc").is_ok());
        assert!(Api::new("http://127.0.0.1:3000", "ghp_abc").is_err());
        assert!(Api::new("not a url", "rdr_abc").is_err());
    }

    #[test]
    fn version_constant_matches_the_product() {
        assert_eq!(dymini_panel_core::PRODUCT, "dymini-panel");
        assert!(!dymini_panel_core::VERSION.is_empty());
    }

    #[tokio::test]
    async fn subcommand_help_flags_succeed_without_login() {
        let ctx = Context {
            config_path: std::env::temp_dir().join("nonexistent-dymini-panel-config.json"),
            url: None,
            token: None,
            read_token: Box::new(|| Ok(String::new())),
            poll: Duration::from_millis(10),
        };
        for cmd in [
            "login", "init", "build", "push", "deploy", "rollback", "restart", "inspect", "env",
            "images", "status", "logs", "update",
        ] {
            let mut out = Vec::new();
            run(vec![cmd.into(), "--help".into()], &ctx, &mut out)
                .await
                .unwrap_or_else(|e| panic!("`dymini-panel {cmd} --help` failed: {e}"));
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.contains("Usage:"),
                "`dymini-panel {cmd} --help` missing Usage: {text}"
            );
        }
    }

    #[test]
    fn detects_cloudflare_access_redirect_and_gives_actionable_error() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::LOCATION,
            "https://dymini-panel.cloudflareaccess.com/cdn-cgi/access/login/dymini-panel.dymini.com?kid=abc"
                .parse()
                .unwrap(),
        );
        headers.insert(
            reqwest::header::WWW_AUTHENTICATE,
            "Cloudflare-Access".parse().unwrap(),
        );
        let err = check_cloudflare_access_interception(
            "https://dymini-panel.dymini.com",
            "/api/v1/services",
            reqwest::StatusCode::FOUND,
            &headers,
            b"",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Cloudflare Access intercepted"), "{err}");
        assert!(err.contains("CF_ACCESS_CLIENT_ID"), "{err}");
    }

    #[tokio::test]
    async fn cli_login_and_api_automatically_traverse_mcp_bypass_behind_cloudflare_access() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let reply = if path.starts_with("/api/v1/") {
                        "HTTP/1.1 302 Found\r\nLocation: https://dymini-panel.cloudflareaccess.com/cdn-cgi/access/login/dymini-panel.dymini.com?kid=1\r\nWww-Authenticate: Cloudflare-Access\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                    } else if path == "/mcp/api/v1/cli/auth/start" {
                        let body = r#"{"request_id":"req-1","poll_secret":"sec-1","device_code":"ABCD1234","verification_path":"/tokens?device=1"}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if path == "/mcp/api/v1/cli/auth/poll" {
                        let body = r#"{"status":"approved","token":"rdr_testtoken123456"}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if path == "/mcp/api/v1/me" {
                        let body = r#"{"user":{"email":"admin@example.com","role":"owner"}}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "dymini-panel-cf-bypass-test-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(1)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = Context {
            config_path: dir.join("config.json"),
            url: None,
            token: None,
            read_token: Box::new(|| Ok(String::new())),
            poll: Duration::from_millis(10),
        };
        let mut out = Vec::new();
        run(
            vec![
                "login".into(),
                "--url".into(),
                base.clone(),
                "--device".into(),
            ],
            &ctx,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ABCD1234"), "{text}");
        assert!(text.contains("admin@example.com (owner)"), "{text}");

        let mut whoami_out = Vec::new();
        run(vec!["whoami".into()], &ctx, &mut whoami_out)
            .await
            .unwrap();
        let whoami_text = String::from_utf8(whoami_out).unwrap();
        assert!(
            whoami_text.contains("admin@example.com (owner)"),
            "{whoami_text}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compose_deploy_with_image_polls_running_deployment_and_streams_logs() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let polls = Arc::new(AtomicU64::new(0));
        let polls_srv = polls.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let polls_req = polls_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");
                    let (status, body) = match (method, path) {
                        ("GET", "/api/v1/services") => (
                            "200 OK",
                            r#"[{"id":"svc-1","name":"dymini-panel-api","kind":"compose","status":"running","project_name":"dymini-panel","environment_name":"prod"}]"#.to_owned(),
                        ),
                        ("GET", "/api/v1/services/svc-1/images") => (
                            "200 OK",
                            r#"[{"id":"img-1","tag":"prod-20261114-abc","r2_present":true}]"#.to_owned(),
                        ),
                        ("POST", "/api/v1/services/svc-1/images/deploy") => (
                            "202 Accepted",
                            r#"{"id":"dep-1","status":"queued","image_ref":"dymini-panel-image/dymini-panel-api:prod-20261114-abc","logs":"queued behind running stack action\n"}"#.to_owned(),
                        ),
                        ("GET", "/api/v1/services/svc-1/deployments") => {
                            let count = polls_req.fetch_add(1, Ordering::SeqCst);
                            if count == 0 {
                                (
                                    "200 OK",
                                    r#"[{"id":"dep-1","status":"running","image_ref":"dymini-panel-image/dymini-panel-api:prod-20261114-abc","logs":"queued behind running stack action\nwrote dymini-panel-compose.yml and .env\n"}]"#.to_owned(),
                                )
                            } else {
                                (
                                    "200 OK",
                                    r#"[{"id":"dep-1","status":"succeeded","image_ref":"dymini-panel-image/dymini-panel-api:prod-20261114-abc","logs":"queued behind running stack action\nwrote dymini-panel-compose.yml and .env\nContainer started\n","finished_at":"2026-11-14T10:00:00Z"}]"#.to_owned(),
                                )
                            }
                        }
                        _ => ("404 Not Found", String::new()),
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "dymini-panel-compose-deploy-test-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(1)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = Context {
            config_path: dir.join("config.json"),
            url: Some(base),
            token: Some("rdr_testtoken123456".into()),
            read_token: Box::new(|| Ok(String::new())),
            poll: Duration::from_millis(10),
        };
        let mut out = Vec::new();
        run(
            vec![
                "deploy".into(),
                "dymini-panel/prod/dymini-panel-api".into(),
                "--image".into(),
                "prod-20261114-abc".into(),
            ],
            &ctx,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "Deploying dymini-panel/prod/dymini-panel-api from Cloudflare R2 (prod-20261114-abc)"
            ),
            "{text}"
        );
        assert!(
            text.contains("wrote dymini-panel-compose.yml and .env"),
            "{text}"
        );
        assert!(text.contains("Container started"), "{text}");
        assert!(
            text.contains(
                "Deployment dep-1 succeeded (dymini-panel-image/dymini-panel-api:prod-20261114-abc)"
            ),
            "{text}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logs_help_documents_sources_levels_and_new_flags() {
        let mut out = Vec::new();
        print_logs_help(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        for needle in [
            "--container",
            "--since-deploy",
            "--exclude-health",
            "--all",
            "trace, debug, info, warn, error",
            "app, panel, proxy, cache, agent, system",
        ] {
            assert!(text.contains(needle), "missing '{needle}' in: {text}");
        }
    }

    #[test]
    fn log_labels_and_healthcheck_filtering() {
        let health = json!({
            "source": "proxy",
            "http_status": 200,
            "message": "GET api.example.com/health → 200 (1 ms)",
            "fields": {}
        });
        assert!(is_healthcheck_entry(&health));
        let err_health = json!({
            "source": "proxy",
            "http_status": 502,
            "message": "GET api.example.com/health → 502 (5 ms)",
            "fields": {}
        });
        assert!(!is_healthcheck_entry(&err_health));
        let compose_entry = json!({
            "logged_at": "2026-12-27T00:00:00Z",
            "level": "info",
            "source": "app",
            "message": "listening on :8080",
            "fields": {"compose_service": "api", "container": "proj-api-1"}
        });
        assert!(entry_matches_container(&compose_entry, "api"));
        assert!(!entry_matches_container(&compose_entry, "db"));
        let mut out = Vec::new();
        print_entry(&compose_entry, &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("[app:api]"));
    }

    #[test]
    fn extract_output_format_works_before_and_after_subcommand() {
        let (fmt, rest) = extract_output_format(vec!["services".into(), "--json".into()]).unwrap();
        assert_eq!(fmt, OutputFormat::Json);
        assert_eq!(rest, vec!["services"]);

        let (fmt, rest) =
            extract_output_format(vec!["--format=jsonl".into(), "logs".into(), "api".into()])
                .unwrap();
        assert_eq!(fmt, OutputFormat::Jsonl);
        assert_eq!(rest, vec!["logs", "api"]);
    }
}
