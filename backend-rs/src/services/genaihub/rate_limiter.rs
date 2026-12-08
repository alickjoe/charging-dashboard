//! GenAI Hub AI Gateway v2 quota handling: tier limits, 429 wait-time parsing,
//! a per-identity sliding-window pacer and the per-query wait budget
//! (docs/specs/genaihub-quota-429.en.md §4.1–§4.2).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use regex::Regex;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::util::pyval::{py_str, py_truthy};

/// Retries per LLM call after a 429.
pub const MAX_RETRIES: u32 = 3;
/// Total seconds a single query may spend waiting (429 waits + pacing).
pub const QUERY_WAIT_BUDGET_SEC: f64 = 60.0;
/// A single wait longer than this is never attempted.
pub const MAX_SINGLE_WAIT_SEC: f64 = 60.0;
/// Pace at this share of the tier limits (room for other clients of the same account).
const HEADROOM: f64 = 0.9;
const WINDOW: Duration = Duration::from_secs(60);

pub const DEFAULT_TIER: &str = "DEFAULT";
/// `(name, rpm, tpm)` from the gateway's quota page.
pub const TIERS: [(&str, u64, u64); 6] = [
    ("DEFAULT", 100, 25_000),
    ("TIER_1", 200, 50_000),
    ("TIER_2", 300, 100_000),
    ("TIER_3", 500, 200_000),
    ("TIER_4", 500, 200_000),
    ("TIER_5", 500, 200_000),
];
/// Values accepted for `llm_configs.genaihub_tier`.
pub const TIER_VALUES: [&str; 7] = ["DEFAULT", "TIER_1", "TIER_2", "TIER_3", "TIER_4", "TIER_5", "OFF"];

/// Effective tier name of a config (`NULL`/unknown → `DEFAULT`).
pub fn tier_name(cfg: &Map<String, Value>) -> &'static str {
    let raw = match cfg.get("genaihub_tier") {
        Some(v) if py_truthy(v) => py_str(v).to_uppercase(),
        _ => return DEFAULT_TIER,
    };
    TIER_VALUES.iter().copied().find(|t| *t == raw).unwrap_or(DEFAULT_TIER)
}

/// `(name, rpm, tpm)` of the config's tier; `None` when pacing is off.
pub fn tier_limits(cfg: &Map<String, Value>) -> Option<(&'static str, u64, u64)> {
    let name = tier_name(cfg);
    TIERS.iter().copied().find(|(n, _, _)| *n == name)
}

// ─── 429 parsing ─────────────────────────────────────────────────────

/// `"33"`, `"1.5s"`, `"500ms"`, `"1m2s"`, `"1h"` → seconds.
pub fn parse_duration_secs(text: &str) -> Option<f64> {
    let t = text.trim().to_lowercase();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = t.parse::<f64>() {
        return (v >= 0.0).then_some(v);
    }
    static UNIT_RE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)(ms|h|m|s)").unwrap());
    let mut total = 0.0;
    let mut consumed = 0;
    for c in UNIT_RE.captures_iter(&t) {
        let v: f64 = c[1].parse().ok()?;
        total += match &c[2] {
            "ms" => v / 1000.0,
            "h" => v * 3600.0,
            "m" => v * 60.0,
            _ => v,
        };
        consumed += c[0].len();
    }
    (consumed == t.len()).then_some(total)
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty())
}

/// Wait suggested by response headers: `(seconds, header name)`.
pub fn wait_from_headers(h: &HeaderMap) -> Option<(f64, &'static str)> {
    if let Some(ms) = header(h, "retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return Some((ms / 1000.0, "retry-after-ms"));
    }
    if let Some(v) = header(h, "retry-after") {
        if let Ok(s) = v.parse::<f64>() {
            return Some((s, "retry-after"));
        }
        if let Ok(at) = chrono::DateTime::parse_from_rfc2822(v) {
            let secs = (at.timestamp_millis() - chrono::Utc::now().timestamp_millis()) as f64 / 1000.0;
            return Some((secs.max(0.0), "retry-after"));
        }
    }
    let resets: Vec<f64> = ["x-ratelimit-reset-tokens", "x-ratelimit-reset-requests"]
        .iter()
        .filter_map(|n| header(h, n).and_then(parse_duration_secs))
        .collect();
    resets.into_iter().reduce(f64::max).map(|s| (s, "x-ratelimit-reset"))
}

/// `"... Try again in 33 seconds."` → 33.
pub fn wait_from_body(text: &str) -> Option<f64> {
    static RE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?i)try again in (\d+(?:\.\d+)?) ?seconds?").unwrap());
    RE.captures(text).and_then(|c| c[1].parse().ok())
}

/// Fallback exponential backoff for retry `attempt` (1-based): 5, 10, 20 s.
pub fn backoff_secs(attempt: u32) -> f64 {
    5.0 * 2f64.powi(attempt.saturating_sub(1).min(4) as i32)
}

/// The monthly allowance is gone — waiting cannot help.
pub fn is_monthly_exhausted(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("month")
}

pub fn request_id(h: &HeaderMap) -> Option<String> {
    ["x-request-id", "apim-request-id", "x-ms-request-id", "x-correlation-id"]
        .iter()
        .find_map(|n| header(h, n).map(str::to_string))
}

/// `name=value` pairs of every `x-ratelimit-remaining-*` header.
pub fn ratelimit_remaining(h: &HeaderMap) -> String {
    let mut parts: Vec<String> = h
        .iter()
        .filter(|(k, _)| k.as_str().starts_with("x-ratelimit-remaining"))
        .map(|(k, v)| format!("{}={}", k.as_str(), v.to_str().unwrap_or("?")))
        .collect();
    parts.sort();
    parts.join(",")
}

// ─── token estimate ──────────────────────────────────────────────────

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
        | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// Rough token count of a serialized request: CJK chars count 1 each, other
/// chars 1 per 4, plus a completion reserve of `min(max_tokens, 1024)`.
pub fn estimate_tokens(payload_text: &str, max_tokens: u64) -> u64 {
    let (mut cjk, mut other) = (0u64, 0u64);
    for c in payload_text.chars() {
        if is_cjk(c) { cjk += 1 } else { other += 1 }
    }
    cjk + other.div_ceil(4) + max_tokens.min(1024)
}

/// Rough token count of streamed output text.
pub fn estimate_text_tokens(text: &str) -> u64 {
    estimate_tokens(text, 0)
}

// ─── pacing ──────────────────────────────────────────────────────────

struct Entry {
    at: Instant,
    tokens: u64,
    id: u64,
}

/// A pacing record that can later be corrected with the actual usage.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub key: String,
    pub id: u64,
    /// Prompt share of the estimate (set by the caller; used when no `usage` is returned).
    pub prompt: u64,
}

/// Process-wide sliding-window pacer keyed by quota identity.
#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<HashMap<String, VecDeque<Entry>>>,
    next_id: AtomicU64,
}

impl RateLimiter {
    fn record(&self, q: &mut VecDeque<Entry>, key: &str, tokens: u64, now: Instant) -> Reservation {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        q.push_back(Entry { at: now, tokens, id });
        Reservation { key: key.to_string(), id, prompt: tokens }
    }

    /// Admit a request of `tokens`, or return how long to wait first. A request
    /// larger than the whole window is admitted once the window is empty.
    pub fn try_acquire(&self, key: &str, rpm: u64, tpm: u64, tokens: u64, now: Instant) -> Result<Reservation, Duration> {
        let rpm_lim = ((rpm as f64) * HEADROOM).floor().max(1.0) as usize;
        let tpm_lim = ((tpm as f64) * HEADROOM).floor() as u64;
        let mut windows = self.windows.lock().unwrap();
        let q = windows.entry(key.to_string()).or_default();
        while q.front().is_some_and(|e| now.duration_since(e.at) >= WINDOW) {
            q.pop_front();
        }
        let fits = |len: usize, sum: u64| len == 0 || (len < rpm_lim && sum + tokens <= tpm_lim);
        let mut sum: u64 = q.iter().map(|e| e.tokens).sum();
        if fits(q.len(), sum) {
            return Ok(self.record(q, key, tokens, now));
        }
        for (i, e) in q.iter().enumerate() {
            sum -= e.tokens;
            if fits(q.len() - i - 1, sum) {
                return Err((e.at + WINDOW).saturating_duration_since(now));
            }
        }
        unreachable!("an empty window always fits")
    }

    /// Record a request without checking the limits (wait budget exhausted).
    pub fn force(&self, key: &str, tokens: u64, now: Instant) -> Reservation {
        let mut windows = self.windows.lock().unwrap();
        let q = windows.entry(key.to_string()).or_default();
        self.record(q, key, tokens, now)
    }

    /// Replace a reservation's estimate with the actual token count.
    pub fn settle(&self, r: &Reservation, actual: u64) {
        let mut windows = self.windows.lock().unwrap();
        if let Some(e) = windows.get_mut(&r.key).and_then(|q| q.iter_mut().find(|e| e.id == r.id)) {
            e.tokens = actual;
        }
    }
}

// ─── per-query context ───────────────────────────────────────────────

/// A wait announced to the UI before it starts.
#[derive(Debug, Clone)]
pub struct WaitInfo {
    pub attempt: u32,
    pub max_attempts: u32,
    pub wait_sec: u64,
    /// `"429"` or `"pacing"`.
    pub reason: &'static str,
}

/// Wait budget shared by every LLM call of one query.
pub struct QuotaCtx {
    pub remaining_sec: f64,
    pub waited_sec: f64,
    pub progress: Option<UnboundedSender<WaitInfo>>,
    /// Real sleep = nominal wait × scale (tests use 0).
    pub sleep_scale: f64,
}

impl Default for QuotaCtx {
    fn default() -> Self {
        Self::new(None)
    }
}

impl QuotaCtx {
    pub fn new(progress: Option<UnboundedSender<WaitInfo>>) -> Self {
        Self { remaining_sec: QUERY_WAIT_BUDGET_SEC, waited_sec: 0.0, progress, sleep_scale: 1.0 }
    }

    /// Announce and perform a wait, charging it to the budget.
    pub async fn wait(&mut self, secs: f64, info: WaitInfo) {
        if let Some(tx) = &self.progress {
            let _ = tx.send(info);
        }
        self.remaining_sec = (self.remaining_sec - secs).max(0.0);
        self.waited_sec += secs;
        let real = secs * self.sleep_scale;
        if real > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(real)).await;
        }
    }
}

/// Why a 429 was finally returned to the caller.
#[derive(Debug, Clone, Default)]
pub struct QuotaFailure {
    pub retries: u32,
    pub waited_sec: f64,
    pub request_id: Option<String>,
    pub monthly: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use serde_json::json;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_secs("33"), Some(33.0));
        assert_eq!(parse_duration_secs("1.5s"), Some(1.5));
        assert_eq!(parse_duration_secs("500ms"), Some(0.5));
        assert_eq!(parse_duration_secs("1m2s"), Some(62.0));
        assert_eq!(parse_duration_secs("soon"), None);
        assert_eq!(parse_duration_secs("2x"), None);
    }

    #[test]
    fn header_precedence() {
        assert_eq!(wait_from_headers(&headers(&[("retry-after-ms", "1500"), ("retry-after", "9")])), Some((1.5, "retry-after-ms")));
        assert_eq!(wait_from_headers(&headers(&[("retry-after", "9")])), Some((9.0, "retry-after")));
        let date = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        let (s, _) = wait_from_headers(&headers(&[("retry-after", &date)])).unwrap();
        assert!((28.0..=31.0).contains(&s));
        assert_eq!(
            wait_from_headers(&headers(&[("x-ratelimit-reset-tokens", "1m2s"), ("x-ratelimit-reset-requests", "500ms")])),
            Some((62.0, "x-ratelimit-reset"))
        );
        assert_eq!(wait_from_headers(&HeaderMap::new()), None);
    }

    #[test]
    fn body_and_misc() {
        assert_eq!(wait_from_body("Token limit is exceeded. Try again in 33 seconds."), Some(33.0));
        assert_eq!(wait_from_body("try again in 1 second"), Some(1.0));
        assert_eq!(wait_from_body("nope"), None);
        assert_eq!((backoff_secs(1), backoff_secs(2), backoff_secs(3)), (5.0, 10.0, 20.0));
        assert!(is_monthly_exhausted("Monthly token quota exceeded"));
        assert!(!is_monthly_exhausted("Token limit is exceeded"));
        let h = headers(&[("apim-request-id", "abc"), ("x-ratelimit-remaining-tokens", "0")]);
        assert_eq!(request_id(&h).as_deref(), Some("abc"));
        assert_eq!(ratelimit_remaining(&h), "x-ratelimit-remaining-tokens=0");
    }

    #[test]
    fn tiers() {
        let c = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(tier_limits(&c(json!({}))), Some(("DEFAULT", 100, 25_000)));
        assert_eq!(tier_limits(&c(json!({"genaihub_tier": "tier_2"}))), Some(("TIER_2", 300, 100_000)));
        assert_eq!(tier_limits(&c(json!({"genaihub_tier": "OFF"}))), None);
        assert_eq!(tier_name(&c(json!({"genaihub_tier": "bogus"}))), "DEFAULT");
    }

    #[test]
    fn estimate() {
        assert_eq!(estimate_tokens("abcdefgh", 0), 2);
        assert_eq!(estimate_tokens("中文ab", 4096), 2 + 1 + 1024);
    }

    #[test]
    fn limiter_waits_for_window() {
        let l = RateLimiter::default();
        let t0 = Instant::now();
        // DEFAULT: 90% of 25k = 22,500 tokens.
        let r = l.try_acquire("k", 100, 25_000, 15_000, t0).unwrap();
        let wait = l.try_acquire("k", 100, 25_000, 10_000, t0 + Duration::from_secs(10)).unwrap_err();
        assert_eq!(wait, Duration::from_secs(50));
        // Another identity is not affected.
        assert!(l.try_acquire("other", 100, 25_000, 10_000, t0).is_ok());
        // Settling the first request lower frees room.
        l.settle(&r, 5_000);
        assert!(l.try_acquire("k", 100, 25_000, 10_000, t0 + Duration::from_secs(10)).is_ok());
        // After the window expires everything fits again.
        assert!(l.try_acquire("k", 100, 25_000, 20_000, t0 + Duration::from_secs(71)).is_ok());
    }

    #[test]
    fn limiter_rpm_and_oversized() {
        let l = RateLimiter::default();
        let t0 = Instant::now();
        // Oversized request is admitted into an empty window, then blocks the next one.
        assert!(l.try_acquire("k", 100, 25_000, 90_000, t0).is_ok());
        assert_eq!(l.try_acquire("k", 100, 25_000, 1, t0).unwrap_err(), Duration::from_secs(60));
        // RPM: 90% of 2 = 1 request per window.
        let l = RateLimiter::default();
        assert!(l.try_acquire("k", 2, 25_000, 1, t0).is_ok());
        assert!(l.try_acquire("k", 2, 25_000, 1, t0).is_err());
        l.force("k", 1, t0);
    }
}
