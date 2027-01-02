'use client';

import { AlertTriangle, CheckCircle2, Info } from 'lucide-react';
import type { AdminUserActiveResponse, ByragSyncOutcome } from '@/lib/api';
import { cn } from '@/lib/utils';

export interface UserActionFeedback {
  username: string;
  action: 'disable' | 'enable';
  is_active?: boolean;
  tenant_id?: string;
  byrag_sync?: ByragSyncOutcome;
  httpStatus?: number;
  errorDetail?: string;
}

/**
 * Renders feedback from `/portal/v1/admin/users/{disable,enable}` responses,
 * clearly distinguishing local state changes from BY_RAG sync outcomes.
 */
export function UserSyncFeedbackCard({
  feedback,
  onDismiss,
}: {
  feedback: UserActionFeedback;
  onDismiss?: () => void;
}) {
  const sync = feedback.byrag_sync;
  const isLocalError = Boolean(feedback.errorDetail && !feedback.is_active && feedback.httpStatus && feedback.httpStatus >= 400);
  const syncOk = Boolean(sync?.ok);
  const syncAttempted = Boolean(sync?.attempted);
  const tone = feedback.errorDetail
    ? sync || isLocalError
      ? 'warning'
      : 'error'
    : !sync
    ? 'info'
    : syncOk
    ? 'success'
    : syncAttempted
    ? 'warning'
    : 'info';

  const styles = {
    success:
      'border-emerald-200 bg-emerald-50/70 text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-100',
    warning:
      'border-amber-200 bg-amber-50/80 text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-100',
    error:
      'border-red-200 bg-red-50/80 text-red-900 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-100',
    info:
      'border-border bg-muted/50 text-text-primary',
  }[tone];

  const Icon = tone === 'success' ? CheckCircle2 : tone === 'info' ? Info : AlertTriangle;

  return (
    <div
      className={cn('rounded-xl border p-3.5 text-xs leading-5', styles)}
      data-testid="byrag-sync-feedback"
      role="status"
    >
      <div className="flex items-start justify-between gap-3">
        <div className="flex items-start gap-2.5">
          <Icon className="mt-0.5 h-4 w-4 shrink-0" />
          <div className="space-y-1">
            <p className="font-semibold" data-testid="byrag-feedback-headline">
              用户 {feedback.username} {feedback.action === 'disable' ? '已停用' : '已启用'}
              {feedback.httpStatus && feedback.httpStatus >= 400
                ? `（HTTP ${feedback.httpStatus}）`
                : feedback.is_active !== undefined
                ? ` · is_active=${feedback.is_active}`
                : ''}
            </p>

            {sync ? (
              <div className="space-y-1">
                <p data-testid="byrag-feedback-status">
                  BY_RAG 同步：{syncOk ? '成功 (byrag_sync.ok = true)' : syncAttempted ? '未成功 (byrag_sync.ok = false)' : '未尝试 (attempted=false，桥接未启用或配置关闭)'}
                </p>
                {sync.detail && (
                  <p className="font-mono text-[11px] opacity-90" data-testid="byrag-feedback-detail">
                    detail: {sync.detail}
                  </p>
                )}
                {sync.internal_tenant_id && (
                  <p className="font-mono text-[11px]" data-testid="byrag-internal-tenant">
                    internal_tenant_id: {sync.internal_tenant_id}
                  </p>
                )}
              </div>
            ) : feedback.errorDetail ? (
              <p className="font-mono text-[11px]" data-testid="byrag-feedback-detail">
                {feedback.errorDetail}
              </p>
            ) : null}

            {feedback.errorDetail && sync && (
              <p className="font-mono text-[11px] opacity-90">服务端提示：{feedback.errorDetail}</p>
            )}
          </div>
        </div>
        {onDismiss && (
          <button
            type="button"
            onClick={onDismiss}
            className="shrink-0 rounded px-2 py-0.5 text-[11px] font-medium opacity-75 hover:opacity-100"
          >
            收起
          </button>
        )}
      </div>
    </div>
  );
}

export function feedbackFromResponse(res: AdminUserActiveResponse, fallbackAction: 'disable' | 'enable'): UserActionFeedback {
  return {
    username: res.username,
    action: res.is_active ? 'enable' : fallbackAction === 'enable' ? 'enable' : 'disable',
    is_active: res.is_active,
    tenant_id: res.tenant_id,
    byrag_sync: res.byrag_sync,
  };
}
