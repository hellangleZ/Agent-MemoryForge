const path = require('path');

/** @type {import('next').NextConfig} */
const nextConfig = {
  reactStrictMode: true,
  devIndicators: false,
  outputFileTracingRoot: path.join(__dirname),
  // 图片配置
  images: {
    remotePatterns: [
      {
        protocol: 'http',
        hostname: 'localhost',
      },
    ],
    unoptimized: true,
  },
  // API 代理由 App Router Route Handlers（src/app/v1/[...path]/route.ts 等）
  // 在运行时读取 PORTAL_API_PROXY_TARGET，避免 next.config.js rewrites 在 build 阶段固化目标地址。
  env: {
    // Prefer same-origin relative requests via runtime proxy route handlers for cookie-based auth.
    // You can still override to an absolute backend URL if you need to bypass Next proxy.
    NEXT_PUBLIC_API_BASE: process.env.NEXT_PUBLIC_API_BASE || '',
    NEXT_PUBLIC_PORTAL_PORT: process.env.NEXT_PUBLIC_PORTAL_PORT || '3000',
  },
};

module.exports = nextConfig;
