import { NextRequest, NextResponse } from 'next/server';

export const dynamic = 'force-dynamic';
export const runtime = 'nodejs';

const HOP_BY_HOP_HEADERS = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
  'host',
  'content-length',
  'accept-encoding',
]);

function getProxyTarget(): string {
  const raw = process.env.PORTAL_API_PROXY_TARGET || 'http://127.0.0.1:8080';
  return raw.replace(/\/+$/, '');
}

/**
 * Runtime reverse proxy for `/api/*`, `/v1/*` and `/portal/v1/*`.
 *
 * Unlike `next.config.js` `rewrites()`, which bake `PORTAL_API_PROXY_TARGET` at
 * build time, this reads the environment variable on each request — so `next start`
 * and Docker runtime `ENV PORTAL_API_PROXY_TARGET=...` work as expected.
 *
 * Also streams SSE (`/v1/chat/stream`) without buffering and preserves all
 * `Set-Cookie` headers for cookie-based portal authentication.
 */
export async function proxyToGateway(req: NextRequest): Promise<Response> {
  const targetBase = getProxyTarget();
  const search = req.nextUrl.search || '';
  const upstreamUrl = `${targetBase}${req.nextUrl.pathname}${search}`;

  const headers = new Headers();
  req.headers.forEach((value, key) => {
    if (HOP_BY_HOP_HEADERS.has(key.toLowerCase())) return;
    headers.set(key, value);
  });

  let body: BodyInit | undefined;
  if (req.method !== 'GET' && req.method !== 'HEAD') {
    const buf = await req.arrayBuffer();
    if (buf.byteLength > 0) body = buf;
  }

  try {
    const upstream = await fetch(upstreamUrl, {
      method: req.method,
      headers,
      body,
      redirect: 'manual',
      // @ts-expect-error Node.js fetch duplex streaming option
      duplex: body ? 'half' : undefined,
      cache: 'no-store',
    });

    const resHeaders = new Headers();
    upstream.headers.forEach((value, key) => {
      const lower = key.toLowerCase();
      if (HOP_BY_HOP_HEADERS.has(lower) || lower === 'set-cookie') return;
      resHeaders.set(key, value);
    });

    // Preserve multiple Set-Cookie headers (portal login sets access + refresh cookies).
    const setCookies =
      typeof upstream.headers.getSetCookie === 'function'
        ? upstream.headers.getSetCookie()
        : upstream.headers.get('set-cookie')
        ? [upstream.headers.get('set-cookie') as string]
        : [];
    for (const cookie of setCookies) {
      resHeaders.append('set-cookie', cookie);
    }

    // Ensure SSE responses are not buffered by proxies.
    const contentType = upstream.headers.get('content-type') || '';
    if (contentType.includes('text/event-stream')) {
      resHeaders.set('Cache-Control', 'no-cache, no-transform');
      resHeaders.set('X-Accel-Buffering', 'no');
    }

    return new Response(upstream.body, {
      status: upstream.status,
      statusText: upstream.statusText,
      headers: resHeaders,
    });
  } catch (err) {
    return NextResponse.json(
      {
        status: 'error',
        detail: `Portal gateway unreachable at ${targetBase}: ${(err as Error).message}`,
      },
      { status: 502 }
    );
  }
}
