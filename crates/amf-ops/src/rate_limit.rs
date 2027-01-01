//! Per-IP sliding-window limiter for auth endpoints, matching Python `gateway/rate_limit.py`.

use axum::{
    Json,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header::HeaderValue},
    middleware::Next,
    response::{IntoResponse, Response},
};
use parking_lot::Mutex;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

pub const AUTH_PATHS: [&str; 3] = [
    "/portal/v1/login",
    "/portal/v1/signup",
    "/portal/v1/token/refresh",
];

pub const MAX_TRACKED_IPS: usize = 10_000;

#[derive(Debug, Clone)]
enum ProxyNet {
    Any,
    V4 { base: u32, mask: u32 },
    V6 { base: u128, mask: u128 },
}

impl ProxyNet {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if text == "*" || text == "ANY" {
            return Some(Self::Any);
        }
        if let Some((prefix, bits)) = text.split_once('/') {
            let base: IpAddr = prefix.trim().parse().ok()?;
            let bits: u8 = bits.trim().parse().ok()?;
            return match base {
                IpAddr::V4(v4) if bits <= 32 => {
                    let mask = if bits == 0 {
                        0
                    } else {
                        u32::MAX << (32 - bits)
                    };
                    Some(Self::V4 {
                        base: u32::from(v4) & mask,
                        mask,
                    })
                }
                IpAddr::V6(v6) if bits <= 128 => {
                    let mask = if bits == 0 {
                        0
                    } else {
                        u128::MAX << (128 - bits)
                    };
                    Some(Self::V6 {
                        base: u128::from(v6) & mask,
                        mask,
                    })
                }
                _ => None,
            };
        }
        match text.parse::<IpAddr>().ok()? {
            IpAddr::V4(v4) => Some(Self::V4 {
                base: u32::from(v4),
                mask: u32::MAX,
            }),
            IpAddr::V6(v6) => Some(Self::V6 {
                base: u128::from(v6),
                mask: u128::MAX,
            }),
        }
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::Any, _) => true,
            (Self::V4 { base, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == *base,
            (Self::V6 { base, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == *base,
            _ => false,
        }
    }
}

struct RateLimitInner {
    hits: HashMap<String, VecDeque<Instant>>,
    ops_since_cleanup: usize,
    last_cleanup: Instant,
}

pub struct RateLimiter {
    max: usize,
    window: Duration,
    window_s: f64,
    trusted_proxies: Vec<ProxyNet>,
    inner: Mutex<RateLimitInner>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitDecision {
    pub allowed: bool,
    pub retry_after_s: u64,
}

impl RateLimiter {
    pub fn new(max: usize, window_s: f64, trusted_proxies: Vec<String>) -> Self {
        let window_s = if window_s.is_finite() && window_s >= 1.0 {
            window_s
        } else {
            1.0
        };
        Self {
            max: max.max(1),
            window: Duration::from_secs_f64(window_s),
            window_s,
            trusted_proxies: trusted_proxies
                .iter()
                .filter_map(|s| ProxyNet::parse(s))
                .collect(),
            inner: Mutex::new(RateLimitInner {
                hits: HashMap::new(),
                ops_since_cleanup: 0,
                last_cleanup: Instant::now(),
            }),
        }
    }

    pub fn from_env() -> Self {
        let max = env_int("LOGIN_RATE_LIMIT_MAX", 20).max(1) as usize;
        let window_s = env_int("LOGIN_RATE_LIMIT_WINDOW_S", 60).max(1) as f64;
        let raw = std::env::var("LOGIN_RATE_LIMIT_TRUSTED_PROXIES")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("TRUSTED_PROXIES").ok())
            .unwrap_or_default();
        let proxies = raw.split(',').map(str::trim).map(str::to_string).collect();
        Self::new(max, window_s, proxies)
    }

    pub fn is_disabled_from_env() -> bool {
        match std::env::var("LOGIN_RATE_LIMIT_DISABLED") {
            Ok(v) => matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Err(_) => false,
        }
    }

    /// Remove expired deques (matching Python `now - v[-1] > window` plus stale fronts).
    pub fn cleanup(&self) {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        self.evict_stale_locked(&mut inner, now);
        inner.last_cleanup = now;
        inner.ops_since_cleanup = 0;
    }

    pub fn tracked_keys(&self) -> usize {
        self.inner.lock().hits.len()
    }

    pub fn check_key(&self, key: &str) -> RateLimitDecision {
        let now = Instant::now();
        self.check_key_at(key, now)
    }

    fn check_key_at(&self, key: &str, now: Instant) -> RateLimitDecision {
        let mut inner = self.inner.lock();
        inner.ops_since_cleanup += 1;
        if inner.ops_since_cleanup >= 500 || now.duration_since(inner.last_cleanup) >= self.window {
            self.evict_stale_locked(&mut inner, now);
            inner.last_cleanup = now;
            inner.ops_since_cleanup = 0;
        }

        if inner.hits.len() >= MAX_TRACKED_IPS && !inner.hits.contains_key(key) {
            self.evict_overflow_locked(&mut inner);
        }
        if inner.hits.len() >= MAX_TRACKED_IPS && !inner.hits.contains_key(key) {
            return RateLimitDecision {
                allowed: false,
                retry_after_s: self.window.as_secs().max(1),
            };
        }

        let dq = inner.hits.entry(key.to_string()).or_default();
        while dq
            .front()
            .map(|t| now.duration_since(*t) > self.window)
            .unwrap_or(false)
        {
            dq.pop_front();
        }
        if dq.len() >= self.max {
            // Python: `int(self._window - (now - dq[0])) + 1`, clamped to >= 1.
            let elapsed = dq
                .front()
                .map(|first| now.duration_since(*first).as_secs_f64())
                .unwrap_or(0.0);
            let retry = ((self.window_s - elapsed) as i64) + 1;
            return RateLimitDecision {
                allowed: false,
                retry_after_s: retry.max(1) as u64,
            };
        }
        dq.push_back(now);
        RateLimitDecision {
            allowed: true,
            retry_after_s: 0,
        }
    }

    fn evict_stale_locked(&self, inner: &mut RateLimitInner, now: Instant) {
        inner.hits.retain(|_, dq| {
            while dq
                .front()
                .map(|t| now.duration_since(*t) > self.window)
                .unwrap_or(false)
            {
                dq.pop_front();
            }
            dq.back()
                .map(|last| now.duration_since(*last) <= self.window)
                .unwrap_or(false)
        });
        self.evict_overflow_locked(inner);
    }

    fn evict_overflow_locked(&self, inner: &mut RateLimitInner) {
        if inner.hits.len() < MAX_TRACKED_IPS {
            return;
        }
        let overflow = inner.hits.len() - MAX_TRACKED_IPS + 1;
        if overflow > inner.hits.len() {
            inner.hits.clear();
            return;
        }
        let mut by_oldest: Vec<(String, Instant)> = inner
            .hits
            .iter()
            .map(|(k, dq)| (k.clone(), dq.back().copied().unwrap_or_else(Instant::now)))
            .collect();
        if overflow == 1 {
            if let Some((k, _)) = by_oldest.iter().min_by_key(|(_, t)| *t) {
                inner.hits.remove(k);
            }
            return;
        }
        // O(n) partial selection instead of full sort for bulk overflow eviction.
        by_oldest.select_nth_unstable_by(overflow - 1, |a, b| a.1.cmp(&b.1));
        for (k, _) in by_oldest.drain(..overflow) {
            inner.hits.remove(&k);
        }
    }

    fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| net.contains(ip))
    }

    fn is_trusted_str(&self, candidate: &str) -> bool {
        candidate
            .trim()
            .parse::<IpAddr>()
            .map(|ip| self.is_trusted_proxy(ip))
            .unwrap_or(false)
    }

    /// Python `_client_ip`:
    /// - Use `peer` unless `peer` is in trusted proxy networks.
    /// - Walk `X-Forwarded-For` right-to-left, skipping trusted hops.
    /// - First non-trusted valid IP wins; an invalid candidate returns `peer`.
    /// - If every hop is trusted and the chain is non-empty, return `chain[0]`.
    pub fn client_ip(&self, peer: Option<SocketAddr>, headers: &axum::http::HeaderMap) -> String {
        let Some(peer) = peer else {
            // Non-loopback placeholder when ConnectInfo is absent: never map unknown peers to
            // 127.0.0.1 or honor XFF (which would allow spoofing or loopback trust bleed).
            return Ipv4Addr::UNSPECIFIED.to_string();
        };
        let peer_str = peer.ip().to_string();
        let peer_ip = Some(peer.ip());
        if !self.trusted_proxies.is_empty()
            && peer_ip.map(|ip| self.is_trusted_proxy(ip)).unwrap_or(false)
        {
            if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
                let chain: Vec<&str> = xff
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                for candidate in chain.iter().rev() {
                    if !self.is_trusted_str(candidate) {
                        return match candidate.parse::<IpAddr>() {
                            Ok(ip) => ip.to_string(),
                            Err(_) => peer_str,
                        };
                    }
                }
                if let Some(first) = chain.first() {
                    return (*first).to_string();
                }
            }
        }
        peer_str
    }
}

fn env_int(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<i64>().ok()
            }
        })
        .unwrap_or(default)
}

pub async fn rate_limit_middleware(
    State(limiter): State<Arc<RateLimiter>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if req.method() != axum::http::Method::POST || !AUTH_PATHS.contains(&path) {
        return next.run(req).await;
    }
    // Populated by into_make_service_with_connect_info; keep None when absent rather than
    // collapsing every client into 127.0.0.1.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = limiter.client_ip(peer, req.headers());
    let decision = limiter.check_key(&ip);
    if !decision.allowed {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": "Too many attempts; please slow down."})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&decision.retry_after_s.max(1).to_string()) {
            resp.headers_mut().insert("retry-after", v);
        }
        return resp;
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_and_retry_after() {
        let rl = RateLimiter::new(2, 60.0, vec![]);
        assert!(rl.check_key("1.2.3.4").allowed);
        assert!(rl.check_key("1.2.3.4").allowed);
        let d = rl.check_key("1.2.3.4");
        assert!(!d.allowed);
        assert!((1..=60).contains(&d.retry_after_s));
        assert!(rl.check_key("1.2.3.5").allowed);
    }

    #[test]
    fn spoofed_xff_ignored_by_default_and_trusted_proxy_walks_chain() {
        let headers = |xff: &str| {
            let mut h = axum::http::HeaderMap::new();
            h.insert("x-forwarded-for", HeaderValue::from_str(xff).unwrap());
            h
        };
        let peer: SocketAddr = "10.0.0.1:1234".parse().unwrap();
        let rl_untrusted = RateLimiter::new(5, 60.0, vec![]);
        assert_eq!(
            rl_untrusted.client_ip(Some(peer), &headers("203.0.113.9")),
            "10.0.0.1"
        );

        let rl = RateLimiter::new(5, 60.0, vec!["10.0.0.0/8".into()]);
        assert_eq!(
            rl.client_ip(Some(peer), &headers("198.51.100.7, 10.1.2.3")),
            "198.51.100.7"
        );
        assert_eq!(
            rl.client_ip(Some(peer), &headers("1.1.1.1, 198.51.100.7, 10.8.8.8")),
            "198.51.100.7"
        );
        assert_eq!(rl.client_ip(Some(peer), &headers("not-an-ip")), "10.0.0.1");
        assert_eq!(
            rl.client_ip(Some(peer), &headers("10.6.6.6, 10.7.7.7")),
            "10.6.6.6"
        );
    }

    #[test]
    fn memory_stays_bounded_under_ip_churn() {
        let rl = RateLimiter::new(1, 60.0, vec![]);
        for i in 0..12_000u32 {
            let key = format!("10.{}.{}.{}", (i >> 16) & 255, (i >> 8) & 255, i & 255);
            let _ = rl.check_key(&key);
        }
        assert!(rl.tracked_keys() <= MAX_TRACKED_IPS);
        rl.cleanup();
        assert!(rl.tracked_keys() <= MAX_TRACKED_IPS);
    }

    #[test]
    fn missing_connect_info_never_maps_to_loopback_or_honors_xff() {
        let rl = RateLimiter::new(5, 60.0, vec!["127.0.0.0/8".into(), "0.0.0.0/32".into()]);
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_str("198.51.100.9").unwrap(),
        );
        assert_ne!(rl.client_ip(None, &h), "127.0.0.1");
        assert_eq!(rl.client_ip(None, &h), "0.0.0.0");
        assert_eq!(
            rl.client_ip(Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 9000))), &h),
            "198.51.100.9"
        );
    }

    #[tokio::test]
    async fn middleware_isolates_connect_info_peers() {
        use axum::{Router, body::Body, middleware, routing::post};
        use tower::ServiceExt;

        let limiter = std::sync::Arc::new(RateLimiter::new(2, 60.0, vec![]));
        let app = Router::new()
            .route("/portal/v1/login", post(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(
                limiter,
                rate_limit_middleware,
            ));

        let send = |peer: Option<SocketAddr>| {
            let mut req = axum::http::Request::builder()
                .method("POST")
                .uri("/portal/v1/login")
                .body(Body::empty())
                .unwrap();
            if let Some(p) = peer {
                req.extensions_mut().insert(ConnectInfo(p));
            }
            req
        };

        let bad: SocketAddr = "203.0.113.10:1234".parse().unwrap();
        let victim: SocketAddr = "203.0.113.11:1234".parse().unwrap();
        for expected in [200, 200, 429] {
            let resp = app.clone().oneshot(send(Some(bad))).await.unwrap();
            assert_eq!(resp.status().as_u16(), expected);
        }
        // A different real peer must not be blocked by 203.0.113.10 exhausting its bucket.
        let resp = app.clone().oneshot(send(Some(victim))).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
    }
}
