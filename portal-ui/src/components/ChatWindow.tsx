'use client';

import { useState, useRef, useEffect, useCallback } from 'react';
import { cn } from '@/lib/utils';
import { Button } from '@/components/ui/Button';
import { Badge } from '@/components/ui/Badge';
import {
  clearToken,
  getAgents,
  getMe,
  getWorkspace,
  isAuthError,
  memoryContext,
  parseApiError,
  setWorkspace,
} from '@/lib/api';
import type { MemoryContextData } from '@/lib/memory';
import { ContextContentBody, ContextStatusBadges } from '@/components/memory/ContextResultView';
import {
  Bot,
  CheckCircle2,
  Database,
  Eye,
  Loader2,
  PanelRightClose,
  PanelRightOpen,
  RotateCcw,
  Send,
  Sparkles,
  Square,
  User,
  Wrench,
  XCircle,
} from 'lucide-react';

interface ToolCall {
  name: string;
  status: 'running' | 'completed' | 'error';
}

interface Message {
  id: string;
  role: 'user' | 'assistant';
  content: string;
  timestamp: Date;
  status?: 'error' | 'stopped';
  toolCalls?: ToolCall[];
  traceId?: string;
}

interface ChatWindowProps {
  agentId?: string;
}

const MODEL_PROVIDER_ERROR =
  'The model provider is not configured for this deployment. Ask an administrator to configure credentials and restart the gateway.';
const SESSION_EXPIRED_MESSAGE = 'Session expired. Sign in again before sending messages.';

function formatChatError(error: unknown): string {
  if (isAuthError(error)) return SESSION_EXPIRED_MESSAGE;
  const parsed = parseApiError(error);
  const raw = parsed.detail || (error instanceof Error ? error.message : String(error || ''));
  if (/OPENAI|AZURE_OPENAI|LLM provider|model provider|provider credentials/i.test(raw)) {
    return MODEL_PROVIDER_ERROR;
  }
  return raw ? `Chat request failed: ${raw}` : 'Chat request failed. Check the gateway logs and try again.';
}

interface StreamHandlers {
  signal?: AbortSignal;
  onToken?: (text: string) => void;
  onMeta?: (meta: Record<string, unknown>) => void;
  onTool?: (tool: { tool_name: string; event: string }) => void;
  onStep?: (step: Record<string, unknown>) => void;
}

async function streamChat(
  body: Record<string, unknown>,
  handlers: StreamHandlers = {}
): Promise<void> {
  const API_BASE = process.env.NEXT_PUBLIC_API_BASE || '';
  const workspaceId = getWorkspace();

  const headers: Record<string, string> = { 'Content-Type': 'application/json' };
  if (workspaceId) headers['x-workspace-id'] = workspaceId;

  const resp = await fetch(`${API_BASE}/v1/chat/stream`, {
    method: 'POST',
    headers,
    body: JSON.stringify(body),
    credentials: 'include',
    signal: handlers.signal,
  });

  if (!resp.ok) {
    const txt = await resp.text();
    let json: Record<string, unknown> | null = null;
    try {
      json = JSON.parse(txt);
    } catch {
      json = { raw: txt };
    }
    throw new Error(JSON.stringify({ status: resp.status, body: json }));
  }

  const reader = resp.body?.getReader();
  if (!reader) throw new Error('No response body');

  const decoder = new TextDecoder('utf-8');
  let buf = '';

  const processEvent = (rawEvent: string): boolean => {
    const lines = rawEvent.split(/\r?\n/);
    let eventType = 'message';
    const dataLines: string[] = [];

    for (const line of lines) {
      if (line.startsWith('event:')) eventType = line.slice(6).trim();
      else if (line.startsWith('data:')) dataLines.push(line.slice(5).replace(/^ /, ''));
    }
    const data = dataLines.join('\n');
    if (eventType === 'done') return true;
    if (!data) return false;

    let payload: Record<string, unknown> = {};
    try {
      const parsed = JSON.parse(data) as unknown;
      payload = parsed && typeof parsed === 'object' ? (parsed as Record<string, unknown>) : { text: String(parsed) };
    } catch {
      payload = { text: data };
    }

    if (eventType === 'error') {
      const msg = payload.error || payload.detail || payload.message || 'unknown error';
      throw new Error(typeof msg === 'string' ? msg : JSON.stringify(msg));
    }

    if (eventType === 'meta' && handlers.onMeta) handlers.onMeta(payload);
    if (eventType === 'step' && handlers.onStep) handlers.onStep(payload);
    if (eventType === 'tool' && handlers.onTool) {
      const name = String(payload.tool_name || payload.name || 'tool');
      let ev = String(payload.event || '');
      if (!ev) {
        const st = String(payload.status || '').toLowerCase();
        ev = st === 'completed' || st === 'success' || st === 'done' ? 'tool.end' : 'tool.start';
      }
      handlers.onTool({ tool_name: name, event: ev });
    }
    if ((eventType === 'token' || eventType === 'message') && handlers.onToken) {
      const text = typeof payload.text === 'string' ? payload.text : typeof payload.content === 'string' ? payload.content : '';
      if (text) handlers.onToken(text);
    }
    return false;
  };

  let doneReceived = false;
  while (!doneReceived) {
    const { value, done } = await reader.read();
    if (done) {
      buf += decoder.decode();
      break;
    }
    buf += decoder.decode(value, { stream: true });
    while (true) {
      const lfIdx = buf.indexOf('\n\n');
      const crlfIdx = buf.indexOf('\r\n\r\n');
      let idx = -1;
      let sepLen = 2;
      if (lfIdx >= 0 && (crlfIdx < 0 || lfIdx <= crlfIdx)) {
        idx = lfIdx;
        sepLen = 2;
      } else if (crlfIdx >= 0) {
        idx = crlfIdx;
        sepLen = 4;
      }
      if (idx < 0) break;
      const rawEvent = buf.slice(0, idx);
      buf = buf.slice(idx + sepLen);
      if (processEvent(rawEvent)) {
        doneReceived = true;
        break;
      }
    }
  }

  if (!doneReceived && buf.trim()) {
    try {
      processEvent(buf);
    } catch {
      // Ignore trailing partial frame after done.
    }
  }

  try {
    await reader.cancel();
  } catch {
    // Stream already closed.
  }
}

export function ChatWindow({ agentId = 'code-assistant' }: ChatWindowProps) {
  const [messages, setMessages] = useState<Message[]>([
    {
      id: 'welcome',
      role: 'assistant',
      content: '你好！我是你的 Agent 助手。可以在下方输入问题，或在右侧预览本次对话将注入的记忆上下文。',
      timestamp: new Date(),
    },
  ]);
  const [input, setInput] = useState('');
  const [loading, setLoading] = useState(false);
  const [currentTool, setCurrentTool] = useState<string | null>(null);
  const [conversationId, setConversationId] = useState<string | null>(null);
  const [conversationDraft, setConversationDraft] = useState('');
  const [workspaceId, setWorkspaceId] = useState('ws_default');
  const [activeAgent, setActiveAgent] = useState(agentId);
  const [availableAgents, setAvailableAgents] = useState<string[]>([agentId, 'default']);
  const [currentUserId, setCurrentUserId] = useState('');
  const [authReady, setAuthReady] = useState(false);
  const [authMessage, setAuthMessage] = useState<string | null>(null);
  const [isHydrated, setIsHydrated] = useState(false);

  // Memory context inspector
  const [inspectorOpen, setInspectorOpen] = useState(true);

  useEffect(() => {
    if (typeof window !== 'undefined' && window.innerWidth < 1280) {
      setInspectorOpen(false);
    }
  }, []);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewData, setPreviewData] = useState<MemoryContextData | null>(null);
  const [previewLatencyMs, setPreviewLatencyMs] = useState<number | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [lastPreviewedQuery, setLastPreviewedQuery] = useState('');

  const messagesEndRef = useRef<HTMLDivElement>(null);
  const pendingMessageRef = useRef<string>('');
  const abortControllerRef = useRef<AbortController | null>(null);

  useEffect(() => {
    setIsHydrated(true);
  }, []);

  useEffect(() => {
    setActiveAgent(agentId);
  }, [agentId]);

  useEffect(() => {
    const ws = getWorkspace() || 'ws_default';
    setWorkspaceId(ws);
    const key = `portal_conversation_id__${agentId}__${ws}`;
    const saved = localStorage.getItem(key);
    if (saved) {
      setConversationId(saved);
      setConversationDraft(saved);
    }

    getAgents()
      .then((res) => {
        const ids = res?.agents ? Object.keys(res.agents) : [];
        if (ids.length > 0) {
          setAvailableAgents(Array.from(new Set([agentId, ...ids])));
        }
      })
      .catch(() => {
        // Keep default agent list on discovery failure.
      });
  }, [agentId]);

  useEffect(() => {
    let cancelled = false;
    getMe()
      .then((me) => {
        if (cancelled) return;
        setCurrentUserId(me.id || '');
        setAuthMessage(null);
        setAuthReady(true);
      })
      .catch((err) => {
        if (cancelled) return;
        if (isAuthError(err)) clearToken();
        setCurrentUserId('');
        setAuthMessage(isAuthError(err) ? SESSION_EXPIRED_MESSAGE : 'Unable to verify session. Refresh or sign in again.');
        setAuthReady(true);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const saveConversationId = useCallback(
    (cid: string) => {
      if (!cid) return;
      const ws = getWorkspace() || 'ws_default';
      localStorage.setItem(`portal_conversation_id__${activeAgent}__${ws}`, cid);
      setConversationId(cid);
      setConversationDraft(cid);
    },
    [activeAgent]
  );

  useEffect(() => {
    messagesEndRef.current?.scrollIntoView({ behavior: 'smooth' });
  }, [messages]);

  useEffect(() => {
    return () => {
      abortControllerRef.current?.abort();
    };
  }, []);

  const previewMemoryContext = useCallback(
    async (overrideQuery?: string) => {
      if (!authReady || !currentUserId) {
        setPreviewError('请先登录后再预览记忆上下文。');
        return;
      }
      const q = (overrideQuery ?? input).trim() || '用户偏好与关键约束';
      setPreviewLoading(true);
      setPreviewError(null);
      const started = performance.now();
      try {
        const data = await memoryContext({
          query: q,
          user_id: currentUserId,
          conversation_id: conversationId || undefined,
          include_preferences: true,
          include_semantic: true,
          include_stm: true,
          max_chars: 4000,
        });
        setPreviewData(data);
        setPreviewLatencyMs(Math.round(performance.now() - started));
        setLastPreviewedQuery(q);
      } catch (err) {
        setPreviewData(null);
        setPreviewError(parseApiError(err).detail || '记忆上下文预览失败');
      } finally {
        setPreviewLoading(false);
      }
    },
    [authReady, conversationId, currentUserId, input]
  );

  const handleSend = async () => {
    const text = input.trim();
    if (!text || loading) return;
    if (!authReady || !currentUserId) {
      setMessages((prev) => [
        ...prev,
        {
          id: Date.now().toString(),
          role: 'assistant',
          content: authMessage || 'Checking session. Try again in a moment.',
          timestamp: new Date(),
          status: 'error',
        },
      ]);
      return;
    }

    // Commit any manual conversation_id edit before sending.
    const draftCid = conversationDraft.trim();
    if (draftCid && draftCid !== conversationId) {
      saveConversationId(draftCid);
    }
    const effectiveConversationId = draftCid || conversationId || undefined;

    const userMessage: Message = {
      id: Date.now().toString(),
      role: 'user',
      content: text,
      timestamp: new Date(),
    };

    setMessages((prev) => [...prev, userMessage]);
    setInput('');
    setLoading(true);
    pendingMessageRef.current = '';

    const assistantId = (Date.now() + 1).toString();
    setMessages((prev) => [
      ...prev,
      { id: assistantId, role: 'assistant', content: '', timestamp: new Date(), toolCalls: [] },
    ]);

    const controller = new AbortController();
    abortControllerRef.current = controller;

    try {
      const body: Record<string, unknown> = {
        agent: activeAgent,
        user_id: currentUserId || 'me',
        messages: [{ role: 'user', content: text }],
      };
      if (effectiveConversationId) body.conversation_id = effectiveConversationId;

      await streamChat(body, {
        signal: controller.signal,
        onToken: (chunk) => {
          pendingMessageRef.current += chunk;
          setMessages((prev) =>
            prev.map((m) => (m.id === assistantId ? { ...m, content: pendingMessageRef.current } : m))
          );
        },
        onMeta: (meta) => {
          const cid = typeof meta.conversation_id === 'string' ? meta.conversation_id : '';
          if (cid) saveConversationId(cid);
          const tid = typeof meta.trace_id === 'string' ? meta.trace_id : undefined;
          if (tid) {
            setMessages((prev) => prev.map((m) => (m.id === assistantId ? { ...m, traceId: tid } : m)));
          }
        },
        onTool: (toolEv) => {
          const name = toolEv.tool_name || '';
          const ev = toolEv.event || '';
          if (ev === 'tool.start' || ev === 'start') {
            setCurrentTool(name);
            setMessages((prev) =>
              prev.map((m) =>
                m.id === assistantId
                  ? { ...m, toolCalls: [...(m.toolCalls || []), { name, status: 'running' }] }
                  : m
              )
            );
          } else if (ev === 'tool.end' || ev === 'end' || ev === 'completed') {
            setCurrentTool(null);
            setMessages((prev) =>
              prev.map((m) =>
                m.id === assistantId
                  ? {
                      ...m,
                      toolCalls: (m.toolCalls || []).map((tc) =>
                        tc.name === name && tc.status === 'running' ? { ...tc, status: 'completed' } : tc
                      ),
                    }
                  : m
              )
            );
          } else if (ev === 'tool.error' || ev === 'error') {
            setMessages((prev) =>
              prev.map((m) =>
                m.id === assistantId
                  ? {
                      ...m,
                      toolCalls: (m.toolCalls || []).map((tc) =>
                        tc.name === name && tc.status === 'running' ? { ...tc, status: 'error' } : tc
                      ),
                    }
                  : m
              )
            );
          }
        },
      });

      if (!pendingMessageRef.current) {
        setMessages((prev) =>
          prev.map((m) => (m.id === assistantId ? { ...m, content: '(未收到模型文本输出，请检查模型凭据与网关日志)' } : m))
        );
      }
    } catch (error) {
      if ((error as Error)?.name === 'AbortError') {
        const partial = pendingMessageRef.current;
        setMessages((prev) =>
          prev.map((m) =>
            m.id === assistantId
              ? { ...m, content: partial || '（已停止生成）', status: 'stopped' }
              : m
          )
        );
      } else {
        const msg = formatChatError(error);
        setMessages((prev) =>
          prev.map((m) => (m.id === assistantId ? { ...m, content: msg, status: 'error' } : m))
        );
      }
    } finally {
      abortControllerRef.current = null;
      setLoading(false);
      setCurrentTool(null);
    }
  };

  const handleStop = () => {
    abortControllerRef.current?.abort();
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      void handleSend();
    }
  };

  const handleNewChat = () => {
    abortControllerRef.current?.abort();
    const ws = getWorkspace() || 'ws_default';
    localStorage.removeItem(`portal_conversation_id__${activeAgent}__${ws}`);
    setConversationId(null);
    setConversationDraft('');
    setPreviewData(null);
    setPreviewError(null);
    setMessages([
      {
        id: Date.now().toString(),
        role: 'assistant',
        content: '已开启新会话。之前的会话摘要仍保留在原 conversation_id 下，不会混入当前上下文。',
        timestamp: new Date(),
      },
    ]);
  };

  const handleWorkspaceCommit = () => {
    const next = workspaceId.trim() || 'ws_default';
    setWorkspace(next);
    setWorkspaceId(next);
  };

  return (
    <div className="flex h-[calc(100vh-150px)] min-h-[600px] flex-col overflow-hidden rounded-2xl border bg-card shadow-sm">
      {/* Workbench header */}
      <div className="border-b bg-card px-4 py-3 sm:px-5">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-primary/10 text-primary">
              <Bot className="h-5 w-5" />
            </div>
            <div>
              <div className="flex flex-wrap items-center gap-2">
                <label className="sr-only" htmlFor="chat-agent-select">
                  选择 Agent
                </label>
                <select
                  id="chat-agent-select"
                  aria-label="选择 Agent"
                  value={activeAgent}
                  onChange={(e) => setActiveAgent(e.target.value)}
                  className="rounded-md border bg-card px-2 py-1 text-sm font-semibold text-text-primary focus:border-ring focus:outline-none"
                >
                  {!availableAgents.includes(activeAgent) && (
                    <option value={activeAgent}>{activeAgent}</option>
                  )}
                  {availableAgents.map((a) => (
                    <option key={a} value={a}>
                      {a}
                    </option>
                  ))}
                </select>
              </div>
              <p className="mt-0.5 text-xs text-text-muted">
                {conversationId ? `会话进行中 · ${conversationId}` : '新会话 · 首次发送后由服务端分配 conversation_id'}
              </p>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <Badge variant={currentUserId ? 'success' : authReady ? 'warning' : 'info'} dot>
              {currentUserId ? `已认证 (${currentUserId})` : authReady ? 'Sign in required' : 'Checking session'}
            </Badge>
            <Button
              variant="ghost"
              size="sm"
              onClick={handleNewChat}
              disabled={loading}
              aria-label="Start new conversation"
              title="开启新会话"
            >
              <RotateCcw className="h-3.5 w-3.5" />
              新会话
            </Button>
            <Button
              variant={inspectorOpen ? 'secondary' : 'outline'}
              size="sm"
              onClick={() => setInspectorOpen((v) => !v)}
              aria-label="Toggle memory context inspector"
              aria-pressed={inspectorOpen}
            >
              {inspectorOpen ? <PanelRightClose className="h-4 w-4" /> : <PanelRightOpen className="h-4 w-4" />}
              记忆上下文
            </Button>
          </div>
        </div>

        {/* Session scope bar: conversation_id & workspace_id */}
        <div className="mt-3 grid grid-cols-1 gap-3 rounded-xl border bg-muted/30 p-3 sm:grid-cols-2">
          <div className="flex items-center gap-2">
            <label htmlFor="chat-conversation-id" className="shrink-0 text-xs font-medium text-text-secondary">
              conversation_id
            </label>
            <input
              id="chat-conversation-id"
              value={conversationDraft}
              onChange={(e) => setConversationDraft(e.target.value)}
              placeholder="留空自动创建会话"
              className="h-8 min-w-0 flex-1 rounded-md border bg-card px-2 font-mono text-xs text-text-primary focus:border-ring/60 focus:outline-none"
            />
          </div>
          <div className="flex items-center gap-2">
            <label htmlFor="chat-workspace-id" className="shrink-0 text-xs font-medium text-text-secondary">
              workspace_id
            </label>
            <input
              id="chat-workspace-id"
              value={workspaceId}
              onChange={(e) => setWorkspaceId(e.target.value)}
              onBlur={handleWorkspaceCommit}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  handleWorkspaceCommit();
                }
              }}
              className="h-8 min-w-0 flex-1 rounded-md border bg-card px-2 font-mono text-xs text-text-primary focus:border-ring/60 focus:outline-none"
            />
          </div>
        </div>
      </div>

      {authMessage && (
        <div className="border-b border-amber-200 bg-amber-50 px-4 py-2 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200">
          {authMessage}
        </div>
      )}

      {/* Body: messages + inspector */}
      <div className="flex min-h-0 flex-1">
        <div className="flex min-w-0 flex-1 flex-col">
          <div className="flex-1 space-y-5 overflow-y-auto px-4 py-5 sm:px-6 scrollbar-thin" data-testid="chat-messages">
            {messages.map((message) => (
              <div
                key={message.id}
                className={cn('flex gap-3', message.role === 'user' ? 'justify-end' : 'justify-start')}
              >
                {message.role === 'assistant' && (
                  <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full border bg-card text-text-secondary">
                    <Bot className="h-4 w-4" />
                  </div>
                )}
                <div className={cn('flex max-w-[85%] flex-col sm:max-w-[78%]', message.role === 'user' && 'items-end')}>
                  <div
                    className={cn(
                      'rounded-2xl px-4 py-3 shadow-sm',
                      message.role === 'user'
                        ? 'rounded-br-sm bg-primary text-primary-foreground'
                        : message.status === 'error'
                        ? 'rounded-bl-sm border border-red-200 bg-red-50 text-red-800 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-200'
                        : message.status === 'stopped'
                        ? 'rounded-bl-sm border border-amber-200 bg-amber-50/60 text-text-primary dark:border-amber-500/30 dark:bg-amber-500/10'
                        : 'rounded-bl-sm border bg-muted/40 text-text-primary'
                    )}
                  >
                    <p className="whitespace-pre-wrap break-words text-sm leading-6">{message.content}</p>
                  </div>

                  {message.toolCalls && message.toolCalls.length > 0 && (
                    <div className="mt-2 flex flex-wrap gap-1.5" data-testid="tool-calls">
                      {message.toolCalls.map((tc, idx) => (
                        <span
                          key={`${tc.name}-${idx}`}
                          className="inline-flex items-center gap-1.5 rounded-full border bg-card px-2.5 py-0.5 font-mono text-[11px] text-text-secondary"
                        >
                          <Wrench className="h-3 w-3 text-text-muted" />
                          {tc.name}
                          {tc.status === 'running' && <Loader2 className="h-3 w-3 animate-spin text-primary" />}
                          {tc.status === 'completed' && <CheckCircle2 className="h-3 w-3 text-emerald-500" />}
                          {tc.status === 'error' && <XCircle className="h-3 w-3 text-red-500" />}
                          <span className="font-sans text-[10px] text-text-muted">
                            {tc.status === 'running' ? '运行中' : tc.status === 'completed' ? '已完成' : '失败'}
                          </span>
                        </span>
                      ))}
                    </div>
                  )}

                  <p className="mt-1 px-1 text-[10px] text-text-muted">
                    {isHydrated ? message.timestamp.toLocaleTimeString('zh-CN', { hour12: false }) : ''}
                    {message.traceId ? ` · trace: ${message.traceId}` : ''}
                  </p>
                </div>
                {message.role === 'user' && (
                  <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-primary/15 text-primary">
                    <User className="h-4 w-4" />
                  </div>
                )}
              </div>
            ))}

            {loading && !messages[messages.length - 1]?.content && (
              <div className="flex items-center gap-3 text-sm text-text-muted">
                <div className="flex h-8 w-8 items-center justify-center rounded-full border bg-card">
                  <Bot className="h-4 w-4" />
                </div>
                <div className="flex items-center gap-2 rounded-2xl border bg-muted/40 px-4 py-2.5">
                  <Sparkles className="h-4 w-4 animate-pulse text-primary" />
                  <span>{currentTool ? `正在调用工具 ${currentTool}...` : '正在思考并组装上下文...'}</span>
                </div>
              </div>
            )}

            <div ref={messagesEndRef} />
          </div>

          {/* Composer */}
          <div className="border-t bg-card p-4">
            <div className="rounded-xl border bg-card p-2 shadow-sm transition-colors focus-within:border-ring/60 focus-within:ring-2 focus-within:ring-ring/10">
              <textarea
                value={input}
                onChange={(e) => setInput(e.target.value)}
                onKeyDown={handleKeyDown}
                aria-label="消息输入框"
                placeholder="Type your message... (Enter to send, Shift+Enter for new line)"
                className="max-h-40 min-h-[64px] w-full resize-none bg-transparent px-2 py-1.5 text-sm leading-6 text-text-primary placeholder:text-text-muted focus:outline-none"
                rows={2}
                disabled={loading}
              />
              <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/60 pt-2">
                <div className="flex items-center gap-2 text-xs text-text-muted">
                  <Database className="h-3.5 w-3.5 text-primary/70" />
                  <span>3-Tier 记忆增强</span>
                  {previewData?.prompt_chars !== undefined && (
                    <span className="font-mono text-[11px]">· 上次预览 {previewData.prompt_chars} chars</span>
                  )}
                </div>
                <div className="flex items-center gap-2">
                  <Button
                    variant="ghost"
                    size="sm"
                    aria-label="预览记忆上下文"
                    onClick={() => {
                      setInspectorOpen(true);
                      void previewMemoryContext(input);
                    }}
                    disabled={loading || !currentUserId}
                  >
                    <Eye className="h-3.5 w-3.5" />
                    预览上下文
                  </Button>
                  {loading ? (
                    <Button variant="danger" onClick={handleStop} aria-label="Stop generating">
                      <Square className="h-3.5 w-3.5 fill-current" />
                      停止 (Stop)
                    </Button>
                  ) : (
                    <Button
                      aria-label="Send message"
                      title="Send message"
                      onClick={() => void handleSend()}
                      disabled={!input.trim() || loading || !authReady || !currentUserId}
                    >
                      <Send className="h-4 w-4" />
                      发送
                    </Button>
                  )}
                </div>
              </div>
            </div>
          </div>
        </div>

        {/* Memory Context Inspector drawer */}
        {inspectorOpen && (
          <>
          <div className="fixed inset-0 z-40 bg-black/40 backdrop-blur-sm xl:hidden" onClick={() => setInspectorOpen(false)} aria-hidden="true" />
          <aside
            aria-label="记忆上下文检查器"
            className="fixed inset-y-0 right-0 z-50 flex w-[min(420px,92vw)] shrink-0 flex-col border-l bg-card shadow-2xl xl:static xl:z-auto xl:w-[360px] xl:bg-muted/15 xl:shadow-none 2xl:w-[400px]"
          >
            <div className="border-b bg-card px-4 py-3">
              <div className="flex items-center justify-between">
                <h3 className="flex items-center gap-2 text-sm font-semibold text-text-primary">
                  <Database className="h-4 w-4 text-primary" />
                  记忆上下文 (Memory Context)
                </h3>
                <button
                  type="button"
                  aria-label="收起记忆上下文面板"
                  onClick={() => setInspectorOpen(false)}
                  className="rounded p-1 text-text-muted hover:bg-muted"
                >
                  <PanelRightClose className="h-4 w-4" />
                </button>
              </div>
              <p className="mt-1 text-[11px] leading-4 text-text-muted">
                预览将注入下一条消息的三层记忆（仅预览，不会发送消息）。
              </p>
            </div>

            <div className="flex-1 space-y-4 overflow-y-auto p-4 scrollbar-thin">
              <div className="rounded-xl border bg-card p-3">
                <p className="text-xs font-medium text-text-secondary">预览查询 (draft query)</p>
                <p className="mt-1.5 line-clamp-3 break-words rounded-md bg-muted/50 px-2.5 py-1.5 text-xs text-text-primary">
                  {input.trim() || '（输入框为空时使用默认探针“用户偏好与关键约束”）'}
                </p>
                <Button
                  size="sm"
                  className="mt-2.5 w-full"
                  onClick={() => void previewMemoryContext(input)}
                  loading={previewLoading}
                  disabled={!currentUserId}
                >
                  {!previewLoading && <Sparkles className="h-3.5 w-3.5" />}
                  刷新记忆上下文预览
                </Button>
              </div>

              {previewData && (
                <ContextStatusBadges
                  ctx={{
                    degraded: previewData.degraded,
                    prefix_stable: previewData.prefix_stable,
                    prompt_chars: previewData.prompt_chars,
                  }}
                  latencyMs={previewLatencyMs}
                />
              )}

              {previewError && (
                <div className="rounded-lg border border-red-200 bg-red-50 p-3 text-xs leading-5 text-red-700 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-300" role="alert">
                  <p className="font-semibold">上下文预览失败</p>
                  <p className="mt-1 break-all font-mono text-[11px]">{previewError}</p>
                </div>
              )}

              {previewData ? (
                <div className="space-y-3" data-testid="chat-context-preview">
                  <p className="text-[11px] text-text-muted">
                    预览基于查询：<span className="font-mono text-text-secondary">{lastPreviewedQuery}</span>
                  </p>
                  <ContextContentBody ctx={previewData} stacked />
                </div>
              ) : !previewLoading && !previewError ? (
                <div className="rounded-xl border border-dashed p-5 text-center text-xs leading-5 text-text-muted">
                  点击上方「刷新记忆上下文预览」查看 preferences / semantic / stm 三层记忆如何组合。
                </div>
              ) : null}
            </div>
          </aside>
          </>
        )}
      </div>
    </div>
  );
}
