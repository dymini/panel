//! Non-blocking, batched, zero-serde JSON access logger for Dymini Edge.
//!
//! Emits the exact JSON schema expected by `dymini-panel-server`'s log collector
//! (`RequestHost`, `RequestPath`, `RequestMethod`, `ClientHost`,
//! `DownstreamStatus`, `Duration`) on a dedicated background writer thread with
//! a 64 KiB `BufWriter<Stdout>`, preventing stdout mutex contention or Docker
//! log pipe backpressure from stalling Tokio proxy workers.

use std::io::{self, BufWriter, Write};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use http::Method;

const CHANNEL_CAPACITY: usize = 32_768;
const WRITER_BUF_BYTES: usize = 64 * 1024;
const FLUSH_INTERVAL: Duration = Duration::from_millis(25);
const FLUSH_THRESHOLD: usize = 48 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessLogMode {
    All,
    Errors,
    Sample(u32),
    Off,
}

impl AccessLogMode {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("all") {
            return Ok(Self::All);
        }
        if value.eq_ignore_ascii_case("errors") {
            return Ok(Self::Errors);
        }
        if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("none") {
            return Ok(Self::Off);
        }
        if let Some(rate) = value
            .strip_prefix("sample:")
            .or_else(|| value.strip_prefix("sample="))
        {
            let n: u32 = rate
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid access-log sample rate '{rate}'"))?;
            anyhow::ensure!(n >= 1, "access-log sample rate must be >= 1");
            return Ok(Self::Sample(n));
        }
        anyhow::bail!(
            "invalid --access-log value '{value}' (expected all, errors, sample:N, or off)"
        )
    }
}

pub struct AccessRecord {
    pub host: Arc<str>,
    pub path: Box<str>,
    pub method: Method,
    pub client_ip: IpAddr,
    pub status: u16,
    pub duration_ns: u64,
}

pub struct AccessLogger {
    mode: AccessLogMode,
    tx: Option<Sender<AccessRecord>>,
    sample_counter: AtomicU64,
    dropped: AtomicU64,
    worker: parking_lot::Mutex<Option<JoinHandle<()>>>,
}

impl AccessLogger {
    pub fn new(mode: AccessLogMode) -> Self {
        if mode == AccessLogMode::Off {
            return Self {
                mode,
                tx: None,
                sample_counter: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                worker: parking_lot::Mutex::new(None),
            };
        }
        let (tx, rx) = crossbeam_channel::bounded(CHANNEL_CAPACITY);
        let handle = std::thread::Builder::new()
            .name("edge-access-log".into())
            .spawn(move || writer_loop(rx))
            .ok();
        Self {
            mode,
            tx: Some(tx),
            sample_counter: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            worker: parking_lot::Mutex::new(handle),
        }
    }

    #[cfg(test)]
    pub fn disabled() -> Self {
        Self::new(AccessLogMode::Off)
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.mode != AccessLogMode::Off
    }

    #[inline]
    pub fn should_log(&self, status: u16) -> bool {
        match self.mode {
            AccessLogMode::Off => false,
            AccessLogMode::All => true,
            AccessLogMode::Errors => status >= 400,
            AccessLogMode::Sample(1) => true,
            AccessLogMode::Sample(n) => {
                status >= 400
                    || self
                        .sample_counter
                        .fetch_add(1, Ordering::Relaxed)
                        .is_multiple_of(u64::from(n))
            }
        }
    }

    #[inline]
    pub fn record(&self, entry: AccessRecord) {
        if let Some(tx) = &self.tx {
            if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = tx.try_send(entry) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn shutdown(&self) {
        let dropped = self.dropped();
        if dropped > 0 {
            tracing::warn!(dropped, "dropped access log records under backpressure");
        }
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle;
        }
    }
}

fn writer_loop(rx: Receiver<AccessRecord>) {
    // Acquire stdout lock only on batched flushes (every 48 KiB or 25 ms),
    // never across blocking channel waits, so operational tracing logs never stall.
    let mut writer = BufWriter::with_capacity(WRITER_BUF_BYTES, io::stdout());
    let mut line = Vec::with_capacity(512);
    let mut ts_cache = TimestampCache::default();
    let mut buffered = 0usize;

    loop {
        match rx.recv_timeout(FLUSH_INTERVAL) {
            Ok(first) => {
                format_record(&mut line, &mut ts_cache, &first);
                let _ = writer.write_all(&line);
                buffered += line.len();
                // Drain available queued entries in a batch without blocking.
                while buffered < FLUSH_THRESHOLD {
                    match rx.try_recv() {
                        Ok(next) => {
                            format_record(&mut line, &mut ts_cache, &next);
                            let _ = writer.write_all(&line);
                            buffered += line.len();
                        }
                        Err(_) => break,
                    }
                }
                if buffered >= FLUSH_THRESHOLD {
                    let _ = writer.flush();
                    buffered = 0;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if buffered > 0 {
                    let _ = writer.flush();
                    buffered = 0;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                if buffered > 0 {
                    let _ = writer.flush();
                }
                break;
            }
        }
    }
}

#[derive(Default)]
struct TimestampCache {
    last_sec: u64,
    formatted: [u8; 20], // "YYYY-MM-DDTHH:MM:SSZ"
}

impl TimestampCache {
    fn current(&mut self) -> &[u8] {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if secs != self.last_sec || self.formatted[0] == 0 {
            self.last_sec = secs;
            format_rfc3339_utc(secs, &mut self.formatted);
        }
        &self.formatted
    }
}

/// Howard Hinnant's civil-from-days algorithm: zero allocations, UTC RFC3339.
fn format_rfc3339_utc(unix_secs: u64, out: &mut [u8; 20]) {
    let days = (unix_secs / 86_400) as i64;
    let rem = (unix_secs % 86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)).clamp(0, 9999) as u32;

    out[0] = b'0' + ((year / 1000) % 10) as u8;
    out[1] = b'0' + ((year / 100) % 10) as u8;
    out[2] = b'0' + ((year / 10) % 10) as u8;
    out[3] = b'0' + (year % 10) as u8;
    out[4] = b'-';
    out[5] = b'0' + (m / 10) as u8;
    out[6] = b'0' + (m % 10) as u8;
    out[7] = b'-';
    out[8] = b'0' + (d / 10) as u8;
    out[9] = b'0' + (d % 10) as u8;
    out[10] = b'T';
    out[11] = b'0' + (hour / 10) as u8;
    out[12] = b'0' + (hour % 10) as u8;
    out[13] = b':';
    out[14] = b'0' + (min / 10) as u8;
    out[15] = b'0' + (min % 10) as u8;
    out[16] = b':';
    out[17] = b'0' + (sec / 10) as u8;
    out[18] = b'0' + (sec % 10) as u8;
    out[19] = b'Z';
}

fn format_record(buf: &mut Vec<u8>, ts_cache: &mut TimestampCache, entry: &AccessRecord) {
    buf.clear();
    let mut num = itoa::Buffer::new();
    buf.extend_from_slice(br#"{"timestamp":""#);
    buf.extend_from_slice(ts_cache.current());
    buf.extend_from_slice(br#"","level":"INFO","target":"edge_access","RequestHost":""#);
    write_json_escaped(buf, &entry.host);
    buf.extend_from_slice(br#"","RequestPath":""#);
    write_json_escaped(buf, &entry.path);
    buf.extend_from_slice(br#"","RequestMethod":""#);
    write_json_escaped(buf, entry.method.as_str());
    buf.extend_from_slice(br#"","ClientHost":""#);
    let _ = write!(buf, "{}", entry.client_ip);
    buf.extend_from_slice(br#"","DownstreamStatus":"#);
    buf.extend_from_slice(num.format(entry.status).as_bytes());
    buf.extend_from_slice(br#","Duration":"#);
    buf.extend_from_slice(num.format(entry.duration_ns).as_bytes());
    buf.extend_from_slice(b"}\n");
}

fn write_json_escaped(out: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escaped: Option<&[u8]> = match b {
            b'"' => Some(br#"\""#),
            b'\\' => Some(br#"\\"#),
            b'\n' => Some(br#"\n"#),
            b'\r' => Some(br#"\r"#),
            b'\t' => Some(br#"\t"#),
            0..=0x1f => {
                if i > start {
                    out.extend_from_slice(&bytes[start..i]);
                }
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(b >> 4) as usize],
                    HEX[(b & 0x0f) as usize],
                ]);
                start = i + 1;
                continue;
            }
            _ => None,
        };
        if let Some(esc) = escaped {
            if i > start {
                out.extend_from_slice(&bytes[start..i]);
            }
            out.extend_from_slice(esc);
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_valid_json_matching_collector_schema() {
        let mut buf = Vec::new();
        let mut ts = TimestampCache::default();
        format_record(
            &mut buf,
            &mut ts,
            &AccessRecord {
                host: Arc::from("app.example.com"),
                path: "/hello\"world\n".into(),
                method: Method::GET,
                client_ip: "203.0.113.8".parse().unwrap(),
                status: 200,
                duration_ns: 1_234_567,
            },
        );
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["target"], "edge_access");
        assert_eq!(parsed["RequestHost"], "app.example.com");
        assert_eq!(parsed["RequestPath"], "/hello\"world\n");
        assert_eq!(parsed["RequestMethod"], "GET");
        assert_eq!(parsed["ClientHost"], "203.0.113.8");
        assert_eq!(parsed["DownstreamStatus"], 200);
        assert_eq!(parsed["Duration"], 1_234_567);
    }

    #[test]
    fn rfc3339_epoch_and_known_date() {
        let mut out = [0u8; 20];
        format_rfc3339_utc(0, &mut out);
        assert_eq!(&out, b"1970-01-01T00:00:00Z");
        format_rfc3339_utc(1_765_000_000, &mut out);
        assert_eq!(&out, b"2025-12-06T05:46:40Z");
    }
}
