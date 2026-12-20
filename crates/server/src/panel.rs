//! Panel disaster recovery: settings export, panel backups, and offline restore.
//!
//! A panel backup is a tar of `manifest.json`, `master.key`, `database.pgdump`
//! (`pg_dump --format=custom`), and `settings.json`. It carries the master key,
//! so it is always encrypted with a passphrase before it leaves the panel.
//! [`restore`] runs before the panel starts, from `dymini-panel-server restore`.

use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context};
use chrono::{DateTime, Utc};
use dymini_panel_core::{ByteStream, Compression, Error};
use futures_util::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};
use uuid::Uuid;

use crate::backup::pipeline;
use crate::backup::tarfilter::{tokio_stream_from, ChannelWriter};
use crate::config::Config;
use crate::error::ApiError;

pub const FORMAT: &str = "dymini-panel-backup";
/// Format marker written before the Dymini Panel rebrand; still accepted on restore.
pub const LEGACY_FORMAT: &str = "rudder-panel-backup";
pub const LEGACY_SETTINGS_FORMAT: &str = "rudder-panel-settings-export";
pub const FORMAT_VERSION: u32 = 1;
pub const MIN_PASSPHRASE: usize = 12;

const MANIFEST: &str = "manifest.json";
const MASTER_KEY: &str = "master.key";
const DUMP: &str = "database.pgdump";
const SETTINGS: &str = "settings.json";
pub(crate) const ENTRIES: [&str; 4] = [MANIFEST, MASTER_KEY, DUMP, SETTINGS];

/// Tables whose rows are history rather than configuration. Skipped unless asked for.
const HISTORY_TABLES: [&str; 4] = [
    "public.log_entries*",
    "public.metrics_samples*",
    "public.metrics_rollups*",
    "public.sessions",
];

/// Describes a panel backup. Stored as `manifest.json` inside the archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    #[serde(alias = "rudder_version")]
    pub dymini_panel_version: String,
    pub created_at: DateTime<Utc>,
    /// Highest applied schema migration when the dump was taken.
    pub migration: i64,
    pub includes_history: bool,
}

pub fn validate_passphrase(passphrase: &str) -> Result<(), Error> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(Error::Validation(format!(
            "the passphrase must be at least {MIN_PASSPHRASE} characters"
        )));
    }
    Ok(())
}

/// Configuration of the panel as JSON, without secrets.
///
/// Columns ending in `_enc` or `_hash`, and session material, are removed at any
/// depth, so new encrypted columns stay out of the export without changes here.
pub async fn settings_export(pool: &PgPool) -> Result<Value, ApiError> {
    let mut export = sqlx::query_scalar!(
        r#"
        SELECT jsonb_build_object(
            'panel_settings', (SELECT to_jsonb(p) FROM panel_settings p),
            'users', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM users t),
            'api_tokens', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM api_tokens t),
            'servers', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM servers t),
            'projects', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM projects t),
            'environments', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM environments t),
            'services', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM services t),
            'env_vars', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM env_vars t),
            'domains', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM domains t),
            'certificates', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM certificates t),
            'registries', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM registries t),
            'git_providers', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM git_providers t),
            'deploy_keys', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM deploy_keys t),
            's3_destinations', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM s3_destinations t),
            'backup_jobs', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM backup_jobs t),
            'cache_policies', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM cache_policies t),
            'cache_rules', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM cache_rules t),
            'alerts', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM alerts t),
            'notification_channels', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM notification_channels t),
            'retention_settings', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM retention_settings t),
            'cleanup_schedules', (SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]'::jsonb) FROM cleanup_schedules t)
        ) AS "export!"
        "#
    )
    .fetch_one(pool)
    .await
    .map_err(ApiError::database)?;
    strip_secrets(&mut export);
    let mut document = serde_json::Map::new();
    document.insert("format".into(), Value::from("dymini-panel-settings-export"));
    document.insert("version".into(), Value::from(1));
    document.insert(
        "dymini_panel_version".into(),
        Value::from(dymini_panel_core::VERSION),
    );
    document.insert("exported_at".into(), Value::from(Utc::now().to_rfc3339()));
    if let Value::Object(tables) = export {
        document.extend(tables);
    }
    Ok(Value::Object(document))
}

fn is_secret_key(key: &str) -> bool {
    key.ends_with("_enc")
        || key.ends_with("_hash")
        || matches!(key, "totp_secret" | "csrf_token" | "password" | "secret")
}

pub fn strip_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !is_secret_key(key));
            map.values_mut().for_each(strip_secrets);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_secrets),
        _ => {}
    }
}

/// libpq environment for a `postgres://` URL, so passwords never reach argv.
pub fn pg_env(database_url: &str) -> Result<Vec<(&'static str, String)>, Error> {
    let url = url::Url::parse(database_url)
        .map_err(|error| Error::Validation(format!("DATABASE_URL: {error}")))?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err(Error::Validation(
            "DATABASE_URL must be a postgres:// URL".into(),
        ));
    }
    let decode = |text: &str| {
        percent_encoding::percent_decode_str(text)
            .decode_utf8_lossy()
            .into_owned()
    };
    let mut env: Vec<(&'static str, String)> = Vec::new();
    let mut set = |name: &'static str, value: String| {
        env.retain(|(key, _)| *key != name);
        if !value.is_empty() {
            env.push((name, value));
        }
    };
    if let Some(host) = url.host_str() {
        set("PGHOST", host.trim_matches(['[', ']']).to_owned());
    }
    if let Some(port) = url.port() {
        set("PGPORT", port.to_string());
    }
    set("PGUSER", decode(url.username()));
    if let Some(password) = url.password() {
        set("PGPASSWORD", decode(password));
    }
    set("PGDATABASE", decode(url.path().trim_start_matches('/')));
    for (key, value) in url.query_pairs() {
        let name = match key.as_ref() {
            "host" => "PGHOST",
            "port" => "PGPORT",
            "user" => "PGUSER",
            "password" => "PGPASSWORD",
            "dbname" => "PGDATABASE",
            "sslmode" => "PGSSLMODE",
            "sslrootcert" => "PGSSLROOTCERT",
            "sslcert" => "PGSSLCERT",
            "sslkey" => "PGSSLKEY",
            _ => continue,
        };
        set(name, value.into_owned());
    }
    Ok(env)
}

async fn run_pg_tool(
    program: &Path,
    args: &[String],
    env: &[(&'static str, String)],
) -> Result<(), Error> {
    let name = program
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string());
    let output = tokio::process::Command::new(program)
        .args(args)
        .env_remove("PGPASSFILE")
        .envs(env.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Error::Node(format!(
                "{name} is not installed; install the PostgreSQL client tools or set its path"
            )),
            _ => Error::Node(format!("could not start {name}: {error}")),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let secrets: Vec<&str> = env
        .iter()
        .filter(|(key, _)| *key == "PGPASSWORD")
        .map(|(_, value)| value.as_str())
        .collect();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = dymini_panel_core::redact(stderr.trim(), &secrets);
    let tail: String = stderr
        .chars()
        .rev()
        .take(800)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Err(Error::Node(format!(
        "{name} failed ({}): {tail}",
        output.status
    )))
}

/// Private scratch directory, removed on drop.
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn create(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        let path = parent.join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

fn io_error(context: &str) -> impl Fn(std::io::Error) -> Error + '_ {
    move |error| Error::Node(format!("{context}: {error}"))
}

pub(crate) async fn applied_migration(pool: &PgPool) -> Result<i64, Error> {
    sqlx::query_scalar!(
        r#"SELECT COALESCE(MAX(version), 0) AS "version!" FROM _sqlx_migrations WHERE success"#
    )
    .fetch_one(pool)
    .await
    .map_err(|error| Error::Node(format!("read schema version: {error}")))
}

/// Dump the panel and stream the uncompressed, unencrypted tar.
///
/// The dump is written to a private directory under the data directory first,
/// because tar needs each entry's size up front. The directory is removed once
/// the stream ends or is dropped.
pub async fn archive(
    pool: &PgPool,
    config: &Config,
    include_history: bool,
) -> Result<ByteStream, Error> {
    archive_with_manifest(pool, config, include_history)
        .await
        .map(|(stream, _)| stream)
}

pub(crate) async fn archive_with_manifest(
    pool: &PgPool,
    config: &Config,
    include_history: bool,
) -> Result<(ByteStream, Manifest), Error> {
    let work = WorkDir::create(&config.data_dir.join("tmp"), "panel-backup")
        .map_err(io_error("create a scratch directory"))?;
    let env = pg_env(&config.database_url)?;
    let mut args = vec![
        "--format=custom".to_owned(),
        "--no-owner".to_owned(),
        "--no-acl".to_owned(),
        format!("--file={}", work.file(DUMP).display()),
    ];
    if !include_history {
        args.extend(
            HISTORY_TABLES
                .iter()
                .map(|table| format!("--exclude-table-data={table}")),
        );
    }
    run_pg_tool(&config.pg_dump, &args, &env).await?;
    #[cfg(unix)]
    std::fs::set_permissions(work.file(DUMP), std::fs::Permissions::from_mode(0o600))
        .map_err(io_error("protect the dump"))?;
    let manifest = Manifest {
        format: FORMAT.into(),
        version: FORMAT_VERSION,
        dymini_panel_version: dymini_panel_core::VERSION.into(),
        created_at: Utc::now(),
        migration: applied_migration(pool).await?,
        includes_history: include_history,
    };
    let settings = settings_export(pool)
        .await
        .map_err(|error| Error::Node(error.public_message()))?;
    write_private(&work.file(MANIFEST), &to_json(&manifest)?)
        .map_err(io_error("write the manifest"))?;
    write_private(&work.file(SETTINGS), &to_json(&settings)?)
        .map_err(io_error("write the settings export"))?;
    let mut key = hex::encode(config.master_key());
    key.push('\n');
    write_private(&work.file(MASTER_KEY), key.as_bytes())
        .map_err(io_error("write the master key"))?;
    Ok((tar_stream(work), manifest))
}

const MAX_VERIFY_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_VERIFY_EXPAND_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_VERIFY_META_BYTES: usize = 16 * 1024 * 1024;

/// Run `pg_restore --list` non-destructively on a custom-format dump file and
/// return the number of TOC items found.
async fn verify_pg_dump_file(pg_restore: &Path, dump_path: &Path) -> anyhow::Result<usize> {
    let output = tokio::process::Command::new(pg_restore)
        .arg("--list")
        .arg(dump_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => anyhow::anyhow!(
                "pg_restore is not installed; install PostgreSQL client tools to verify PostgreSQL dumps"
            ),
            _ => anyhow::anyhow!("pg_restore could not be started: {error}"),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = stderr.trim().chars().take(400).collect();
        if detail.is_empty() {
            bail!(
                "pg_restore --list rejected the dump; use a compatible PostgreSQL client version"
            );
        }
        bail!("pg_restore --list failed: {detail}");
    }
    let items = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with(';')
        })
        .count();
    Ok(items)
}

pub(crate) async fn verify_backup(
    mut stream: ByteStream,
    expected: &str,
    compression: Compression,
    passphrase: Option<&str>,
    settings_only: bool,
    config: &Config,
) -> anyhow::Result<Value> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;
    let work = WorkDir::create(&config.data_dir.join("tmp"), "panel-verify")?;
    let path = work.file("download");
    write_private(&path, b"")?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .await?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = stream
        .try_next()
        .await
        .map_err(|error| anyhow::anyhow!("download stream error: {error}"))?
    {
        size += chunk.len() as u64;
        if size > MAX_VERIFY_DOWNLOAD_BYTES {
            bail!("verification download exceeds the 4 GiB limit");
        }
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.shutdown().await?;
    if hex::encode(hash.finalize()) != expected.to_ascii_lowercase() {
        bail!("backup checksum mismatch");
    }
    let file = tokio::fs::File::open(&path).await?;
    let mut stream: ByteStream =
        Box::pin(ReaderStream::new(file).map_err(|e| Error::Node(e.to_string())));
    if let Some(passphrase) = passphrase {
        stream = pipeline::decrypt(stream, passphrase);
    }
    let stream = pipeline::decompress(stream, compression);
    let reader = SyncIoBridge::new(StreamReader::new(
        stream.map_err(|e| std::io::Error::other(e.to_string())),
    ));
    let dir = work.path.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use std::io::Read;
        let mut reader = reader.take(MAX_VERIFY_EXPAND_BYTES + 1);
        if settings_only {
            let mut bytes = Vec::new();
            reader
                .by_ref()
                .take(MAX_VERIFY_META_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_VERIFY_META_BYTES {
                bail!("settings export exceeds 16 MiB");
            }
            let settings: Value = serde_json::from_slice(&bytes)?;
            if !matches!(
                settings["format"].as_str(),
                Some("dymini-panel-settings-export") | Some(LEGACY_SETTINGS_FORMAT)
            ) || settings["version"] != 1
            {
                bail!("invalid settings export");
            }
            write_private(&dir.join(SETTINGS), &bytes)?;
        } else {
            let mut archive = tar::Archive::new(reader.by_ref());
            let mut total = 0u64;
            for entry in archive.entries()? {
                let mut entry = entry?;
                let path = entry.path()?.to_string_lossy().into_owned();
                let name = path.strip_prefix("./").unwrap_or(&path);
                if !ENTRIES.contains(&name) || !entry.header().entry_type().is_file() {
                    bail!("unexpected archive entry");
                }
                total = total
                    .checked_add(entry.size())
                    .context("archive size overflow")?;
                if total > MAX_VERIFY_EXPAND_BYTES
                    || (name != DUMP && entry.size() > MAX_VERIFY_META_BYTES as u64)
                {
                    bail!("verification archive expansion limit exceeded");
                }
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                std::io::copy(&mut entry, &mut options.open(dir.join(name))?)?;
            }
            let reader = archive.into_inner();
            let mut buf = [0u8; 8192];
            loop {
                let count = reader.read(&mut buf)?;
                if count == 0 {
                    break;
                }
                if buf[..count].iter().any(|b| *b != 0) {
                    bail!("unexpected trailing archive data");
                }
            }
        }
        if reader.limit() == 0 {
            bail!("verification archive expansion limit exceeded");
        }
        Ok(())
    })
    .await??;
    if !work.file(SETTINGS).exists() {
        bail!("missing required entry '{SETTINGS}' in backup archive");
    }
    let settings: Value = serde_json::from_slice(&std::fs::read(work.file(SETTINGS))?)?;
    if !matches!(
        settings["format"].as_str(),
        Some("dymini-panel-settings-export") | Some(LEGACY_SETTINGS_FORMAT)
    ) || settings["version"] != 1
    {
        bail!("invalid settings export");
    }
    if settings_only {
        return Ok(
            serde_json::json!({"format":"dymini-panel-settings-export","version":1,"dymini_panel_version":settings.get("dymini_panel_version").or_else(|| settings.get("rudder_version")).cloned().unwrap_or(serde_json::Value::Null),"contents":[SETTINGS],"sql_check":"not_applicable"}),
        );
    }
    for required in [MANIFEST, MASTER_KEY, DUMP] {
        if !work.file(required).exists() {
            bail!("missing required entry '{required}' in panel backup archive");
        }
    }
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(work.file(MANIFEST))?)?;
    if !matches!(manifest.format.as_str(), FORMAT | LEGACY_FORMAT)
        || manifest.version != FORMAT_VERSION
        || manifest.dymini_panel_version.is_empty()
        || manifest.migration < 0
    {
        bail!("unsupported panel manifest");
    }
    let _key = parse_key(&std::fs::read_to_string(work.file(MASTER_KEY))?)?;
    let dump_entries = verify_pg_dump_file(&config.pg_restore, &work.file(DUMP)).await?;
    let mut result = serde_json::to_value(manifest)?;
    result["contents"] = serde_json::json!(ENTRIES);
    result["sql_check"] = Value::from("pg_restore --list (no SQL executed)");
    result["dump_entries"] = Value::from(dump_entries);
    Ok(result)
}

/// Outcome of verifying an arbitrary backup object stored in an S3 destination.
#[derive(Debug, Clone)]
pub(crate) struct StorageVerifyReport {
    pub size_bytes: u64,
    pub sha256: String,
    pub encrypted: bool,
    pub compression: String,
    pub detected_format: String,
    pub details: Value,
}

/// Strip `.enc` and compression extensions to recover the inner payload extension hint.
fn inner_extension_hint(object_key: &str) -> String {
    let mut name = object_key
        .rsplit('/')
        .next()
        .unwrap_or(object_key)
        .to_ascii_lowercase();
    if let Some(stripped) = name.strip_suffix(".enc") {
        name = stripped.to_owned();
    }
    for ext in [".zst", ".gz", ".gzip"] {
        if let Some(stripped) = name.strip_suffix(ext) {
            name = stripped.to_owned();
            break;
        }
    }
    name.rsplit_once('.')
        .map(|(_, ext)| format!(".{ext}"))
        .unwrap_or_default()
}

fn looks_like_tar(head: &[u8]) -> bool {
    head.len() >= 263 && &head[257..262] == b"ustar"
}

fn detect_sql_dialect(head: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(head).ok()?;
    let lower = text.to_ascii_lowercase();
    if lower.contains("postgresql database") || lower.contains("pg_dump") {
        Some("postgresql")
    } else if lower.contains("mariadb dump") {
        Some("mariadb")
    } else if lower.contains("mysql dump") || lower.contains("mysqldump") {
        Some("mysql")
    } else {
        None
    }
}

fn looks_like_sql(head: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(head) else {
        return false;
    };
    let trimmed = text.trim_start();
    trimmed.starts_with("--")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("SET ")
        || trimmed.starts_with("BEGIN")
        || trimmed.starts_with("CREATE ")
        || trimmed.starts_with("DROP ")
        || trimmed.starts_with("INSERT ")
        || trimmed.starts_with("USE ")
}

/// Download and non-destructively verify any backup object from an S3 bucket.
///
/// Auto-detects `RDRENC01` encryption, zstd/gzip compression, and payload type
/// (panel backup archive, settings export, PostgreSQL custom dump, SQL dump,
/// volume/Redis tar archive, MongoDB archive, or generic archive).
pub(crate) async fn verify_storage_object(
    mut stream: ByteStream,
    object_key: &str,
    passphrase: Option<&str>,
    expected_checksum: Option<&str>,
    config: &Config,
) -> anyhow::Result<StorageVerifyReport> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let work = WorkDir::create(&config.data_dir.join("tmp"), "storage-verify")?;
    let download_path = work.file("download");
    write_private(&download_path, b"")?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&download_path)
        .await?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut magic = [0u8; 8];
    let mut magic_len = 0usize;
    while let Some(chunk) = stream
        .try_next()
        .await
        .map_err(|error| anyhow::anyhow!("download stream error: {error}"))?
    {
        size += chunk.len() as u64;
        if size > MAX_VERIFY_DOWNLOAD_BYTES {
            bail!("verification download exceeds the 4 GiB limit");
        }
        if magic_len < magic.len() {
            let take = (magic.len() - magic_len).min(chunk.len());
            magic[magic_len..magic_len + take].copy_from_slice(&chunk[..take]);
            magic_len += take;
        }
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.shutdown().await?;
    if size == 0 {
        bail!("the backup object is empty");
    }
    let sha256 = hex::encode(hash.finalize());
    if let Some(expected) = expected_checksum.filter(|s| !s.trim().is_empty()) {
        if sha256 != expected.trim().to_ascii_lowercase() {
            bail!("backup checksum mismatch");
        }
    }

    let encrypted = magic_len == magic.len() && &magic == dymini_panel_core::ENVELOPE_MAGIC;
    let file = tokio::fs::File::open(&download_path).await?;
    let mut decoded: ByteStream =
        Box::pin(ReaderStream::new(file).map_err(|e| Error::Node(e.to_string())));
    if encrypted {
        let passphrase = passphrase
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "passphrase required: this backup object is encrypted; provide its passphrase to verify it"
                )
            })?;
        decoded = pipeline::decrypt(decoded, passphrase);
    }

    let first = match decoded.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(error)) => bail!("{error}"),
        None => bail!("the decrypted backup stream is empty"),
    };
    let compression = if first.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Compression::Zstd
    } else if first.starts_with(&[0x1f, 0x8b]) {
        Compression::Gzip
    } else {
        Compression::None
    };
    let combined: ByteStream =
        Box::pin(futures_util::stream::once(async move { Ok(first) }).chain(decoded));
    let plain_stream = pipeline::decompress(combined, compression);
    let reader = SyncIoBridge::new(StreamReader::new(
        plain_stream.map_err(|e| std::io::Error::other(e.to_string())),
    ));
    let dir = work.path.clone();
    let ext_hint = inner_extension_hint(object_key);

    enum Inspected {
        PanelBackup {
            uncompressed_bytes: u64,
        },
        PanelSettings {
            settings: Value,
            uncompressed_bytes: u64,
        },
        Json {
            uncompressed_bytes: u64,
        },
        PostgresDump {
            dump_path: PathBuf,
            uncompressed_bytes: u64,
        },
        TarArchive {
            entries: usize,
            sample_entries: Vec<String>,
            uncompressed_bytes: u64,
            is_redis: bool,
        },
        SqlDump {
            dialect: Option<&'static str>,
            uncompressed_bytes: u64,
        },
        BinaryArchive {
            is_mongo: bool,
            uncompressed_bytes: u64,
        },
    }

    let inspected = tokio::task::spawn_blocking(move || -> anyhow::Result<Inspected> {
        use std::io::Read;
        let mut limited = reader.take(MAX_VERIFY_EXPAND_BYTES + 1);
        let mut head = Vec::with_capacity(512);
        while head.len() < 512 {
            let mut buf = [0u8; 512];
            let need = 512 - head.len();
            let n = limited.read(&mut buf[..need])?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        if head.is_empty() {
            bail!("the decompressed backup payload is empty");
        }
        let mut chained = std::io::Cursor::new(head.clone()).chain(&mut limited);

        let is_pgdmp = head.starts_with(b"PGDMP");
        let is_tar = looks_like_tar(&head)
            || (ext_hint == ".tar" && (head.iter().all(|b| *b == 0) || head.len() >= 512));
        let is_json = head
            .iter()
            .find(|b| !b.is_ascii_whitespace())
            .is_some_and(|b| *b == b'{')
            || ext_hint == ".json";

        let outcome = if is_pgdmp || ext_hint == ".dump" {
            if !is_pgdmp {
                bail!("invalid PostgreSQL custom dump header (expected PGDMP)");
            }
            let dump_path = dir.join("verify.pgdump");
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut out = opts.open(&dump_path)?;
            let uncompressed_bytes = std::io::copy(&mut chained, &mut out)?;
            Inspected::PostgresDump {
                dump_path,
                uncompressed_bytes,
            }
        } else if is_tar {
            let mut archive = tar::Archive::new(&mut chained);
            let mut total_bytes = 0u64;
            let mut entries = 0usize;
            let mut sample_entries = Vec::new();
            let mut panel_dir_used = false;
            let mut panel_entries = std::collections::BTreeSet::new();
            let mut has_non_panel = false;
            let mut is_redis = false;
            let panel_dir = dir.join("panel");
            for entry in archive.entries()? {
                let mut entry = entry?;
                let path = entry.path()?.to_string_lossy().into_owned();
                let name = path.strip_prefix("./").unwrap_or(&path).to_owned();
                let entry_size = entry.size();
                total_bytes = total_bytes
                    .checked_add(entry_size)
                    .context("archive size overflow")?;
                if total_bytes > MAX_VERIFY_EXPAND_BYTES {
                    bail!("verification archive expansion limit exceeded");
                }
                entries += 1;
                if sample_entries.len() < 50 && !name.is_empty() {
                    sample_entries.push(name.clone());
                }
                if name == "dump.rdb"
                    || name == "appendonlydir"
                    || name.starts_with("appendonlydir/")
                {
                    is_redis = true;
                }
                if ENTRIES.contains(&name.as_str())
                    && entry.header().entry_type().is_file()
                    && !has_non_panel
                {
                    if name != DUMP && entry_size > MAX_VERIFY_META_BYTES as u64 {
                        bail!("verification archive expansion limit exceeded");
                    }
                    if !panel_dir_used {
                        std::fs::create_dir_all(&panel_dir)?;
                        #[cfg(unix)]
                        std::fs::set_permissions(
                            &panel_dir,
                            std::fs::Permissions::from_mode(0o700),
                        )?;
                        panel_dir_used = true;
                    }
                    let mut opts = std::fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    opts.mode(0o600);
                    std::io::copy(&mut entry, &mut opts.open(panel_dir.join(&name))?)?;
                    panel_entries.insert(name);
                } else {
                    has_non_panel = true;
                    std::io::copy(&mut entry, &mut std::io::sink())?;
                }
            }
            // Drain any trailing zero padding blocks and ensure the compressed/encrypted
            // stream finishes cleanly without corruption or truncation.
            let mut drain = [0u8; 8192];
            loop {
                let n = chained.read(&mut drain)?;
                if n == 0 {
                    break;
                }
            }
            let is_panel = !has_non_panel && ENTRIES.iter().all(|req| panel_entries.contains(*req));
            if is_panel {
                Inspected::PanelBackup {
                    uncompressed_bytes: total_bytes,
                }
            } else {
                Inspected::TarArchive {
                    entries,
                    sample_entries,
                    uncompressed_bytes: total_bytes,
                    is_redis,
                }
            }
        } else if is_json {
            let mut bytes = Vec::new();
            chained
                .by_ref()
                .take(MAX_VERIFY_META_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_VERIFY_META_BYTES {
                bail!("JSON backup exceeds the 16 MiB verification limit");
            }
            let value: Value = serde_json::from_slice(&bytes)?;
            let uncompressed_bytes = bytes.len() as u64;
            if matches!(
                value["format"].as_str(),
                Some("dymini-panel-settings-export") | Some(LEGACY_SETTINGS_FORMAT)
            ) && value["version"] == 1
            {
                Inspected::PanelSettings {
                    settings: value,
                    uncompressed_bytes,
                }
            } else {
                Inspected::Json { uncompressed_bytes }
            }
        } else if ext_hint == ".sql" || looks_like_sql(&head) {
            let dialect = detect_sql_dialect(&head);
            let mut total = 0u64;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = chained.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
            }
            Inspected::SqlDump {
                dialect,
                uncompressed_bytes: total,
            }
        } else {
            let mut total = 0u64;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = chained.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
            }
            Inspected::BinaryArchive {
                is_mongo: ext_hint == ".archive",
                uncompressed_bytes: total,
            }
        };

        if limited.limit() == 0 {
            bail!("verification archive expansion limit exceeded");
        }
        Ok(outcome)
    })
    .await??;

    let (detected_format, details) = match inspected {
        Inspected::PanelBackup { uncompressed_bytes } => {
            let panel_dir = work.path.join("panel");
            let settings: Value =
                serde_json::from_slice(&std::fs::read(panel_dir.join(SETTINGS))?)?;
            if !matches!(
                settings["format"].as_str(),
                Some("dymini-panel-settings-export") | Some(LEGACY_SETTINGS_FORMAT)
            ) || settings["version"] != 1
            {
                bail!("invalid settings export inside panel backup");
            }
            let manifest: Manifest =
                serde_json::from_slice(&std::fs::read(panel_dir.join(MANIFEST))?)?;
            if !matches!(manifest.format.as_str(), FORMAT | LEGACY_FORMAT)
                || manifest.version != FORMAT_VERSION
                || manifest.dymini_panel_version.is_empty()
                || manifest.migration < 0
            {
                bail!("unsupported panel manifest");
            }
            let _key = parse_key(&std::fs::read_to_string(panel_dir.join(MASTER_KEY))?)?;
            let dump_entries =
                verify_pg_dump_file(&config.pg_restore, &panel_dir.join(DUMP)).await?;
            let mut details = serde_json::to_value(manifest)?;
            details["contents"] = serde_json::json!(ENTRIES);
            details["sql_check"] = Value::from("pg_restore --list (no SQL executed)");
            details["dump_entries"] = Value::from(dump_entries);
            details["uncompressed_bytes"] = Value::from(uncompressed_bytes);
            ("panel_backup".to_owned(), details)
        }
        Inspected::PanelSettings {
            settings,
            uncompressed_bytes,
        } => {
            let details = serde_json::json!({
                "format": "dymini-panel-settings-export",
                "version": 1,
                "dymini_panel_version": settings
                    .get("dymini_panel_version")
                    .or_else(|| settings.get("rudder_version"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "exported_at": settings.get("exported_at").cloned().unwrap_or(Value::Null),
                "contents": [SETTINGS],
                "sql_check": "not_applicable",
                "uncompressed_bytes": uncompressed_bytes,
            });
            ("panel_settings".to_owned(), details)
        }
        Inspected::Json { uncompressed_bytes } => (
            "json".to_owned(),
            serde_json::json!({ "uncompressed_bytes": uncompressed_bytes }),
        ),
        Inspected::PostgresDump {
            dump_path,
            uncompressed_bytes,
        } => {
            let dump_entries = verify_pg_dump_file(&config.pg_restore, &dump_path).await?;
            (
                "postgres_dump".to_owned(),
                serde_json::json!({
                    "sql_check": "pg_restore --list (no SQL executed)",
                    "dump_entries": dump_entries,
                    "uncompressed_bytes": uncompressed_bytes,
                }),
            )
        }
        Inspected::TarArchive {
            entries,
            sample_entries,
            uncompressed_bytes,
            is_redis,
        } => (
            if is_redis {
                "redis_archive".to_owned()
            } else {
                "tar_archive".to_owned()
            },
            serde_json::json!({
                "entry_count": entries,
                "sample_entries": sample_entries,
                "uncompressed_bytes": uncompressed_bytes,
            }),
        ),
        Inspected::SqlDump {
            dialect,
            uncompressed_bytes,
        } => (
            "sql_dump".to_owned(),
            serde_json::json!({
                "dialect": dialect.unwrap_or("sql"),
                "uncompressed_bytes": uncompressed_bytes,
            }),
        ),
        Inspected::BinaryArchive {
            is_mongo,
            uncompressed_bytes,
        } => (
            if is_mongo {
                "mongo_archive".to_owned()
            } else {
                "binary_archive".to_owned()
            },
            serde_json::json!({
                "uncompressed_bytes": uncompressed_bytes,
            }),
        ),
    };

    Ok(StorageVerifyReport {
        size_bytes: size,
        sha256,
        encrypted,
        compression: compression.as_str().to_owned(),
        detected_format,
        details,
    })
}

/// Map an internal verification error to a concise, actionable user-facing message.
pub(crate) fn classify_verify_error(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let lower = text.to_lowercase();
    if lower.contains("download stream error") {
        "The backup object could not be downloaded from storage.".into()
    } else if lower.contains("checksum") {
        "Stored SHA-256 does not match the downloaded object.".into()
    } else if lower.contains("passphrase required") {
        "This backup object is encrypted; provide its passphrase to verify it.".into()
    } else if lower.contains("crypto")
        || lower.contains("passphrase")
        || lower.contains("not a dymini panel encrypted backup")
        || lower.contains("truncated")
    {
        "Decryption/authentication failed; check the passphrase or verify the object is not truncated."
            .into()
    } else if lower.contains("pg_restore is not installed") {
        "pg_restore is not installed on the panel host; install PostgreSQL client tools.".into()
    } else if lower.contains("pg_restore") {
        text
    } else if lower.contains("limit") || lower.contains("exceeds") {
        "The verification size limit was exceeded.".into()
    } else if lower.contains("missing required entry") {
        text
    } else if lower.contains("empty") {
        "The backup object is empty or contains no payload.".into()
    } else if lower.contains("invalid postgresql custom dump") {
        "Invalid PostgreSQL custom dump header (expected PGDMP).".into()
    } else {
        "The archive, compression stream, manifest, master key or settings export is invalid."
            .into()
    }
}

fn to_json(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    serde_json::to_vec_pretty(value).map_err(|error| Error::Node(format!("serialize: {error}")))
}

fn tar_stream(work: WorkDir) -> ByteStream {
    let (tx, rx) = mpsc::channel(8);
    let error_tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let result = (|| -> std::io::Result<()> {
            let mut builder = tar::Builder::new(ChannelWriter::new(tx));
            builder.mode(tar::HeaderMode::Deterministic);
            for name in ENTRIES {
                builder.append_path_with_name(work.file(name), name)?;
            }
            builder.into_inner()?.flush()
        })();
        if let Err(error) = result {
            let _ = error_tx.blocking_send(Err(Error::Node(format!("panel archive: {error}"))));
        }
        drop(work);
    });
    Box::pin(tokio_stream_from(rx))
}

/// Compress and encrypt a panel archive for download or upload.
pub fn seal(archive: ByteStream, passphrase: &str) -> Result<ByteStream, Error> {
    validate_passphrase(passphrase)?;
    pipeline::encrypt(
        pipeline::compress(archive, Compression::Zstd, 3),
        passphrase,
    )
}

pub fn file_name(at: DateTime<Utc>) -> String {
    format!("dymini-panel-{}.tar.zst.enc", at.format("%Y%m%d-%H%M%S"))
}

/// Inputs of an offline restore.
pub struct RestoreOptions {
    pub archive: PathBuf,
    /// Needed when the archive is encrypted, which panel backups always are.
    pub passphrase: Option<String>,
    pub database_url: String,
    /// Where the master key from the backup is written, mode 0600.
    pub master_key_out: PathBuf,
    /// Replace a database that already has tables, and overwrite a different key file.
    pub force: bool,
    pub pg_restore: PathBuf,
    /// Highest migration this binary knows. Newer backups are refused.
    pub known_migration: i64,
}

impl std::fmt::Debug for RestoreOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RestoreOptions")
            .field("archive", &self.archive)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "[redacted]"),
            )
            .field("master_key_out", &self.master_key_out)
            .field("force", &self.force)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct RestoreReport {
    pub manifest: Manifest,
    pub replaced_existing: bool,
}

async fn open_plain(path: &Path, passphrase: Option<&str>) -> anyhow::Result<ByteStream> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0u8; 8];
    let read = tokio::io::AsyncReadExt::read(&mut file, &mut magic).await?;
    tokio::io::AsyncSeekExt::rewind(&mut file).await?;
    let mut stream: ByteStream = Box::pin(
        ReaderStream::new(file).map_err(|error| Error::Node(format!("read archive: {error}"))),
    );
    if read == magic.len() && &magic == dymini_panel_core::ENVELOPE_MAGIC {
        let passphrase = passphrase
            .filter(|value| !value.is_empty())
            .context("the backup is encrypted; provide its passphrase")?;
        stream = pipeline::decrypt(stream, passphrase);
    }
    let first = match stream.next().await {
        Some(Ok(chunk)) => chunk,
        Some(Err(error)) => return Err(map_stream_error(error)),
        None => bail!("the backup file is empty"),
    };
    let compression = if first.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Compression::Zstd
    } else if first.starts_with(&[0x1f, 0x8b]) {
        Compression::Gzip
    } else {
        Compression::None
    };
    let rest = futures_util::stream::once(async move { Ok(first) }).chain(stream);
    Ok(pipeline::decompress(Box::pin(rest), compression))
}

fn map_stream_error(error: Error) -> anyhow::Error {
    match error {
        Error::Crypto => anyhow::anyhow!("the passphrase is wrong or the backup is damaged"),
        other => anyhow::anyhow!(other.to_string()),
    }
}

/// Unpack the four known entries. Anything else is refused.
async fn extract(stream: ByteStream, work: &WorkDir) -> anyhow::Result<()> {
    let reader = SyncIoBridge::new(StreamReader::new(
        stream.map_err(|error| std::io::Error::other(error.to_string())),
    ));
    let dir = work.path.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut archive = tar::Archive::new(reader);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            let name = path.trim_start_matches("./");
            if !ENTRIES.contains(&name) || !entry.header().entry_type().is_file() {
                bail!("unexpected entry '{path}' in the backup");
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = opts
                .open(dir.join(name))
                .with_context(|| format!("unpack {name}"))?;
            std::io::copy(&mut entry, &mut file).with_context(|| format!("unpack {name}"))?;
        }
        Ok(())
    })
    .await
    .context("unpack task")?
    .map_err(|error| {
        let text = format!("{error:#}");
        if text.contains("crypto") {
            anyhow::anyhow!("the passphrase is wrong or the backup is damaged")
        } else {
            error
        }
    })
}

fn parse_key(text: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = hex::decode(text.trim()).context("master.key is not hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("master.key is not 32 bytes"))
}

fn write_key(path: &Path, key: &[u8; 32]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let temp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    let mut text = hex::encode(key);
    text.push('\n');
    write_private(&temp, text.as_bytes()).with_context(|| format!("write {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn existing_key(path: &Path) -> anyhow::Result<Option<[u8; 32]>> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() == 32 => Ok(Some(bytes.try_into().expect("32 bytes"))),
        Ok(bytes) => parse_key(&String::from_utf8_lossy(&bytes)).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Restore a panel backup into an empty database and write its master key.
///
/// The database is restored in one transaction, so a failure leaves it as it was.
/// Start the panel afterwards; it applies newer migrations and republishes every
/// server's proxy configuration.
pub async fn restore(options: RestoreOptions) -> anyhow::Result<RestoreReport> {
    let work = WorkDir::create(&std::env::temp_dir(), "dymini-panel-restore")
        .context("create a scratch directory")?;
    let stream = open_plain(&options.archive, options.passphrase.as_deref()).await?;
    extract(stream, &work).await?;
    for name in [MANIFEST, MASTER_KEY, DUMP] {
        if !work.file(name).exists() {
            bail!("the backup has no {name}; is it a panel backup?");
        }
    }
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(work.file(MANIFEST))?)
        .context("manifest.json is not valid")?;
    if !matches!(manifest.format.as_str(), FORMAT | LEGACY_FORMAT)
        || manifest.version > FORMAT_VERSION
    {
        bail!(
            "unsupported backup format {} v{}",
            manifest.format,
            manifest.version
        );
    }
    if manifest.migration > options.known_migration {
        bail!(
            "the backup was taken by Dymini Panel {} (schema {}), newer than this binary (schema {}); install that version and restore again",
            manifest.dymini_panel_version,
            manifest.migration,
            options.known_migration
        );
    }
    let key = parse_key(&std::fs::read_to_string(work.file(MASTER_KEY))?)?;
    let current_key = existing_key(&options.master_key_out)?;
    if let Some(current) = current_key {
        if current != key && !options.force {
            bail!(
                "{} holds a different master key; pass --force to replace it",
                options.master_key_out.display()
            );
        }
    }

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&options.database_url)
        .await
        .context("connect to the database")?;
    let has_tables: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_tables WHERE schemaname = 'public')")
            .fetch_one(&pool)
            .await
            .context("inspect the database")?;
    if has_tables {
        if !options.force {
            bail!("the database already has tables; pass --force to replace them");
        }
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
            .execute(&pool)
            .await
            .context("clear the database")?;
    }
    let server_major = server_major(&pool).await?;
    pool.close().await;

    let env = pg_env(&options.database_url)?;
    let client_major = client_major(&options.pg_restore).await;
    // pg_restore 17 and newer emits `SET transaction_timeout = 0`, which
    // PostgreSQL 16 and older reject. Load the script with psql there and
    // drop that statement. The same client against PostgreSQL 17 keeps using
    // pg_restore directly, so the timeout stays disabled for a long restore.
    if server_major < 17 && client_major.is_some_and(|major| major >= 17) {
        load_dump_with_psql(&options.pg_restore, &work.file(DUMP), &env).await
    } else {
        let args = vec![
            "--no-owner".to_owned(),
            "--no-acl".to_owned(),
            "--exit-on-error".to_owned(),
            "--single-transaction".to_owned(),
            format!("--dbname={}", database_name(&env)),
            work.file(DUMP).display().to_string(),
        ];
        run_pg_tool(&options.pg_restore, &args, &env).await
    }
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    // The key file may be a read-only mount; leave it alone when it already matches.
    if current_key != Some(key) {
        write_key(&options.master_key_out, &key)?;
    }
    Ok(RestoreReport {
        manifest,
        replaced_existing: has_tables,
    })
}

async fn server_major(pool: &PgPool) -> anyhow::Result<i64> {
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(pool)
        .await
        .context("read the PostgreSQL version")?;
    let numeric: i64 = version
        .trim()
        .parse()
        .context("PostgreSQL version is not a number")?;
    Ok(numeric / 10_000)
}

async fn client_major(program: &Path) -> Option<i64> {
    let output = tokio::process::Command::new(program)
        .arg("--version")
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .find_map(|word| word.split('.').next().and_then(|major| major.parse().ok()))
}

/// `psql` installed next to `pg_restore`, or `psql` on `PATH`.
fn psql_for(pg_restore: &Path) -> PathBuf {
    let sibling = match pg_restore.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("psql"),
        _ => PathBuf::from("psql"),
    };
    if sibling.exists() {
        sibling
    } else {
        PathBuf::from("psql")
    }
}

/// A restore script line that PostgreSQL 16 cannot execute.
///
/// The match is the whole statement, not a tab-separated `COPY` row, so a
/// stored value that mentions the setting is still restored.
fn skip_restore_line(line: &[u8]) -> bool {
    let trimmed = trim_ascii(line);
    if trimmed.contains(&b'\t') {
        return false;
    }
    if let Some(rest) = strip_prefix_ignore_ascii(trimmed, b"set transaction_timeout") {
        let rest = trim_ascii(rest);
        return rest.first() == Some(&b'=') || strip_prefix_ignore_ascii(rest, b"to").is_some();
    }
    strip_prefix_ignore_ascii(trimmed, b"\\restrict").is_some()
        || strip_prefix_ignore_ascii(trimmed, b"\\unrestrict").is_some()
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map(|index| index + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

fn strip_prefix_ignore_ascii<'a>(bytes: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if bytes.len() < prefix.len() {
        return None;
    }
    if !bytes[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    Some(&bytes[prefix.len()..])
}

async fn load_dump_with_psql(
    pg_restore: &Path,
    dump: &Path,
    env: &[(&'static str, String)],
) -> Result<(), Error> {
    let psql = psql_for(pg_restore);
    let mut restore = spawn_pg(
        pg_restore,
        &[
            "--no-owner".into(),
            "--no-acl".into(),
            "--file=-".into(),
            dump.display().to_string(),
        ],
        env,
        true,
    )?;
    let mut load = spawn_pg(
        &psql,
        &[
            "--set=ON_ERROR_STOP=1".into(),
            "--single-transaction".into(),
        ],
        env,
        false,
    )?;
    let script = restore.stdout.take().expect("pg_restore stdout");
    let sql = load.stdin.take().expect("psql stdin");
    let restore_err = restore.stderr.take().expect("pg_restore stderr");
    let load_err = load.stderr.take().expect("psql stderr");
    let (copied, restore_stderr, load_stderr) = tokio::join!(
        filter_restore_script(script, sql),
        read_to_end(restore_err),
        read_to_end(load_err),
    );
    let restore_status = restore
        .wait()
        .await
        .map_err(|error| Error::Node(format!("pg_restore failed to exit: {error}")))?;
    let load_status = load
        .wait()
        .await
        .map_err(|error| Error::Node(format!("psql failed to exit: {error}")))?;
    if let Err(error) = copied {
        return Err(Error::Node(format!(
            "could not filter the restore script: {error}"
        )));
    }
    if !restore_status.success() {
        return Err(tool_failure(
            "pg_restore",
            restore_status,
            &restore_stderr,
            env,
        ));
    }
    if !load_status.success() {
        return Err(tool_failure("psql", load_status, &load_stderr, env));
    }
    Ok(())
}

fn spawn_pg(
    program: &Path,
    args: &[String],
    env: &[(&'static str, String)],
    capture_stdout: bool,
) -> Result<tokio::process::Child, Error> {
    let name = program
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string());
    tokio::process::Command::new(program)
        .args(args)
        .env_remove("PGPASSFILE")
        .envs(env.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(if capture_stdout {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Error::Node(format!(
                "{name} is not installed; install the PostgreSQL client tools or set its path"
            )),
            _ => Error::Node(format!("could not start {name}: {error}")),
        })
}

async fn filter_restore_script(
    script: impl tokio::io::AsyncRead + Unpin,
    mut sql: impl tokio::io::AsyncWrite + Unpin,
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut reader = tokio::io::BufReader::new(script);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).await?;
        if read == 0 {
            break;
        }
        if skip_restore_line(&line) {
            continue;
        }
        sql.write_all(&line).await?;
    }
    sql.shutdown().await
}

async fn read_to_end(mut pipe: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = tokio::io::copy(&mut pipe, &mut buf).await;
    buf
}

fn tool_failure(
    name: &str,
    status: std::process::ExitStatus,
    stderr: &[u8],
    env: &[(&'static str, String)],
) -> Error {
    let secrets: Vec<&str> = env
        .iter()
        .filter(|(key, _)| *key == "PGPASSWORD")
        .map(|(_, value)| value.as_str())
        .collect();
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = dymini_panel_core::redact(stderr.trim(), &secrets);
    let tail: String = stderr
        .chars()
        .rev()
        .take(800)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Error::Node(format!("{name} failed ({status}): {tail}"))
}

fn database_name(env: &[(&'static str, String)]) -> String {
    env.iter()
        .find(|(key, _)| *key == "PGDATABASE")
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| "postgres".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrations = "./migrations")]
    async fn verify_checks_checksum_decryption_manifest_and_pg_dump_without_writing_database(
        pool: PgPool,
    ) {
        let work = WorkDir::create(&std::env::temp_dir(), "panel-verify-test").unwrap();
        let base = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgres://dymini-panel:dymini-panel@localhost:5432/dymini-panel".into()
        });
        let mut url = url::Url::parse(&base).unwrap();
        url.set_path(pool.connect_options().get_database().unwrap());
        let config = Config::from_map(
            &std::collections::HashMap::from([
                ("DATABASE_URL".into(), url.to_string()),
                ("DYMINI_PANEL_MASTER_KEY".into(), "ab".repeat(32)),
                (
                    "DYMINI_PANEL_DATA_DIR".into(),
                    work.path.display().to_string(),
                ),
            ]),
            |_| unreachable!(),
        )
        .unwrap();
        let archive = archive(&pool, &config, false).await.unwrap();
        let passphrase = "verification-test-passphrase";
        let sealed = seal(archive, passphrase)
            .unwrap()
            .try_fold(Vec::new(), |mut out, chunk| async move {
                out.extend_from_slice(&chunk);
                Ok(out)
            })
            .await
            .unwrap();
        let stream = |data: Vec<u8>| -> ByteStream {
            Box::pin(futures_util::stream::once(async move {
                Ok(bytes::Bytes::from(data))
            }))
        };
        let checksum = pipeline::sha256_of(stream(sealed.clone())).await.unwrap().0;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        let result = verify_backup(
            stream(sealed.clone()),
            &checksum,
            Compression::Zstd,
            Some(passphrase),
            false,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(result["format"], FORMAT);
        assert_eq!(result["contents"], serde_json::json!(ENTRIES));
        assert_eq!(result["sql_check"], "pg_restore --list (no SQL executed)");
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, after);
        assert!(verify_backup(
            stream(sealed.clone()),
            &"0".repeat(64),
            Compression::Zstd,
            Some(passphrase),
            false,
            &config
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("checksum"));
        assert!(verify_backup(
            stream(sealed.clone()),
            &checksum,
            Compression::Zstd,
            Some("wrong-password"),
            false,
            &config
        )
        .await
        .is_err());
        let mut corrupt = sealed.clone();
        corrupt.truncate(corrupt.len() / 2);
        let corrupt_sum = pipeline::sha256_of(stream(corrupt.clone()))
            .await
            .unwrap()
            .0;
        assert!(verify_backup(
            stream(corrupt),
            &corrupt_sum,
            Compression::Zstd,
            Some(passphrase),
            false,
            &config
        )
        .await
        .is_err());
        assert!(verify_backup(
            stream(Vec::new()),
            &checksum,
            Compression::Zstd,
            Some(passphrase),
            false,
            &config
        )
        .await
        .is_err());
        let mut plain = pipeline::decrypt(stream(sealed), passphrase)
            .try_fold(Vec::new(), |mut out, c| async move {
                out.extend_from_slice(&c);
                Ok(out)
            })
            .await
            .unwrap();
        plain[0] ^= 0xff;
        let sum = pipeline::sha256_of(stream(plain.clone())).await.unwrap().0;
        assert!(
            verify_backup(stream(plain), &sum, Compression::Zstd, None, false, &config)
                .await
                .is_err()
        );
    }
    use serde_json::json;

    #[test]
    fn strips_secret_columns_at_any_depth() {
        let mut value = json!({
            "users": [{ "email": "a@b.c", "password_hash": "x", "totp_secret": "y" }],
            "env_vars": [{ "key": "TOKEN", "value_enc": "z" }],
            "services": [{ "spec": { "registry": { "password_enc": "q", "user": "u" } } }],
            "sessions": { "csrf_token": "t" }
        });
        strip_secrets(&mut value);
        assert_eq!(
            value,
            json!({
                "users": [{ "email": "a@b.c" }],
                "env_vars": [{ "key": "TOKEN" }],
                "services": [{ "spec": { "registry": { "user": "u" } } }],
                "sessions": {}
            })
        );
    }

    #[test]
    fn database_urls_become_libpq_environment() {
        let env =
            pg_env("postgres://rud%40der:p%2Fss@db.internal:6543/dymini-panel?sslmode=require")
                .unwrap();
        assert_eq!(
            env,
            vec![
                ("PGHOST", "db.internal".to_owned()),
                ("PGPORT", "6543".to_owned()),
                ("PGUSER", "rud@der".to_owned()),
                ("PGPASSWORD", "p/ss".to_owned()),
                ("PGDATABASE", "dymini-panel".to_owned()),
                ("PGSSLMODE", "require".to_owned()),
            ]
        );
        let socket = pg_env("postgresql:///dymini-panel?host=/run/postgresql&user=me").unwrap();
        assert!(socket.contains(&("PGHOST", "/run/postgresql".to_owned())));
        assert!(socket.contains(&("PGUSER", "me".to_owned())));
        assert!(pg_env("mysql://x@y/z").is_err());
    }

    #[test]
    fn passphrases_need_twelve_characters() {
        assert!(validate_passphrase("short").is_err());
        assert!(validate_passphrase("twelve chars").is_ok());
    }

    #[test]
    fn restore_script_drops_only_the_incompatible_statements() {
        assert!(skip_restore_line(b"SET transaction_timeout = 0;\n"));
        assert!(skip_restore_line(b"  set transaction_timeout TO 0;\r\n"));
        assert!(skip_restore_line(b"\\restrict abc123\n"));
        assert!(skip_restore_line(b"\\unrestrict abc123\n"));
        assert!(!skip_restore_line(b"SET statement_timeout = 0;\n"));
        assert!(!skip_restore_line(b"SET transaction_timeout = 0;\tkept\n"));
        assert!(!skip_restore_line(
            b"INSERT INTO notes VALUES ('SET transaction_timeout = 0;');\n"
        ));
    }

    #[tokio::test]
    async fn old_server_restore_skips_transaction_timeout() {
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        if admin_url.is_empty() {
            return;
        }
        let name = format!("dymini_panel_to_{}", Uuid::new_v4().simple());
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("connect");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create database");
        let _cleanup = TempDb {
            admin: admin_url.clone(),
            name: name.clone(),
        };
        let mut url = url::Url::parse(&admin_url).unwrap();
        url.set_path(&name);
        let script = std::env::temp_dir().join(format!(
            "dymini-panel-fake-pg-restore-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \\\n  'SET transaction_timeout = 0;' \\\n  '\\restrict tok' \\\n  'CREATE TABLE probe (n int);' \\\n  'INSERT INTO probe VALUES (7);' \\\n  '\\unrestrict tok'\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env = pg_env(url.as_str()).unwrap();
        load_dump_with_psql(&script, &script, &env)
            .await
            .expect("filtered restore");
        let restored = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(url.as_str())
            .await
            .unwrap();
        let value: i32 = sqlx::query_scalar("SELECT n FROM probe")
            .fetch_one(&restored)
            .await
            .unwrap();
        assert_eq!(value, 7);
        let _ = std::fs::remove_file(&script);
    }

    #[tokio::test]
    async fn verify_storage_object_inspects_encrypted_tar_settings_sql_and_rejects_corrupt() {
        let work = WorkDir::create(&std::env::temp_dir(), "storage-verify-unit").unwrap();
        let config = Config::from_map(
            &std::collections::HashMap::from([
                (
                    "DATABASE_URL".into(),
                    "postgres://dymini-panel:dymini-panel@localhost:5432/dymini-panel".into(),
                ),
                ("DYMINI_PANEL_MASTER_KEY".into(), "ab".repeat(32)),
                (
                    "DYMINI_PANEL_DATA_DIR".into(),
                    work.path.display().to_string(),
                ),
            ]),
            |_| unreachable!(),
        )
        .unwrap();
        let to_stream = |data: Vec<u8>| -> ByteStream {
            Box::pin(futures_util::stream::once(async move {
                Ok(bytes::Bytes::from(data))
            }))
        };

        // 1. Encrypted + zstd tar archive (volume backup)
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let payload = b"hello volume backup";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, "data/hello.txt", &payload[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let sealed_tar = pipeline::collect(
            pipeline::encrypt(
                pipeline::compress(to_stream(tar_buf), Compression::Zstd, 3),
                "secret-passphrase-123",
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let expected_sha = pipeline::sha256_of(to_stream(sealed_tar.clone()))
            .await
            .unwrap()
            .0;

        // Missing passphrase rejected cleanly
        let err = verify_storage_object(
            to_stream(sealed_tar.clone()),
            "backups/vol.tar.zst.enc",
            None,
            None,
            &config,
        )
        .await
        .unwrap_err();
        assert!(classify_verify_error(&err).contains("passphrase"));

        // Wrong passphrase rejected cleanly
        let err = verify_storage_object(
            to_stream(sealed_tar.clone()),
            "backups/vol.tar.zst.enc",
            Some("wrong-passphrase-123"),
            None,
            &config,
        )
        .await
        .unwrap_err();
        assert!(classify_verify_error(&err).contains("Decryption"));

        // Checksum mismatch rejected cleanly
        let err = verify_storage_object(
            to_stream(sealed_tar.clone()),
            "backups/vol.tar.zst.enc",
            Some("secret-passphrase-123"),
            Some(&"0".repeat(64)),
            &config,
        )
        .await
        .unwrap_err();
        assert!(classify_verify_error(&err).contains("SHA-256"));

        // Valid encrypted tar passes
        let report = verify_storage_object(
            to_stream(sealed_tar.clone()),
            "backups/vol.tar.zst.enc",
            Some("secret-passphrase-123"),
            Some(&expected_sha),
            &config,
        )
        .await
        .unwrap();
        assert_eq!(report.sha256, expected_sha);
        assert!(report.encrypted);
        assert_eq!(report.compression, "zstd");
        assert_eq!(report.detected_format, "tar_archive");
        assert_eq!(report.details["entry_count"], 1);
        assert_eq!(report.details["sample_entries"], json!(["data/hello.txt"]));

        // 2. Unencrypted gzipped settings export
        let settings_bytes = serde_json::to_vec(&json!({
            "format": "dymini-panel-settings-export",
            "version": 1,
            "dymini_panel_version": "0.27.0",
            "exported_at": "2026-12-12T00:00:00Z"
        }))
        .unwrap();
        let gzipped_settings = pipeline::collect(pipeline::compress(
            to_stream(settings_bytes),
            Compression::Gzip,
            6,
        ))
        .await
        .unwrap();
        let report = verify_storage_object(
            to_stream(gzipped_settings),
            "panel/settings.json.gz",
            None,
            None,
            &config,
        )
        .await
        .unwrap();
        assert!(!report.encrypted);
        assert_eq!(report.compression, "gzip");
        assert_eq!(report.detected_format, "panel_settings");
        assert_eq!(report.details["dymini_panel_version"], "0.27.0");

        // 3. Plain SQL dump (uncompressed)
        let sql_bytes =
            b"-- PostgreSQL database cluster dump\nSET statement_timeout = 0;\n".to_vec();
        let report = verify_storage_object(to_stream(sql_bytes), "db/all.sql", None, None, &config)
            .await
            .unwrap();
        assert!(!report.encrypted);
        assert_eq!(report.compression, "none");
        assert_eq!(report.detected_format, "sql_dump");
        assert_eq!(report.details["dialect"], "postgresql");

        // 4. Truncated encrypted object fails cleanly
        let mut truncated = sealed_tar;
        truncated.truncate(truncated.len() / 2);
        let err = verify_storage_object(
            to_stream(truncated),
            "backups/vol.tar.zst.enc",
            Some("secret-passphrase-123"),
            None,
            &config,
        )
        .await
        .unwrap_err();
        assert!(classify_verify_error(&err).contains("Decryption"));
    }

    struct TempDb {
        admin: String,
        name: String,
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::process::Command::new("psql")
                .arg(&self.admin)
                .args([
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name),
                ])
                .output();
        }
    }
}
