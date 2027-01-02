'use client';

import { cn } from '@/lib/utils';

export function parseDateSafe(value?: string | number | Date | null): Date | null {
  if (value === null || value === undefined || value === '') return null;
  const d = value instanceof Date ? value : new Date(value);
  if (Number.isNaN(d.getTime())) return null;
  return d;
}

export function relativeTimeFrom(d: Date, nowMs: number): string {
  const diffSec = Math.round((d.getTime() - nowMs) / 1000);
  const abs = Math.abs(diffSec);
  const future = diffSec > 0;
  let text: string;
  if (abs < 60) text = `${abs} 秒`;
  else if (abs < 3600) text = `${Math.round(abs / 60)} 分钟`;
  else if (abs < 86400) text = `${Math.round(abs / 3600)} 小时`;
  else if (abs < 86400 * 30) text = `${Math.round(abs / 86400)} 天`;
  else if (abs < 86400 * 365) text = `${Math.round(abs / (86400 * 30))} 个月`;
  else text = `${Math.round(abs / (86400 * 365))} 年`;
  return future ? `${text}后` : `${text}前`;
}

export function formatIsoDisplay(value?: string | number | Date | null): string {
  const d = parseDateSafe(value);
  if (!d) return typeof value === 'string' && value ? value : '未知';
  return d.toISOString().replace('T', ' ').replace(/\.\d{3}Z$/, 'Z');
}

interface TimeDisplayProps {
  value?: string | number | Date | null;
  emptyText?: string;
  showRelative?: boolean;
  mode?: 'local' | 'iso';
  className?: string;
}

export function TimeDisplay({
  value,
  emptyText = '未知',
  showRelative = false,
  mode = 'iso',
  className,
}: TimeDisplayProps) {
  const d = parseDateSafe(value);
  if (!d) {
    return (
      <span className={cn('text-text-muted', className)} title="时间字段为空">
        {emptyText}
      </span>
    );
  }
  const localText = d.toLocaleString('zh-CN', { hour12: false });
  const isoText = d.toISOString();
  const primary = mode === 'iso' ? formatIsoDisplay(d) : localText;
  const tooltip = `UTC (ISO): ${isoText}\n本地时间: ${localText}`;
  const rel = relativeTimeFrom(d, Date.now());

  return (
    <span className={cn('font-mono text-xs text-text-secondary', className)} title={tooltip}>
      {primary}
      {showRelative && <span className="ml-1.5 font-sans text-[11px] text-text-muted">({rel})</span>}
    </span>
  );
}
