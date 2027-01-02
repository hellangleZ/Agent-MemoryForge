import { test, expect, type Page } from '@playwright/test';

const caps = {
  tenant_id: 'acme',
  actor_user_id: 'lin',
  profile: 'simple',
  documents: true,
  publish_facts: false,
  can_manage: false,
  team_traces: false,
};

async function fixture(page: Page, connected = false) {
  let queries = 0;
  const log = {
    trace_id: 'business-trace',
    actor: 'lin',
    delivery: 'unreported',
    created_at: '2027-01-02T08:00:00Z',
    route: { source: 'both', reason: 'compare' },
    request: { conversation_id: 'orders', query: 'OrcaPay', source: 'memory' },
    state: 'ok',
    memory_state: 'ok',
    document_state: 'complete',
    assembled_items: 1,
    prompt_chars: 80,
    selections: [{ tier: 'semantic', reason: 'included', entry_id: 'decision' }],
    passages: [{ id: 'manual-1', document_id: '手册', passage_revision: 'a'.repeat(64), chunk_index: 2 }],
  };
  await page.addInitScript(() => {
    localStorage.setItem('portal_auth', '1');
    localStorage.setItem('portal_workspace_id', 'ws_default');
  });
  await page.route('**/portal/v1/**', (route) =>
    route.fulfill({ json: { id: 'lin', email: 'lin@example.com', role: 'user' } }),
  );
  await page.route('**/v1/memory/**', async (route) => {
    const req = route.request();
    const api = new URL(req.url()).pathname.split('/').pop();
    const body = req.postDataJSON();
    const workspace = await req.headerValue('x-workspace-id');
    let data: unknown;
    switch (api) {
      case 'capabilities':
        data = caps;
        break;
      case 'traces':
        queries++;
        data = { items: connected && workspace === 'ws_default' ? [log] : [] };
        break;
      case 'demo':
        data = {
          lin: [{ tier: 'semantic', line: '- 15 分钟', reason: 'included' }],
          chen: [],
          revised: [{ tier: 'semantic', line: '- 30 分钟', reason: 'included' }],
          isolated: true,
        };
        break;
      case 'passage':
        expect(body).toMatchObject({ trace_id: log.trace_id, index: 0 });
        data = { ...log.passages[0], text: '发布冻结窗口为星期五' };
        break;
      case 'context':
        expect(body).toMatchObject({ preview: true, source: 'memory', query: 'OrcaPay' });
        data = {
          ...log,
          trace_id: 'trial',
          selections: [
            { tier: 'semantic', reason: 'included', entry_id: 'revised', line: '- 已更正为 30 分钟' },
          ],
          document_state: 'skipped',
          passages: [],
          route: { source: 'memory', reason: 'explicit' },
        };
        break;
      case 'list':
        data =
          body.entry_id === 'decision' && workspace === 'ws_default'
            ? {
                total: 1,
                items: [
                  {
                    tier: 'semantic',
                    entry_id: 'decision',
                    data: { text: '已确认 15 分钟' },
                    metadata: { superseded_by: 'revised' },
                  },
                ],
              }
            : { items: [], total: 0 };
        break;
      case 'maintenance':
        data = { forget: [], retractions: [] };
        break;
      case 'observations':
        data = { items: [] };
        break;
      default:
        return route.fulfill({ status: 404, json: { detail: 'Unexpected route' } });
    }
    return route.fulfill({ json: { status: 'success', data } });
  });
  return () => queries;
}

test('first visit can try isolated example and refresh real calls', async ({ page }) => {
  const count = await fixture(page);
  await page.goto('/workspace');
  await expect(page).toHaveURL(/view=connect/);
  await page.getByRole('button', { name: '运行隔离示例' }).click();
  await expect(page.getByText('15 分钟', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: '更正后' }).click();
  await expect(page.getByText('30 分钟', { exact: true })).toBeVisible();
  const before = count();
  await page.getByTitle('检查接入状态').click();
  await expect.poll(count).toBeGreaterThan(before);
  await page.getByRole('button', { name: '打开记忆库' }).click();
  await expect(page.getByRole('button', { name: '新建记忆' })).toBeVisible();
  await expect(page.getByRole('main').getByRole('alert')).toHaveCount(0);
});

test('a real call shows evidence and receipt state, a trial stays in its workspace', async ({ page }) => {
  await fixture(page, true);
  await page.goto('/workspace');
  await expect(page).toHaveURL(/view=calls/);
  await expect(page.getByText('调用方未报告', { exact: true })).toBeVisible();
  await page.getByRole('button', { name: '核验原文' }).click();
  await expect(page.getByText('发布冻结窗口为星期五')).toBeVisible();
  await page.getByLabel('试查问题').fill('OrcaPay');
  await page.getByLabel('依据范围').selectOption('memory');
  await page.getByRole('button', { name: '试查', exact: true }).click();
  await expect(page.getByText('试查 · 未发送')).toBeVisible();
  await expect(page.getByText('发布冻结窗口为星期五')).toHaveCount(0);
  const workspace = page.getByLabel('当前工作空间 ID');
  await workspace.fill('second');
  await workspace.press('Enter');
  await expect(page.getByLabel('试查问题')).toHaveValue('');
  await expect(page.getByText('从一次试查开始')).toBeVisible();
  await expect(page.getByText('已确认 15 分钟')).toHaveCount(0);
  await expect(page.getByText('试查 · 未发送')).toHaveCount(0);
});

test('retesting a saved call resolves the original version without trace text', async ({ page }) => {
  await fixture(page, true);
  await page.goto('/workspace');
  await expect(page.getByText('已确认 15 分钟')).toBeVisible();
  await page.getByRole('button', { name: '用当前版本复测' }).click();
  const comparison = page.locator('.mf-compare');
  await expect(comparison).toContainText('已确认 15 分钟');
  await expect(comparison).toContainText('已更正为 30 分钟');
});

test('invalid sessions cannot fetch protected workspace records', async ({ page }) => {
  let calls = 0;
  await page.addInitScript(() => localStorage.setItem('portal_auth', '1'));
  await page.route('**/portal/v1/**', (route) =>
    route.fulfill({ status: 401, json: { detail: 'Not authenticated' } }),
  );
  await page.route('**/v1/memory/**', (route) => {
    calls++;
    return route.fulfill({ status: 500 });
  });
  await page.goto('/workspace');
  await expect(page).toHaveURL(/\/login/);
  await expect(page.locator('#username')).toBeVisible();
  await expect.poll(() => page.evaluate(() => localStorage.getItem('portal_auth'))).toBeNull();
  expect(calls).toBe(0);
});
