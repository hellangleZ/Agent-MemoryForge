'use client';

import type { ReactNode } from 'react';
import { cn } from '@/lib/utils';

export interface TabItem<T extends string = string> {
  value: T;
  label: ReactNode;
  icon?: React.ComponentType<{ className?: string }>;
  badge?: ReactNode;
}

interface TabsProps<T extends string = string> {
  tabs: TabItem<T>[];
  value: T;
  onChange: (value: T) => void;
  className?: string;
  ariaLabel?: string;
  variant?: 'underline' | 'pills';
}

export function Tabs<T extends string = string>({
  tabs,
  value,
  onChange,
  className,
  ariaLabel = '选项卡',
  variant = 'underline',
}: TabsProps<T>) {
  if (variant === 'pills') {
    return (
      <div role="tablist" aria-label={ariaLabel} className={cn('inline-flex flex-wrap gap-1 rounded-lg border bg-muted/60 p-1', className)}>
        {tabs.map((tab) => {
          const active = tab.value === value;
          const Icon = tab.icon;
          return (
            <button
              key={tab.value}
              type="button"
              role="tab"
              aria-selected={active}
              onClick={() => onChange(tab.value)}
              className={cn(
                'inline-flex items-center gap-1.5 rounded-md px-3 py-1.5 text-xs font-medium transition-all sm:text-sm',
                active
                  ? 'bg-card text-text-primary shadow-sm ring-1 ring-border'
                  : 'text-text-secondary hover:text-text-primary'
              )}
            >
              {Icon && <Icon className="h-3.5 w-3.5" />}
              {tab.label}
              {tab.badge}
            </button>
          );
        })}
      </div>
    );
  }

  return (
    <div role="tablist" aria-label={ariaLabel} className={cn('flex flex-wrap gap-1 border-b', className)}>
      {tabs.map((tab) => {
        const active = tab.value === value;
        const Icon = tab.icon;
        return (
          <button
            key={tab.value}
            type="button"
            role="tab"
            aria-selected={active}
            onClick={() => onChange(tab.value)}
            className={cn(
              '-mb-px inline-flex items-center gap-2 border-b-2 px-3.5 py-2.5 text-sm font-medium transition-colors',
              active
                ? 'border-primary text-text-primary'
                : 'border-transparent text-text-muted hover:border-border hover:text-text-primary'
            )}
          >
            {Icon && <Icon className="h-4 w-4" />}
            {tab.label}
            {tab.badge}
          </button>
        );
      })}
    </div>
  );
}
