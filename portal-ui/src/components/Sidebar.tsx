'use client';

import Link from 'next/link';
import { usePathname } from 'next/navigation';
import { cn } from '@/lib/utils';
import {
  Bot,
  BrainCircuit,
  Database,
  FolderKanban,
  Gauge,
  Home,
  Layers,
  LogOut,
  MessageSquare,
  Settings2,
  ShieldCheck,
  TerminalSquare,
  UserRound,
  UsersRound,
  Wrench,
  X,
} from 'lucide-react';

interface SidebarProps {
  variant?: 'admin' | 'customer';
  mobileOpen?: boolean;
  onCloseMobile?: () => void;
}

export function getPortalVariant(pathname: string): 'admin' | 'customer' {
  return pathname.startsWith('/admin') ? 'admin' : 'customer';
}

interface NavItem {
  href: string;
  label: string;
  subLabel?: string;
  icon: React.ComponentType<{ className?: string }>;
  matchPrefix?: string;
  exact?: boolean;
}

interface NavSection {
  title: string;
  items: NavItem[];
}

const adminSections: NavSection[] = [
  {
    title: '总览',
    items: [{ href: '/admin', label: '工作台仪表盘', subLabel: 'Overview', icon: Home, exact: true }],
  },
  {
    title: 'Agent 工作台',
    items: [
      {
        href: '/admin/chat/code-assistant',
        label: 'Agent 对话',
        subLabel: 'Chat',
        icon: MessageSquare,
        matchPrefix: '/admin/chat',
      },
      { href: '/admin/agents', label: 'Agents 管理', subLabel: 'Agents', icon: Bot },
      { href: '/admin/runs', label: '运行记录', subLabel: 'Runs', icon: TerminalSquare },
      { href: '/admin/tools', label: '工具管理', subLabel: 'Tools', icon: Wrench },
    ],
  },
  {
    title: '记忆中心',
    items: [
      {
        href: '/admin/memory',
        label: '记忆中心',
        subLabel: '3-Tier Memory',
        icon: BrainCircuit,
      },
    ],
  },
  {
    title: '用户与系统',
    items: [
      { href: '/admin/users', label: '用户与 BY_RAG 同步', subLabel: 'Users & Sync', icon: UsersRound },
      { href: '/admin/workspaces', label: '工作空间', subLabel: 'Workspaces', icon: FolderKanban },
      { href: '/admin/monitoring', label: '监控与审计', subLabel: 'Monitoring', icon: Gauge },
      { href: '/admin/me', label: '个人中心', subLabel: 'Profile', icon: UserRound },
    ],
  },
];

const customerSections: NavSection[] = [
  {
    title: 'Agent 工作台',
    items: [
      {
        href: '/chat/code-assistant',
        label: 'Agent 对话',
        subLabel: 'Chat',
        icon: MessageSquare,
        matchPrefix: '/chat',
      },
      { href: '/workspace', label: '工作空间概览', subLabel: 'Workspace', icon: Layers },
    ],
  },
  {
    title: '配置与工具',
    items: [
      { href: '/config', label: '工作空间配置', subLabel: 'Configuration', icon: Settings2 },
      { href: '/tools', label: '工具管理', subLabel: 'Tools', icon: Wrench },
      { href: '/profile', label: '个人中心', subLabel: 'Profile', icon: UserRound },
    ],
  },
];

function isItemActive(pathname: string, item: NavItem): boolean {
  if (item.exact || item.href === '/admin') return pathname === item.href;
  const prefix = item.matchPrefix || item.href;
  return pathname === prefix || pathname.startsWith(`${prefix}/`);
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
  const sections = variant === 'admin' ? adminSections : customerSections;

  return (
    <div className="flex h-full flex-col bg-card">
      <div className="flex h-14 shrink-0 items-center justify-between border-b px-4">
        <Link href={variant === 'admin' ? '/admin' : '/workspace'} className="flex items-center gap-2.5" onClick={onCloseMobile}>
          <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-primary text-primary-foreground shadow-sm">
            <Database className="h-4 w-4" />
          </div>
          <div className="leading-tight">
            <p className="text-sm font-semibold tracking-tight text-text-primary">Agent-MemoryForge</p>
            <p className="text-[11px] text-text-muted">Control Plane · 3-Tier Memory</p>
          </div>
        </Link>
        {onCloseMobile && (
          <button
            type="button"
            aria-label="关闭导航菜单"
            onClick={onCloseMobile}
            className="rounded-md p-1.5 text-text-muted hover:bg-muted lg:hidden"
          >
            <X className="h-4 w-4" />
          </button>
        )}
      </div>

      <nav aria-label="主导航" className="flex-1 space-y-5 overflow-y-auto px-3 py-4 scrollbar-thin">
        {sections.map((section) => (
          <div key={section.title}>
            <p className="mb-1.5 px-2.5 text-[11px] font-semibold uppercase tracking-wider text-text-muted">
              {section.title}
            </p>
            <ul className="space-y-0.5">
              {section.items.map((item) => {
                const active = isItemActive(pathname, item);
                const Icon = item.icon;
                return (
                  <li key={item.href}>
                    <Link
                      href={item.href}
                      onClick={onCloseMobile}
                      aria-current={active ? 'page' : undefined}
                      className={cn(
                        'group flex items-center gap-2.5 rounded-lg px-2.5 py-2 text-sm transition-colors duration-150',
                        active
                          ? 'bg-primary/10 font-medium text-primary dark:bg-primary/15'
                          : 'text-text-secondary hover:bg-muted hover:text-text-primary'
                      )}
                    >
                      <Icon
                        className={cn(
                          'h-4 w-4 shrink-0 transition-colors',
                          active ? 'text-primary' : 'text-text-muted group-hover:text-text-primary'
                        )}
                      />
                      <span className="min-w-0 flex-1 truncate">{item.label}</span>
                    </Link>
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
      </nav>

      <div className="border-t p-3 space-y-1">
        <Link
          href={variant === 'admin' ? '/workspace' : '/admin'}
          onClick={onCloseMobile}
          className="flex items-center gap-2.5 rounded-lg px-2.5 py-2 text-xs font-medium text-text-secondary transition-colors hover:bg-muted hover:text-text-primary"
        >
          <ShieldCheck className="h-4 w-4 text-text-muted" />
          {variant === 'admin' ? '切换到开发者工作区视图' : '切换到管理员控制台'}
        </Link>
        <Link
          href="/logout"
          onClick={onCloseMobile}
          className="flex items-center gap-2.5 rounded-lg px-2.5 py-2 text-xs font-medium text-text-muted transition-colors hover:bg-muted hover:text-red-600 dark:hover:text-red-400"
        >
          <LogOut className="h-4 w-4" />
          退出登录 (Sign out)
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
      <aside className="fixed inset-y-0 left-0 z-30 hidden w-64 border-r lg:block">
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
