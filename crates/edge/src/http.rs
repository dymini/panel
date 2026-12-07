//! HTTP helpers shared by the public edge and the private Cloudflare origin.

use std::borrow::Cow;

use http::header::{self, HeaderName, HeaderValue};
use http::uri::{Authority, PathAndQuery};
use http::{HeaderMap, Uri};
use smallvec::SmallVec;

pub const HEADER_KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
pub const HEADER_PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");
pub const HEADER_FORWARDED: HeaderName = HeaderName::from_static("forwarded");
pub const HEADER_X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
pub const HEADER_X_REAL_IP: HeaderName = HeaderName::from_static("x-real-ip");
pub const HEADER_X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
pub const HEADER_X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
pub const HEADER_X_FORWARDED_PORT: HeaderName = HeaderName::from_static("x-forwarded-port");
pub const HEADER_X_FORWARDED_URI: HeaderName = HeaderName::from_static("x-forwarded-uri");
pub const HEADER_X_FORWARDED_METHOD: HeaderName = HeaderName::from_static("x-forwarded-method");
pub const HEADER_X_FORWARDED_PREFIX: HeaderName = HeaderName::from_static("x-forwarded-prefix");
pub const HEADER_X_FORWARDED_SERVER: HeaderName = HeaderName::from_static("x-forwarded-server");
pub const HEADER_CF_CONNECTING_IP: HeaderName = HeaderName::from_static("cf-connecting-ip");
pub const HEADER_TRUE_CLIENT_IP: HeaderName = HeaderName::from_static("true-client-ip");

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

pub const IDENTITY_HEADER_NAMES: [HeaderName; 8] = [
    HeaderName::from_static("x-dymini-panel-access-email"),
    HeaderName::from_static("x-dymini-panel-access-user"),
    HeaderName::from_static("x-dymini-panel-access-departments"),
    HeaderName::from_static("x-dymini-panel-access-ranks"),
    HeaderName::from_static("x-rudder-access-email"),
    HeaderName::from_static("x-rudder-access-user"),
    HeaderName::from_static("x-rudder-access-departments"),
    HeaderName::from_static("x-rudder-access-ranks"),
];

pub const FORWARDED_STRIP_HEADERS: [HeaderName; 7] = [
    HEADER_FORWARDED,
    HEADER_X_FORWARDED_URI,
    HEADER_X_FORWARDED_METHOD,
    HEADER_X_FORWARDED_PREFIX,
    HEADER_X_FORWARDED_SERVER,
    HEADER_CF_CONNECTING_IP,
    HEADER_TRUE_CLIENT_IP,
];

const HOP_HEADERS: [HeaderName; 9] = [
    header::CONNECTION,
    HEADER_KEEP_ALIVE,
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    HEADER_PROXY_CONNECTION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

pub fn upstream_uri(upstream: &Authority, original: &Uri, path: &str) -> Result<Uri, http::Error> {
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

#[inline]
pub fn origin_uri(original: &Uri, path: &str) -> Result<Uri, http::Error> {
    if original.scheme().is_none() && original.authority().is_none() && original.path() == path {
        return Ok(original.clone());
    }
    let pq = match original.path_and_query() {
        Some(pq) if pq.path() == path => pq.clone(),
        _ => match original.query() {
            Some(query) => PathAndQuery::try_from(format!("{path}?{query}"))?,
            None => PathAndQuery::try_from(path)?,
        },
    };
    let mut parts = http::uri::Parts::default();
    parts.path_and_query = Some(pq);
    Uri::from_parts(parts).map_err(http::Error::from)
}

#[inline]
fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
}

#[inline]
pub fn remove_hop_headers(headers: &mut HeaderMap) {
    if headers.contains_key(header::CONNECTION) {
        let mut nominated: SmallVec<[HeaderName; 4]> = SmallVec::new();
        for token in connection_tokens(headers) {
            // Fast path: standard connection tokens are already removed below.
            if token.is_empty()
                || token.eq_ignore_ascii_case("keep-alive")
                || token.eq_ignore_ascii_case("close")
                || token.eq_ignore_ascii_case("upgrade")
            {
                continue;
            }
            if let Ok(name) = HeaderName::from_bytes(token.as_bytes()) {
                nominated.push(name);
            }
        }
        for name in nominated {
            headers.remove(name);
        }
    }
    for name in &HOP_HEADERS {
        headers.remove(name);
    }
}

#[inline]
pub fn is_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && connection_tokens(headers).any(|value| value.eq_ignore_ascii_case("upgrade"))
}

#[inline]
pub fn set_websocket_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
}

/// Extract and lowercase a valid DNS hostname from an HTTP `Host` header value
/// into a stack buffer with zero heap allocations. Rejects userinfo, paths,
/// invalid ports, IPv6 brackets, or invalid DNS labels.
pub fn parse_host_into<'a>(raw: &str, buf: &'a mut [u8; 253]) -> Option<&'a str> {
    if raw.is_empty() || raw.contains(['@', '/', '?', '#', '\\', '[']) {
        return None;
    }
    let host = match raw.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() || port.len() > 5 || port.parse::<u16>().is_err() {
                return None;
            }
            host
        }
        None => raw,
    };
    let host = host.trim_end_matches('.');
    let bytes = host.as_bytes();
    if bytes.is_empty() || bytes.len() > buf.len() {
        return None;
    }
    let mut has_dot = false;
    let mut label_len = 0usize;
    let mut prev = b'.';
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'.' {
            if label_len == 0 || label_len > 63 || prev == b'-' {
                return None;
            }
            has_dot = true;
            label_len = 0;
            buf[i] = b'.';
            prev = b'.';
        } else if b.is_ascii_alphanumeric() || b == b'-' {
            if label_len == 0 && b == b'-' {
                return None;
            }
            label_len += 1;
            if label_len > 63 {
                return None;
            }
            buf[i] = b.to_ascii_lowercase();
            prev = b;
        } else {
            return None;
        }
    }
    if !has_dot || label_len == 0 || prev == b'-' {
        return None;
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

#[derive(Debug, Clone, Copy)]
pub struct InvalidPath;

// Authorize using the same normalized path sent upstream and preserve escapes
// that backends use as data, such as space and slash in an object key.
#[inline]
pub fn normalize_path(path: &str) -> Result<Cow<'_, str>, InvalidPath> {
    let bytes = path.as_bytes();
    if bytes.first() != Some(&b'/') {
        return Err(InvalidPath);
    }
    // Single fast scan for clean paths (the 99.9% case): zero heap allocations.
    let mut has_percent = false;
    let mut needs_clean = false;
    let mut prev = 0u8;
    for &b in bytes {
        match b {
            b'\\' => return Err(InvalidPath),
            b'%' => has_percent = true,
            b'/' if prev == b'/' => needs_clean = true,
            b'.' if prev == b'/' => needs_clean = true,
            _ => {}
        }
        prev = b;
    }
    if !has_percent && !needs_clean {
        return Ok(Cow::Borrowed(path));
    }
    normalize_path_slow(path, has_percent)
}

#[cold]
fn normalize_path_slow(path: &str, has_percent: bool) -> Result<Cow<'_, str>, InvalidPath> {
    let path = if has_percent {
        let mut normalized = Vec::with_capacity(path.len());
        let mut bytes = path.as_bytes().iter().copied();
        while let Some(byte) = bytes.next() {
            if byte != b'%' {
                normalized.push(byte);
                continue;
            }
            let hi = bytes.next().ok_or(InvalidPath)?.to_ascii_uppercase();
            let lo = bytes.next().ok_or(InvalidPath)?.to_ascii_uppercase();
            let decode = |c: u8| match c {
                b'0'..=b'9' => Ok(c - b'0'),
                b'A'..=b'F' => Ok(c - b'A' + 10),
                _ => Err(InvalidPath),
            };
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

#[inline]
pub fn routing_path(path: &str) -> Option<Cow<'_, str>> {
    if memchr::memchr(b'%', path.as_bytes()).is_none() || !path.contains("%2F") {
        return Some(Cow::Borrowed(path));
    }
    // Match the same path prefixes as Traefik 3.3 even though the upstream
    // request retains the encoded slash. Reject paths where decoding it would
    // uncover dot segments or duplicate separators.
    let decoded = path.replace("%2F", "/");
    (normalize_path(&decoded).ok()?.as_ref() == decoded).then_some(Cow::Owned(decoded))
}
