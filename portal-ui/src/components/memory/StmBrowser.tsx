'use client';

import { useState } from 'react';
import { History, Loader2, MessageSquareText, Play } from 'lucide-react';
import { getMe, memoryRead } from '@/lib/api';
import { isPlainObject, normalizeStmReadItems, type StmData } from '@/lib/memory';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader } from '@/components/ui/Card';
import { EmptyState } from '@/components/ui/EmptyState';
import { Input } from '@/components/ui/Input';
import { useToast } from '@/components/ui/Toast';
import { StmItemCard } from './MemoryCard';

export function StmBrowser({ defaultUserId = '' }: { defaultUserId?: string }) {
  const { addToast } = useToast();
  const [conversationId, setConversationId] = useState('');
  const [userId, setUserId] = useState(defaultUserId);
  const [limit, setLimit] = useState(50);
  const [excludeRecentTurns, setExcludeRecentTurns] = useState(0);
  const [loading, setLoading] = useState(false);
  const [items, setItems] = useState<StmData[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [elapsedMs, setElapsedMs] = useState<number | null>(null);

  const handleLoad = async () => {
    const cid = conversationId.trim();
    if (!cid) {
      addToast('请输入 conversation_id 以读取会话摘要', 'warning');
      return;
    }
    setLoading(true);
    setError(null);
    const started = performance.now();
    try {
      let effectiveUserId = userId.trim();
      if (!effectiveUserId) {
        try {
          const me = await getMe();
          effectiveUserId = me.id || '';
        } catch {
          // getMe failure is fine — gateway derives user_id from JWT when omitted.
        }
      }
      const res = await memoryRead({
        tier: 'stm',
        conversation_id: cid,
        user_id: effectiveUserId || undefined,
        limit,
        exclude_recent_turns: excludeRecentTurns > 0 ? excludeRecentTurns : 0,
      });
      const list = normalizeStmReadItems(res);
      // Chronological order by occurred_at / recorded_at / covers_from_turn when timestamps exist.
      const sorted = [...list].sort((a, b) => {
        const ta = a.recorded_at || a.occurred_from || a.created_at || '';
        const tb = b.recorded_at || b.occurred_from || b.created_at || '';
        if (ta && tb && ta !== tb) return ta.localeCompare(tb);
        return (a.covers_from_turn ?? 0) - (b.covers_from_turn ?? 0);
      });
      setItems(sorted);
      setElapsedMs(Math.round(performance.now() - started));
      addToast(`已加载 ${sorted.length} 条会话摘要`, sorted.length ? 'success' : 'info');
    } catch (err) {
      setItems([]);
      setError(err instanceof Error ? err.message : '读取 STM 失败');
      addToast(`读取会话摘要失败: ${err instanceof Error ? err.message : 'Unknown error'}`, 'error');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div className="space-y-6">
      <Card>
        <CardHeader
          title="会话摘要浏览 (STM Browser)"
          description="通过 /v1/memory/read 按 conversation_id 读取私有会话摘要（tier=stm），按时间正序排列。semantic 请使用检索页。"
          action={<Badge variant="info">POST /v1/memory/read · tier=stm</Badge>}
        />
        <CardContent className="space-y-4">
          <div className="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-4">
            <Input
              label="会话 ID (conversation_id)"
              required
              placeholder="conv_2026_0001"
              value={conversationId}
              onChange={(e) => setConversationId(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  void handleLoad();
                }
              }}
              className="font-mono"
            />
            <Input
              label="归属用户 (user_id)"
              placeholder="留空默认当前登录用户；管理员可指定其他用户"
              value={userId}
              onChange={(e) => setUserId(e.target.value)}
            />
            <Input
              label="返回条数上限 (limit)"
              type="number"
              min={1}
              max={200}
              value={limit}
              onChange={(e) => setLimit(Math.max(1, Number(e.target.value) || 50))}
            />
            <Input
              label="跳过最近 N 轮 (exclude_recent_turns)"
              type="number"
              min={0}
              value={excludeRecentTurns}
              onChange={(e) => setExcludeRecentTurns(Math.max(0, Number(e.target.value) || 0))}
              hint="例如设为 2 可预览上下文压缩时跳过最近 2 轮后的摘要"
            />
          </div>
          <div className="flex flex-wrap items-center justify-between gap-3">
            <p className="flex items-center gap-1.5 text-xs text-text-muted">
              <History className="h-3.5 w-3.5" />
              每条摘要展示 15 个规范字段（summary / covers_from_turn–covers_to_turn / key_points / relationship 与双时态时间）。
            </p>
            <Button onClick={() => void handleLoad()} loading={loading}>
              {!loading && <Play className="h-3.5 w-3.5" />}
              加载会话摘要
            </Button>
          </div>
        </CardContent>
      </Card>

      {error && (
        <Card className="border-red-200 bg-red-50/50 p-4 text-sm text-red-700 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-300" role="alert">
          <p className="font-semibold">读取会话摘要失败</p>
          <p className="mt-1 break-all font-mono text-xs">{error}</p>
        </Card>
      )}

      {items !== null && !error && (
        <div className="space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <h3 className="text-sm font-semibold text-text-primary">时间轴摘要</h3>
              <Badge variant="warning">{items.length} 条</Badge>
              {excludeRecentTurns > 0 && (
                <Badge variant="outline">已跳过最近 {excludeRecentTurns} 轮</Badge>
              )}
              {elapsedMs !== null && <span className="font-mono text-xs text-text-muted">{elapsedMs} ms</span>}
            </div>
          </div>

          {loading ? (
            <div className="flex items-center justify-center gap-2 rounded-xl border border-dashed py-12 text-sm text-text-muted">
              <Loader2 className="h-4 w-4 animate-spin" />
              正在读取会话摘要...
            </div>
          ) : items.length === 0 ? (
            <EmptyState
              icon={MessageSquareText}
              title="该会话暂无摘要记录"
              description="确认 conversation_id 是否正确，或调低 exclude_recent_turns（跳过最近 N 轮可能过滤了全部结果）。"
            />
          ) : (
            <ol className="relative ml-3 space-y-4 border-l-2 border-border pl-5">
              {items.map((item, idx) => (
                <li key={item.entry_id || idx} className="relative">
                  <span className="absolute -left-[31px] top-5 flex h-5 w-5 items-center justify-center rounded-full border bg-card text-[10px] font-semibold text-text-muted ring-4 ring-background">
                    {idx + 1}
                  </span>
                  <StmItemCard item={item} index={idx} />
                </li>
              ))}
            </ol>
          )}
        </div>
      )}
    </div>
  );
}

/** Reads preferences map via `/v1/memory/read` with tier=preferences (helper for preview tooling). */
export function extractPreferenceMap(res: unknown): Record<string, unknown> {
  if (!isPlainObject(res)) return {};
  const data = isPlainObject(res.data) ? res.data : {};
  return isPlainObject(data.value) ? data.value : isPlainObject(data.items) ? data.items : {};
}
