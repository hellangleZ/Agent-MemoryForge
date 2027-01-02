'use client';

import { cn } from '@/lib/utils';

export type BadgeVariant = 'default' | 'secondary' | 'success' | 'warning' | 'danger' | 'info' | 'outline';

interface BadgeProps {
  children: React.ReactNode;
  variant?: BadgeVariant;
  dot?: boolean;
  className?: string;
  title?: string;
  'data-testid'?: string;
}

const variants: Record<BadgeVariant, string> = {
  default: 'border-border bg-muted text-text-secondary',
  secondary: 'border-border bg-secondary text-secondary-foreground',
  success:
    'border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-500/25 dark:bg-emerald-500/10 dark:text-emerald-300',
  warning:
    'border-amber-200 bg-amber-50 text-amber-800 dark:border-amber-500/25 dark:bg-amber-500/10 dark:text-amber-300',
  danger:
    'border-red-200 bg-red-50 text-red-700 dark:border-red-500/25 dark:bg-red-500/10 dark:text-red-300',
  info:
    'border-indigo-200 bg-indigo-50 text-indigo-700 dark:border-indigo-500/25 dark:bg-indigo-500/10 dark:text-indigo-300',
  outline: 'border-border bg-transparent text-text-secondary',
};

const dotColors: Record<BadgeVariant, string> = {
  default: 'bg-slate-400',
  secondary: 'bg-slate-500',
  success: 'bg-emerald-500',
  warning: 'bg-amber-500',
  danger: 'bg-red-500',
  info: 'bg-indigo-500',
  outline: 'bg-slate-400',
};

export function Badge({ children, variant = 'default', dot = false, className, title, ...rest }: BadgeProps) {
  return (
    <span
      title={title}
      data-testid={rest['data-testid']}
      className={cn(
        'inline-flex items-center gap-1.5 whitespace-nowrap rounded-md border px-2 py-0.5 text-xs font-medium leading-5 transition-colors',
        variants[variant],
        className
      )}
    >
      {dot && <span className={cn('h-1.5 w-1.5 rounded-full', dotColors[variant])} />}
      {children}
    </span>
  );
}

interface StatusDotProps {
  status: 'online' | 'offline' | 'warning' | 'error';
}

export function StatusDot({ status }: StatusDotProps) {
  const colors = {
    online: 'bg-emerald-500',
    offline: 'bg-slate-400',
    warning: 'bg-amber-500',
    error: 'bg-red-500',
  };
  return <span className={cn('inline-block h-2 w-2 rounded-full', colors[status])} />;
}
