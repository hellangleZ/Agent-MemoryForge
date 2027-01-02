'use client';

import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  Ban,
  CheckCircle2,
  Gauge,
  KeyRound,
  Plus,
  RefreshCw,
  Search,
  Settings2,
  Shield,
  Trash2,
  UserCheck,
  UserRound,
  UsersRound,
} from 'lucide-react';
import {postJson} from '@/lib/api';
import { AppShell, PageHeader } from '@/components/layout/AppShell';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader } from '@/components/ui/Card';
import { EmptyState } from '@/components/ui/EmptyState';
import { Input } from '@/components/ui/Input';
import { useToast } from '@/components/ui/Toast';
import {
  AdminQuotaItem,
  AdminUsageItem,
  AdminUser,
  adminUserUsername,
  createAdminUser,
  deleteAdminUser,
  disableAdminUser,
  enableAdminUser,
  getAdminQuotas,
  getAdminUsage,
  getAdminUsers,
  getWorkspace,
  parseApiError,
  resetAdminUserPassword,
  setAdminQuota,
  updateAdminUser,
} from '@/lib/api';
import { isPlainObject } from '@/lib/memory';
import { SyncUsersModal } from '@/components/users/SyncUsersModal';
import { feedbackFromResponse, UserSyncFeedbackCard, type UserActionFeedback } from '@/components/users/UserSyncFeedback';

type Role = 'admin' | 'user';

function formatDate(value?: string | null): string {
  if (!value) return '—';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString('zh-CN', { hour12: false });
}

function formatNumber(value?: number | null): string {
  return new Intl.NumberFormat().format(Number(value || 0));
}

function formatUnixSeconds(value?: number | null): string {
  if (!value) return 'never';
  return formatDate(new Date(value * 1000).toISOString());
}

function workspaceDefault(): string {
  return getWorkspace() || 'ws_default';
}

function quotaForWorkspace(items: AdminQuotaItem[], workspaceId: string): AdminQuotaItem | undefined {
  return items.find((item) => item.workspace_id === workspaceId) || items[0];
}

function usageForWorkspace(items: AdminUsageItem[], workspaceId: string): AdminUsageItem | undefined {
  return items.find((item) => item.workspace_id === workspaceId) || items[0];
}

function AdminUsersContent() {
  const { addToast } = useToast();
  const [users, setUsers] = useState<AdminUser[]>([]);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [creating, setCreating] = useState(false);
  const [showCreateForm, setShowCreateForm] = useState(false);
  const [selectedId, setSelectedId] = useState<string>('');
  const [selectedLoading, setSelectedLoading] = useState(false);
  const [savingUser, setSavingUser] = useState(false);
  const [savingPassword, setSavingPassword] = useState(false);
  const [savingQuota, setSavingQuota] = useState(false);
  const [deletingUserId, setDeletingUserId] = useState<string>('');
  const [activeTogglingUser, setActiveTogglingUser] = useState<string>('');
  const [syncEnabled,setSyncEnabled]=useState(false)
  useEffect(()=>{
    void postJson<{data:{user_sync:boolean}}>('/v1/memory/capabilities').then(res=>setSyncEnabled(res.data.user_sync)).catch(()=>setSyncEnabled(false))
  },[])
  const [strictByragSync, setStrictByragSync] = useState(false);
  const [feedback, setFeedback] = useState<UserActionFeedback | null>(null);
  const [syncModalOpen, setSyncModalOpen] = useState(false);
  const [search, setSearch] = useState('');

  const [usageItems, setUsageItems] = useState<AdminUsageItem[]>([]);
  const [quotaItems, setQuotaItems] = useState<AdminQuotaItem[]>([]);
  const [userEdit, setUserEdit] = useState({ role: 'user' as Role, tenant_id: '' });
  const [quotaForm, setQuotaForm] = useState({
    workspace_id: workspaceDefault(),
    monthly_token_quota: '',
    enabled: false,
  });
  const [passwordForm, setPasswordForm] = useState({ new_password: '', confirm_password: '' });
  const [form, setForm] = useState({
    username: '',
    password: '',
    role: 'user' as Role,
    tenant_id: '',
  });

  const selectedUser = useMemo(
    () => users.find((user) => user.id === selectedId || adminUserUsername(user) === selectedId) || null,
    [selectedId, users]
  );

  const loadUsers = useCallback(
    async (quiet = false) => {
      if (quiet) setRefreshing(true);
      try {
        const res = await getAdminUsers();
        setUsers(res.users || []);
      } catch (err) {
        addToast(`加载用户失败: ${parseApiError(err).detail}`, 'error');
      } finally {
        setLoading(false);
        setRefreshing(false);
      }
    },
    [addToast]
  );

  const loadUserControls = useCallback(
    async (user: AdminUser) => {
      const username = adminUserUsername(user);
      const tenantId = user.tenant_id || '';
      const workspaceId = quotaForm.workspace_id || workspaceDefault();
      setSelectedLoading(true);
      try {
        const [usageRes, quotaRes] = await Promise.all([
          getAdminUsage({ tenant_id: tenantId || undefined, user_id: username }),
          getAdminQuotas({ tenant_id: tenantId || undefined, user_id: username }),
        ]);
        const usage = usageRes.data?.items || [];
        const quotas = quotaRes.data?.items || [];
        const quota = quotaForWorkspace(quotas, workspaceId);
        setUsageItems(usage);
        setQuotaItems(quotas);
        setUserEdit({ role: user.role === 'admin' ? 'admin' : 'user', tenant_id: tenantId });
        setQuotaForm({
          workspace_id: quota?.workspace_id || workspaceId,
          monthly_token_quota: quota ? String(quota.monthly_token_quota) : '',
          enabled: quota ? quota.enabled : false,
        });
        setPasswordForm({ new_password: '', confirm_password: '' });
      } catch {
        setUsageItems([]);
        setQuotaItems([]);
        setUserEdit({ role: user.role === 'admin' ? 'admin' : 'user', tenant_id: tenantId });
      } finally {
        setSelectedLoading(false);
      }
    },
    [quotaForm.workspace_id]
  );

  useEffect(() => {
    void loadUsers();
  }, [loadUsers]);

  useEffect(() => {
    if (!selectedUser) {
      setUsageItems([]);
      setQuotaItems([]);
      return;
    }
    void loadUserControls(selectedUser);
  }, [loadUserControls, selectedUser]);

  const filteredUsers = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return users;
    return users.filter((u) => {
      const name = adminUserUsername(u).toLowerCase();
      return (
        name.includes(q) ||
        String(u.email || '').toLowerCase().includes(q) ||
        String(u.tenant_id || '').toLowerCase().includes(q) ||
        String(u.role || '').toLowerCase().includes(q)
      );
    });
  }, [search, users]);

  const counts = useMemo(() => {
    const admins = users.filter((u) => u.role === 'admin').length;
    const disabled = users.filter((u) => u.is_active === false).length;
    const active = users.filter((u) => u.is_active !== false).length;
    return { admins, total: users.length, active, disabled };
  }, [users]);

  const defaultSyncTenant = useMemo(() => {
    const candidate = users.find((u) => u.tenant_id && u.tenant_id !== 'admin');
    return candidate?.tenant_id || users[0]?.tenant_id || form.tenant_id || 'default';
  }, [form.tenant_id, users]);

  const selectedUsage = useMemo(
    () => usageForWorkspace(usageItems, quotaForm.workspace_id),
    [quotaForm.workspace_id, usageItems]
  );

  const handleToggleActive = async (user: AdminUser, targetAction: 'disable' | 'enable') => {
    const username = adminUserUsername(user);
    const tenantId = user.tenant_id || undefined;
    setActiveTogglingUser(`${username}:${targetAction}`);
    try {
      const fn = targetAction === 'disable' ? disableAdminUser : enableAdminUser;
      const res = await fn({
        username,
        tenant_id: tenantId,
        strict_byrag_sync: strictByragSync || undefined,
      });
      setUsers((prev) =>
        prev.map((u) =>
          adminUserUsername(u) === username
            ? { ...u, is_active: res.is_active !== undefined ? res.is_active : targetAction === 'enable' }
            : u
        )
      );
      setFeedback(feedbackFromResponse(res, targetAction));
      if (res.byrag_sync && !res.byrag_sync.ok) {
        addToast(
          `用户已${targetAction === 'disable' ? '停用' : '启用'}，但 BY_RAG 同步未成功（见下方详情）`,
          'warning'
        );
      } else {
        addToast(`已${targetAction === 'disable' ? '停用' : '启用'} ${username}`, 'success');
      }
    } catch (err) {
      const parsed = parseApiError(err);
      const rawSync = parsed.body && isPlainObject(parsed.body.byrag_sync) ? parsed.body.byrag_sync : undefined;
      const byragSync = rawSync
        ? {
            attempted: Boolean(rawSync.attempted),
            ok: Boolean(rawSync.ok),
            detail: typeof rawSync.detail === 'string' ? rawSync.detail : undefined,
            internal_tenant_id:
              typeof rawSync.internal_tenant_id === 'string' ? rawSync.internal_tenant_id : null,
          }
        : undefined;

      setFeedback({
        username,
        action: targetAction,
        is_active: user.is_active !== false,
        tenant_id: tenantId,
        byrag_sync: byragSync,
        httpStatus: parsed.status || undefined,
        errorDetail: parsed.detail,
      });
      addToast(
        parsed.status === 502
          ? `严格同步模式失败：本地状态未变更（HTTP 502）`
          : `操作失败: ${parsed.detail}`,
        'error'
      );
    } finally {
      setActiveTogglingUser('');
    }
  };

  const submitCreate = async () => {
    const username = form.username.trim();
    const password = form.password;
    if (!username) {
      addToast('Username is required', 'error');
      return;
    }
    if (password.length < 8) {
      addToast('Password must be at least 8 characters', 'error');
      return;
    }
    setCreating(true);
    try {
      const created = await createAdminUser({
        username,
        password,
        role: form.role,
        tenant_id: form.tenant_id.trim() || undefined,
      });
      setForm((prev) => ({ ...prev, username: '', password: '' }));
      await loadUsers(true);
      setSelectedId(created.data?.id || username);
      setShowCreateForm(false);
      addToast('用户创建成功 (User created)', 'success');
    } catch (err) {
      addToast(`创建用户失败: ${parseApiError(err).detail}`, 'error');
    } finally {
      setCreating(false);
    }
  };

  const saveSelectedUser = async () => {
    if (!selectedUser) return;
    const username = adminUserUsername(selectedUser);
    const tenantId = userEdit.tenant_id.trim();
    if (!tenantId) {
      addToast('Tenant ID is required', 'error');
      return;
    }
    setSavingUser(true);
    try {
      const res = await updateAdminUser(username, { role: userEdit.role, tenant_id: tenantId });
      if (res.data) {
        setUsers((prev) => prev.map((u) => (u.id === res.data.id ? { ...u, ...res.data } : u)));
      } else {
        await loadUsers(true);
      }
      addToast('用户信息已更新 (User updated)', 'success');
    } catch (err) {
      addToast(`更新失败: ${parseApiError(err).detail}`, 'error');
    } finally {
      setSavingUser(false);
    }
  };

  const resetSelectedPassword = async () => {
    if (!selectedUser) return;
    const nextPassword = passwordForm.new_password;
    if (nextPassword.length < 8) {
      addToast('New password must be at least 8 characters', 'error');
      return;
    }
    if (nextPassword !== passwordForm.confirm_password) {
      addToast('Passwords do not match', 'error');
      return;
    }
    setSavingPassword(true);
    try {
      await resetAdminUserPassword(adminUserUsername(selectedUser), { new_password: nextPassword });
      setPasswordForm({ new_password: '', confirm_password: '' });
      addToast('密码已重置 (Password reset)', 'success');
    } catch (err) {
      addToast(`重置密码失败: ${parseApiError(err).detail}`, 'error');
    } finally {
      setSavingPassword(false);
    }
  };

  const saveSelectedQuota = async () => {
    if (!selectedUser) return;
    const workspaceId = quotaForm.workspace_id.trim();
    const rawQuota = quotaForm.monthly_token_quota.trim();
    const quotaValue = rawQuota === '' ? 0 : Number(rawQuota);
    if (!workspaceId) {
      addToast('Workspace ID is required', 'error');
      return;
    }
    if (quotaForm.enabled && rawQuota === '') {
      addToast('Enter a token quota before enabling enforcement', 'error');
      return;
    }
    if (!Number.isFinite(quotaValue) || quotaValue < 0) {
      addToast('Quota must be a non-negative number', 'error');
      return;
    }
    if (quotaForm.enabled && quotaValue <= 0) {
      addToast('Quota must be greater than 0 when enforcement is enabled', 'error');
      return;
    }
    const normalizedQuota = Math.floor(quotaValue);
    setSavingQuota(true);
    try {
      await setAdminQuota({
        tenant_id: selectedUser.tenant_id || undefined,
        workspace_id: workspaceId,
        user_id: adminUserUsername(selectedUser),
        monthly_token_quota: normalizedQuota,
        enabled: quotaForm.enabled,
      });
      await loadUserControls(selectedUser);
      addToast('配额已更新 (Quota updated)', 'success');
    } catch (err) {
      addToast(`更新配额失败: ${parseApiError(err).detail}`, 'error');
    } finally {
      setSavingQuota(false);
    }
  };

  const removeUser = async (user: AdminUser) => {
    const username = adminUserUsername(user);
    if (!window.confirm(`确认删除用户 ${username}？此操作会移除其登录权限与配额。`)) {
      return;
    }
    setDeletingUserId(username);
    try {
      await deleteAdminUser(username);
      setUsers((prev) => prev.filter((item) => item.id !== user.id && adminUserUsername(item) !== username));
      if (selectedId === user.id || selectedId === username) setSelectedId('');
      addToast('用户已删除 (User deleted)', 'success');
    } catch (err) {
      addToast(`删除用户失败: ${parseApiError(err).detail}`, 'error');
    } finally {
      setDeletingUserId('');
    }
  };

  return (
    <AppShell variant="admin" title="用户与权限">
      <PageHeader
        icon={UsersRound}
        title="用户与权限"
        description="管理工作空间的账号状态、角色与配额。"
        actions={
          <>
            <Button variant="secondary" onClick={() => void loadUsers(true)} loading={refreshing}>
              {!refreshing && <RefreshCw className="h-4 w-4" />}
              Refresh
            </Button>
            <Button variant="secondary" onClick={() => setShowCreateForm((v) => !v)}>
              <Plus className="h-4 w-4" />
              新建用户
            </Button>
            {syncEnabled&&<Button onClick={() => setSyncModalOpen(true)}>
              <UserCheck className="h-4 w-4" />
              同步用户到 BY_RAG
            </Button>}
          </>
        }
      />

      {/* Summary cards */}
      <div className="mb-6 grid grid-cols-2 gap-4 lg:grid-cols-4">
        {[
          { label: '总用户数 (Total)', value: counts.total, sub: 'Auth 数据库账户' },
          { label: '启用中 (Active)', value: counts.active, sub: '可正常登录与调用 API', accent: 'text-emerald-600 dark:text-emerald-400' },
          { label: '已停用 (Disabled)', value: counts.disabled, sub: 'Token 已吊销或拒绝访问', accent: counts.disabled > 0 ? 'text-red-600 dark:text-red-400' : '' },
          { label: '管理员 (Admins)', value: counts.admins, sub: 'role = admin' },
        ].map((s) => (
          <Card key={s.label} className="p-4">
            <p className="text-xs font-medium text-text-muted">{s.label}</p>
            <p className={`mt-1.5 text-2xl font-semibold tabular-nums text-text-primary ${s.accent}`}>{s.value}</p>
            <p className="mt-1 text-xs text-text-muted">{s.sub}</p>
          </Card>
        ))}
      </div>

      {/* Sync options bar */}
      {syncEnabled&&<Card className="mb-6 p-4">
        <div className="flex flex-col gap-3 md:flex-row md:items-center md:justify-between">
          <label className="flex cursor-pointer items-center gap-2.5 text-sm text-text-secondary">
            <input
              type="checkbox"
              checked={strictByragSync}
              onChange={(e) => setStrictByragSync(e.target.checked)}
              className="h-4 w-4 rounded accent-indigo-600"
            />
            <span>
              严格同步模式 (<code className="font-mono text-xs">strict_byrag_sync</code>)
            </span>
          </label>
          <p className="text-xs leading-5 text-text-muted md:max-w-2xl">
            勾选后，启用/停用会先推送状态到 BY_RAG；若 BY_RAG 同步失败（HTTP 502），本地账户状态保持不变。
            未勾选时先更新本地状态，BY_RAG 同步失败以琥珀色警告提示。
          </p>
        </div>
      </Card>}

      {/* Inline feedback */}
      {feedback && (
        <div className="mb-6">
          <UserSyncFeedbackCard feedback={feedback} onDismiss={() => setFeedback(null)} />
        </div>
      )}

      {/* Create user form */}
      {showCreateForm && (
        <Card className="mb-6">
          <CardHeader title="新建用户 (Create User)" description="开通门户租户账户（密码至少 8 位）" />
          <CardContent className="space-y-4">
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2 xl:grid-cols-4">
              <Input
                label="用户名 (Username)"
                value={form.username}
                onChange={(e) => setForm((prev) => ({ ...prev, username: e.target.value }))}
                placeholder="alice@example.com"
                autoComplete="off"
              />
              <Input
                label="初始密码 (Password)"
                type="password"
                value={form.password}
                onChange={(e) => setForm((prev) => ({ ...prev, password: e.target.value }))}
                placeholder="最少 8 位字符"
                autoComplete="new-password"
              />
              <Input
                label="角色 (Role)"
                value={form.role}
                onChange={(e) => {
                  const val = e.target.value;
                  if (val === 'admin' || val === 'user') setForm((prev) => ({ ...prev, role: val }));
                }}
              />
              <Input
                label="租户 ID (Tenant ID)"
                value={form.tenant_id}
                onChange={(e) => setForm((prev) => ({ ...prev, tenant_id: e.target.value }))}
                placeholder="留空为默认租户"
              />
            </div>
            <div className="flex justify-end gap-2">
              <Button variant="ghost" onClick={() => setShowCreateForm(false)}>
                取消
              </Button>
              <Button onClick={() => void submitCreate()} loading={creating}>
                <Plus className="h-4 w-4" />
                Create user
              </Button>
            </div>
          </CardContent>
        </Card>
      )}

      {/* Selected user management drawer/panel */}
      {selectedUser && (
        <Card className="mb-6" data-testid="user-controls-panel">
          <CardHeader
            title={`用户详情与权限设置 · ${adminUserUsername(selectedUser)}`}
            description={`${selectedUser.tenant_id || 'unknown tenant'} · 修改角色、重置密码或配置 Token 配额`}
            action={
              <Button variant="ghost" size="sm" onClick={() => setSelectedId('')}>
                关闭
              </Button>
            }
          />
          <CardContent>
            {selectedLoading ? (
              <div className="py-10 text-center text-sm text-text-muted">正在加载用户配额与用量...</div>
            ) : (
              <div className="space-y-6">
                <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
                  <div>
                    <label htmlFor="edit-user-role" className="mb-1.5 block text-xs font-medium text-text-secondary sm:text-sm">
                      角色 (Role)
                    </label>
                    <select
                      id="edit-user-role"
                      value={userEdit.role}
                      onChange={(e) => {
                        const val = e.target.value;
                        if (val === 'admin' || val === 'user') setUserEdit((prev) => ({ ...prev, role: val }));
                      }}
                      className="h-9 w-full rounded-lg border bg-card px-3 text-sm text-text-primary shadow-sm"
                    >
                      <option value="user">User</option>
                      <option value="admin">Admin</option>
                    </select>
                  </div>
                  <Input
                    label="Tenant ID"
                    value={userEdit.tenant_id}
                    onChange={(e) => setUserEdit((prev) => ({ ...prev, tenant_id: e.target.value }))}
                  />
                  <div className="flex items-end">
                    <Button className="w-full" onClick={() => void saveSelectedUser()} loading={savingUser}>
                      Save user
                    </Button>
                  </div>
                </div>

                <div className="grid grid-cols-1 gap-4 border-t pt-5 md:grid-cols-3">
                  <Input
                    label="New password"
                    type="password"
                    value={passwordForm.new_password}
                    onChange={(e) => setPasswordForm((prev) => ({ ...prev, new_password: e.target.value }))}
                    placeholder="至少 8 位字符"
                    autoComplete="new-password"
                  />
                  <Input
                    label="Confirm password"
                    type="password"
                    value={passwordForm.confirm_password}
                    onChange={(e) => setPasswordForm((prev) => ({ ...prev, confirm_password: e.target.value }))}
                    placeholder="再次输入新密码"
                    autoComplete="new-password"
                  />
                  <div className="flex items-end">
                    <Button variant="secondary" className="w-full" onClick={() => void resetSelectedPassword()} loading={savingPassword}>
                      <KeyRound className="h-4 w-4" />
                      Reset password
                    </Button>
                  </div>
                </div>

                <div className="grid grid-cols-1 gap-4 md:grid-cols-4">
                  <Input
                    label="Workspace ID"
                    value={quotaForm.workspace_id}
                    onChange={(e) => setQuotaForm((prev) => ({ ...prev, workspace_id: e.target.value }))}
                  />
                  <Input
                    label="Monthly token quota"
                    type="number"
                    min={0}
                    value={quotaForm.monthly_token_quota}
                    onChange={(e) => setQuotaForm((prev) => ({ ...prev, monthly_token_quota: e.target.value }))}
                    placeholder="不限制"
                  />
                  <label className="flex h-9 items-center gap-2 self-end rounded-lg border bg-card px-3 text-sm text-text-primary">
                    <input
                      type="checkbox"
                      checked={quotaForm.enabled}
                      onChange={(e) => setQuotaForm((prev) => ({ ...prev, enabled: e.target.checked }))}
                    />
                    Enforce quota
                  </label>
                  <div className="flex items-end">
                    <Button className="w-full" onClick={() => void saveSelectedQuota()} loading={savingQuota}>
                      <Gauge className="h-4 w-4" />
                      Save quota
                    </Button>
                  </div>
                </div>

                <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
                  <div className="rounded-lg border bg-muted/30 p-3">
                    <p className="text-xs text-text-muted">Requests</p>
                    <p className="mt-1 text-lg font-semibold text-text-primary">{formatNumber(selectedUsage?.request_count)}</p>
                  </div>
                  <div className="rounded-lg border bg-muted/30 p-3">
                    <p className="text-xs text-text-muted">Tokens used</p>
                    <p className="mt-1 text-lg font-semibold text-text-primary">{formatNumber(selectedUsage?.total_tokens)}</p>
                  </div>
                  <div className="rounded-lg border bg-muted/30 p-3">
                    <p className="text-xs text-text-muted">Remaining</p>
                    <p className="mt-1 text-lg font-semibold text-text-primary">
                      {selectedUsage?.remaining_tokens == null ? 'unlimited' : formatNumber(selectedUsage.remaining_tokens)}
                    </p>
                  </div>
                  <div className="rounded-lg border bg-muted/30 p-3">
                    <p className="text-xs text-text-muted">Quota state</p>
                    <div className="mt-1.5">
                      <Badge variant={selectedUsage?.blocked ? 'danger' : selectedUsage?.quota_enabled ? 'success' : 'default'}>
                        {selectedUsage?.blocked ? 'blocked' : selectedUsage?.quota_enabled ? 'enforced' : 'off'}
                      </Badge>
                    </div>
                  </div>
                </div>

                {quotaItems.length > 0 && (
                  <div className="overflow-x-auto rounded-lg border">
                    <table className="w-full min-w-[560px] text-xs">
                      <thead className="bg-muted/40 text-text-muted">
                        <tr className="text-left">
                          <th className="px-3 py-2 font-medium">Workspace</th>
                          <th className="px-3 py-2 font-medium">Quota</th>
                          <th className="px-3 py-2 font-medium">Enabled</th>
                          <th className="px-3 py-2 font-medium">Updated</th>
                        </tr>
                      </thead>
                      <tbody className="divide-y">
                        {quotaItems.map((q) => (
                          <tr key={`${q.workspace_id}:${q.user_id}`}>
                            <td className="px-3 py-2 font-mono text-text-secondary">{q.workspace_id}</td>
                            <td className="px-3 py-2 text-text-primary">{formatNumber(q.monthly_token_quota)}</td>
                            <td className="px-3 py-2">
                              <Badge variant={q.enabled ? 'success' : 'default'}>{q.enabled ? 'yes' : 'no'}</Badge>
                            </td>
                            <td className="px-3 py-2 text-text-muted">{formatUnixSeconds(q.updated_at)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}

                <div className="flex justify-end border-t pt-4">
                  <Button variant="danger" onClick={() => void removeUser(selectedUser)} loading={deletingUserId === adminUserUsername(selectedUser)}>
                    <Trash2 className="h-4 w-4" />
                    Delete user
                  </Button>
                </div>
              </div>
            )}
          </CardContent>
        </Card>
      )}

      {/* User directory table */}
      <Card>
        <CardHeader
          title="用户目录 (User Directory)"
          description="支持按用户名、邮箱、角色或租户搜索；点击「管理」展开角色、密码与配额设置。"
          action={
            <div className="relative w-full sm:w-64">
              <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-text-muted" />
              <input
                type="text"
                aria-label="搜索用户"
                placeholder="搜索用户名 / 租户 / 角色"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                className="h-8 w-full rounded-lg border bg-card pl-8 pr-3 text-xs text-text-primary placeholder:text-text-muted focus:border-ring/60 focus:outline-none"
              />
            </div>
          }
        />
        <CardContent className="p-0">
          {loading ? (
            <div className="py-16 text-center text-sm text-text-muted">正在加载用户列表...</div>
          ) : filteredUsers.length === 0 ? (
            <div className="p-6">
              <EmptyState icon={UserRound} title="未找到匹配的用户" description="尝试清空搜索框，或点击右上角「新建用户」创建账户。" />
            </div>
          ) : (
            <div className="overflow-x-auto">
              <table className="w-full min-w-[1000px] text-sm" data-testid="users-table">
                <thead>
                  <tr className="border-b bg-muted/30 text-left text-xs font-medium text-text-muted">
                    <th className="px-5 py-3 font-medium">用户 (User)</th>
                    <th className="px-3 py-3 font-medium">状态 (Status)</th>
                    <th className="px-3 py-3 font-medium">角色 (Role)</th>
                    {syncEnabled&&<th className="px-3 py-3 font-medium">BY_RAG 同步</th>}
                    <th className="px-3 py-3 font-medium">租户 (Tenant)</th>
                    <th className="px-3 py-3 font-medium">创建时间</th>
                    <th className="px-5 py-3 text-right font-medium">操作 (Actions)</th>
                  </tr>
                </thead>
                <tbody className="divide-y">
                  {filteredUsers.map((user) => {
                    const username = adminUserUsername(user);
                    const isActive = user.is_active !== false;
                    const isRowSelected = selectedUser?.id === user.id;
                    const disabling = activeTogglingUser === `${username}:disable`;
                    const enabling = activeTogglingUser === `${username}:enable`;
                    return (
                      <tr
                        key={`${username}:${user.tenant_id || ''}`}
                        className={isRowSelected ? 'bg-primary/5' : 'transition-colors hover:bg-muted/30'}
                        data-testid={`user-row-${username}`}
                      >
                        <td className="px-5 py-3.5">
                          <div className="flex items-center gap-3">
                            <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-full border bg-muted text-text-secondary">
                              {user.role === 'admin' ? <Shield className="h-4 w-4" /> : <UserRound className="h-4 w-4" />}
                            </div>
                            <div className="min-w-0">
                              <p className="font-medium text-text-primary">{username}</p>
                              <p className="text-xs text-text-muted">{user.email || username}</p>
                            </div>
                          </div>
                        </td>
                        <td className="px-3 py-3.5">
                          {isActive ? (
                            <Badge variant="success" dot>
                              启用中
                            </Badge>
                          ) : (
                            <Badge variant="danger" dot>
                              已停用
                            </Badge>
                          )}
                        </td>
                        <td className="px-3 py-3.5">
                          <Badge variant={user.role === 'admin' ? 'info' : 'outline'}>{user.role}</Badge>
                        </td>
                        {syncEnabled&&<td className="px-3 py-3.5">
                          {user.byrag_sync_enabled ? (
                            <Badge variant="success">桥接已开启</Badge>
                          ) : (
                            <Badge variant="outline">桥接未开启</Badge>
                          )}
                        </td>}
                        <td className="px-3 py-3.5 font-mono text-xs text-text-secondary">{user.tenant_id || '—'}</td>
                        <td className="px-3 py-3.5 text-xs text-text-muted">{formatDate(user.created_at)}</td>
                        <td className="px-5 py-3.5">
                          <div className="flex flex-wrap items-center justify-end gap-1.5">
                            {isActive ? (
                              <Button
                                variant="secondary"
                                size="sm"
                                aria-label={`停用 ${username}`}
                                onClick={() => void handleToggleActive(user, 'disable')}
                                loading={disabling}
                              >
                                {!disabling && <Ban className="h-3.5 w-3.5" />}
                                停用
                              </Button>
                            ) : (
                              <Button
                                variant="secondary"
                                size="sm"
                                aria-label={`启用 ${username}`}
                                onClick={() => void handleToggleActive(user, 'enable')}
                                loading={enabling}
                              >
                                {!enabling && <CheckCircle2 className="h-3.5 w-3.5" />}
                                启用
                              </Button>
                            )}
                            <Button
                              variant="ghost"
                              size="sm"
                              onClick={() => setSelectedId(user.id || username)}
                            >
                              <Settings2 className="h-3.5 w-3.5" />
                              管理
                            </Button>
                            <Button
                              variant="ghost"
                              size="sm"
                              aria-label={`删除 ${username}`}
                              onClick={() => void removeUser(user)}
                              loading={deletingUserId === username}
                              className="text-text-muted hover:text-red-600"
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                            </Button>
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </CardContent>
      </Card>

      {syncEnabled&&<SyncUsersModal
        key={`${defaultSyncTenant}:${syncModalOpen}`}
        open={syncModalOpen}
        defaultTenantId={defaultSyncTenant}
        defaultWorkspaceId={workspaceDefault()}
        onClose={() => setSyncModalOpen(false)}
      />}
    </AppShell>
  );
}

export default function AdminUsersPage() {
  return <AdminUsersContent />;
}
