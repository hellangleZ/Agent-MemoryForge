import { postJson, parseApiError, getWorkspace } from '@/lib/api';

export type Tier = 'preferences' | 'semantic' | 'stm';
export type Source = 'auto' | 'memory' | 'both' | 'documents';
export type Caps = {
  tenant_id: string;
  actor_user_id: string;
  profile: 'simple' | 'byrag' | 'upstream';
  documents: boolean;
  publish_facts: boolean;
  can_manage: boolean;
  team_traces: boolean;
};
export type Relation = { subject: string; relation: string; object: string };
type Meta = {
  user_id?: string;
  valid_from?: string;
  valid_until?: string;
  created_at?: string;
  recorded_at?: string;
  expires_at?: string;
  source?: string;
  source_event_id?: string;
  conversation_id?: string;
  superseded_by?: string;
  superseded_from?: string;
  supersedes?: string[];
  derived_from?: string[];
  revision_id?: string;
  fact_key?: string;
  revision?: number;
  _versions?: { id?: string; revision_id?: string; recorded_at?: string; value: unknown }[];
};
export type Entry = {
  entry_id: string;
  tier: Tier;
  snippet: string;
  path: string;
  created_at: string;
  line: number;
  data: Meta & {
    text?: string;
    summary?: string;
    key?: string;
    value?: unknown;
    relationship?: Relation;
    category?: string;
  };
  metadata: Meta;
};
export type Selection = {
  tier: Tier;
  entry_id?: string;
  key?: string;
  reason: string;
  line?: string;
  valid_from?: string;
  valid_until?: string;
  recorded_at?: string;
  revision_id?: string;
};
export type Passage = {
  id: string;
  source?: string;
  text?: string;
  document_id?: string;
  chunk_index?: number;
  passage_revision?: string;
};
export type Ask = {
  query?: string;
  source?: Source;
  conversation_id?: string;
  max_chars?: number;
  valid_at?: string;
  as_of?: string;
  require_documents?: boolean;
};
export type Trace = {
  trace_id: string;
  actor: string;
  created_at: string;
  delivery: 'reported' | 'unreported' | 'preview' | 'built_in';
  request: Ask;
  route: { source: Source; reason: string; budget_ms?: number };
  elapsed_ms?: number;
  state: string;
  memory_state: string;
  document_state: string;
  document_reason?: string;
  selections: Selection[];
  passages?: Passage[];
  sent_entry_ids?: string[];
  prompt_chars: number;
  truncated: boolean;
  assembled_items: number;
  documents?: { items: Passage[]; reason?: string };
  content?: string;
};
export type Observation = {
  job_id: string;
  event_id: string;
  created_at: string;
  state: string;
  tier?: Tier;
  key?: string;
  text?: string;
  reason?: string;
  entry_id?: string;
};
export const tiers: Record<Tier, string> = { preferences: '个人偏好', semantic: '团队事实', stm: '会话摘要' };
export const sources: Record<Source, string> = {
  auto: '自动判断',
  memory: '只查记忆',
  documents: '只查文档',
  both: '记忆和文档',
};
export const statusName: Record<string, string> = {
  ok: '正常',
  complete: '取证完整',
  degraded: '部分不可用',
  unavailable: '不可用',
  empty: '无匹配',
  skipped: '未查询',
  partial: '部分返回',
};
export const resultTitle = (state: string) => statusName[state] || state;
export function date(s?: string, full = false) {
  if (!s) return '—';
  const d = new Date(s);
  if (Number.isNaN(d.getTime())) return '—';
  return d.toLocaleString('zh-CN', {
    ...(full ? { year: 'numeric' as const } : {}),
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  });
}
export function active(row: Entry) {
  const m = row.metadata;
  if (m.superseded_by)
    return m.superseded_from && Date.parse(m.superseded_from) > Date.now() ? '即将替代' : '历史';
  if (m.valid_from && Date.parse(m.valid_from) > Date.now()) return '计划';
  if (m.valid_until && Date.parse(m.valid_until) <= Date.now()) return '已失效';
  return '当前';
}
export function excerpt(r: Entry) {
  const value = r.data.value;
  return r.tier === 'preferences'
    ? typeof value === 'string'
      ? value
      : JSON.stringify(value)
    : r.data.text || r.data.summary || r.snippet;
}
export function describeError(error: unknown) {
  const { status, detail, body } = parseApiError(error);
  if (status === 403) return '账号没有此项权限，请核对工作空间和操作范围。';
  if (status === 409 && (body?.detail as { reason?: string })?.reason === 'already_revised')
    return '该版本已被更正。请先刷新查看最新版本，再决定如何修改。';
  if (status === 424) return '本次要求核对原文，文档证据不足。请检查文档服务或调整问题。';
  if (status === 410) return '该来源已被遗忘，不能重新写入。';
  if (status === 404) return '记录已删除或当前账号无权查看。';
  return detail || '请求失败，请稍后重试。';
}
export async function api<T>(name: string, body: object = {}): Promise<T> {
  const ws = getWorkspace();
  const res = await postJson<{ status: string; data: T }>('/v1/memory/' + name, { ...body });
  if (ws !== getWorkspace()) throw new Error('工作空间已切换');
  return res.data;
}
export async function lookup(id: string) {
  return (await api<{ items: Entry[] }>('list', { entry_id: id })).items[0];
}
