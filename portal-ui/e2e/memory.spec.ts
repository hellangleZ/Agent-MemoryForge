import { test, expect, type Page } from '@playwright/test';

const PREF_HIT = {
  score: 0.98,
  snippet: 'theme = dark',
  path: 'mem/pref/theme.json',
  line: 1,
  entry_id: 'pref_001',
  tier: 'preferences',
  scope: 'user',
  memory_kind: 'preference',
  created_at: '2026-12-20T08:00:00Z',
  metadata: { key: 'theme' },
  data: {
    entry_id: 'pref_001',
    key: 'theme',
    value: 'dark',
    type: 'string',
    user_id: 'alice',
    valid_from: '2026-12-20T08:00:00Z',
    valid_until: null,
    recorded_at: '2026-12-20T08:00:01Z',
    created_at: '2026-12-20T08:00:01Z',
    updated_at: '2026-12-21T09:30:00Z',
    expires_at: null,
  },
};

const SEMANTIC_HIT = {
  score: 0.91,
  snippet: '订单服务采用蓝绿部署',
  path: 'mem/sem/fact_002.json',
  line: 1,
  entry_id: 'sem_002',
  tier: 'semantic',
  scope: 'project',
  memory_kind: 'fact',
  created_at: '2026-12-18T12:00:00Z',
  metadata: { source: 'chat' },
  data: {
    entry_id: 'sem_002',
    text: '订单服务生产环境采用蓝绿部署策略',
    category: 'decision',
    tags: ['deploy', 'prod'],
    importance: 0.85,
    source: 'chat',
    user_id: 'alice',
    occurred_at: '2026-12-01T10:00:00Z',
    valid_from: '2026-12-01T10:00:00Z',
    valid_until: '2027-06-01T00:00:00Z',
    recorded_at: '2026-12-18T12:00:00Z',
    created_at: '2026-12-18T12:00:00Z',
    expires_at: null,
    supersedes: ['sem_old'],
    relationship: { subject: 'billing-service', relation: 'depends_on', object: 'auth-gateway' },
  },
};

const STM_HIT = {
  score: 0.88,
  snippet: '讨论了回滚窗口',
  path: 'mem/stm/round_3.json',
  line: 1,
  entry_id: 'stm_003',
  tier: 'stm',
  scope: 'conversation',
  memory_kind: 'summary',
  created_at: '2026-12-22T15:00:00Z',
  metadata: { format_repaired: true, format_notes: ['occurred_at not valid ISO -> null'] },
  data: {
    entry_id: 'stm_003',
    summary: '用户确认了 15 分钟回滚窗口与值班通知流程',
    content: '用户确认了 15 分钟回滚窗口与值班通知流程',
    covers_from_turn: 5,
    covers_to_turn: 9,
    round_id: 'r_9',
    conversation_id: 'conv_demo_1',
    key_points: ['15分钟回滚', '值班通知'],
    occurred_at: null,
    occurred_from: null,
    occurred_to: null,
    recorded_at: '2026-12-22T15:00:00Z',
    created_at: '2026-12-22T15:00:00Z',
    expires_at: null,
    relationship: null,
  },
};

const STM_READ_ITEMS = [
  {
    ...STM_HIT.data,
    entry_id: 'stm_001',
    summary: '第 1-4 轮：讨论部署架构选型',
    content: '第 1-4 轮：讨论部署架构选型',
    covers_from_turn: 1,
    covers_to_turn: 4,
    occurred_at: '2026-12-22T14:00:00Z',
    occurred_from: '2026-12-22T13:50:00Z',
    occurred_to: '2026-12-22T14:00:00Z',
    recorded_at: '2026-12-22T14:00:05Z',
    relationship: { subject: 'billing-service', relation: 'hosted_in', object: 'region-shanghai' },
  },
  {
    ...STM_HIT.data,
    entry_id: 'stm_002',
    summary: '第 5-8 轮：确认灰度比例与监控告警',
    content: '第 5-8 轮：确认灰度比例与监控告警',
    covers_from_turn: 5,
    covers_to_turn: 8,
    occurred_at: '2026-12-22T14:20:00Z',
    occurred_from: '2026-12-22T14:05:00Z',
    occurred_to: '2026-12-22T14:20:00Z',
    recorded_at: '2026-12-22T14:20:05Z',
    relationship: null,
  },
];

async function setupMemoryMocks(page: Page, statsBody?: Record<string, unknown>) {
  await page.route('**/portal/v1/**', async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === '/portal/v1/memory/stats') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(
          statsBody || {
            status: 'success',
            data: {
              preferences: { count: 42, size_bytes: 8192 },
              semantic: { count: 305, size_bytes: 204800 },
              stm: 150,
              by_tier: {
                preferences: { count: 42, size_bytes: 8192 },
                semantic: { count: 305, size_bytes: 204800 },
                stm: { count: 150, size_bytes: 51200 },
              },
              entries: 497,
              file_first: { index: { stale: false, mtime_s: 1760000000 } },
            },
          }
        ),
      });
      return;
    }
    if (path === '/portal/v1/me') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ id: 'admin', email: 'admin@example.com', role: 'admin', created_at: '2026-01-01T00:00:00Z' }),
      });
      return;
    }
    if (path === '/portal/v1/memory/index/rebuild') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: { started: true } }),
      });
      return;
    }
    await route.fulfill({
      status: 404,
      contentType: 'application/json',
      body: JSON.stringify({ detail: `mocked: no route for ${path}` }),
    });
  });

  await page.addInitScript(() => {
    localStorage.setItem('portal_auth', '1');
    localStorage.setItem('portal_workspace_id', 'ws_default');
  });
}

test.describe('Memory Center — 3-tier model & bitemporal cards', () => {
  test('loads memory center with exactly 3 tier cards and no wm/graph options', async ({ page }) => {
    await setupMemoryMocks(page);
    await page.goto('/admin/memory/advanced');

    await expect(page).toHaveURL(/admin\/memory/);
    await expect(page.getByRole('heading', { name: /记忆中心.*Memory Management/i })).toBeVisible();
    await expect(page.getByText(/Memory Management/i).first()).toBeVisible();

    await expect(page.getByTestId('stat-count-preferences')).toHaveText('42');
    await expect(page.getByTestId('stat-count-semantic')).toHaveText('305');
    await expect(page.getByTestId('stat-count-stm')).toHaveText('150');
    await expect(page.getByText(/KB|MB|GB/i).first()).toBeVisible();

    // Tier <select> must offer ONLY all/preferences/semantic/stm.
    const options = await page.getByLabel('Memory tier').locator('option').evaluateAll((els) =>
      els.map((e) => (e as HTMLOptionElement).value)
    );
    expect(options).toEqual(['all', 'preferences', 'semantic', 'stm']);

    const bodyText = await page.locator('body').innerText();
    expect(bodyText).not.toContain('Working Memory');
    expect(bodyText).not.toContain('Knowledge Graph');
  });

  test('sends correct tiers filter for preferences/semantic/stm and never graph', async ({ page }) => {
    await setupMemoryMocks(page);
    const payloads: Record<string, unknown>[] = [];
    await page.route('**/v1/memory/search', async (route) => {
      payloads.push(route.request().postDataJSON());
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: { hits: [PREF_HIT] } }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByPlaceholder(/搜索记忆关键词/).fill('theme');

    await page.getByLabel('Memory tier').selectOption('preferences');
    await page.getByRole('button', { name: 'Search', exact: true }).click();
    await expect.poll(() => payloads[0]?.tiers).toEqual(['preferences']);

    await page.getByLabel('Memory tier').selectOption('semantic');
    await page.getByRole('button', { name: 'Search', exact: true }).click();
    await expect.poll(() => payloads[1]?.tiers).toEqual(['semantic']);

    await page.getByLabel('Memory tier').selectOption('stm');
    await page.getByRole('button', { name: 'Search', exact: true }).click();
    await expect.poll(() => payloads[2]?.tiers).toEqual(['stm']);

    await page.getByLabel('Memory tier').selectOption('all');
    await page.getByRole('button', { name: 'Search', exact: true }).click();
    await expect.poll(() => payloads[3]?.tiers).toEqual(['preferences', 'semantic', 'stm']);

    for (const p of payloads) {
      const tiers = (p.tiers as string[]) || [];
      expect(tiers).not.toContain('wm');
      expect(tiers).not.toContain('graph');
    }
  });

  test('renders canonical data fields, relationship chips, format_repaired badge and temporal fields', async ({ page }) => {
    await setupMemoryMocks(page);
    await page.route('**/v1/memory/search', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: { hits: [PREF_HIT, SEMANTIC_HIT, STM_HIT] } }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByPlaceholder(/搜索记忆关键词/).fill('部署');
    await page.getByRole('button', { name: 'Search', exact: true }).click();

    // Preferences canonical card: key + typed value
    const prefCard = page.getByTestId('memory-card-preferences');
    await expect(prefCard).toBeVisible();
    await expect(prefCard.getByText('theme', { exact: true })).toBeVisible();
    await expect(prefCard.getByTestId('preference-value')).toHaveText('dark');
    await expect(prefCard.getByText(/用户: alice/)).toBeVisible();

    // Semantic canonical card: text, category, tags, relationship
    const semCard = page.getByTestId('memory-card-semantic');
    await expect(semCard.getByText('订单服务生产环境采用蓝绿部署策略')).toBeVisible();
    await expect(semCard.getByText('decision 决策')).toBeVisible();
    await expect(semCard.getByText('#deploy')).toBeVisible();
    await expect(semCard.getByTestId('relationship-chip')).toContainText('billing-service');
    await expect(semCard.getByTestId('relationship-chip')).toContainText('depends_on');
    await expect(semCard.getByTestId('relationship-chip')).toContainText('auth-gateway');

    // STM canonical card: summary, turns, key_points, format_repaired badge, occurred_at null -> 未知
    const stmCard = page.getByTestId('memory-card-stm');
    await expect(stmCard.getByText('用户确认了 15 分钟回滚窗口与值班通知流程')).toBeVisible();
    await expect(stmCard.getByText('5–9').first()).toBeVisible();
    await expect(stmCard.getByText('15分钟回滚')).toBeVisible();
    await expect(stmCard.getByTestId('format-repaired-badge')).toContainText('格式已自动修正');
    await expect(stmCard.getByTestId('temporal-timeline')).toContainText('未知');
    // recorded_at must be displayed separately and never substituted for occurred_at
    await expect(stmCard.getByTestId('temporal-timeline')).toContainText('2026-12-22 15:00:00Z');

    // Normal format badge on pref card
    await expect(prefCard.getByTestId('format-clean-badge')).toBeVisible();

    // Expand format notes
    await stmCard.getByTestId('format-repaired-badge').click();
    await expect(stmCard.getByTestId('format-notes-list')).toContainText('occurred_at not valid ISO -> null');

    // Temporal distinction on semantic: occurred_at is 2026-12-01, recorded_at is 2026-12-18
    const semTimeline = semCard.getByTestId('temporal-timeline');
    await expect(semTimeline).toContainText('2026-12-01 10:00:00Z');
    await expect(semTimeline).toContainText('2026-12-18 12:00:00Z');
    await expect(semTimeline).toContainText('2027-06-01 00:00:00Z');

    // Collapsible raw JSON
    await semCard.getByRole('button', { name: /原始 JSON/ }).click();
    await expect(semCard.getByText('h.data (canonical)')).toBeVisible();
  });

  test('passes as_of, valid_at, include_superseded, entity and relation in search body', async ({ page }) => {
    await setupMemoryMocks(page);
    let payload: Record<string, unknown> | null = null;
    await page.route('**/v1/memory/search', async (route) => {
      payload = route.request().postDataJSON();
      // Server returns unfiltered fixture; UI also filters entity/relation client-side.
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: { hits: [SEMANTIC_HIT, PREF_HIT] } }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByPlaceholder(/搜索记忆关键词/).fill('billing');
    await page.getByLabel('as_of').fill('2026-12-19T08:00');
    await page.getByLabel('valid_at').fill('2026-12-20T08:00');
    await page.getByLabel('关联实体 (Entity)').fill('billing-service');
    await page.getByLabel('关系类型 (Relation)').fill('depends_on');
    await page.getByLabel(/显示已取代记忆/).check();
    await expect(page.getByText('按 relationship 三元组精确筛选相关记忆（不填则全部）')).toBeVisible();

    await page.getByRole('button', { name: 'Search', exact: true }).click();

    await expect.poll(() => payload !== null).toBe(true);
    const sent = payload as unknown as Record<string, unknown>;
    expect(sent.as_of).toMatch(/^2026-12-19T/);
    expect(sent.valid_at).toMatch(/^2026-12-20T/);
    expect(sent.include_superseded).toBe(true);
    expect(sent.entity).toBe('billing-service');
    expect(sent.relation).toBe('depends_on');

    // PREF_HIT has no relationship so entity/relation filter excludes it from rendered list.
    await expect(page.getByTestId('memory-card-semantic')).toBeVisible();
    await expect(page.getByTestId('memory-card-preferences')).toHaveCount(0);
  });

  test('rebuild index button triggers API call', async ({ page }) => {
    await setupMemoryMocks(page);
    await page.goto('/admin/memory/advanced');
    const reqPromise = page.waitForRequest(
      (req) => req.url().includes('/portal/v1/memory/index/rebuild') && req.method() === 'POST'
    );
    await page.getByRole('button', { name: /Rebuild Index/i }).click();
    await reqPromise;
  });

  test('handles stats API error gracefully while keeping search usable', async ({ page }) => {
    await page.route('**/portal/v1/**', async (route) => {
      const path = new URL(route.request().url()).pathname;
      if (path === '/portal/v1/me') {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ id: 'admin', role: 'admin' }),
        });
        return;
      }
      if (path === '/portal/v1/memory/stats') {
        await route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: 'Failed to fetch memory stats' }) });
        return;
      }
      await route.fulfill({ status: 404, contentType: 'application/json', body: JSON.stringify({ detail: 'not mocked' }) });
    });
    await page.addInitScript(() => localStorage.setItem('portal_auth', '1'));
    await page.goto('/admin/memory/advanced');
    await expect(page.getByText(/无法获取记忆统计/)).toBeVisible({ timeout: 5000 });
    await expect(page.getByRole('button', { name: 'Search', exact: true })).toBeEnabled();
  });
});

test.describe('Memory Center — Write, STM browser and Context preview', () => {
  test('write form posts canonical data, scope, relationship, and handles server error detail verbatim', async ({ page }) => {
    await setupMemoryMocks(page);
    const bodies: Record<string, unknown>[] = [];
    let mode: 'ok' | 'fail' = 'ok';
    await page.route('**/v1/memory/write', async (route) => {
      bodies.push(route.request().postDataJSON());
      if (mode === 'fail') {
        await route.fulfill({
          status: 422,
          contentType: 'application/json',
          body: JSON.stringify({ detail: 'preferences write requires non-empty key (custom backend detail)' }),
        });
        return;
      }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'success',
          data: {
            entry_id: 'sem_written_99',
            tier: 'semantic',
            text: '生产数据库每周日进行备份演练',
            category: 'constraint',
            tags: ['ops'],
            importance: 0.9,
            occurred_at: null,
            recorded_at: '2026-12-25T10:00:00Z',
            relationship: { subject: 'postgres', relation: 'backed_up_by', object: 'pgbackrest' },
          },
        }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByRole('tab', { name: /写入记忆/ }).click();
    await page.getByRole('tab', { name: /长期事实 \(semantic\)/ }).click();

    await page.getByLabel('Scope（作用域）').fill('project');
    await page.getByLabel(/事实内容 \(text\)/).fill('生产数据库每周日进行备份演练');
    await page.getByLabel(/标签 \(tags/).fill('ops, backup');
    await page.getByLabel('发生时间 (occurred_at，可选)').fill('2026-12-24T10:00');

    await page.getByRole('button', { name: /关联关系 \(Relationship/ }).click();
    await page.getByLabel('主体 subject').fill('postgres');
    await page.getByLabel('关系 relation').fill('backed_up_by');
    await page.getByLabel('客体 object').fill('pgbackrest');

    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();

    await expect.poll(() => bodies.length).toBe(1);
    const body = bodies[0];
    expect(body.tier).toBe('semantic');
    expect(body.scope).toBe('project');
    const data = body.data as Record<string, unknown>;
    expect(data.text).toBe('生产数据库每周日进行备份演练');
    expect(data.tags).toEqual(['ops', 'backup']);
    expect(data.occurred_at).toMatch(/^2026-12-24T/);
    expect(data.relationship).toEqual({ subject: 'postgres', relation: 'backed_up_by', object: 'pgbackrest' });

    await expect(page.getByTestId('write-success')).toBeVisible();
    await expect(page.getByTestId('write-success')).toContainText('sem_written_99');
    await expect(page.getByTestId('write-success').getByTestId('memory-card-semantic').getByText('生产数据库每周日进行备份演练')).toBeVisible();

    // Now simulate server 422 error and assert verbatim detail is shown.
    mode = 'fail';
    await page.getByRole('tab', { name: /偏好 \(preferences\)/ }).click();
    await page.getByLabel(/偏好键名/).fill('theme');
    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();
    await expect(page.getByTestId('write-error-detail')).toHaveText('preferences write requires non-empty key (custom backend detail)');
  });

  test('preferences write supports typed number value and stm write requires conversation_id', async ({ page }) => {
    await setupMemoryMocks(page);
    const bodies: Record<string, unknown>[] = [];
    await page.route('**/v1/memory/write', async (route) => {
      bodies.push(route.request().postDataJSON());
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: { entry_id: 'w1', ...(route.request().postDataJSON() as object) } }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByRole('tab', { name: /写入记忆/ }).click();

    // Preferences number value
    await page.getByLabel(/偏好键名/).fill('max_tokens');
    await page.getByRole('button', { name: '数字 number' }).click();
    await page.getByLabel('偏好值 value').fill('4096');
    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();

    await expect.poll(() => bodies.length).toBe(1);
    expect(bodies[0].tier).toBe('preferences');
    expect(bodies[0].scope).toBe('user');
    expect(bodies[0].key).toBe('max_tokens');
    expect(bodies[0].value).toBe(4096);
    expect((bodies[0].metadata as Record<string, unknown>).value).toBe(4096);

    // STM requires conversation_id — empty should not call API
    await page.getByRole('tab', { name: /会话摘要 \(stm\)/ }).click();
    await page.getByLabel(/会话摘要 \(summary\)/).fill('测试摘要');
    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();
    await page.waitForTimeout(200);
    expect(bodies.length).toBe(1);

    await page.getByLabel('会话 ID (conversation_id)').fill('conv_write_1');
    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();
    await expect.poll(() => bodies.length).toBe(2);
    expect(bodies[1].tier).toBe('stm');
    expect(bodies[1].scope).toBe('conversation');
    expect(bodies[1].conversation_id).toBe('conv_write_1');
  });

  test('raw JSON data mode validates syntax locally and posts canonical data', async ({ page }) => {
    await setupMemoryMocks(page);
    let posted: Record<string, unknown> | null = null;
    await page.route('**/v1/memory/write', async (route) => {
      posted = route.request().postDataJSON();
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: { entry_id: 'raw_1', tier: 'preferences' } }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByRole('tab', { name: /写入记忆/ }).click();
    await page.getByLabel(/高级 JSON \(data\) 模式/).check();

    await page.getByLabel(/规范 data JSON/).fill('{ "key": "theme", "value": ');
    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();
    await expect(page.getByText(/^JSON 语法错误:/)).toBeVisible();
    expect(posted).toBeNull();

    await page.getByLabel(/规范 data JSON/).fill(JSON.stringify({ key: 'font_size', value: 14 }));
    await page.getByRole('button', { name: /写入记忆 \(Write\)/ }).click();
    await expect.poll(() => posted !== null).toBe(true);
    const sent = posted as unknown as Record<string, unknown>;
    expect(sent.tier).toBe('preferences');
    expect(sent.scope).toBe('user');
    expect(sent.data).toEqual({ key: 'font_size', value: 14 });
  });

  test('STM browser calls /read with tier=stm, exclude_recent_turns and renders chronological items', async ({ page }) => {
    await setupMemoryMocks(page);
    const readBodies: Record<string, unknown>[] = [];
    await page.route('**/v1/memory/read', async (route) => {
      const body = route.request().postDataJSON();
      readBodies.push(body);
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ status: 'success', data: STM_READ_ITEMS }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByRole('tab', { name: /会话记忆浏览/ }).click();
    await page.getByLabel(/会话 ID \(conversation_id\)/).first().fill('conv_demo_1');
    await page.getByLabel(/跳过最近 N 轮/).fill('2');
    await page.getByRole('button', { name: '加载会话摘要' }).click();

    await expect.poll(() => readBodies.length).toBe(1);
    expect(readBodies[0].tier).toBe('stm');
    expect(readBodies[0].conversation_id).toBe('conv_demo_1');
    expect(readBodies[0].exclude_recent_turns).toBe(2);
    expect(readBodies[0].user_id).toBe('admin');

    await expect(page.getByText('第 1-4 轮：讨论部署架构选型')).toBeVisible();
    await expect(page.getByText('第 5-8 轮：确认灰度比例与监控告警')).toBeVisible();
    await expect(page.getByTestId('relationship-chip').first()).toContainText('region-shanghai');
    await expect(page.getByText(/已跳过最近 2 轮/)).toBeVisible();
  });

  test('Context preview calls /v1/memory/context and shows stable_prefix/dynamic_context and status badges', async ({ page }) => {
    await setupMemoryMocks(page);
    let ctxBody: Record<string, unknown> | null = null;
    await page.route('**/v1/memory/context', async (route) => {
      ctxBody = route.request().postDataJSON();
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'success',
          data: {
            content: '## 用户偏好\n- theme: dark\n\n## 长期事实\n- 生产采用蓝绿部署\n\n## 会话摘要\n- 讨论了回滚窗口',
            messages: [{ role: 'system', content: 'memory context' }],
            stable_prefix: '## 用户偏好\n- theme: dark',
            dynamic_context: '## 长期事实\n- 生产采用蓝绿部署',
            backend_calls: 3,
            prefix_stable: true,
            prompt_chars: 128,
            degraded: true,
            state: { preferences: 'ok', semantic: 'ok', stm: 'timeout' },
            recall_mode: 'hybrid',
          },
        }),
      });
    });

    await page.goto('/admin/memory/advanced');
    await page.getByRole('tab', { name: /上下文预览/ }).click();
    await page.getByLabel('当前查询 (query)').fill('蓝绿部署与主题偏好');
    await page.getByLabel(/会话 ID \(conversation_id\)/).first().fill('conv_ctx_1');
    await page.getByRole('button', { name: '预览组合上下文' }).click();

    await expect.poll(() => ctxBody !== null).toBe(true);
    const sent = ctxBody as unknown as Record<string, unknown>;
    expect(sent.query).toBe('蓝绿部署与主题偏好');
    expect(sent.conversation_id).toBe('conv_ctx_1');
    expect(sent.include_preferences).toBe(true);
    expect(sent.include_semantic).toBe(true);
    expect(sent.include_stm).toBe(true);

    await expect(page.getByTestId('context-preview-result')).toBeVisible();
    await expect(page.getByTestId('context-content')).toContainText('## 用户偏好');
    await expect(page.getByText('稳定前缀 (stable_prefix)')).toBeVisible();
    await expect(page.getByText('动态上下文 (dynamic_context)')).toBeVisible();
    await expect(page.getByText('degraded=true')).toBeVisible();
    await expect(page.getByText('prefix_stable=true')).toBeVisible();
    await expect(page.getByText('prompt_chars: 128')).toBeVisible();
  });

  test('never calls /v1/memory/read with tier semantic and handles numeric-only stats', async ({ page }) => {
    await setupMemoryMocks(page, {
      data: {
        preferences: 12,
        semantic: 34,
        stm: 56,
        by_tier: { stm: { count: 56, size_bytes: 1024 } },
      },
    });
    const readBodies: Record<string, unknown>[] = [];
    await page.route('**/v1/memory/read', async (route) => {
      readBodies.push(route.request().postDataJSON());
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ data: {} }) });
    });

    await page.goto('/admin/memory/advanced');
    await expect(page.getByTestId('stat-count-preferences')).toHaveText('12');
    await expect(page.getByTestId('stat-count-semantic')).toHaveText('34');
    await expect(page.getByTestId('stat-count-stm')).toHaveText('56');

    expect(readBodies.every((b) => b.tier !== 'semantic')).toBe(true);
  });
});
