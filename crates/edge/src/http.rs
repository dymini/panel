//! HTTP helpers shared by the public edge and the private Cloudflare origin.

use std::borrow::Cow;

use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::uri::{Authority, PathAndQuery};
use axum::http::{HeaderMap, Uri};

pub fn upstream_uri(
    upstream: &Authority,
    original: &Uri,
    path: &str,
) -> Result<Uri, axum::http::Error> {
    let path_and_query = match original.path_and_query() {
        Some(original) if original.path() == path => original.clone(),
        _ => match original.query() {
            Some(query) => PathAndQuery::try_from(format!("{path}?{query}"))?,
            None => PathAndQuery::try_from(path)?,
        },
    };
    Uri::builder()
        .scheme("http")
        .authority(upstream.clone())
        .path_and_query(path_and_query)
        .build()
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
}

pub fn remove_hop_headers(headers: &mut HeaderMap) {
    if headers.contains_key(header::CONNECTION) {
        let nominated: Vec<_> = connection_tokens(headers)
            .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
            .collect();
        for name in nominated {
            headers.remove(name);
        }
    }
    for name in [
        header::CONNECTION,
        HeaderName::from_static("keep-alive"),
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        HeaderName::from_static("proxy-connection"),
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
}

pub fn is_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && connection_tokens(headers).any(|value| value.eq_ignore_ascii_case("upgrade"))
}

pub fn set_websocket_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
}

#[derive(Debug, Clone, Copy)]
pub struct InvalidPath;

// Authorize using the same normalized path sent upstream and preserve escapes
// that backends use as data, such as space and slash in an object key.
pub fn normalize_path(path: &str) -> Result<Cow<'_, str>, InvalidPath> {
    if !path.starts_with('/') || path.contains('\\') {
        return Err(InvalidPath);
    }
    let path = if path.contains('%') {
        let mut normalized = Vec::with_capacity(path.len());
        let mut bytes = path.as_bytes().iter().copied();
        while let Some(byte) = bytes.next() {
            if byte != b'%' {
                normalized.push(byte);
                continue;
            }
            let hi = bytes.next().ok_or(InvalidPath)?.to_ascii_uppercase();
            let lo = bytes.next().ok_or(InvalidPath)?.to_ascii_uppercase();
            let decode = |c: u8| (c as char).to_digit(16).map(|n| n as u8).ok_or(InvalidPath);
            let value = (decode(hi)? << 4) | decode(lo)?;
            match value {
                0..=31 | 127 | b'\\' | b'%' | b';' | b'?' | b'#' => return Err(InvalidPath),
                b'.' | b'-' | b'_' | b'~' => normalized.push(value),
                value if value.is_ascii_alphanumeric() => normalized.push(value),
                _ => normalized.extend([b'%', hi, lo]),
            }
        }
        Cow::Owned(String::from_utf8(normalized).map_err(|_| InvalidPath)?)
    } else {
        Cow::Borrowed(path)
    };
    if !(path.contains("//")
        || path.contains("/./")
        || path.contains("/../")
        || path.ends_with("/.")
        || path.ends_with("/.."))
    {
        return Ok(path);
    }
    let trailing = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut cleaned = String::with_capacity(path.len());
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => cleaned.truncate(cleaned.rfind('/').unwrap_or(0)),
            segment => {
                cleaned.push('/');
                cleaned.push_str(segment);
            }
        }
    }
    if trailing || cleaned.is_empty() {
        cleaned.push('/');
    }
    Ok(Cow::Owned(cleaned))
}

pub fn routing_path(path: &str) -> Option<Cow<'_, str>> {
    if !path.contains("%2F") {
        return Some(Cow::Borrowed(path));
    }
    // Match the same path prefixes as Traefik 3.3 even though the upstream
    // request retains the encoded slash. Reject paths where decoding it would
    // uncover dot segments or duplicate separators.
    let decoded = path.replace("%2F", "/");
    (normalize_path(&decoded).ok()?.as_ref() == decoded).then_some(Cow::Owned(decoded))
}

pub const IDENTITY_HEADERS: [&str; 8] = [
    "x-dymini-panel-access-email",
    "x-dymini-panel-access-user",
    "x-dymini-panel-access-departments",
    "x-dymini-panel-access-ranks",
    "x-rudder-access-email",
    "x-rudder-access-user",
    "x-rudder-access-departments",
    "x-rudder-access-ranks",
];
