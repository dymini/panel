use std::path::PathBuf;

use anyhow::{bail, Context, Result};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .json()
        .flatten_event(true)
        .with_ansi(false)
        .init();

    let mut switch_job: Option<String> = None;
    let mut node_data: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--switch-job" => {
                switch_job = Some(args.next().context("--switch-job requires a JSON value")?);
            }
            "--node-data" => {
                node_data = Some(PathBuf::from(
                    args.next().context("--node-data requires a directory")?,
                ));
            }
            "--version" | "-V" => {
                println!("dymini-edge-switch {}", dymini_panel_core::VERSION);
                return Ok(());
            }
            other => bail!("unknown argument {other}"),
        }
    }
    let job = switch_job.context("--switch-job is required")?;
    let host_data = node_data.context("--node-data is required")?;
    let driver = dymini_panel_node::LocalDriver::connect("/var/lib/dymini-panel", None);
    let request: dymini_panel_core::EdgeSwitch =
        serde_json::from_str(&job).context("parse edge switch request")?;
    dymini_panel_node::edge::run(&driver, &host_data, &request).await?;
    Ok(())
}
