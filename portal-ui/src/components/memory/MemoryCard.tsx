'use client';

import { useState } from 'react';
import {
  Braces,
  CalendarClock,
  ChevronDown,
  ChevronRight,
  Clock,
  GitBranch,
  Hash,
  Sparkles,
} from 'lucide-react';
import type {
  MemoryHit,
  MemoryRelationship,
  PreferenceData,
  SemanticData,
  StmData,
} from '@/lib/memory';
import { formatRelationship, TIER_META } from '@/lib/memory';
import { Badge } from '@/components/ui/Badge';
import { Card } from '@/components/ui/Card';
import { JsonView } from '@/components/ui/JsonView';
import { TimeDisplay } from '@/components/ui/TimeDisplay';
import { cn } from '@/lib/utils';

const CATEGORY_LABELS: Record<string, string> = {
  fact: 'fact 事实',
  decision: 'decision 决策',
  constraint: 'constraint 约束',
  contract: 'contract 契约',
};

export function FormatStatusBadge({ metadata }: { metadata: Record<string, unknown> }) {
  const [notesOpen, setNotesOpen] = useState(false);
  const repaired = metadata.format_repaired === true;
  const rawNotes = metadata.format_notes;
  const notes: string[] = Array.isArray(rawNotes)
    ? rawNotes.map((n) => String(n)).filter(Boolean)
    : typeof rawNotes === 'string' && rawNotes.trim()
    ? [rawNotes.trim()]
    : [];
  const tooltip = repaired
    ? notes.length > 0
      ? `格式修正说明:\n${notes.join('\n')}`
      : '后端已对非标准 JSON 字段进行容错归一，记忆未丢失。'
    : '字段符合规范 JSON 格式，未触发自动修正';

  return (
    <div className="inline-flex flex-col items-start gap-1" data-testid="format-status-wrap">
      <button
        type="button"
        title={tooltip}
        onClick={() => {
          if (notes.length > 0 || repaired) setNotesOpen((v) => !v);
        }}
        className="inline-flex items-center rounded-md transition-opacity hover:opacity-85"
        data-testid={repaired ? 'format-repaired-badge' : 'format-clean-badge'}
        aria-expanded={notesOpen}
      >
        {repaired ? (
          <span className="inline-flex items-center gap-1.5 rounded-md border border-amber-200 bg-amber-50 px-2 py-0.5 text-xs font-medium text-amber-800 dark:border-amber-500/25 dark:bg-amber-500/10 dark:text-amber-300">
            <Sparkles className="h-3 w-3" />
            格式已自动修正
          </span>
        ) : (
          <span className="inline-flex items-center gap-1 rounded-md border border-border bg-muted/50 px-2 py-0.5 text-[11px] font-medium text-text-muted">
            规范格式
          </span>
        )}
      </button>
      {notesOpen && repaired && notes.length > 0 && (
        <ul className="w-full rounded-md border border-amber-200/80 bg-amber-50/60 px-2.5 py-1.5 font-mono text-[11px] leading-4 text-amber-900 dark:border-amber-500/25 dark:bg-amber-500/10 dark:text-amber-200" data-testid="format-notes-list">
          {notes.map((note, i) => (
            <li key={i} className="break-all">· {note}</li>
          ))}
        </ul>
      )}
    </div>
  );
}

export function RelationshipLine({ relationship }: { relationship?: MemoryRelationship | null }) {
  const formatted = formatRelationship(relationship);
  if (!formatted || !relationship) return null;
  return (
    <div
      className="mt-3 flex flex-wrap items-center gap-2 rounded-lg border border-indigo-200/80 bg-indigo-50/60 px-2.5 py-1.5 text-xs text-indigo-900 dark:border-indigo-500/25 dark:bg-indigo-500/10 dark:text-indigo-200"
      data-testid="relationship-chip"
    >
      <GitBranch className="h-3.5 w-3.5 shrink-0 text-indigo-500 dark:text-indigo-300" />
      <span className="font-medium">关系:</span>
      <span className="rounded bg-card/80 px-1.5 py-0.5 font-mono font-medium text-text-primary">{relationship.subject}</span>
      <span className="font-mono text-text-muted">→</span>
      <span className="rounded bg-indigo-100 px-1.5 py-0.5 font-mono font-semibold text-indigo-800 dark:bg-indigo-500/20 dark:text-indigo-200">
        {relationship.relation}
      </span>
      <span className="font-mono text-text-muted">→</span>
      <span className="rounded bg-card/80 px-1.5 py-0.5 font-mono font-medium text-text-primary">{relationship.object}</span>
      <span className="sr-only">{formatted}</span>
    </div>
  );
}

function TemporalCell({
  label,
  field,
  children,
  icon: Icon = Clock,
}: {
  label: string;
  field: string;
  children: React.ReactNode;
  icon?: React.ComponentType<{ className?: string }>;
}) {
  return (
    <div className="min-w-0 space-y-1">
      <div className="flex items-center gap-1.5 text-[11px] font-medium text-text-muted">
        <Icon className="h-3 w-3 shrink-0" />
        <span>{label}</span>
        <span className="hidden font-mono text-[10px] text-text-muted/80 xl:inline">({field})</span>
      </div>
      <div className="break-words text-xs leading-5 text-text-secondary">{children}</div>
    </div>
  );
}

export function TemporalTimelineFooter({ tier, data }: { tier: MemoryHit['tier']; data: MemoryHit['data'] }) {
  if (tier === 'preferences') {
    const p = data as PreferenceData;
    return (
      <div
        className="mt-4 grid grid-cols-1 gap-3 rounded-lg border bg-muted/35 px-3 py-2.5 sm:grid-cols-2 xl:grid-cols-4"
        data-testid="temporal-timeline"
      >
        <TemporalCell label="发生时间" field="occurred_at">
          <TimeDisplay value={(p as Record<string, unknown>).occurred_at as string | null | undefined} emptyText="未知" />
        </TemporalCell>
        <TemporalCell label="记录/更新时间" field="recorded_at">
          <div className="space-y-0.5">
            <div className="flex flex-wrap items-baseline gap-1">
              <span className="text-[10px] text-text-muted">记录</span>
              <TimeDisplay value={p.recorded_at ?? p.created_at} emptyText="未知" />
            </div>
            {p.updated_at && (
              <div className="flex flex-wrap items-baseline gap-1">
                <span className="text-[10px] text-text-muted">更新</span>
                <TimeDisplay value={p.updated_at} emptyText="未知" />
              </div>
            )}
          </div>
        </TemporalCell>
        <TemporalCell label="生效窗口" field="valid_from~valid_until" icon={CalendarClock}>
          {p.valid_from || p.valid_until ? (
            <div className="space-y-0.5">
              <div className="flex flex-wrap items-baseline gap-1">
                <span className="text-[10px] text-text-muted">从</span>
                <TimeDisplay value={p.valid_from} emptyText="不限" />
              </div>
              <div className="flex flex-wrap items-baseline gap-1">
                <span className="text-[10px] text-text-muted">至</span>
                <TimeDisplay value={p.valid_until} emptyText="不限" />
              </div>
            </div>
          ) : (
            <span className="text-text-muted">未设置</span>
          )}
        </TemporalCell>
        <TemporalCell label="过期时间" field="expires_at">
          <TimeDisplay value={p.expires_at} emptyText="永不过期" />
        </TemporalCell>
      </div>
    );
  }

  if (tier === 'semantic') {
    const s = data as SemanticData;
    return (
      <div
        className="mt-4 grid grid-cols-1 gap-3 rounded-lg border bg-muted/35 px-3 py-2.5 sm:grid-cols-2 xl:grid-cols-4"
        data-testid="temporal-timeline"
      >
        <TemporalCell label="发生时间" field="occurred_at">
          <TimeDisplay value={s.occurred_at} emptyText="未知" />
        </TemporalCell>
        <TemporalCell label="记录/创建时间" field="recorded_at">
          <div className="space-y-0.5">
            <div className="flex flex-wrap items-baseline gap-1">
              <span className="text-[10px] text-text-muted">记录</span>
              <TimeDisplay value={s.recorded_at} emptyText="未知" />
            </div>
            <div className="flex flex-wrap items-baseline gap-1">
              <span className="text-[10px] text-text-muted">创建</span>
              <TimeDisplay value={s.created_at} emptyText="未知" />
            </div>
          </div>
        </TemporalCell>
        <TemporalCell label="生效窗口" field="valid_from~valid_until" icon={CalendarClock}>
          {s.valid_from || s.valid_until ? (
            <div className="space-y-0.5">
              <div className="flex flex-wrap items-baseline gap-1">
                <span className="text-[10px] text-text-muted">从</span>
                <TimeDisplay value={s.valid_from} emptyText="不限" />
              </div>
              <div className="flex flex-wrap items-baseline gap-1">
                <span className="text-[10px] text-text-muted">至</span>
                <TimeDisplay value={s.valid_until} emptyText="不限" />
              </div>
            </div>
          ) : (
            <span className="text-text-muted">未设置</span>
          )}
        </TemporalCell>
        <TemporalCell label="过期时间" field="expires_at">
          <TimeDisplay value={s.expires_at} emptyText="永不过期" />
        </TemporalCell>
      </div>
    );
  }

  const st = data as StmData;
  const rangeText = (() => {
    if (st.occurred_from || st.occurred_to) {
      return (
        <div className="space-y-0.5">
          {st.occurred_from && (
            <div className="flex flex-wrap items-baseline gap-1">
              <span className="text-[10px] text-text-muted">起</span>
              <TimeDisplay value={st.occurred_from} emptyText="未知" />
            </div>
          )}
          {st.occurred_to && (
            <div className="flex flex-wrap items-baseline gap-1">
              <span className="text-[10px] text-text-muted">止</span>
              <TimeDisplay value={st.occurred_to} emptyText="未知" />
            </div>
          )}
        </div>
      );
    }
    return null;
  })();

  return (
    <div
      className="mt-4 grid grid-cols-1 gap-3 rounded-lg border bg-muted/35 px-3 py-2.5 sm:grid-cols-2 xl:grid-cols-4"
      data-testid="temporal-timeline"
    >
      <TemporalCell label="发生时间" field="occurred_at / occurred_from">
        {st.occurred_at ? (
          <TimeDisplay value={st.occurred_at} emptyText="未知" />
        ) : rangeText ? (
          rangeText
        ) : (
          <TimeDisplay value={null} emptyText="未知" />
        )}
      </TemporalCell>
      <TemporalCell label="记录/创建时间" field="recorded_at">
        <div className="space-y-0.5">
          <div className="flex flex-wrap items-baseline gap-1">
            <span className="text-[10px] text-text-muted">记录</span>
            <TimeDisplay value={st.recorded_at} emptyText="未知" />
          </div>
          <div className="flex flex-wrap items-baseline gap-1">
            <span className="text-[10px] text-text-muted">创建</span>
            <TimeDisplay value={st.created_at} emptyText="未知" />
          </div>
        </div>
      </TemporalCell>
      <TemporalCell label="覆盖轮次 / 过期" field="turns / expires_at" icon={Hash}>
        <div className="space-y-0.5">
          <div className="font-mono text-xs">
            {st.covers_from_turn != null || st.covers_to_turn != null
              ? `${st.covers_from_turn ?? '?'}–${st.covers_to_turn ?? '?'}`
              : '轮次未知'}
          </div>
          <div className="flex flex-wrap items-baseline gap-1">
            <span className="text-[10px] text-text-muted">过期</span>
            <TimeDisplay value={st.expires_at} emptyText="永不过期" />
          </div>
        </div>
      </TemporalCell>
      <TemporalCell label="会话" field="conversation_id">
        <span className="break-all font-mono text-xs">{st.conversation_id || '未知'}</span>
      </TemporalCell>
    </div>
  );
}

function PreferenceBody({ data }: { data: PreferenceData }) {
  const isComplex = data.value !== null && typeof data.value === 'object';
  return (
    <div className="space-y-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-xs font-medium text-text-muted">Key</span>
        <code className="rounded-md bg-indigo-50 px-2 py-0.5 font-mono text-xs font-semibold text-indigo-700 dark:bg-indigo-500/15 dark:text-indigo-300">
          {data.key || '(空 key)'}
        </code>
        {data.type && <Badge variant="outline">{data.type}</Badge>}
        {data.user_id && (
          <span className="font-mono text-xs text-text-muted">用户: {data.user_id}</span>
        )}
      </div>
      <div className="rounded-lg border bg-muted/20 px-3 py-2.5">
        <p className="mb-1 text-[11px] font-medium text-text-muted">值 (value)</p>
        {isComplex ? (
          <pre className="max-h-56 overflow-auto whitespace-pre-wrap break-all font-mono text-xs leading-5 text-text-primary">
            {JSON.stringify(data.value, null, 2)}
          </pre>
        ) : (
          <p className="break-words font-mono text-sm text-text-primary" data-testid="preference-value">
            {data.value === null ? <span className="text-text-muted">null</span> : String(data.value)}
          </p>
        )}
      </div>
    </div>
  );
}

function SemanticBody({ data }: { data: SemanticData }) {
  const pct = Math.round((data.importance ?? 0) * 100);
  return (
    <div className="space-y-2.5">
      <p className="text-sm leading-6 text-text-primary">{data.text || '(空文本)'}</p>
      <div className="flex flex-wrap items-center gap-2">
        <Badge variant="success">{CATEGORY_LABELS[data.category] || data.category}</Badge>
        <div className="flex items-center gap-2 text-xs text-text-muted" title={`重要性 importance = ${data.importance}`}>
          <Sparkles className="h-3 w-3" />
          <span>重要性 {Number(data.importance).toFixed(2)}</span>
          <span className="h-1.5 w-20 overflow-hidden rounded-full bg-muted">
            <span
              className="block h-full rounded-full bg-emerald-500 transition-all"
              style={{ width: `${Math.min(100, Math.max(0, pct))}%` }}
            />
          </span>
        </div>
        {data.source && <span className="text-xs text-text-muted">来源: {data.source}</span>}
      </div>
      {data.tags && data.tags.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {data.tags.map((tag) => (
            <span
              key={tag}
              className="rounded-md border bg-muted/60 px-1.5 py-0.5 font-mono text-[11px] text-text-secondary"
            >
              #{tag}
            </span>
          ))}
        </div>
      )}
      {data.supersedes && data.supersedes.length > 0 && (
        <p className="text-xs text-text-muted">取代 (supersedes): {data.supersedes.join(', ')}</p>
      )}
      <RelationshipLine relationship={data.relationship} />
    </div>
  );
}

function StmBody({ data }: { data: StmData }) {
  const from = data.covers_from_turn ?? null;
  const to = data.covers_to_turn ?? null;
  return (
    <div className="space-y-2.5">
      <p className="text-sm leading-6 text-text-primary">{data.summary || '(空摘要)'}</p>
      <div className="flex flex-wrap items-center gap-2 text-xs text-text-muted">
        <span className="inline-flex items-center gap-1.5 rounded-md border bg-muted/50 px-2 py-0.5 font-medium text-text-secondary">
          <Hash className="h-3 w-3" />
          覆盖轮次:{' '}
          <span className="font-mono text-text-primary">
            {from !== null || to !== null ? `${from ?? '?'}–${to ?? '?'}` : '未知'}
          </span>
        </span>
        {data.conversation_id && (
          <span className="font-mono">会话: {data.conversation_id}</span>
        )}
        {data.round_id !== null && data.round_id !== undefined && data.round_id !== '' && (
          <span className="font-mono">round: {String(data.round_id)}</span>
        )}
      </div>
      {data.key_points && data.key_points.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {data.key_points.map((point, i) => (
            <span
              key={`${i}-${point}`}
              className="rounded-md border border-amber-200/70 bg-amber-50/70 px-2 py-0.5 text-[11px] text-amber-900 dark:border-amber-500/25 dark:bg-amber-500/10 dark:text-amber-200"
            >
              {point}
            </span>
          ))}
        </div>
      )}
      <RelationshipLine relationship={data.relationship} />
    </div>
  );
}

interface MemoryCardProps {
  hit: MemoryHit;
  index?: number;
  className?: string;
}

export function MemoryCard({ hit, index = 0, className }: MemoryCardProps) {
  const [rawOpen, setRawOpen] = useState(false);
  const meta = TIER_META[hit.tier];

  return (
    <Card
      className={cn('p-4 transition-shadow hover:shadow-md sm:p-5', className)}
      data-testid={`memory-card-${hit.tier}`}
    >
      <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <Badge variant={meta.badgeVariant} dot>
            {meta.label}
          </Badge>
          <span className="font-mono text-xs font-semibold text-text-secondary">{hit.tier}</span>
          {hit.scope && <Badge variant="outline">scope: {hit.scope}</Badge>}
          {hit.score !== undefined && (
            <span className="font-mono text-xs text-text-muted">score: {hit.score.toFixed(3)}</span>
          )}
          <FormatStatusBadge metadata={hit.metadata} />
        </div>
        <span className="max-w-full truncate font-mono text-[11px] text-text-muted" title={hit.entry_id}>
          #{index + 1} · {hit.entry_id}
        </span>
      </div>

      {hit.tier === 'preferences' && <PreferenceBody data={hit.data as PreferenceData} />}
      {hit.tier === 'semantic' && <SemanticBody data={hit.data as SemanticData} />}
      {hit.tier === 'stm' && <StmBody data={hit.data as StmData} />}

      <TemporalTimelineFooter tier={hit.tier} data={hit.data} />

      <div className="mt-3">
        <button
          type="button"
          aria-expanded={rawOpen}
          onClick={() => setRawOpen((v) => !v)}
          className="inline-flex items-center gap-1.5 rounded-md px-2 py-1 text-xs font-medium text-text-muted transition-colors hover:bg-muted hover:text-text-primary"
        >
          {rawOpen ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
          <Braces className="h-3.5 w-3.5" />
          原始 JSON (data / metadata)
        </button>
        {rawOpen && (
          <div className="mt-2 grid grid-cols-1 gap-3 lg:grid-cols-2">
            <JsonView data={hit.data} label="h.data (canonical)" defaultExpanded maxDepth={4} maxHeight="18rem" />
            <JsonView data={hit.metadata} label="h.metadata" defaultExpanded maxDepth={3} maxHeight="18rem" />
          </div>
        )}
      </div>
    </Card>
  );
}

/** Renders an STM `/read` item wrapped in the same card layout. */
export function StmItemCard({ item, index }: { item: StmData; index: number }) {
  const hit: MemoryHit = {
    entry_id: item.entry_id || `stm-${index}`,
    tier: 'stm',
    data: item,
    metadata: {},
    created_at: item.created_at ?? null,
  };
  return <MemoryCard hit={hit} index={index} />;
}
