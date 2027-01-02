'use client';

import { Suspense, useState } from 'react';
import { useSearchParams } from 'next/navigation';
import { Brand } from '@/components/console/Brand';
import Link from 'next/link';
import { usePathname } from 'next/navigation';
import { cn } from '@/lib/utils';
import {
  Activity,
  Archive,
  Bot,
  Cable,
  ChevronDown,
  FolderKanban,
  Gauge,
  LogOut,
  MessageSquare,
  Settings2,
  SlidersHorizontal,
  TerminalSquare,
  UserRound,
  UsersRound,
  Wrench,
  X,
  type LucideIcon,
} from 'lucide-react';

interface SidebarProps {
  variant?: 'admin' | 'customer';
  mobileOpen?: boolean;
  onCloseMobile?: () => void;
}

export function getPortalVariant(pathname: string): 'admin' | 'customer' {
  return pathname.startsWith('/admin') ? 'admin' : 'customer';
}

type NavItem = [string, string, LucideIcon];
const tabs: NavItem[] = [
  ['calls', '调用排查', Activity],
  ['library', '记忆库', Archive],
  ['connect', '接入 Agent', Cable],
];
const adminTools: NavItem[] = [
  ['/admin/operations', '用量与配额', Gauge],
  ['/admin/users', '用户与权限', UsersRound],
  ['/admin/workspaces', '工作空间', FolderKanban],
  ['/admin/agents', '内置 Agent', Bot],
  ['/admin/runs', '运行记录', TerminalSquare],
  ['/admin/tools', '工具与 MCP', Wrench],
  ['/admin/monitoring', '监控与审计', Activity],
  ['/admin/memory/advanced', '高级检索与写入', SlidersHorizontal],
];
const personalTools: NavItem[] = [
  ['/config', '工作空间配置', Settings2],
  ['/tools', '工具与 MCP', Wrench],
];

function MainNav({ pathname, onCloseMobile }: { pathname: string; onCloseMobile?: () => void }) {
  const params = useSearchParams();
  const view = pathname === '/workspace' ? params.get('view') : null;
  return (
    <>
      {tabs.map(([key, label, Icon]) => (
        <Link
          href={'/workspace?view=' + key}
          onClick={onCloseMobile}
          key={key}
          aria-current={view === key ? 'page' : undefined}
          className={cn(
            'flex items-center gap-3 rounded-lg px-3 py-2.5 text-[14px] font-medium transition-colors',
            view === key
              ? 'bg-accent text-accent-foreground'
              : 'text-text-secondary hover:bg-muted hover:text-text-primary',
          )}
        >
          <Icon className="h-[17px] w-[17px]" />
          {label}
        </Link>
      ))}
    </>
  );
}

function SidebarContent({
  variant,
  pathname,
  onCloseMobile,
}: {
  variant: 'admin' | 'customer';
  pathname: string;
  onCloseMobile?: () => void;
}) {
  const admin = variant === 'admin';
  const tools = admin ? adminTools : personalTools;
  const [expanded, setExpanded] = useState(tools.some(([href]) => pathname.startsWith(href)));
  return (
    <div className="flex h-full flex-col bg-card">
      <div className="flex h-[68px] shrink-0 items-center justify-between px-5">
        <Brand href="/workspace" onClick={onCloseMobile} />
        {onCloseMobile && (
          <button type="button" aria-label="关闭导航菜单" onClick={onCloseMobile}>
            <X size={18} />
          </button>
        )}
      </div>
      <nav aria-label="主导航" className="flex-1 space-y-1 overflow-y-auto px-3 pt-6">
        <div className="px-3 pb-2 text-xs font-medium text-text-muted">记忆控制台</div>
        <Suspense>
          <MainNav pathname={pathname} onCloseMobile={onCloseMobile} />
        </Suspense>
        <div className="px-3 pb-2 pt-8 text-xs font-medium text-text-muted">辅助工具</div>
        <Link
          href={admin ? '/admin/chat/code-assistant' : '/chat/code-assistant'}
          onClick={onCloseMobile}
          className="flex items-center gap-3 rounded-lg px-3 py-2.5 text-sm text-text-secondary hover:bg-muted"
        >
          <MessageSquare size={17} /> 对话测试
        </Link>
        <button
          type="button"
          onClick={() => setExpanded(!expanded)}
          aria-expanded={expanded}
          className="flex w-full items-center gap-3 rounded-lg px-3 py-2.5 text-sm text-text-secondary hover:bg-muted"
        >
          <Settings2 size={17} /> 设置{' '}
          <ChevronDown className={cn('ml-auto transition-transform', expanded && 'rotate-180')} size={15} />
        </button>
        {expanded &&
          tools.map(([href, name, Icon]) => (
            <Link
              key={href}
              href={href}
              onClick={onCloseMobile}
              className={cn(
                'ml-3 flex items-center gap-2.5 rounded-lg px-3 py-2 text-[13px] hover:bg-muted',
                pathname.startsWith(href) ? 'font-semibold text-primary' : 'text-text-secondary',
              )}
            >
              <Icon size={15} />
              {name}
            </Link>
          ))}
      </nav>
      <div className="m-3 border-t pt-3">
        <Link
          href={admin ? '/admin/me' : '/profile'}
          onClick={onCloseMobile}
          className="flex items-center gap-3 rounded-lg px-3 py-2 text-sm text-text-secondary hover:bg-muted"
        >
          <UserRound size={17} />
          个人账号
        </Link>
        <Link
          href="/logout"
          onClick={onCloseMobile}
          className="flex items-center gap-3 rounded-lg px-3 py-2 text-sm text-text-muted hover:bg-muted"
        >
          <LogOut size={17} />
          退出登录
        </Link>
      </div>
    </div>
  );
}

export function Sidebar({ variant: propVariant, mobileOpen = false, onCloseMobile }: SidebarProps) {
  const pathname = usePathname() || '/admin';
  const variant = propVariant || getPortalVariant(pathname);

  return (
    <>
      {/* Desktop sidebar */}
      <aside className="fixed inset-y-0 left-0 z-30 hidden w-56 border-r lg:block">
        <SidebarContent variant={variant} pathname={pathname} />
      </aside>

      {/* Mobile drawer */}
      {mobileOpen && (
        <div className="fixed inset-0 z-50 lg:hidden">
          <div
            className="absolute inset-0 bg-black/50 backdrop-blur-sm"
            onClick={onCloseMobile}
            aria-hidden="true"
          />
          <aside className="relative h-full w-72 max-w-[85vw] shadow-2xl">
            <SidebarContent variant={variant} pathname={pathname} onCloseMobile={onCloseMobile} />
          </aside>
        </div>
      )}
    </>
  );
}
