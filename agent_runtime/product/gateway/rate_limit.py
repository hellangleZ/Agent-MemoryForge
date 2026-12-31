# -*- coding: utf-8 -*-
"""E) Conservative per-IP rate limiting for auth endpoints (brute-force / abuse guard).

Only throttles POSTs to login/signup/token-refresh. Defaults are generous so real
users are unaffected; tune via env. Disable with LOGIN_RATE_LIMIT_DISABLED=1.
In-memory sliding window (per process) - good enough for a single gateway worker;
move to Redis if you scale to multiple workers.
"""
from __future__ import annotations

import os
import threading
import time
import ipaddress
from collections import defaultdict, deque

from starlette.middleware.base import BaseHTTPMiddleware
from starlette.responses import JSONResponse

_AUTH_PATHS = {
    "/portal/v1/login",
    "/portal/v1/signup",
    "/portal/v1/token/refresh",
}


def _int_env(name: str, default: int) -> int:
    try:
        return int(os.getenv(name, str(default)) or default)
    except Exception:
        return default


def _trusted_proxy_networks():
    raw = os.getenv("LOGIN_RATE_LIMIT_TRUSTED_PROXIES") or os.getenv("TRUSTED_PROXIES") or ""
    networks = []
    for item in raw.split(","):
        text = item.strip()
        if not text:
            continue
        try:
            if text == "*":
                networks.append("ANY")
            else:
                networks.append(ipaddress.ip_network(text, strict=False))
        except ValueError:
            continue
    return networks


def _ip_in_networks(ip_value: str, networks) -> bool:
    if not networks:
        return False
    if "ANY" in networks:
        return True
    try:
        addr = ipaddress.ip_address(str(ip_value or "").strip())
    except ValueError:
        return False
    return any(addr in net for net in networks if net != "ANY")


class LoginRateLimitMiddleware(BaseHTTPMiddleware):
    _MAX_TRACKED_IPS = 10000

    def __init__(self, app):
        super().__init__(app)
        self._max = max(1, _int_env("LOGIN_RATE_LIMIT_MAX", 20))
        self._window = float(max(1, _int_env("LOGIN_RATE_LIMIT_WINDOW_S", 60)))
        self._disabled = str(os.getenv("LOGIN_RATE_LIMIT_DISABLED", "")).strip().lower() in {
            "1", "true", "yes", "on",
        }
        self._hits: dict[str, deque] = defaultdict(deque)
        self._lock = threading.Lock()

    def _client_ip(self, request) -> str:
        peer = request.client.host if request.client else "unknown"
        networks = _trusted_proxy_networks()
        if networks and _ip_in_networks(peer, networks):
            xff = request.headers.get("x-forwarded-for")
            if xff:
                # Walk from the trusted proxy back toward the client, skipping
                # trusted proxy hops so spoofed leading entries are ignored.
                chain = [part.strip() for part in xff.split(",") if part.strip()]
                for candidate in reversed(chain):
                    if not _ip_in_networks(candidate, networks):
                        try:
                            return str(ipaddress.ip_address(candidate))
                        except ValueError:
                            return peer
                if chain:
                    return chain[0]
        return peer

    def _evict_locked(self, now: float) -> None:
        stale = [
            k for k, v in list(self._hits.items())
            if not v or now - v[-1] > self._window
        ]
        for k in stale:
            self._hits.pop(k, None)
        if len(self._hits) >= self._MAX_TRACKED_IPS:
            overflow = len(self._hits) - self._MAX_TRACKED_IPS + 1
            oldest = sorted(
                self._hits.items(), key=lambda kv: kv[1][-1] if kv[1] else 0
            )[:overflow]
            for k, _ in oldest:
                self._hits.pop(k, None)

    async def dispatch(self, request, call_next):
        if (
            self._disabled
            or request.method != "POST"
            or request.url.path not in _AUTH_PATHS
        ):
            return await call_next(request)

        ip = self._client_ip(request)
        now = time.time()
        with self._lock:
            if len(self._hits) >= self._MAX_TRACKED_IPS and ip not in self._hits:
                self._evict_locked(now)
            if len(self._hits) >= self._MAX_TRACKED_IPS and ip not in self._hits:
                # All tracked IPs are active within the window; throttle rather
                # than allowing unbounded memory growth.
                return JSONResponse(
                    status_code=429,
                    content={"detail": "Too many attempts; please slow down."},
                    headers={"Retry-After": str(int(self._window))},
                )
            dq = self._hits[ip]
            while dq and now - dq[0] > self._window:
                dq.popleft()
            if len(dq) >= self._max:
                retry_after = int(self._window - (now - dq[0])) + 1
                return JSONResponse(
                    status_code=429,
                    content={"detail": "Too many attempts; please slow down."},
                    headers={"Retry-After": str(max(1, retry_after))},
                )
            dq.append(now)
            if len(self._hits) % 500 == 0:
                self._evict_locked(now)
        return await call_next(request)
