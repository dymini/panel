//! Transfer a Panel image archive as one OCI upload blob.
use super::{apply_cf_access_headers, Api};
use anyhow::{bail, ensure, Context, Result};
use bytes::Bytes;
use reqwest::{header, Method, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path, sync::atomic::Ordering, time::Duration};
use tokio::io::AsyncReadExt;
use url::Url;

pub(super) fn chunk_bytes(mb: &str) -> Result<u64> {
    let size = mb
        .parse::<u64>()
        .ok()
        .filter(|n| (1..=95).contains(n))
        .context("--chunk-size-mb must be an integer from 1 to 95")?;
    Ok(size * 1_000_000)
}

pub(super) fn chunk_range(start: u64, total: u64, chunk_bytes: u64) -> String {
    format!("{start}-{}", start + (total - start).min(chunk_bytes) - 1)
}

fn request(api: &Api, method: Method, url: &Url) -> reqwest::RequestBuilder {
    apply_cf_access_headers(
        api.http
            .request(method, url.clone())
            .bearer_auth(&api.token),
    )
}

fn location(api: &Api, resp: &Response) -> Result<Url> {
    let path = resp
        .headers()
        .get(header::LOCATION)
        .context("missing upload Location")?
        .to_str()?;
    let mut next = resp.url().join(path)?;
    ensure!(
        next.origin() == Url::parse(&api.base)?.origin(),
        "refusing cross-origin upload Location"
    );
    if api.use_mcp_prefix.load(Ordering::Relaxed) && next.path().starts_with("/v2/") {
        next.set_path(&format!("/mcp{}", next.path()));
    }
    Ok(next)
}

fn offset(resp: &Response) -> Result<Option<u64>> {
    let headers = resp.headers();
    if let Some(value) = headers.get("Upload-Offset") {
        return Ok(Some(value.to_str()?.parse()?));
    }
    let Some(range) = headers.get(header::RANGE) else {
        return Ok(None);
    };
    let range = range.to_str()?;
    let end = range
        .strip_prefix("bytes=")
        .unwrap_or(range)
        .strip_prefix("0-")
        .context("invalid upload Range")?
        .parse::<u64>()?;
    Ok(Some(end.checked_add(1).context("upload Range overflow")?))
}

async fn patch(api: &Api, url: &mut Url, start: u64, data: Bytes) -> Result<()> {
    let end = start + data.len() as u64;
    let mut pos = start;
    for attempt in 0..=3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 << (attempt - 1))).await;
            // A dropped response can mean the server already stored some or all bytes.
            if let Ok(status) = request(api, Method::GET, url).send().await {
                if status.status().is_success() {
                    if status.headers().contains_key(header::LOCATION) {
                        *url = location(api, &status)?;
                    }
                    if let Some(received) = offset(&status)? {
                        ensure!(
                            (pos..=end).contains(&received),
                            "unexpected upload offset {received}, expected {pos}..={end}"
                        );
                        pos = received;
                        if pos == end {
                            return Ok(());
                        }
                    }
                }
            }
        }
        let result = request(api, Method::PATCH, url)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_RANGE, chunk_range(pos, end, end - pos))
            .header(header::CONTENT_LENGTH, end - pos)
            .body(data.slice((pos - start) as usize..))
            .send()
            .await;
        let resp = match result {
            Ok(r) if r.status().is_server_error() && attempt < 3 => continue,
            Err(_) if attempt < 3 => continue,
            other => other?,
        };
        if !resp.status().is_success() {
            bail!(
                "PATCH {}: {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        *url = location(api, &resp)?;
        if let Some(received) = offset(&resp)? {
            ensure!(
                received == end,
                "server acknowledged {received} bytes, expected {end}"
            );
        }
        return Ok(());
    }
    unreachable!()
}

pub(super) async fn push(
    api: &Api,
    id: &str,
    query: &[(&str, String)],
    archive: &Path,
    chunk_bytes: u64,
    out: &mut (dyn Write + Send),
) -> Result<Value> {
    let mut file = tokio::fs::File::open(archive).await?;
    let total = file.metadata().await?.len();
    if total <= chunk_bytes {
        return api
            .post_stream(
                &format!("/api/v1/services/{id}/images"),
                query,
                archive,
                out,
            )
            .await;
    }
    let expected = query
        .iter()
        .find(|(key, _)| *key == "expected_sha256")
        .context("missing expected SHA-256")?
        .1
        .as_str();
    let prefix = if api.use_mcp_prefix.load(Ordering::Relaxed) {
        "/mcp"
    } else {
        ""
    };
    let endpoint = api.url(&format!("{prefix}/v2/{id}/blobs/uploads/"), query)?;
    let opened = request(api, Method::POST, &endpoint)
        .header(header::CONTENT_LENGTH, 0)
        .send()
        .await?;
    ensure!(
        opened.status().is_success(),
        "open upload session failed ({}), check Panel version",
        opened.status()
    );
    let mut url =
        location(api, &opened).context("open upload session (update Panel for chunked uploads)")?;
    let mut hash = Sha256::new();
    let count = total.div_ceil(chunk_bytes);
    for i in 0..count {
        let start = i * chunk_bytes;
        let size = (total - start).min(chunk_bytes);
        let mut data = vec![0; size as usize];
        let part = format!("chunk {}/{count}", i + 1);
        file.read_exact(&mut data)
            .await
            .with_context(|| part.clone())?;
        hash.update(&data);
        patch(api, &mut url, start, data.into())
            .await
            .with_context(|| part.clone())?;
        writeln!(
            out,
            "==> Uploaded {part} ({} / {total} bytes)",
            start + size
        )?;
        out.flush()?;
    }
    let digest = hex::encode(hash.finalize());
    ensure!(
        digest == expected,
        "SHA-256 mismatch after chunk {count}/{count}: expected {expected}, got {digest}"
    );
    url.query_pairs_mut()
        .append_pair("digest", &format!("sha256:{digest}"));
    let resp = request(api, Method::PUT, &url)
        .header(header::CONTENT_LENGTH, 0)
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!(
            "finalize upload {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(resp.json().await?)
}
