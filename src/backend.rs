use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const READ_TIMEOUT: Duration = Duration::from_millis(300);

/// Parsed performance snapshot from a local Basalt/Strata backend.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct BackendMetrics {
    /// Decode speed in tokens/sec (live while generating, else last completed request).
    pub(crate) decode_tok_s: Option<f64>,
    /// Last completed request prefill speed in tokens/sec.
    pub(crate) prefill_tok_s: Option<f64>,
    /// Cumulative prompt cache reuse percentage (0.0..=100.0).
    pub(crate) cache_pct: Option<f64>,
    /// True when the backend is actively generating/prefilling right now.
    pub(crate) active: bool,
}

/// Parse an `http://host:port` (or `http://host`) base URL into `(host, port)`.
/// Returns `None` for HTTPS or invalid URLs so Anthropic cloud endpoints are never probed.
fn parse_http_host_port(base_url: &str) -> Option<(String, u16)> {
    let rest = base_url.trim().strip_prefix("http://")?;
    let authority = rest.split('/').next()?.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        let port = port_str.parse::<u16>().ok()?;
        Some((host.to_string(), port))
    } else {
        Some((authority.to_string(), 80))
    }
}

/// Extract session-scoped metrics from a Basalt `/api/state/stream` JSON `data:` payload.
///
/// Only requests whose Unix `time` is at or after `session_start_ts - 5.0` are included.
/// When `session_start_ts` is `None` (or no requests match and the backend is idle), returns `None`
/// so a brand-new session does not display stale metrics from earlier sessions.
pub(crate) fn parse_basalt_state(json_str: &str, session_start_ts: Option<f64>) -> Option<BackendMetrics> {
    let v: Value = serde_json::from_str(json_str).ok()?;
    let mut m = BackendMetrics::default();

    if let Some(live) = v.get("live") {
        let state = live.get("state").and_then(|s| s.as_str()).unwrap_or("idle");
        m.active = state != "idle";
        if m.active {
            m.decode_tok_s = live.get("tok_s").and_then(|x| x.as_f64()).filter(|&x| x > 0.0);
            m.prefill_tok_s = live
                .get("prefill_tok_s_mean")
                .and_then(|x| x.as_f64())
                .filter(|&x| x > 0.0);
        }
    }

    if let Some(start_ts) = session_start_ts {
        let cutoff = start_ts - 5.0;
        if let Some(reqs) = v.get("requests").and_then(|r| r.as_array()) {
            let mut sum_prompt = 0.0;
            let mut sum_reused = 0.0;
            for req in reqs {
                let ts = match req.get("time").and_then(|x| x.as_f64()) {
                    Some(t) if t >= cutoff => t,
                    _ => continue,
                };
                let _ = ts;
                if m.decode_tok_s.is_none() {
                    m.decode_tok_s = req.get("decode_tok_s").and_then(|x| x.as_f64()).filter(|&x| x > 0.0);
                }
                if m.prefill_tok_s.is_none() {
                    let pt = req.get("prompt_tokens").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    let pm = req.get("prompt_ms").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    if pt > 0.0 && pm > 0.0 {
                        m.prefill_tok_s = Some(pt / (pm / 1000.0));
                    }
                }
                sum_prompt += req.get("prompt_tokens").and_then(|x| x.as_f64()).unwrap_or(0.0);
                sum_reused += req.get("reused").and_then(|x| x.as_f64()).unwrap_or(0.0);
            }
            if sum_prompt > 0.0 {
                m.cache_pct = Some((sum_reused / sum_prompt * 100.0).clamp(0.0, 100.0));
            }
        }
    }

    if m.decode_tok_s.is_some() || m.prefill_tok_s.is_some() || m.cache_pct.is_some() {
        Some(m)
    } else {
        None
    }
}

/// Probe a local Basalt backend's `/api/state/stream` SSE endpoint and return the first snapshot.
/// Gracefully returns `None` on timeout, 404 (e.g., Strata), auth failure, or non-HTTP URL.
pub(crate) fn fetch_metrics(base_url: &str, token: Option<&str>, session_start_ts: Option<f64>) -> Option<BackendMetrics> {
    let (host, port) = parse_http_host_port(base_url)?;
    let addr = (host.as_str(), port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).ok()?;
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECT_TIMEOUT));

    let auth_header = match token.filter(|t| !t.is_empty()) {
        Some(t) => format!("Authorization: Bearer {}\r\n", t),
        None => String::new(),
    };
    let req = format!(
        "GET /api/state/stream HTTP/1.1\r\nHost: {}:{}\r\n{}Connection: close\r\n\r\n",
        host, port, auth_header
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).ok()?;
    if !status_line.contains(" 200 ") {
        return None;
    }

    // Read headers until blank line, then inspect the first SSE data line.
    let mut line = String::new();
    let mut in_body = false;
    for _ in 0..64 {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if !in_body {
            if trimmed.is_empty() {
                in_body = true;
            }
            continue;
        }
        if let Some(payload) = trimmed.strip_prefix("data:") {
            return parse_basalt_state(payload.trim(), session_start_ts);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_http_host_port() {
        assert_eq!(parse_http_host_port("http://192.168.122.1:51847"), Some(("192.168.122.1".into(), 51847)));
        assert_eq!(parse_http_host_port("http://192.168.122.1:51847/"), Some(("192.168.122.1".into(), 51847)));
        assert_eq!(parse_http_host_port("http://localhost"), Some(("localhost".into(), 80)));
        assert_eq!(parse_http_host_port("https://api.anthropic.com"), None);
    }

    #[test]
    fn test_parse_basalt_state_filters_to_session() {
        let sample = r#"{
            "live": {"state": "idle", "tok_s": null, "prefill_tok_s_mean": null},
            "requests": [
                {"time": 1020.0, "prompt_tokens": 20000, "reused": 18000, "prompt_ms": 10000.0, "decode_tok_s": 160.4},
                {"time": 900.0, "prompt_tokens": 50000, "reused": 0, "prompt_ms": 20000.0, "decode_tok_s": 80.0}
            ],
            "totals": {"prompt": 22635126, "reused": 22090033}
        }"#;
        // Brand-new session started after the last request -> None (no stale metrics)
        assert_eq!(parse_basalt_state(sample, Some(1050.0)), None);
        // No session start timestamp -> None when idle
        assert_eq!(parse_basalt_state(sample, None), None);
        // Session started at 1000.0 -> includes only the t=1020.0 request (90% cache, 160.4 t/s)
        let m = parse_basalt_state(sample, Some(1000.0)).unwrap();
        assert!(!m.active);
        assert_eq!(m.decode_tok_s, Some(160.4));
        assert!((m.prefill_tok_s.unwrap() - 2000.0).abs() < 1.0);
        assert!((m.cache_pct.unwrap() - 90.0).abs() < 0.1);
    }
}
