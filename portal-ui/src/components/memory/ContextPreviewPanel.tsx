'use client';

import { useEffect, useState } from 'react';
import { FlaskConical, Loader2, Play } from 'lucide-react';
import { memoryContext, parseApiError } from '@/lib/api';
import type { MemoryContextData } from '@/lib/memory';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader } from '@/components/ui/Card';
import { Input, Textarea } from '@/components/ui/Input';
import { EmptyState } from '@/components/ui/EmptyState';
import { useToast } from '@/components/ui/Toast';
import { ContextContentBody, ContextStatusBadges } from './ContextResultView';

export function ContextPreviewPanel({ defaultUserId = '' }: { defaultUserId?: string }) {
  const { addToast } = useToast();
  const [query, setQuery] = useState('');
  const [conversationId, setConversationId] = useState('');
  const [userId, setUserId] = useState(defaultUserId);
  const [excludeRecentTurns, setExcludeRecentTurns] = useState(0);
  const [maxChars, setMaxChars] = useState(4000);
  const [includePreferences, setIncludePreferences] = useState(true);
  const [includeSemantic, setIncludeSemantic] = useState(true);
  const [includeStm, setIncludeStm] = useState(true);

  const [loading, setLoading] = useState(false);
  const [ctx, setCtx] = useState<MemoryContextData | null>(null);
  const [latencyMs, setLatencyMs] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (defaultUserId) setUserId((prev) => prev || defaultUserId);
  }, [defaultUserId]);

  const handleRun = async () => {
    setLoading(true);
    setError(null);
    const started = performance.now();
    try {
      const data = await memoryContext({
        query: query.trim(),
        user_id: userId.trim() || undefined,
        conversation_id: conversationId.trim() || undefined,
        exclude_recent_turns: excludeRecentTurns,
        max_chars: maxChars,
        include_preferences: includePreferences,
        include_semantic: includeSemantic,
        include_stm: includeStm,
      });
      setCtx(data);
      setLatencyMs(Math.round(performance.now() - started));
    } catch (err) {
      setCtx(null);
      setError(parseApiError(err).detail || '上下文预览失败');
    } finally {
      setLoading(false);
    }
  };


  return (
    <div className="grid grid-cols-1 gap-6 xl:grid-cols-[380px_minmax(0,1fr)]">
      <Card className="h-fit">
        <CardHeader
          title="上下文模拟器"
          description="调用 /v1/memory/context 查看三层记忆如何组合注入 Agent 提示词。"
          action={<FlaskConical className="h-4 w-4 text-primary" />}
        />
        <CardContent className="space-y-4">
          <Textarea
            label="当前查询 (query)"
            rows={3}
            placeholder="例如：用户喜欢什么风格的代码？本周部署约束是什么？"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
          <Input
            label="会话 ID (conversation_id)"
            placeholder="会话摘要(STM)通道需要 conversation_id"
            value={conversationId}
            onChange={(e) => setConversationId(e.target.value)}
            hint="STM 通道依赖会话 ID；未填时将不返回会话摘要"
          />
          <Input
            label="用户 ID (user_id)"
            placeholder="默认当前登录用户"
            value={userId}
            onChange={(e) => setUserId(e.target.value)}
            hint="偏好 (preferences) 通道按用户隔离"
          />
          <div className="grid grid-cols-2 gap-3">
            <Input
              label="跳过最近 N 轮"
              type="number"
              min={0}
              value={excludeRecentTurns}
              onChange={(e) => setExcludeRecentTurns(Math.max(0, Number(e.target.value) || 0))}
            />
            <Input
              label="最大字符数 (max_chars)"
              type="number"
              min={200}
              step={100}
              value={maxChars}
              onChange={(e) => setMaxChars(Math.max(200, Number(e.target.value) || 4000))}
            />
          </div>

          <div className="space-y-2 rounded-lg border bg-muted/30 p-3">
            <p className="text-xs font-medium text-text-secondary">启用记忆通道</p>
            {[
              { label: '偏好 (include_preferences)', checked: includePreferences, set: setIncludePreferences },
              { label: '长期事实 (include_semantic)', checked: includeSemantic, set: setIncludeSemantic },
              { label: '会话摘要 (include_stm)', checked: includeStm, set: setIncludeStm },
            ].map((item) => (
              <label key={item.label} className="flex cursor-pointer items-center gap-2 text-xs text-text-primary">
                <input
                  type="checkbox"
                  checked={item.checked}
                  onChange={(e) => item.set(e.target.checked)}
                  className="h-3.5 w-3.5 accent-indigo-600"
                />
                {item.label}
              </label>
            ))}
          </div>

          <Button className="w-full" size="lg" onClick={() => void handleRun()} loading={loading}>
            {!loading && <Play className="h-4 w-4" />}
            预览组合上下文
          </Button>
          {ctx?.backend_calls !== undefined && (
            <p className="text-center text-xs text-text-muted">后端通道调用次数: {ctx.backend_calls}</p>
          )}
          <Badge variant="outline" className="w-full justify-center py-1">
            POST /v1/memory/context
          </Badge>
        </CardContent>
      </Card>

      <div className="space-y-4">
        {error && (
          <Card className="border-red-200 bg-red-50/70 p-4 text-sm text-red-700 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-300" role="alert">
            <p className="font-semibold">上下文预览失败</p>
            <p className="mt-1 break-all font-mono text-xs">{error}</p>
          </Card>
        )}

        {loading && (
          <Card className="flex items-center justify-center gap-2 p-12 text-sm text-text-muted">
            <Loader2 className="h-4 w-4 animate-spin" />
            正在组装记忆上下文...
          </Card>
        )}

        {!loading && ctx && (
          <Card data-testid="context-preview-result">
            <CardHeader
              title="上下文预览结果"
              description="展示将注入模型的记忆内容、稳定前缀与动态段（只读预览，不会发送消息）。"
            />
            <CardContent className="space-y-4">
              <ContextStatusBadges ctx={ctx} latencyMs={latencyMs} />
              <ContextContentBody ctx={ctx} />
            </CardContent>
          </Card>
        )}

        {!loading && !ctx && !error && (
          <EmptyState
            icon={FlaskConical}
            title="填写左侧参数并点击「预览组合上下文」"
            description="可清楚看到偏好 (preferences)、长期事实 (semantic) 与会话摘要 (stm) 如何拼成稳定前缀与动态上下文，以及 prefix_stable / degraded / prompt_chars 状态。"
          />
        )}
      </div>
    </div>
  );
}
