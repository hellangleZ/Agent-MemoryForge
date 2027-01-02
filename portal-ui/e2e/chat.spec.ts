import { test, expect } from '@playwright/test';

test.describe('Chat', () => {
  test.beforeEach(async ({ page }) => {
    await page.context().clearCookies();
    await page.addInitScript(() => {
      localStorage.setItem('portal_auth', '1');
      localStorage.setItem('portal_workspace_id', 'ws_default');
    });
  });

  test('blocks sending when the local auth marker is stale', async ({ page }) => {
    let chatCalls = 0;

    await page.route('**/portal/v1/me', async (route) => {
      await route.fulfill({
        status: 401,
        contentType: 'application/json',
        body: JSON.stringify({ detail: 'Not authenticated' }),
      });
    });

    await page.route('**/v1/chat/stream', async (route) => {
      chatCalls += 1;
      await route.fulfill({
        status: 500,
        contentType: 'application/json',
        body: JSON.stringify({ detail: 'chat should not be called without a valid session' }),
      });
    });

    await page.goto('/chat/code-assistant');

    await expect(page.getByText(/Session expired|Sign in again/i)).toBeVisible({ timeout: 10000 });
    await page.getByPlaceholder(/Type your message/i).fill('hi');
    await expect(page.getByRole('button', { name: /Send message/i })).toBeDisabled();
    expect(chatCalls).toBe(0);
  });

  test('streams SSE tokens, shows tool call badges and saves conversation_id', async ({ page }) => {
    await page.route('**/portal/v1/me', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ id: 'u_chat', email: 'u@example.com', role: 'admin' }),
      });
    });
    await page.route('**/portal/v1/agents', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ agents: { 'code-assistant': { id: 'code-assistant' }, researcher: { id: 'researcher' } } }),
      });
    });

    let streamBody: Record<string, unknown> | null = null;
    await page.route('**/v1/chat/stream', async (route) => {
      streamBody = route.request().postDataJSON();
      const sse = [
        'event: meta\ndata: {"conversation_id":"conv_sse_42","trace_id":"trace_42"}\n\n',
        'event: tool\ndata: {"tool_name":"memory_search","event":"tool.start"}\n\n',
        'event: tool\ndata: {"tool_name":"memory_search","event":"tool.end"}\n\n',
        'event: token\ndata: {"text":"你好，"}\n\n',
        'event: token\ndata: {"text":"已为你查询记忆。"}\n\n',
        'event: done\ndata: {}\n\n',
      ].join('');
      await route.fulfill({
        status: 200,
        contentType: 'text/event-stream',
        body: sse,
      });
    });

    await page.goto('/admin/chat/code-assistant');
    await expect(page.getByText(/已认证 \(u_chat\)/)).toBeVisible({ timeout: 10000 });

    await page.getByPlaceholder(/Type your message/i).fill('帮我查一下部署约束');
    await page.getByRole('button', { name: /Send message/i }).click();

    await expect.poll(() => streamBody !== null).toBe(true);
    expect(streamBody!.agent).toBe('code-assistant');
    expect(streamBody!.user_id).toBe('u_chat');
    expect(streamBody!.messages).toEqual([{ role: 'user', content: '帮我查一下部署约束' }]);

    await expect(page.getByText('你好，已为你查询记忆。')).toBeVisible({ timeout: 10000 });
    await expect(page.getByTestId('tool-calls').getByText('memory_search')).toBeVisible();
    await expect(page.getByTestId('tool-calls').getByText('已完成')).toBeVisible();
    await expect(page.getByText(/会话进行中 · conv_sse_42/)).toBeVisible();
  });

  test('shows memory context inspector preview without sending chat message', async ({ page }) => {
    await page.route('**/portal/v1/me', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ id: 'u_ctx', email: 'u@example.com', role: 'user' }),
      });
    });
    await page.route('**/portal/v1/agents', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ agents: { 'code-assistant': { id: 'code-assistant' } } }),
      });
    });

    let chatCalls = 0;
    let ctxPayload: Record<string, unknown> | null = null;

    await page.route('**/v1/chat/stream', async (route) => {
      chatCalls += 1;
      await route.fulfill({ status: 200, contentType: 'text/event-stream', body: 'event: done\ndata: {}\n\n' });
    });

    await page.route('**/v1/memory/context', async (route) => {
      ctxPayload = route.request().postDataJSON();
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          status: 'success',
          data: {
            content: '## 用户偏好\n- 使用深色模式',
            stable_prefix: '## 用户偏好\n- 使用深色模式',
            dynamic_context: '',
            prefix_stable: true,
            prompt_chars: 64,
            degraded: false,
            backend_calls: 3,
          },
        }),
      });
    });

    await page.goto('/chat/code-assistant');
    await expect(page.getByText(/已认证 \(u_ctx\)/)).toBeVisible({ timeout: 10000 });

    await page.getByPlaceholder(/Type your message/i).fill('我喜欢什么主题？');

    // On narrow screens inspector starts closed — open via header toggle.
    const inspectorToggle = page.getByRole('button', { name: 'Toggle memory context inspector' });
    const aside = page.getByRole('complementary', { name: '记忆上下文检查器' });
    if (!(await aside.isVisible())) {
      await inspectorToggle.click();
    }
    await expect(aside).toBeVisible();

    // Click preview inside the inspector drawer (works on desktop panel & mobile overlay).
    await aside.getByRole('button', { name: /刷新记忆上下文预览/ }).click();

    await expect.poll(() => ctxPayload !== null).toBe(true);
    const sent = ctxPayload as unknown as Record<string, unknown>;
    expect(sent.query).toBe('我喜欢什么主题？');
    expect(sent.user_id).toBe('u_ctx');
    expect(sent.preview).toBe(true);
    expect(sent.source).toBe('memory');
    expect(sent.include_preferences).toBe(true);
    expect(sent.include_semantic).toBe(true);
    expect(sent.include_stm).toBe(true);

    await expect(page.getByTestId('chat-context-preview')).toBeVisible();
    await expect(page.getByTestId('context-content')).toContainText('使用深色模式');
    await expect(aside.getByText('prompt_chars: 64')).toBeVisible();
    expect(chatCalls).toBe(0);
  });
});
