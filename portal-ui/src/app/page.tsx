'use client';

import { useEffect, useState } from 'react';
import Link from 'next/link';
import { useRouter } from 'next/navigation';
import {
  ArrowRight,
  Braces,
  Clock3,
  Database,
  Layers,
  MessageSquareCode,
  ShieldCheck,
  UsersRound,
} from 'lucide-react';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { ThemeToggleButton } from '@/components/layout/ThemeToggleButton';
import { clearToken, getMe, isAuthError, setToken } from '@/lib/api';

export default function HomePage() {
  const router = useRouter();
  const [checkingSession, setCheckingSession] = useState(true);

  useEffect(() => {
    let cancelled = false;

    getMe()
      .then((me) => {
        if (cancelled) return;
        setToken('1');
        router.replace(me.role === 'admin' ? '/admin' : '/workspace');
      })
      .catch((error) => {
        if (isAuthError(error)) clearToken();
        if (!cancelled) setCheckingSession(false);
      });

    return () => {
      cancelled = true;
    };
  }, [router]);

  if (checkingSession) {
    return (
      <main className="console-page flex min-h-screen items-center justify-center px-6">
        <div className="text-center">
          <div className="mx-auto h-5 w-5 animate-spin rounded-full border-2 border-border border-t-primary" />
          <p className="mt-3 text-sm text-text-muted">正在检查会话状态...</p>
        </div>
      </main>
    );
  }

  return (
    <main className="console-page min-h-screen">
      <div className="console-container">
        <header className="flex items-center justify-between border-b py-5">
          <div className="flex items-center gap-3">
            <div className="flex h-9 w-9 items-center justify-center rounded-xl bg-primary text-primary-foreground shadow-sm">
              <Braces className="h-4 w-4" />
            </div>
            <div>
              <p className="text-sm font-semibold text-text-primary">Agent-MemoryForge</p>
              <p className="text-xs text-text-muted">Agent Memory & Workbench Control Plane</p>
            </div>
          </div>
          <div className="flex items-center gap-2.5">
            <ThemeToggleButton />
            <Link href="/login">
              <Button variant="secondary" size="sm">
                登录
              </Button>
            </Link>
            <Link href="/admin/login">
              <Button size="sm">
                管理控制台
                <ArrowRight className="h-3.5 w-3.5" />
              </Button>
            </Link>
          </div>
        </header>

        <section className="grid items-center gap-12 py-16 lg:grid-cols-[1.08fr_0.92fr] lg:py-24">
          <div>
            <Badge variant="info" dot>
              3-Tier JSON Memory · 双时态模型
            </Badge>
            <h1 className="mt-6 text-balance text-4xl font-semibold leading-tight tracking-tight text-text-primary sm:text-5xl">
              让 Agent 拥有清晰、可控、可追溯的记忆。
            </h1>
            <p className="mt-5 max-w-xl text-base leading-7 text-text-secondary">
              统一的三层 JSON 记忆模型（偏好 preferences、长期事实 semantic、会话摘要 stm）配合双时态时间轴与 BY_RAG 企业账户同步，提供现代、克制、高效的控制平面与 Agent 工作台。
            </p>
            <div className="mt-8 flex flex-wrap gap-3">
              <Link href="/admin/login">
                <Button size="lg">
                  进入控制台
                  <ArrowRight className="h-4 w-4" />
                </Button>
              </Link>
              <Link href="/login">
                <Button variant="secondary" size="lg">
                  开发者登录
                </Button>
              </Link>
            </div>

            <div className="mt-10 grid grid-cols-3 gap-4 border-t pt-6">
              <div>
                <p className="text-xl font-semibold text-text-primary">3 Tiers</p>
                <p className="mt-0.5 text-xs text-text-muted">精简三层记忆模型</p>
              </div>
              <div>
                <p className="text-xl font-semibold text-text-primary">Bitemporal</p>
                <p className="mt-0.5 text-xs text-text-muted">as_of × valid_at 回溯</p>
              </div>
              <div>
                <p className="text-xl font-semibold text-text-primary">BY_RAG Sync</p>
                <p className="mt-0.5 text-xs text-text-muted">企业账户启停同步</p>
              </div>
            </div>
          </div>

          <div className="space-y-3 rounded-2xl border bg-card p-4 shadow-lg shadow-black/5">
            {[
              {
                icon: Layers,
                tag: 'preferences',
                title: '偏好 (Preferences)',
                body: '用户私有键值偏好，支持任意原生 JSON 值与按 key 幂等覆盖。',
              },
              {
                icon: Database,
                tag: 'semantic',
                title: '长期事实 (Semantic)',
                body: '工作空间共享的事实、决策、约束与契约，支持关系三元组与取代链。',
              },
              {
                icon: Clock3,
                tag: 'stm',
                title: '会话摘要 (STM)',
                body: '按 conversation_id 组织的滚动摘要，支持覆盖轮次与跳过最近 N 轮。',
              },
            ].map((item) => (
              <div key={item.tag} className="rounded-xl border bg-muted/25 p-4">
                <div className="flex items-center justify-between">
                  <span className="flex items-center gap-2 text-sm font-semibold text-text-primary">
                    <item.icon className="h-4 w-4 text-primary" />
                    {item.title}
                  </span>
                  <code className="rounded bg-card px-1.5 py-0.5 font-mono text-[11px] text-text-muted">{item.tag}</code>
                </div>
                <p className="mt-2 text-xs leading-5 text-text-secondary">{item.body}</p>
              </div>
            ))}
          </div>
        </section>

        <section className="grid gap-4 border-t py-10 md:grid-cols-3">
          {[
            { icon: MessageSquareCode, title: 'Agent 工作台', body: '流式对话、工具调用状态与实时记忆上下文预览检查器。' },
            { icon: UsersRound, title: '用户与 BY_RAG 同步', body: '账户启停、严格同步模式与企业 BY_RAG 批量用户同步。' },
            { icon: ShieldCheck, title: '企业级隔离与审计', body: '租户与工作空间隔离、RBAC 权限守卫与配额监控。' },
          ].map((item) => (
            <div key={item.title} className="rounded-xl border bg-card p-5">
              <item.icon className="h-5 w-5 text-primary" />
              <p className="mt-4 text-sm font-semibold text-text-primary">{item.title}</p>
              <p className="mt-2 text-sm leading-6 text-text-muted">{item.body}</p>
            </div>
          ))}
        </section>
      </div>
    </main>
  );
}
