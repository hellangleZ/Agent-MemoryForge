'use client';

import { useEffect, useState, type ReactNode } from 'react';
import { usePathname } from 'next/navigation';
import { Check, Menu, Moon, Sun } from 'lucide-react';
import { Sidebar } from '@/components/Sidebar';
import { ToastProvider } from '@/components/ui/Toast';
import { getWorkspace, setWorkspace } from '@/lib/api';
import { useTheme } from '@/lib/theme';
import { cn } from '@/lib/utils';

interface AppShellProps {
  children: ReactNode;
  variant?: 'admin' | 'customer';
  /** Optional page heading rendered in the sticky top bar. */
  title?: string;
}

const PATH_TITLES: Array<[string, string]> = [
  ['/admin/memory', '记忆中心 · Memory Center'],
  ['/admin/users', '用户与 BY_RAG 同步 · Users'],
  ['/admin/workspaces', '工作空间 · Workspaces'],
  ['/admin/monitoring', '监控与审计 · Monitoring'],
  ['/admin/tools', '工具管理 · Tools'],
  ['/admin/agents', 'Agents 管理'],
  ['/admin/runs', 'Agent 运行记录 · Runs'],
  ['/admin/chat', 'Agent 工作台 · Chat'],
  ['/admin/me', '个人中心 · Profile'],
  ['/admin', '工作台仪表盘 · Overview'],
  ['/chat', 'Agent 工作台 · Chat'],
  ['/tools', '工具管理 · Tools'],
  ['/config', '工作空间配置 · Configuration'],
  ['/workspace', '工作空间 · Workspace'],
  ['/profile', '个人中心 · Profile'],
];

function resolveTitle(pathname: string, explicit?: string): string {
  if (explicit) return explicit;
  for (const [prefix, title] of PATH_TITLES) {
    if (pathname === prefix || pathname.startsWith(`${prefix}/`)) return title;
  }
  return 'Agent-MemoryForge';
}

function TopBar({
  variant,
  title,
  onOpenMobile,
}: {
  variant: 'admin' | 'customer';
  title: string;
  onOpenMobile: () => void;
}) {
  const { isDark, toggleTheme } = useTheme();
  const [wsId, setWsId] = useState('ws_default');
  const [wsDraft, setWsDraft] = useState('ws_default');
  const [wsSaved, setWsSaved] = useState(false);

  useEffect(() => {
    const current = getWorkspace() || 'ws_default';
    setWsId(current);
    setWsDraft(current);
  }, []);

  const commitWorkspace = () => {
    const next = wsDraft.trim() || 'ws_default';
    if (next !== wsId) {
      setWorkspace(next);
      setWsId(next);
      window.dispatchEvent(new CustomEvent('portal:workspace-change', { detail: next }));
      setWsSaved(true);
      setTimeout(() => setWsSaved(false), 1600);
    } else {
      setWsDraft(next);
    }
  };

  return (
    <header className="sticky top-0 z-20 flex h-14 items-center justify-between gap-3 border-b bg-card/90 px-4 backdrop-blur sm:px-6">
      <div className="flex min-w-0 items-center gap-3">
        <button
          type="button"
          aria-label="打开导航菜单"
          onClick={onOpenMobile}
          className="rounded-lg p-2 text-text-secondary hover:bg-muted lg:hidden"
        >
          <Menu className="h-5 w-5" />
        </button>
        <h1 className="truncate text-sm font-semibold text-text-primary sm:text-base">{title}</h1>
      </div>

      <div className="flex items-center gap-2 sm:gap-3">
        <div className="hidden items-center gap-1.5 rounded-lg border bg-muted/40 px-2.5 py-1 md:flex">
          <span className="text-[11px] font-medium text-text-muted">Workspace</span>
          <input
            aria-label="当前工作空间 ID"
            value={wsDraft}
            onChange={(e) => setWsDraft(e.target.value)}
            onBlur={commitWorkspace}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                (e.target as HTMLInputElement).blur();
              }
            }}
            className="w-28 bg-transparent font-mono text-xs text-text-primary focus:outline-none sm:w-32"
            title="当前 x-workspace-id，修改后回车生效"
          />
          {wsSaved && <Check className="h-3.5 w-3.5 text-emerald-500" />}
        </div>

        <button
          type="button"
          aria-label={isDark ? '切换到浅色主题' : '切换到深色主题'}
          title={isDark ? '切换到浅色主题' : '切换到深色主题'}
          onClick={toggleTheme}
          className="inline-flex h-8 w-8 items-center justify-center rounded-lg border bg-card text-text-secondary transition-colors hover:bg-muted hover:text-text-primary"
        >
          {isDark ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
        </button>

        <span
          className={cn(
            'hidden items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11px] font-medium sm:inline-flex',
            variant === 'admin'
              ? 'border-indigo-200 bg-indigo-50 text-indigo-700 dark:border-indigo-500/30 dark:bg-indigo-500/10 dark:text-indigo-300'
              : 'border-border bg-muted text-text-secondary'
          )}
        >
          {variant === 'admin' ? 'Admin Console' : 'Developer'}
        </span>
      </div>
    </header>
  );
}

export function AppShell({ children, variant, title }: AppShellProps) {
  const pathname = usePathname() || '/admin';
  const resolvedVariant = variant || (pathname.startsWith('/admin') ? 'admin' : 'customer');
  const [mobileOpen, setMobileOpen] = useState(false);

  return (
    <ToastProvider>
      <div className="console-page min-h-screen">
        <Sidebar variant={resolvedVariant} mobileOpen={mobileOpen} onCloseMobile={() => setMobileOpen(false)} />
        <div className="lg:pl-64">
          <TopBar variant={resolvedVariant} title={resolveTitle(pathname, title)} onOpenMobile={() => setMobileOpen(true)} />
          <main className="mx-auto w-full max-w-[1480px] px-4 py-6 sm:px-6 lg:px-8">{children}</main>
        </div>
      </div>
    </ToastProvider>
  );
}

export function PageHeader({
  title,
  description,
  actions,
  icon: Icon,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  icon?: React.ComponentType<{ className?: string }>;
}) {
  return (
    <div className="mb-6 flex flex-col gap-4 sm:flex-row sm:items-start sm:justify-between">
      <div className="flex items-start gap-3.5">
        {Icon && (
          <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl border bg-card text-primary shadow-sm">
            <Icon className="h-5 w-5" />
          </div>
        )}
        <div>
          <h2 className="text-xl font-semibold tracking-tight text-text-primary sm:text-2xl">{title}</h2>
          {description && <p className="mt-1 text-sm leading-6 text-text-muted">{description}</p>}
        </div>
      </div>
      {actions && <div className="flex flex-wrap items-center gap-2">{actions}</div>}
    </div>
  );
}
