'use client';

import { useState } from 'react';
import { AlertTriangle, Layers, Lock, Unlock } from 'lucide-react';
import type { MemoryContextData } from '@/lib/memory';
import { Badge } from '@/components/ui/Badge';
import { JsonView } from '@/components/ui/JsonView';
import { cn } from '@/lib/utils';

export function ContextStatusBadges({
  ctx,
  latencyMs,
}: {
  ctx: Pick<MemoryContextData, 'degraded' | 'prefix_stable' | 'prompt_chars' | 'recall_mode'> | null;
  latencyMs?: number | null;
}) {
  if (!ctx) return null;
  return (
    <div className="flex flex-wrap items-center gap-2" data-testid="context-status-badges">
      {ctx.degraded !== undefined && (
        <Badge variant={ctx.degraded ? 'warning' : 'success'} dot data-testid="context-degraded-badge">
          {ctx.degraded ? '降级模式 (degraded=true)' : '正常 (degraded=false)'}
        </Badge>
      )}
      {ctx.prefix_stable !== undefined && (
        <Badge variant={ctx.prefix_stable ? 'info' : 'default'}>
          {ctx.prefix_stable ? <Lock className="mr-1 inline h-3 w-3" /> : <Unlock className="mr-1 inline h-3 w-3" />}
          prefix_stable={String(ctx.prefix_stable)}
        </Badge>
      )}
      {ctx.prompt_chars !== undefined && (
        <Badge variant="outline">prompt_chars: {ctx.prompt_chars}</Badge>
      )}
      {ctx.recall_mode && <Badge variant="outline">recall_mode: {ctx.recall_mode}</Badge>}
      {latencyMs !== undefined && latencyMs !== null && (
        <span className="font-mono text-xs text-text-muted">{latencyMs} ms</span>
      )}
    </div>
  );
}

export function ContextContentBody({ ctx, stacked = false }: { ctx: MemoryContextData; stacked?: boolean }) {
  const hasPrefixParts = Boolean(ctx.stable_prefix || ctx.dynamic_context);
  return (
    <div className="space-y-4">
      {hasPrefixParts && (
        <div className={stacked ? 'grid grid-cols-1 gap-3' : 'grid grid-cols-1 gap-4 md:grid-cols-2'}>
          {ctx.stable_prefix !== undefined && (
            <div className="overflow-hidden rounded-xl border">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1 border-b bg-muted/50 px-3 py-2 text-xs font-semibold text-text-secondary">
                <Lock className="h-3.5 w-3.5 shrink-0 text-indigo-500" />
                <span>稳定前缀 (stable_prefix)</span>
                <span className="ml-auto font-mono font-normal text-text-muted">{ctx.stable_prefix.length} chars</span>
              </div>
              <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-words bg-card p-3 font-mono text-xs leading-5 text-text-primary">
                {ctx.stable_prefix || '(空)'}
              </pre>
            </div>
          )}
          {ctx.dynamic_context !== undefined && (
            <div className="overflow-hidden rounded-xl border">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1 border-b bg-muted/50 px-3 py-2 text-xs font-semibold text-text-secondary">
                <Layers className="h-3.5 w-3.5 shrink-0 text-emerald-500" />
                <span>动态上下文 (dynamic_context)</span>
                <span className="ml-auto font-mono font-normal text-text-muted">{ctx.dynamic_context.length} chars</span>
              </div>
              <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-words bg-card p-3 font-mono text-xs leading-5 text-text-primary">
                {ctx.dynamic_context || '(空)'}
              </pre>
            </div>
          )}
        </div>
      )}

      <div className="overflow-hidden rounded-xl border">
        <div className="border-b bg-muted/40 px-3 py-2 text-xs font-semibold text-text-secondary">
          合成上下文内容 (content)
        </div>
        <pre
          className={cn(
            'max-h-[32rem] overflow-auto whitespace-pre-wrap break-words bg-card p-4 text-xs leading-6 text-text-primary'
          )}
          data-testid="context-content"
        >
          {ctx.content || '(本次未返回上下文文本内容)'}
        </pre>
      </div>

      {ctx.degraded && (
        <div className="flex items-start gap-2 rounded-lg border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>部分记忆通道本次未能返回结果（降级运行），Agent 仍可继续对话，上下文可能不完整。</span>
        </div>
      )}

      {ctx.state && Object.keys(ctx.state).length > 0 && (
        <JsonView data={ctx.state} label="state（通道状态元数据）" maxHeight="14rem" />
      )}
    </div>
  );
}
