import { test, expect, type Page } from '@playwright/test';

interface MockUser {
  id: string;
  username: string;
  email: string;
  role: string;
  tenant_id: string;
  is_active: boolean;
  byrag_sync_enabled: boolean;
  created_at: string;
}

function initialUsers(): MockUser[] {
  return [
    {
      id: 'alice',
      username: 'alice',
      email: 'alice@example.com',
      role: 'user',
      tenant_id: 'tenant_acme',
      is_active: true,
      byrag_sync_enabled: true,
      created_at: '2026-11-01T00:00:00Z',
    },
    {
      id: 'bob',
      username: 'bob',
      email: 'bob@example.com',
      role: 'user',
      tenant_id: 'tenant_acme',
      is_active: false,
      byrag_sync_enabled: true,
      created_at: '2026-11-02T00:00:00Z',
    },
    {
      id: 'admin',
      username: 'admin',
      email: 'admin@example.com',
      role: 'admin',
      tenant_id: 'tenant_acme',
      is_active: true,
      byrag_sync_enabled: true,
      created_at: '2026-10-01T00:00:00Z',
    },
  ];
}

interface SyncMocksOptions {
  disableResponse?: (body: Record<string, unknown>) => { status: number; body: Record<string, unknown> };
  enableResponse?: (body: Record<string, unknown>) => { status: number; body: Record<string, unknown> };
  syncUsersResponse?: { status: number; body: Record<string, unknown> };
}

async function setupUserMocks(page: Page, options: SyncMocksOptions = {}) {
  const users = initialUsers();
  const calls: { disable: Record<string, unknown>[]; enable: Record<string, unknown>[]; sync: Record<string, unknown>[] } = {
    disable: [],
    enable: [],
    sync: [],
  };

  await page.addInitScript(() => {
    localStorage.setItem('portal_auth', '1');
    localStorage.setItem('portal_workspace_id', 'ws_default');
  });

  await page.route('**/v1/memory/capabilities', route =>
    route.fulfill({ json: { status: 'success', data: { user_sync: true } } }));
  await page.route('**/portal/v1/**', async (route) => {
    const req = route.request();
    const url = new URL(req.url());
    const path = url.pathname;

    if (path === '/portal/v1/me') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ id: 'admin', username: 'admin', email: 'admin@example.com', role: 'admin', tenant_id: 'tenant_acme' }),
      });
      return;
    }

    if (path === '/portal/v1/admin/users' && req.method() === 'GET') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ users, total: users.length }),
      });
      return;
    }

    if (path === '/portal/v1/admin/users/disable' && req.method() === 'POST') {
      const body = req.postDataJSON();
      calls.disable.push(body);
      if (options.disableResponse) {
        const custom = options.disableResponse(body);
        if (custom.status === 200) {
          const u = users.find((x) => x.username === body.username);
          if (u) u.is_active = false;
        }
        await route.fulfill({
          status: custom.status,
          contentType: 'application/json',
          body: JSON.stringify(custom.body),
        });
        return;
      }
      const u = users.find((x) => x.username === body.username);
      if (u) u.is_active = false;
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'success',
          username: body.username,
          tenant_id: body.tenant_id || 'tenant_acme',
          is_active: false,
          byrag_sync: {
            attempted: true,
            ok: true,
            detail: 'synced to BY_RAG',
            internal_tenant_id: 'byrag_internal_42',
          },
        }),
      });
      return;
    }

    if (path === '/portal/v1/admin/users/enable' && req.method() === 'POST') {
      const body = req.postDataJSON();
      calls.enable.push(body);
      if (options.enableResponse) {
        const custom = options.enableResponse(body);
        if (custom.status === 200) {
          const u = users.find((x) => x.username === body.username);
          if (u) u.is_active = true;
        }
        await route.fulfill({
          status: custom.status,
          contentType: 'application/json',
          body: JSON.stringify(custom.body),
        });
        return;
      }
      const u = users.find((x) => x.username === body.username);
      if (u) u.is_active = true;
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'success',
          username: body.username,
          tenant_id: body.tenant_id || 'tenant_acme',
          is_active: true,
          byrag_sync: {
            attempted: true,
            ok: false,
            detail: 'BY_RAG upstream timeout after 5000ms',
            internal_tenant_id: 'byrag_internal_42',
          },
        }),
      });
      return;
    }

    if (path === '/portal/v1/admin/byrag/sync-users' && req.method() === 'POST') {
      const body = req.postDataJSON();
      calls.sync.push(body);
      const preset = options.syncUsersResponse || {
        status: 200,
        body: {
          tenant_id: body.tenant_id,
          users_total: 3,
          batches: 1,
          synced_batches: 1,
          ok: true,
          byrag: { received: 3 },
          errors: [],
        },
      };
      await route.fulfill({
        status: preset.status,
        contentType: 'application/json',
        body: JSON.stringify(preset.body),
      });
      return;
    }

    if (path === '/portal/v1/admin/usage' || path === '/portal/v1/admin/quotas') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'success',
          data: { tenant_id: 'tenant_acme', month: '2026-12', items: [], total: 0 },
        }),
      });
      return;
    }

    await route.fulfill({
      status: 404,
      contentType: 'application/json',
      body: JSON.stringify({ detail: `unmocked ${path}` }),
    });
  });

  return calls;
}

test.describe('Users & BY_RAG Sync', () => {
  test('renders is_active status badges, role badges and byrag_sync_enabled badges', async ({ page }) => {
    await setupUserMocks(page);
    await page.goto('/admin/users');

    await expect(page.getByRole('heading', { name: '用户与权限', level: 2 })).toBeVisible();
    const aliceRow = page.getByTestId('user-row-alice');
    const bobRow = page.getByTestId('user-row-bob');

    await expect(aliceRow.getByText('启用中', { exact: true })).toBeVisible();
    await expect(bobRow.getByText('已停用', { exact: true })).toBeVisible();
    await expect(aliceRow.getByText('桥接已开启')).toBeVisible();
    await expect(aliceRow.getByText('user', { exact: true })).toBeVisible();
    await expect(page.getByTestId('user-row-admin').locator('span').filter({ hasText: /^admin$/ })).toBeVisible();
  });

  test('disable sends username/tenant_id and shows green byrag_sync ok feedback with internal_tenant_id', async ({ page }) => {
    const calls = await setupUserMocks(page);
    await page.goto('/admin/users');

    await page.getByTestId('user-row-alice').getByRole('button', { name: /停用/ }).click();

    await expect.poll(() => calls.disable.length).toBe(1);
    expect(calls.disable[0].username).toBe('alice');
    expect(calls.disable[0].tenant_id).toBe('tenant_acme');
    expect(calls.disable[0].strict_byrag_sync).toBeUndefined();

    await expect(page.getByTestId('user-row-alice').getByText('已停用', { exact: true })).toBeVisible();
    const fb = page.getByTestId('byrag-sync-feedback');
    await expect(fb).toBeVisible();
    await expect(fb.getByTestId('byrag-feedback-status')).toContainText('成功');
    await expect(fb.getByTestId('byrag-feedback-detail')).toContainText('synced to BY_RAG');
    await expect(fb.getByTestId('byrag-internal-tenant')).toContainText('byrag_internal_42');
  });

  test('enable with strict_byrag_sync checkbox sends strict_byrag_sync=true and shows amber warning when byrag_sync.ok=false', async ({ page }) => {
    const calls = await setupUserMocks(page);
    await page.goto('/admin/users');

    await page.getByLabel(/严格同步模式/).check();
    await page.getByTestId('user-row-bob').getByRole('button', { name: /启用/ }).click();

    await expect.poll(() => calls.enable.length).toBe(1);
    expect(calls.enable[0].username).toBe('bob');
    expect(calls.enable[0].strict_byrag_sync).toBe(true);

    await expect(page.getByTestId('user-row-bob').getByText('启用中', { exact: true })).toBeVisible();
    const fb = page.getByTestId('byrag-sync-feedback');
    await expect(fb.getByTestId('byrag-feedback-status')).toContainText('未成功');
    await expect(fb.getByTestId('byrag-feedback-detail')).toContainText('BY_RAG upstream timeout after 5000ms');
  });

  test('strict mode HTTP 502 keeps local user active and surfaces server detail + byrag_sync', async ({ page }) => {
    const calls = await setupUserMocks(page, {
      disableResponse: (body) => ({
        status: 502,
        body: {
          status: 'error',
          detail: 'strict_byrag_sync requested and BY_RAG sync failed; local state unchanged',
          byrag_sync: {
            attempted: true,
            ok: false,
            detail: 'connection refused',
            internal_tenant_id: null,
          },
        },
      }),
    });
    void calls;
    await page.goto('/admin/users');

    await page.getByLabel(/严格同步模式/).check();
    await page.getByTestId('user-row-alice').getByRole('button', { name: /停用/ }).click();

    // Local state must remain active (启用中) because 502 left local state unchanged.
    await expect(page.getByTestId('user-row-alice').getByText('启用中', { exact: true })).toBeVisible();
    const fb = page.getByTestId('byrag-sync-feedback');
    await expect(fb).toContainText('HTTP 502');
    await expect(fb).toContainText('strict_byrag_sync requested and BY_RAG sync failed; local state unchanged');
    await expect(fb).toContainText('connection refused');
  });

  test('bulk Sync Users modal shows users_total and ok on success, and friendly bridge hint on HTTP 400', async ({ page }) => {
    await setupUserMocks(page);
    await page.goto('/admin/users');

    // Success flow
    await page.getByRole('button', { name: /同步用户到 BY_RAG/ }).click();
    await expect(page.getByRole('dialog')).toBeVisible();
    await page.getByLabel('租户 ID (tenant_id)').fill('tenant_acme');
    await page.getByRole('button', { name: '开始同步' }).click();

    await expect(page.getByTestId('byrag-sync-result')).toBeVisible();
    await expect(page.getByTestId('byrag-sync-result')).toContainText('ok=true');
    await expect(page.getByTestId('byrag-batches-summary')).toHaveText('1/1');
    await page.getByRole('button', { name: '关闭', exact: true }).click();
    await expect(page.getByRole('dialog')).toHaveCount(0);

    // Re-mock for HTTP 400 (bridge not configured)
    await page.route('**/portal/v1/admin/byrag/sync-users', async (route) => {
      await route.fulfill({
        status: 400,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'error',
          ok: false,
          detail: 'BY_RAG user sync bridge is not configured: set AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true',
        }),
      });
    });

    await page.getByRole('button', { name: /同步用户到 BY_RAG/ }).click();
    await page.getByRole('button', { name: '开始同步' }).click();

    await expect(page.getByTestId('byrag-sync-error')).toBeVisible();
    await expect(page.getByTestId('byrag-sync-error-detail')).toContainText('BY_RAG user sync bridge is not configured');
    await expect(page.getByTestId('byrag-bridge-hint')).toContainText('AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true');
  });

  test('bulk sync partial failure renders errors list', async ({ page }) => {
    await setupUserMocks(page, {
      syncUsersResponse: {
        status: 200,
        body: {
          tenant_id: 'tenant_acme',
          users_total: 5,
          batches: 2,
          synced_batches: 1,
          ok: false,
          byrag: {},
          errors: ['batch 1: HTTP 500 internal error from BY_RAG'],
        },
      },
    });
    await page.goto('/admin/users');
    await page.getByRole('button', { name: /同步用户到 BY_RAG/ }).click();
    await page.getByRole('button', { name: '开始同步' }).click();

    await expect(page.getByTestId('byrag-sync-result')).toContainText('ok=false');
    await expect(page.getByTestId('byrag-batches-summary')).toHaveText('1/2');
    await expect(page.getByTestId('byrag-sync-errors-list')).toContainText('batch 1: HTTP 500');
  });

  test('Manage opens role/password/quota controls and memory page has no wm or graph tier options', async ({ page }) => {
    await setupUserMocks(page);
    await page.goto('/admin/users');

    await page.getByTestId('user-row-alice').getByRole('button', { name: /管理/ }).click();
    await expect(page.getByTestId('user-controls-panel')).toBeVisible();
    await expect(page.getByLabel('New password')).toBeVisible();
    await expect(page.getByLabel('Monthly token quota')).toBeVisible();

    // Navigate to memory center via sidebar and confirm no wm/graph anywhere in tier controls.
    await page.route('**/portal/v1/memory/stats', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ data: { preferences: { count: 1 }, semantic: { count: 2 }, stm: { count: 3 } } }),
      });
    });
    await page.goto('/admin/memory/advanced');
    const options = await page.getByLabel('Memory tier').locator('option').evaluateAll((els) =>
      els.map((e) => (e as HTMLOptionElement).value)
    );
    expect(options).toEqual(['all', 'preferences', 'semantic', 'stm']);
  });
});
