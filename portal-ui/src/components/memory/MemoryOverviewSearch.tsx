'use client';

import { useCallback, useEffect, useMemo, useState } from 'react';
import { BookMarked, Braces, Database, Info, Loader2, MessageSquareText, RefreshCw, RotateCcw, Search, SlidersHorizontal } from 'lucide-react';
import {
  getMemoryStats,
  memorySearch,
  rebuildMemoryIndex,
} from '@/lib/api';
import {
  formatBytes,
  normalizeMemoryStats,
  TIER_META,
  type MemoryHit,
  type MemoryTier,
  type NormalizedMemoryStats,
} from '@/lib/memory';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader } from '@/components/ui/Card';
import { EmptyState } from '@/components/ui/EmptyState';
import { Input } from '@/components/ui/Input';
import { useToast } from '@/components/ui/Toast';
import { MemoryCard } from './MemoryCard';

const TIER_ICONS: Record<MemoryTier, React.ComponentType<{ className?: string }>> = {
  preferences: SlidersHorizontal,
  semantic: BookMarked,
  stm: MessageSquareText,
};

type TierFilter = 'all' | MemoryTier;

interface MemoryOverviewSearchProps {
  externalQuery?: { query: string; nonce: number } | null;
}

export function MemoryOverviewSearch({ externalQuery }: MemoryOverviewSearchProps) {
  const { addToast } = useToast();
  const [stats, setStats] = useState<NormalizedMemoryStats | null>(null);
  const [statsLoading, setStatsLoading] = useState(true);
  const [statsError, setStatsError] = useState<string | null>(null);
  const [rebuilding, setRebuilding] = useState(false);

  const [query, setQuery] = useState('');
  const [tierFilter, setTierFilter] = useState<TierFilter>('all');
  const [asOf, setAsOf] = useState('');
  const [validAt, setValidAt] = useState('');
  const [entity, setEntity] = useState('');
  const [relation, setRelation] = useState('');
  const [includeSuperseded, setIncludeSuperseded] = useState(false);
  const [topK, setTopK] = useState(20);

  const [searching, setSearching] = useState(false);
  const [hits, setHits] = useState<MemoryHit[] | null>(null);
  const [searchError, setSearchError] = useState<string | null>(null);
  const [lastLatencyMs, setLastLatencyMs] = useState<number | null>(null);

  const fetchStats = useCallback(async () => {
    try {
      setStatsError(null);
      const res = await getMemoryStats();
      setStats(normalizeMemoryStats(res));
    } catch (err) {
      setStatsError(err instanceof Error ? err.message : 'Failed to load memory stats');
      setStats(null);
    } finally {
      setStatsLoading(false);
    }
  }, []);

  useEffect(() => {
    void fetchStats();
  }, [fetchStats]);

  const handleRebuild = async () => {
    setRebuilding(true);
    try {
      await rebuildMemoryIndex();
      addToast('索引重建已触发 (Index rebuild started)', 'success');
      await fetchStats();
    } catch (err) {
      addToast(err instanceof Error ? err.message : '索引重建失败', 'error');
    } finally {
      setRebuilding(false);
    }
  };

  const runSearch = useCallback(
    async (overrideQuery?: string) => {
      const q = (overrideQuery ?? query).trim();
      if (!q) {
        addToast('请输入检索关键词 (Please enter a search query)', 'warning');
        return;
      }
      setSearching(true);
      setSearchError(null);
      const start = performance.now();
      try {
        const tiers: MemoryTier[] =
          tierFilter === 'all' ? ['preferences', 'semantic', 'stm'] : [tierFilter];
        const res = await memorySearch({
          query: q,
          top_k: topK,
          tiers,
          as_of: asOf || undefined,
          valid_at: validAt || undefined,
          include_superseded: includeSuperseded || undefined,
          entity: entity.trim() || undefined,
          relation: relation.trim() || undefined,
        });
        const rawHits = res.data.hits || [];
        // Backend already filters entity/relation; applying the same rule client-side
        // keeps results consistent even with non-filtering proxy layers.
        const entityNeedle = entity.trim().toLowerCase();
        const relationNeedle = relation.trim().toLowerCase();
        const filtered = rawHits.filter((hit) => {
          if (!entityNeedle && !relationNeedle) return true;
          const rel =
            (hit.data as { relationship?: { subject?: string; relation?: string; object?: string } | null })
              .relationship || null;
          const meta = hit.metadata || {};
          const subj = String(rel?.subject || meta.subject || '').toLowerCase();
          const obj = String(rel?.object || meta.object || '').toLowerCase();
          const relType = String(rel?.relation || meta.relation || '').toLowerCase();
          if (entityNeedle && !subj.includes(entityNeedle) && !obj.includes(entityNeedle)) return false;
          if (relationNeedle && !relType.includes(relationNeedle)) return false;
          return true;
        });
        setHits(filtered);
        setLastLatencyMs(Math.round(performance.now() - start));
        addToast(
          filtered.length > 0
            ? `找到 ${filtered.length} 条匹配记忆`
            : '未找到匹配记忆 (0 results)',
          filtered.length > 0 ? 'success' : 'info'
        );
      } catch (err) {
        setHits([]);
        setSearchError(err instanceof Error ? err.message : 'Memory search failed');
        addToast(`检索失败: ${err instanceof Error ? err.message : 'Unknown error'}`, 'error');
      } finally {
        setSearching(false);
      }
    },
    [addToast, asOf, entity, includeSuperseded, query, relation, tierFilter, topK, validAt]
  );

  useEffect(() => {
    if (externalQuery && externalQuery.query.trim()) {
      setQuery(externalQuery.query);
      setTierFilter('all');
      void runSearch(externalQuery.query);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [externalQuery?.nonce]);

  const indexLabel = useMemo(() => {
    if (!stats || !stats.index.available) return { text: '派生索引状态未上报', variant: 'default' as const };
    if (stats.index.stale) return { text: '索引可能过期 (Stale)', variant: 'warning' as const };
    return { text: '索引健康 (Healthy)', variant: 'success' as const };
  }, [stats]);

  const tierCards = useMemo(() => {
    if (!stats) return [];
    const totalCount = stats.totalCount || 0;
    return (['preferences', 'semantic', 'stm'] as MemoryTier[]).map((tier) => {
      const t = stats[tier];
      const share = totalCount > 0 ? Math.round((t.count / totalCount) * 100) : 0;
      return {
        tier,
        meta: TIER_META[tier],
        Icon: TIER_ICONS[tier],
        count: t.count,
        size: t.size_bytes,
        share,
      };
    });
  }, [stats]);

  return (
    <div className="space-y-6">
      {/* 3-tier stats cards */}
      <div>
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2 text-xs text-text-muted">
            <Database className="h-3.5 w-3.5" />
            <span>三层 JSON 记忆总览（仅 preferences / semantic / stm）</span>
            {stats && (
              <>
                <Badge variant="outline">总计 {stats.totalCount.toLocaleString()} 条</Badge>
                <Badge variant="outline">{formatBytes(stats.totalSizeBytes)}</Badge>
              </>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Badge variant={indexLabel.variant} dot>
              {indexLabel.text}
            </Badge>
            <Button variant="secondary" size="sm" onClick={fetchStats} loading={statsLoading}>
              <RefreshCw className="h-3.5 w-3.5" />
              刷新统计
            </Button>
            <Button variant="secondary" size="sm" aria-label="Rebuild Index" onClick={handleRebuild} loading={rebuilding}>
              重建索引 (Rebuild Index)
            </Button>
          </div>
        </div>

        {statsError && (
          <div className="mb-3 flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 px-3 py-2.5 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200" role="status">
            <Info className="mt-0.5 h-4 w-4 shrink-0" />
            <div>
              <p className="font-medium">无法获取记忆统计，仍可继续使用检索与写入功能。</p>
              <p className="mt-0.5 break-all font-mono text-[11px] opacity-80">{statsError}</p>
            </div>
          </div>
        )}

        <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
          {(statsLoading && !stats ? (['preferences', 'semantic', 'stm'] as MemoryTier[]).map((tier) => ({
            tier,
            meta: TIER_META[tier],
            Icon: TIER_ICONS[tier],
            count: null as number | null,
            size: 0,
            share: 0,
          })) : tierCards).map((item) => (
            <Card key={item.tier} className="relative overflow-hidden p-4">
              <div className="flex items-start justify-between gap-3">
                <div className="flex items-center gap-3">
                  <div className="flex h-10 w-10 items-center justify-center rounded-lg bg-primary/10 text-primary">
                    <item.Icon className="h-5 w-5" />
                  </div>
                  <div>
                    <h3 className="text-sm font-semibold text-text-primary">{item.meta.label}</h3>
                    <p className="font-mono text-xs text-text-muted">{item.meta.english}</p>
                  </div>
                </div>
                <Badge variant={item.meta.badgeVariant}>scope: {item.meta.scope}</Badge>
              </div>
              <p className="mt-3 text-xs leading-5 text-text-muted">{item.meta.description}</p>
              <div className="mt-4 flex items-end justify-between">
                <div>
                  <p className="text-2xl font-semibold tracking-tight text-text-primary tabular-nums" data-testid={`stat-count-${item.tier}`}>
                    {item.count === null ? '…' : item.count.toLocaleString()}
                  </p>
                  <p className="text-xs text-text-muted">条目数 · 占用 {stats ? formatBytes(item.size) : '—'}</p>
                </div>
                <span className="font-mono text-xs text-text-muted">{item.share}%</span>
              </div>
              <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-muted">
                <div className="h-full rounded-full bg-primary transition-all" style={{ width: `${item.share}%` }} />
              </div>
            </Card>
          ))}
        </div>
      </div>

      {/* Search panel */}
      <Card>
        <CardHeader
          title="跨层记忆检索"
          description="支持关键词检索、层级过滤、双时态回溯（as_of 记录时间 / valid_at 事件生效时间）与关系三元组筛选。"
          action={<Badge variant="info">POST /v1/memory/search</Badge>}
        />
        <CardContent className="space-y-5">
          <div className="flex flex-col gap-3 md:flex-row">
            <div className="relative flex-1">
              <Search className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-text-muted" />
              <input
                type="text"
                aria-label="搜索记忆"
                placeholder="搜索记忆关键词... (例如: 偏好 / 架构决策 / 部署约束)"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    void runSearch();
                  }
                }}
                className="h-10 w-full rounded-lg border bg-card pl-10 pr-3 text-sm text-text-primary shadow-sm placeholder:text-text-muted focus:border-ring/60 focus:outline-none focus:ring-2 focus:ring-ring/15"
              />
            </div>

            {/* Accessible tier select kept in sync with pills */}
            <select
              aria-label="Memory tier"
              value={tierFilter}
              onChange={(e) => setTierFilter(e.target.value as TierFilter)}
              className="h-10 rounded-lg border bg-card px-3 text-sm text-text-primary shadow-sm focus:border-ring/60 focus:outline-none focus:ring-2 focus:ring-ring/15 md:w-52"
            >
              <option value="all">全部 (All 3 Tiers)</option>
              <option value="preferences">preferences (用户偏好)</option>
              <option value="semantic">semantic (长期事实)</option>
              <option value="stm">stm (会话摘要)</option>
            </select>

            <Button aria-label="Search" onClick={() => void runSearch()} loading={searching} size="lg">
              {!searching && <Search className="h-4 w-4" />}
              搜索 (Search)
            </Button>
          </div>

          {/* Tier pills */}
          <div className="flex flex-wrap items-center gap-2">
            <span className="mr-1 text-xs font-medium text-text-muted">层级筛选:</span>
            {(
              [
                { value: 'all', label: '全部' },
                { value: 'preferences', label: 'preferences' },
                { value: 'semantic', label: 'semantic' },
                { value: 'stm', label: 'stm' },
              ] as Array<{ value: TierFilter; label: string }>
            ).map((pill) => (
              <button
                key={pill.value}
                type="button"
                aria-pressed={tierFilter === pill.value}
                onClick={() => setTierFilter(pill.value)}
                className={`rounded-full border px-3 py-1 text-xs font-medium transition-colors ${
                  tierFilter === pill.value
                    ? 'border-primary bg-primary text-primary-foreground shadow-sm'
                    : 'border-border bg-card text-text-secondary hover:bg-muted'
                }`}
              >
                {pill.label}
              </button>
            ))}
            <label className="ml-auto flex cursor-pointer items-center gap-2 text-xs text-text-secondary">
              <input
                type="checkbox"
                checked={includeSuperseded}
                onChange={(e) => setIncludeSuperseded(e.target.checked)}
                className="h-3.5 w-3.5 rounded border-border accent-indigo-600"
              />
              显示已取代记忆 (include_superseded)
            </label>
          </div>

          {/* Bitemporal & relationship filters */}
          <div className="rounded-xl border bg-muted/25 p-4">
            <p className="mb-3 flex items-center gap-1.5 text-xs font-semibold text-text-secondary">
              <SlidersHorizontal className="h-3.5 w-3.5" />
              高级过滤：双时态回溯与关系筛选（可选）
            </p>
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-4">
              <Input
                label="记录时间回溯 as_of"
                type="datetime-local"
                value={asOf}
                onChange={(e) => setAsOf(e.target.value)}
                aria-label="as_of"
                hint="回溯到该时刻“已记录”的记忆版本（事务时间）"
              />
              <Input
                label="事件生效时间 valid_at"
                type="datetime-local"
                value={validAt}
                onChange={(e) => setValidAt(e.target.value)}
                aria-label="valid_at"
                hint="只返回在该时刻“业务上有效”的记忆（有效时间）"
              />
              <Input
                label="关联实体 (Entity)"
                placeholder="billing-service"
                value={entity}
                onChange={(e) => setEntity(e.target.value)}
                hint="匹配 relationship.subject 或 object"
              />
              <Input
                label="关系类型 (Relation)"
                placeholder="depends_on / hosted_in"
                value={relation}
                onChange={(e) => setRelation(e.target.value)}
                hint="匹配 relationship.relation"
              />
            </div>
            <div className="mt-3 flex flex-wrap items-center justify-between gap-3">
              <p className="flex items-center gap-1.5 text-xs text-text-muted">
                <Info className="h-3.5 w-3.5" />
                按 relationship 三元组精确筛选相关记忆（不填则全部）
              </p>
              <div className="flex items-center gap-3">
                <label className="flex items-center gap-2 text-xs text-text-secondary">
                  top_k
                  <input
                    type="number"
                    min={1}
                    max={100}
                    value={topK}
                    onChange={(e) => setTopK(Math.max(1, Number(e.target.value) || 20))}
                    className="h-8 w-16 rounded-md border bg-card px-2 font-mono text-xs"
                  />
                </label>
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => {
                    setAsOf('');
                    setValidAt('');
                    setEntity('');
                    setRelation('');
                    setIncludeSuperseded(false);
                  }}
                >
                  <RotateCcw className="h-3.5 w-3.5" />
                  清空过滤
                </Button>
              </div>
            </div>
          </div>
        </CardContent>
      </Card>

      {/* Results */}
      {searchError && (
        <Card className="border-red-200 bg-red-50/50 p-4 text-sm text-red-700 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-300" data-testid="search-error">
          <p className="font-semibold">记忆检索失败</p>
          <p className="mt-1 break-all font-mono text-xs opacity-90">{searchError}</p>
        </Card>
      )}

      {hits !== null && !searchError && (
        <div className="space-y-4" data-testid="search-results">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <h3 className="text-sm font-semibold text-text-primary">检索结果</h3>
              <Badge variant="info">{hits.length} 条</Badge>
              {lastLatencyMs !== null && (
                <span className="font-mono text-xs text-text-muted">耗时 {lastLatencyMs} ms</span>
              )}
            </div>
            {(asOf || validAt) && (
              <div className="flex flex-wrap items-center gap-2 text-xs text-text-muted">
                <Braces className="h-3.5 w-3.5" />
                双时态视角：
                {asOf && <Badge variant="outline">as_of {new Date(asOf).toISOString()}</Badge>}
                {validAt && <Badge variant="outline">valid_at {new Date(validAt).toISOString()}</Badge>}
              </div>
            )}
          </div>

          {searching ? (
            <div className="flex items-center justify-center gap-2 rounded-xl border border-dashed py-12 text-sm text-text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              正在检索记忆...
            </div>
          ) : hits.length === 0 ? (
            <EmptyState
              icon={Search}
              title="没有匹配的记忆条目"
              description="尝试放宽关键词、切换为“全部”层级，或勾选“显示已取代记忆”。"
            />
          ) : (
            <div className="space-y-3">
              {hits.map((hit, idx) => (
                <MemoryCard key={`${hit.entry_id}-${idx}`} hit={hit} index={idx} />
              ))}
            </div>
          )}
        </div>
      )}

      {hits === null && (
        <EmptyState
          icon={Database}
          title="输入关键词开始检索三层记忆"
          description="每条结果都会按 tier 展示规范 JSON 字段（key/value、text/category/tags、summary/key_points）、relationship 三元组与双时态时间轴。"
        />
      )}
    </div>
  );
}
