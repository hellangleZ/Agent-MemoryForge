'use client';

import { useEffect, useState } from 'react';
import { CheckCircle2, ChevronDown, ChevronRight, Code2, GitBranch, PlusCircle, Search, Send } from 'lucide-react';
import { parseApiError, writeMemoryBody } from '@/lib/api';
import {
  buildWriteBody,
  isPlainObject,
  MEMORY_TIERS,
  TIER_META,
  type MemoryRelationship,
  type MemoryTier,
  type SemanticCategory,
} from '@/lib/memory';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent, CardHeader } from '@/components/ui/Card';
import { Input, Select, Textarea } from '@/components/ui/Input';
import { JsonValueEditor, type JsonEditorType } from '@/components/ui/JsonValueEditor';
import { JsonView } from '@/components/ui/JsonView';
import { Tabs } from '@/components/ui/Tabs';
import { useToast } from '@/components/ui/Toast';
import { MemoryCard } from './MemoryCard';
import { normalizeMemoryHit } from '@/lib/memory';

interface WriteMemoryPanelProps {
  defaultUserId?: string;
  onJumpToSearch?: (query: string) => void;
}

function parseTags(raw: string): string[] {
  return raw
    .split(/[,，\n]/)
    .map((s) => s.trim())
    .filter(Boolean);
}

export function WriteMemoryPanel({ defaultUserId = '', onJumpToSearch }: WriteMemoryPanelProps) {
  const { addToast } = useToast();
  const [tier, setTier] = useState<MemoryTier>('preferences');
  const [rawMode, setRawMode] = useState(false);

  // Shared scope fields
  const [userId, setUserId] = useState(defaultUserId);
  const [scope, setScope] = useState<string>(TIER_META.preferences.scope);

  // Preferences
  const [prefKey, setPrefKey] = useState('');
  const [prefType, setPrefType] = useState<JsonEditorType>('string');
  const [prefValue, setPrefValue] = useState<unknown>('dark');
  const [prefValidFrom, setPrefValidFrom] = useState('');
  const [prefValidUntil, setPrefValidUntil] = useState('');

  // Semantic
  const [semText, setSemText] = useState('');
  const [semCategory, setSemCategory] = useState<SemanticCategory>('fact');
  const [semTags, setSemTags] = useState('');
  const [semImportance, setSemImportance] = useState(0.8);
  const [semOccurredAt, setSemOccurredAt] = useState('');
  const [semValidFrom, setSemValidFrom] = useState('');
  const [semValidUntil, setSemValidUntil] = useState('');

  // STM
  const [stmSummary, setStmSummary] = useState('');
  const [conversationId, setConversationId] = useState('');
  const [stmFromTurn, setStmFromTurn] = useState('');
  const [stmToTurn, setStmToTurn] = useState('');
  const [stmKeyPoints, setStmKeyPoints] = useState('');
  const [stmOccurredFrom, setStmOccurredFrom] = useState('');
  const [stmOccurredTo, setStmOccurredTo] = useState('');

  // Relationship (semantic & stm only)
  const [relOpen, setRelOpen] = useState(false);
  const [relSubject, setRelSubject] = useState('');
  const [relRelation, setRelRelation] = useState('');
  const [relObject, setRelObject] = useState('');

  // Raw data JSON mode
  const [rawDataText, setRawDataText] = useState('');
  const [rawJsonError, setRawJsonError] = useState<string | null>(null);

  const [submitting, setSubmitting] = useState(false);
  const [writeResult, setWriteResult] = useState<Record<string, unknown> | null>(null);
  const [writeError, setWriteError] = useState<string | null>(null);

  useEffect(() => {
    setScope(TIER_META[tier].scope);
  }, [tier]);

  useEffect(() => {
    if (!defaultUserId) return;
    setUserId((prev) => (prev ? prev : defaultUserId));
  }, [defaultUserId]);

  const buildRelationship = (): MemoryRelationship | undefined => {
    const subject = relSubject.trim();
    const relation = relRelation.trim();
    const object = relObject.trim();
    if (!subject || !relation || !object) return undefined;
    return { subject, relation, object };
  };

  const switchTier = (next: MemoryTier) => {
    setTier(next);
    setWriteResult(null);
    setWriteError(null);
    setRawJsonError(null);
  };

  const parseRawData = (): Record<string, unknown> | null => {
    if (!rawDataText.trim()) {
      setRawJsonError('请粘贴 JSON 对象，例如 {"key": "theme", "value": "dark"}');
      return null;
    }
    try {
      const parsed = JSON.parse(rawDataText) as unknown;
      if (!isPlainObject(parsed)) {
        setRawJsonError('data 必须是 JSON 对象 (object)，不能是数组或标量');
        return null;
      }
      setRawJsonError(null);
      return parsed;
    } catch (e) {
      setRawJsonError(`JSON 语法错误: ${(e as Error).message}`);
      return null;
    }
  };

  // Exact-body write helper so raw JSON mode is transmitted unaltered.
  const submitExactBody = async (exactBody: Record<string, unknown>) => {
    setSubmitting(true);
    setWriteError(null);
    setWriteResult(null);
    try {
      const res = await writeMemoryBody(exactBody);
      setWriteResult(res);
      const returnedData = isPlainObject(res.data) ? res.data : null;
      const createdId =
        (returnedData && (returnedData.entry_id as string | undefined)) ||
        (typeof res.entry_id === 'string' ? res.entry_id : '') ||
        '';
      addToast(
        createdId ? `写入成功，entry_id = ${createdId}` : '记忆写入成功 (Memory written)',
        'success'
      );
    } catch (err) {
      const parsed = parseApiError(err);
      setWriteError(parsed.detail || '写入失败');
      addToast(`写入失败: ${parsed.detail}`, 'error');
    } finally {
      setSubmitting(false);
    }
  };

  const handleSubmit = async () => {
    setWriteError(null);
    setWriteResult(null);

    let exactBody: Record<string, unknown> | null = null;

    if (rawMode) {
      const parsedData = parseRawData();
      if (!parsedData) {
        addToast('data JSON 语法错误，请检查红色提示后再提交', 'error');
        return;
      }
      exactBody = buildWriteBody({ tier, scope, user_id: userId.trim() || undefined, data: parsedData });
      // Merge top-level passthrough fields that buildWriteBody may not include.
      for (const k of ['key', 'value', 'text', 'summary', 'category', 'tags', 'importance', 'relationship', 'conversation_id', 'covers_from_turn', 'covers_to_turn', 'key_points']) {
        if (parsedData[k] !== undefined) {
          (exactBody.metadata as Record<string, unknown>)[k] = parsedData[k];
        }
      }
      if (isPlainObject(parsedData.data)) {
        exactBody.data = parsedData.data;
      } else {
        exactBody.data = { ...(isPlainObject(exactBody.data) ? exactBody.data : {}), ...parsedData };
      }
      if (tier === 'preferences') {
        const key = (parsedData.key as string) || String(exactBody.key || '');
        const value = 'value' in parsedData ? parsedData.value : exactBody.value;
        exactBody.key = key;
        exactBody.value = value;
        exactBody.content = typeof value === 'string' ? value : JSON.stringify(value ?? null);
        exactBody.data = { ...(isPlainObject(exactBody.data) ? exactBody.data : {}), key, value };
        exactBody.metadata = { ...(isPlainObject(exactBody.metadata) ? exactBody.metadata : {}), key, value };
      }
      if (tier === 'stm') {
        const cid = String(parsedData.conversation_id || conversationId || '').trim();
        if (cid) exactBody.conversation_id = cid;
        if (!String(exactBody.content || '').trim() && parsedData.summary) {
          exactBody.content = String(parsedData.summary);
        }
      }
      if (tier === 'semantic') {
        const text = String(parsedData.text || exactBody.content || '');
        if (text) exactBody.content = text;
      }
    } else {
      if (tier === 'preferences') {
        if (!prefKey.trim()) {
          addToast('偏好 key 不能为空', 'warning');
          return;
        }
        exactBody = buildWriteBody({
          tier,
          scope,
          user_id: userId.trim() || undefined,
          key: prefKey.trim(),
          value: prefValue,
          data: {
            ...(prefValidFrom ? { valid_from: new Date(prefValidFrom).toISOString() } : {}),
            ...(prefValidUntil ? { valid_until: new Date(prefValidUntil).toISOString() } : {}),
          },
        });
        if (prefValidFrom) {
          const iso = new Date(prefValidFrom).toISOString();
          (exactBody.metadata as Record<string, unknown>).valid_from = iso;
          (exactBody.data as Record<string, unknown>).valid_from = iso;
        }
        if (prefValidUntil) {
          const iso = new Date(prefValidUntil).toISOString();
          (exactBody.metadata as Record<string, unknown>).valid_until = iso;
          (exactBody.data as Record<string, unknown>).valid_until = iso;
        }
      } else if (tier === 'semantic') {
        if (!semText.trim()) {
          addToast('事实内容 text 不能为空', 'warning');
          return;
        }
        exactBody = buildWriteBody({
          tier,
          scope,
          user_id: userId.trim() || undefined,
          text: semText.trim(),
          category: semCategory,
          tags: parseTags(semTags),
          importance: semImportance,
          occurred_at: semOccurredAt || undefined,
          valid_from: semValidFrom || undefined,
          valid_until: semValidUntil || undefined,
          relationship: buildRelationship(),
        });
      } else {
        if (!stmSummary.trim()) {
          addToast('会话摘要 summary 不能为空', 'warning');
          return;
        }
        if (!conversationId.trim()) {
          addToast('STM 写入必须提供 conversation_id', 'warning');
          return;
        }
        exactBody = buildWriteBody({
          tier,
          scope,
          user_id: userId.trim() || undefined,
          summary: stmSummary.trim(),
          conversation_id: conversationId.trim(),
          covers_from_turn: stmFromTurn.trim() ? Number(stmFromTurn) : null,
          covers_to_turn: stmToTurn.trim() ? Number(stmToTurn) : null,
          key_points: parseTags(stmKeyPoints),
          occurred_from: stmOccurredFrom || undefined,
          occurred_to: stmOccurredTo || undefined,
          relationship: buildRelationship(),
        });
      }
    }

    await submitExactBody(exactBody);
  };

  const resultEntryId = (() => {
    if (!writeResult) return null;
    if (typeof writeResult.entry_id === 'string') return writeResult.entry_id;
    if (isPlainObject(writeResult.data) && typeof writeResult.data.entry_id === 'string') {
      return writeResult.data.entry_id;
    }
    if (isPlainObject(writeResult.data) && isPlainObject(writeResult.data.item)) {
      const inner = writeResult.data.item.entry_id;
      if (typeof inner === 'string') return inner;
    }
    return null;
  })();

  const resultMemoryHit = (() => {
    if (!writeResult) return null;
    const dataCandidate = isPlainObject(writeResult.data) && isPlainObject(writeResult.data.item)
      ? writeResult.data.item
      : isPlainObject(writeResult.data) && (writeResult.data.entry_id || writeResult.data.text || writeResult.data.summary || writeResult.data.key)
        ? writeResult.data
        : null;
    if (!dataCandidate) return null;
    return normalizeMemoryHit(
      {
        entry_id: dataCandidate.entry_id || resultEntryId || 'written-item',
        tier: isMemoryTierValue(writeResult.tier) ? writeResult.tier : isMemoryTierValue(dataCandidate.tier) ? dataCandidate.tier : tier,
        data: dataCandidate,
      },
      0
    );
  })();

  const jumpQuery = () => {
    if (tier === 'preferences' && prefKey.trim()) return prefKey.trim();
    if (tier === 'semantic' && semText.trim()) return semText.trim().slice(0, 60);
    if (tier === 'stm' && stmSummary.trim()) return stmSummary.trim().slice(0, 60);
    return 'memory';
  };

  return (
    <div className="space-y-6">
      <Card>
        <CardHeader
          title="写入记忆 (Write Memory)"
          description="按层级填写结构化字段，或切换“高级 JSON (data) 模式”直接编写规范 data 对象。每次写入自动携带 scope 与 tier。"
          action={
            <label className="inline-flex cursor-pointer items-center gap-2 rounded-lg border bg-muted/40 px-3 py-1.5 text-xs font-medium text-text-secondary">
              <input
                type="checkbox"
                checked={rawMode}
                onChange={(e) => {
                  setRawMode(e.target.checked);
                  setRawJsonError(null);
                }}
                className="h-3.5 w-3.5 accent-indigo-600"
              />
              <Code2 className="h-3.5 w-3.5" />
              高级 JSON (data) 模式
            </label>
          }
        />
        <CardContent className="space-y-6">
          <Tabs
            ariaLabel="选择写入记忆层级"
            value={tier}
            onChange={switchTier}
            tabs={MEMORY_TIERS.map((t) => ({
              value: t,
              label: `${TIER_META[t].shortLabel} (${t})`,
            }))}
          />

          {/* Common fields */}
          <div className="grid grid-cols-1 gap-4 rounded-xl border bg-muted/20 p-4 md:grid-cols-3">
            <Input
              label="Scope（作用域）"
              required
              value={scope}
              onChange={(e) => setScope(e.target.value)}
              hint="preferences=user · semantic=project · stm=conversation"
              className="font-mono"
            />
            <Input
              label="归属用户 (user_id)"
              placeholder="留空默认当前登录用户"
              value={userId}
              onChange={(e) => setUserId(e.target.value)}
              hint="偏好 / 会话摘要私有作用域归属用户"
            />
            <div className="flex flex-col justify-center">
              <p className="text-xs font-medium text-text-secondary">当前层级 (tier)</p>
              <div className="mt-1.5 flex items-center gap-2">
                <Badge variant={TIER_META[tier].badgeVariant}>{tier}</Badge>
                <span className="text-xs text-text-muted">{TIER_META[tier].label}</span>
              </div>
            </div>
          </div>

          {rawMode ? (
            <div className="space-y-2">
              <Textarea
                label="规范 data JSON (data)"
                value={rawDataText}
                onChange={(e) => {
                  setRawDataText(e.target.value);
                  if (rawJsonError) setRawJsonError(null);
                }}
                rows={10}
                error={rawJsonError || undefined}
                placeholder={JSON.stringify(
                  tier === 'preferences'
                    ? { key: 'theme', value: 'dark' }
                    : tier === 'semantic'
                    ? {
                        text: '网关默认使用蓝绿部署',
                        category: 'decision',
                        tags: ['deploy'],
                        importance: 0.9,
                        relationship: { subject: 'gateway', relation: 'deployed_as', object: 'blue-green' },
                      }
                    : { summary: '讨论了部署与回滚方案', key_points: ['蓝绿部署'], covers_from_turn: 1, covers_to_turn: 4 },
                  null,
                  2
                )}
                hint="提交前会进行本地 JSON.parse 语法校验；JSON 语法合法但字段细节偏差时后端会进行容错归一。"
                className="font-mono"
              />
              {tier === 'stm' && (
                <Input
                  label="会话 ID (conversation_id)"
                  required
                  value={conversationId}
                  onChange={(e) => setConversationId(e.target.value)}
                  placeholder="conv_2026_0001"
                />
              )}
            </div>
          ) : (
            <div className="space-y-5">
              {tier === 'preferences' && (
                <>
                  <Input
                    label="偏好键名 (key)"
                    required
                    placeholder="例如 theme / language / preferred_timezone"
                    value={prefKey}
                    onChange={(e) => setPrefKey(e.target.value)}
                  />
                  <div className="space-y-1.5">
                    <span className="block text-xs font-medium text-text-secondary sm:text-sm">偏好值 (value，原生 JSON 类型)</span>
                    <JsonValueEditor
                      value={prefValue}
                      type={prefType}
                      onTypeChange={setPrefType}
                      onChange={setPrefValue}
                    />
                    <div className="rounded-lg border bg-muted/30 px-3 py-2 text-xs text-text-muted">
                      预览 value：<code className="font-mono text-text-primary">{JSON.stringify(prefValue)}</code>
                    </div>
                  </div>
                  <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
                    <Input
                      label="生效开始 (valid_from，可选)"
                      type="datetime-local"
                      value={prefValidFrom}
                      onChange={(e) => setPrefValidFrom(e.target.value)}
                    />
                    <Input
                      label="生效截止 (valid_until，可选)"
                      type="datetime-local"
                      value={prefValidUntil}
                      onChange={(e) => setPrefValidUntil(e.target.value)}
                    />
                  </div>
                </>
              )}

              {tier === 'semantic' && (
                <>
                  <Textarea
                    label="事实内容 (text)"
                    required
                    rows={4}
                    placeholder="例如：订单服务生产环境采用蓝绿发布，回滚窗口为 15 分钟。"
                    value={semText}
                    onChange={(e) => setSemText(e.target.value)}
                  />
                  <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
                    <Select label="类别 (category)" value={semCategory} onChange={(e) => setSemCategory(e.target.value as SemanticCategory)}>
                      <option value="fact">fact · 事实</option>
                      <option value="decision">decision · 决策</option>
                      <option value="constraint">constraint · 约束</option>
                      <option value="contract">contract · 契约</option>
                    </Select>
                    <Input
                      label="标签 (tags，逗号分隔)"
                      placeholder="架构, 发布, 后端"
                      value={semTags}
                      onChange={(e) => setSemTags(e.target.value)}
                    />
                    <div className="space-y-1.5">
                      <label htmlFor="sem-importance" className="flex items-center justify-between text-xs font-medium text-text-secondary sm:text-sm">
                        <span>重要性 (importance)</span>
                        <span className="font-mono text-primary">{semImportance.toFixed(2)}</span>
                      </label>
                      <input
                        id="sem-importance"
                        type="range"
                        min={0}
                        max={1}
                        step={0.05}
                        value={semImportance}
                        onChange={(e) => setSemImportance(Number(e.target.value))}
                        className="h-9 w-full accent-indigo-600"
                      />
                    </div>
                  </div>
                  <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
                    <Input
                      label="发生时间 (occurred_at，可选)"
                      type="datetime-local"
                      value={semOccurredAt}
                      onChange={(e) => setSemOccurredAt(e.target.value)}
                    />
                    <Input
                      label="生效开始 (valid_from，可选)"
                      type="datetime-local"
                      value={semValidFrom}
                      onChange={(e) => setSemValidFrom(e.target.value)}
                    />
                    <Input
                      label="生效截止 (valid_until，可选)"
                      type="datetime-local"
                      value={semValidUntil}
                      onChange={(e) => setSemValidUntil(e.target.value)}
                    />
                  </div>
                </>
              )}

              {tier === 'stm' && (
                <>
                  <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
                    <Input
                      label="会话 ID (conversation_id)"
                      required
                      placeholder="conv_2026_0001"
                      value={conversationId}
                      onChange={(e) => setConversationId(e.target.value)}
                    />
                    <Input
                      label="关键要点 (key_points，逗号分隔)"
                      placeholder="要点一, 要点二, 待办事项"
                      value={stmKeyPoints}
                      onChange={(e) => setStmKeyPoints(e.target.value)}
                    />
                  </div>
                  <Textarea
                    label="会话摘要 (summary)"
                    required
                    rows={4}
                    placeholder="例如：用户确认了本周上线计划，采用蓝绿部署并保留 15 分钟回滚窗口。"
                    value={stmSummary}
                    onChange={(e) => setStmSummary(e.target.value)}
                  />
                  <div className="grid grid-cols-2 gap-4 md:grid-cols-4">
                    <Input
                      label="起始轮次 (covers_from_turn)"
                      type="number"
                      min={0}
                      value={stmFromTurn}
                      onChange={(e) => setStmFromTurn(e.target.value)}
                      placeholder="1"
                    />
                    <Input
                      label="结束轮次 (covers_to_turn)"
                      type="number"
                      min={0}
                      value={stmToTurn}
                      onChange={(e) => setStmToTurn(e.target.value)}
                      placeholder="4"
                    />
                    <Input
                      label="发生起始 (occurred_from)"
                      type="datetime-local"
                      value={stmOccurredFrom}
                      onChange={(e) => setStmOccurredFrom(e.target.value)}
                    />
                    <Input
                      label="发生截止 (occurred_to)"
                      type="datetime-local"
                      value={stmOccurredTo}
                      onChange={(e) => setStmOccurredTo(e.target.value)}
                    />
                  </div>
                </>
              )}

              {tier !== 'preferences' && (
                <div className="rounded-xl border bg-muted/20">
                  <button
                    type="button"
                    aria-expanded={relOpen}
                    onClick={() => setRelOpen((v) => !v)}
                    className="flex w-full items-center justify-between px-4 py-3 text-left text-sm font-medium text-text-primary"
                  >
                    <span className="flex items-center gap-2">
                      <GitBranch className="h-4 w-4 text-primary" />
                      关联关系 (Relationship，可选三元组)
                      {relSubject && relRelation && relObject && <Badge variant="success">已填写</Badge>}
                    </span>
                    {relOpen ? <ChevronDown className="h-4 w-4 text-text-muted" /> : <ChevronRight className="h-4 w-4 text-text-muted" />}
                  </button>
                  {relOpen && (
                    <div className="space-y-3 border-t px-4 py-4">
                      <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
                        <Input
                          label="主体 subject"
                          placeholder="billing-service"
                          value={relSubject}
                          onChange={(e) => setRelSubject(e.target.value)}
                        />
                        <Input
                          label="关系 relation"
                          placeholder="depends_on"
                          value={relRelation}
                          onChange={(e) => setRelRelation(e.target.value)}
                        />
                        <Input
                          label="客体 object"
                          placeholder="auth-gateway"
                          value={relObject}
                          onChange={(e) => setRelObject(e.target.value)}
                        />
                      </div>
                      <p className="text-xs text-text-muted">
                        三项全部填写后才会写入 <code className="font-mono">relationship: {'{'}subject, relation, object{'}'}</code>；留空则不携带该字段。preferences 不支持关系字段。
                      </p>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}

          <div className="flex flex-wrap items-center justify-between gap-3 border-t pt-4">
            <p className="text-xs text-text-muted">
              目标接口：<code className="font-mono text-text-secondary">POST /v1/memory/write</code>
            </p>
            <Button onClick={() => void handleSubmit()} loading={submitting} size="lg">
              {!submitting && <Send className="h-4 w-4" />}
              写入记忆 (Write)
            </Button>
          </div>
        </CardContent>
      </Card>

      {/* Error banner shows server detail verbatim */}
      {writeError && (
        <Card className="border-red-200 bg-red-50/70 p-4 dark:border-red-500/30 dark:bg-red-500/10" role="alert">
          <p className="text-sm font-semibold text-red-800 dark:text-red-200">写入失败</p>
          <p className="mt-1 whitespace-pre-wrap break-all text-sm text-red-700 dark:text-red-300" data-testid="write-error-detail">
            {writeError}
          </p>
        </Card>
      )}

      {/* Success card */}
      {writeResult && !writeError && (
        <Card className="border-emerald-200 bg-emerald-50/30 dark:border-emerald-500/25 dark:bg-emerald-500/5" data-testid="write-success">
          <CardContent className="space-y-4">
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div className="flex items-center gap-2.5">
                <CheckCircle2 className="h-5 w-5 text-emerald-600 dark:text-emerald-400" />
                <div>
                  <p className="text-sm font-semibold text-emerald-900 dark:text-emerald-200">记忆已成功写入</p>
                  <p className="text-xs text-emerald-800/80 dark:text-emerald-300/80">
                    entry_id: <code className="font-mono font-semibold">{resultEntryId || '(由服务端返回，见下方响应)'}</code>
                  </p>
                </div>
              </div>
              <div className="flex flex-wrap gap-2">
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => onJumpToSearch?.(jumpQuery())}
                >
                  <Search className="h-3.5 w-3.5" />
                  立即在搜索结果中查看
                </Button>
              </div>
            </div>

            {resultMemoryHit && <MemoryCard hit={resultMemoryHit} />}

            <div className="grid grid-cols-1 gap-3 lg:grid-cols-2">
              <JsonView data={writeResult} label="服务端响应" defaultExpanded maxHeight="16rem" />
            </div>
          </CardContent>
        </Card>
      )}

      <Card className="p-4 text-xs leading-5 text-text-muted">
        <p className="flex items-center gap-2 font-medium text-text-secondary">
          <PlusCircle className="h-3.5 w-3.5" />
          字段约定速查
        </p>
        <ul className="mt-2 list-inside list-disc space-y-1">
          <li>
            <code className="font-mono">preferences</code>：按 key 幂等 upsert，私有于用户（scope=user），value 支持任意 JSON 类型（字符串、数字、布尔、数组、对象）。
          </li>
          <li>
            <code className="font-mono">semantic</code>：工作空间共享的长期事实（scope=project），请通过上方「概览与检索」搜索读取（不支持 /read）。
          </li>
          <li>
            <code className="font-mono">stm</code>：会话摘要（scope=conversation），必须提供 <code className="font-mono">conversation_id</code>。
          </li>
        </ul>
      </Card>
    </div>
  );
}

function isMemoryTierValue(v: unknown): v is MemoryTier {
  return v === 'preferences' || v === 'semantic' || v === 'stm';
}
