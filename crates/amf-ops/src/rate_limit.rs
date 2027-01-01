use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header::HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use parking_lot::Mutex;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

const AUTH_PATHS: [&str; 3] = [
    "/portal/v1/login",
    "/portal/v1/signup",
    "/portal/v1/token/refresh",
];

const MAX_TRACKED_IPS: usize = 10_000;

pub struct RateLimiter {
    max: usize,
    window: Duration,
    trusted_proxies: Vec<String>,
    hits: Mutex<HashMap<String, VecDeque<Instant>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitDecision {
    pub allowed: bool,
    pub retry_after_s: u64,
}

impl RateLimiter {
    pub fn new(max: usize, window_s: f64, trusted_proxies: Vec<String>) -> Self {
        Self {
            max: max.max(1),
            window: Duration::from_secs_f64(window_s.max(1.0)),
            trusted_proxies,
            hits: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_key(&self, key: &str) -> RateLimitDecision {
        let now = Instant::now();
        let mut map = self.hits.lock();
        self.evict_locked(&mut map, now);
        if map.len() >= MAX_TRACKED_IPS && !map.contains_key(key) {
            return RateLimitDecision {
                allowed: false,
                retry_after_s: self.window.as_secs().max(1),
            };
        }
        let dq = map.entry(key.to_string()).or_default();
        while dq
            .front()
            .map(|t| now.duration_since(*t) > self.window)
            .unwrap_or(false)
        {
            dq.pop_front();
        }
        if dq.len() >= self.max {
            let retry = dq
                .front()
                .map(|first| {
                    let elapsed = now.duration_since(*first).as_secs_f64();
                    ((self.window.as_secs_f64() - elapsed).ceil() as u64).max(1)
                })
                .unwrap_or(1);
            return RateLimitDecision {
                allowed: false,
                retry_after_s: retry,
            };
        }
        dq.push_back(now);
        RateLimitDecision {
            allowed: true,
            retry_after_s: 0,
        }
    }

    fn evict_locked(&self, map: &mut HashMap<String, VecDeque<Instant>>, now: Instant) {
        map.retain(|_, v| {
            while v
                .front()
                .map(|t| now.duration_since(*t) > self.window)
                .unwrap_or(false)
            {
                v.pop_front();
            }
            !v.is_empty()
        });
        if map.len() >= MAX_TRACKED_IPS {
            if let Some(oldest) = map
                .iter()
                .filter_map(|(k, v)| v.back().map(|t| (k.clone(), *t)))
                .min_by_key(|(_, t)| *t)
                .map(|(k, _)| k)
            {
                map.remove(&oldest);
            }
        }
    }

    fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| {
            if net == "*" || net == "ANY" {
                return true;
            }
            if net == &ip.to_string() {
                return true;
            }
            if let Some((prefix, bits)) = net.split_once('/') {
                if let (Ok(base), Ok(bits_n)) = (prefix.parse::<IpAddr>(), bits.parse::<u8>()) {
                    return ip_in_subnet(ip, base, bits_n);
                }
            }
            false
        })
    }

    pub fn client_ip(&self, peer: Option<SocketAddr>, headers: &axum::http::HeaderMap) -> String {
        let peer_ip = peer
            .map(|s| s.ip())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        if self.is_trusted_proxy(peer_ip) {
            if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
                let chain: Vec<&str> = xff
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                for cand in chain.iter().rev() {
                    if let Ok(ip) = cand.parse::<IpAddr>() {
                        if !self.is_trusted_proxy(ip) {
                            return ip.to_string();
                        }
                    }
                }
                if let Some(first) = chain.first() {
                    return (*first).to_string();
                }
            }
        }
        peer_ip.to_string()
    }
}

fn ip_in_subnet(ip: IpAddr, base: IpAddr, bits: u8) -> bool {
    match (ip, base) {
        (IpAddr::V4(a), IpAddr::V4(b)) if bits <= 32 => {
            let mask = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - bits)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) if bits <= 128 => {
            let mask = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - bits)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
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
