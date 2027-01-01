'use client';

import { useState } from 'react';
import { RefreshCw, CheckCircle2, AlertTriangle, XCircle } from 'lucide-react';
import { parseApiError, syncAdminUsersToByrag, type ByragBulkSyncResponse } from '@/lib/api';
import { Button } from '@/components/ui/Button';
import { Input } from '@/components/ui/Input';
import { Modal } from '@/components/ui/Modal';
import { JsonView } from '@/components/ui/JsonView';

interface SyncUsersModalProps {
  open: boolean;
  defaultTenantId: string;
  defaultWorkspaceId: string;
  onClose: () => void;
}

export function SyncUsersModal({
  open,
  defaultTenantId,
  defaultWorkspaceId,
  onClose,
}: SyncUsersModalProps) {
  const [tenantId, setTenantId] = useState(defaultTenantId || '');
  const [workspaceId, setWorkspaceId] = useState(defaultWorkspaceId || '');
  const [syncing, setSyncing] = useState(false);
  const [result, setResult] = useState<ByragBulkSyncResponse | null>(null);
  const [errorInfo, setErrorInfo] = useState<{
    status: number | null;
    detail: string;
    bridgeDisabledHint: boolean;
  } | null>(null);

  const handleRun = async () => {
    const tid = tenantId.trim();
    if (!tid) {
      setErrorInfo({ status: null, detail: '请填写 tenant_id', bridgeDisabledHint: false });
      return;
    }
    setSyncing(true);
    setResult(null);
    setErrorInfo(null);
    try {
      const res = await syncAdminUsersToByrag({
        tenant_id: tid,
        workspace_id: workspaceId.trim() || undefined,
      });
      setResult(res);
    } catch (err) {
      const parsed = parseApiError(err);
      setErrorInfo({
        status: parsed.status,
        detail: parsed.detail,
        bridgeDisabledHint: parsed.status === 400,
      });
    } finally {
      setSyncing(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      title="批量同步用户到 BY_RAG (Sync Users)"
      description="将指定租户下的门户用户（含启用/停用状态与角色映射）批量推送到 BY_RAG 账户系统。"
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            关闭
          </Button>
          <Button onClick={() => void handleRun()} loading={syncing}>
            {!syncing && <RefreshCw className="h-4 w-4" />}
            开始同步
          </Button>
        </>
      }
    >
      <div className="space-y-4">
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <Input
            label="租户 ID (tenant_id)"
            required
            value={tenantId}
            onChange={(e) => setTenantId(e.target.value)}
            placeholder="例如 default 或企业租户 ID"
          />
          <Input
            label="工作空间 ID (workspace_id，可选)"
            value={workspaceId}
            onChange={(e) => setWorkspaceId(e.target.value)}
            placeholder={defaultWorkspaceId || 'ws_default'}
            hint="留空则使用网关默认工作空间"
          />
        </div>

        {errorInfo && (
          <div
            className="rounded-xl border border-red-200 bg-red-50/80 p-3.5 text-xs leading-5 text-red-800 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-200"
            data-testid="byrag-sync-error"
            role="alert"
          >
            <p className="flex items-center gap-2 font-semibold">
              <XCircle className="h-4 w-4" />
              同步失败{errorInfo.status ? ` (HTTP ${errorInfo.status})` : ''}
            </p>
            <p className="mt-1 font-mono text-[11px]" data-testid="byrag-sync-error-detail">
              {errorInfo.detail}
            </p>
            {errorInfo.bridgeDisabledHint && (
              <div className="mt-2.5 rounded-lg border border-amber-200 bg-amber-50 p-2.5 text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200" data-testid="byrag-bridge-hint">
                <p className="font-semibold">BY_RAG 用户同步桥接未启用（HTTP 400）</p>
                <p className="mt-1">
                  请在网关环境变量中配置并开启 <code className="font-mono">AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true</code>，
                  同时设置 <code className="font-mono">BY_RAG_BASE_URL</code> 与 BY_RAG 服务访问凭据后重启网关。
                </p>
              </div>
            )}
          </div>
        )}

        {result && (
          <div
            className={`rounded-xl border p-3.5 text-xs leading-5 ${
              result.ok
                ? 'border-emerald-200 bg-emerald-50/70 text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-100'
                : 'border-amber-200 bg-amber-50/80 text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-100'
            }`}
            data-testid="byrag-sync-result"
          >
            <p className="flex items-center gap-2 text-sm font-semibold">
              {result.ok ? <CheckCircle2 className="h-4 w-4" /> : <AlertTriangle className="h-4 w-4" />}
              {result.ok ? '批量同步成功 (ok=true)' : '部分批次同步失败 (ok=false)'}
            </p>
            <div className="mt-2 grid grid-cols-3 gap-2 font-mono text-xs">
              <div className="rounded-lg bg-card/70 px-2.5 py-2">
                <p className="text-[10px] font-sans text-text-muted">用户数 users_total</p>
                <p className="text-base font-semibold">{result.users_total ?? 0}</p>
              </div>
              <div className="rounded-lg bg-card/70 px-2.5 py-2">
                <p className="text-[10px] font-sans text-text-muted">成功批次</p>
                <p className="text-base font-semibold" data-testid="byrag-batches-summary">
                  {result.synced_batches ?? 0}/{result.batches ?? 0}
                </p>
              </div>
              <div className="rounded-lg bg-card/70 px-2.5 py-2">
                <p className="text-[10px] font-sans text-text-muted">ok</p>
                <p className="text-base font-semibold">{String(Boolean(result.ok))}</p>
              </div>
            </div>
            {result.errors && result.errors.length > 0 && (
              <div className="mt-3" data-testid="byrag-sync-errors-list">
                <p className="font-semibold">错误列表 (errors):</p>
                <ul className="mt-1 list-inside list-disc space-y-0.5 font-mono text-[11px]">
                  {result.errors.map((e, i) => (
                    <li key={i} className="break-all">
                      {e}
                    </li>
                  ))}
                </ul>
              </div>
            )}
            <div className="mt-3">
              <JsonView data={result} label="完整响应" maxHeight="12rem" />
            </div>
          </div>
        )}
      </div>
    </Modal>
  );
}
