/**
 * Canonical 3-tier JSON memory types, defensive stats normalizers, and
 * gateway request builders.
 *
 * Tiers: `preferences` | `semantic` | `stm` ONLY (`wm` and `graph` are removed).
 */

export const MEMORY_TIERS = ['preferences', 'semantic', 'stm'] as const;

export type MemoryTier = (typeof MEMORY_TIERS)[number];

export type PreferenceValueType = 'string' | 'number' | 'boolean' | 'array' | 'object' | 'null';

export type SemanticCategory = 'fact' | 'decision' | 'constraint' | 'contract';

export interface MemoryRelationship {
  subject: string;
  relation: string;
  object: string;
}

/** Canonical `h.data` for `preferences` (11 keys). */
export interface PreferenceData {
  entry_id?: string;
  key: string;
  value: unknown;
  type?: PreferenceValueType;
  user_id?: string | null;
  valid_from?: string | null;
  valid_until?: string | null;
  recorded_at?: string | null;
  created_at?: string | null;
  updated_at?: string | null;
  expires_at?: string | null;
  [key: string]: unknown;
}

/** Canonical `h.data` for `semantic` (15 keys including nullable `relationship`). */
export interface SemanticData {
  entry_id?: string;
  text: string;
  category: SemanticCategory;
  tags: string[];
  importance: number;
  source?: string | null;
  user_id?: string | null;
  occurred_at?: string | null;
  valid_from?: string | null;
  valid_until?: string | null;
  recorded_at?: string | null;
  created_at?: string | null;
  expires_at?: string | null;
  supersedes?: string[];
  relationship?: MemoryRelationship | null;
  [key: string]: unknown;
}

/** Canonical `h.data` / `/read` item for `stm` (15 keys including nullable `relationship`). */
export interface StmData {
  entry_id?: string;
  summary: string;
  content?: string;
  covers_from_turn?: number | null;
  covers_to_turn?: number | null;
  round_id?: string | number | null;
  conversation_id?: string | null;
  key_points?: string[];
  occurred_at?: string | null;
  occurred_from?: string | null;
  occurred_to?: string | null;
  recorded_at?: string | null;
  created_at?: string | null;
  expires_at?: string | null;
  relationship?: MemoryRelationship | null;
  [key: string]: unknown;
}

export type CanonicalMemoryData = PreferenceData | SemanticData | StmData;

export interface MemoryHit {
  entry_id: string;
  tier: MemoryTier;
  score?: number;
  snippet?: string;
  path?: string | null;
  line?: number | null;
  scope?: string;
  memory_kind?: string;
  created_at?: string | null;
  metadata: Record<string, unknown>;
  data: CanonicalMemoryData;
}

export interface TierStatSummary {
  count: number;
  size_bytes: number;
}

export interface NormalizedMemoryStats {
  preferences: TierStatSummary;
  semantic: TierStatSummary;
  stm: TierStatSummary;
  totalCount: number;
  totalSizeBytes: number;
  index: {
    available: boolean;
    stale: boolean | null;
    mtime_s: number | null;
  };
}

export interface MemoryContextData {
  content: string;
  messages?: Array<{ role: string; content: string }>;
  stable_prefix?: string;
  dynamic_context?: string;
  backend_calls?: number;
  prefix_stable?: boolean;
  prompt_chars?: number;
  degraded?: boolean;
  state?: Record<string, unknown>;
  recall_mode?: string;
  [key: string]: unknown;
}

export const TIER_META: Record<
  MemoryTier,
  {
    label: string;
    shortLabel: string;
    english: string;
    description: string;
    scope: string;
    accent: string;
    badgeVariant: 'info' | 'success' | 'warning';
  }
> = {
  preferences: {
    label: '偏好 (Preferences)',
    shortLabel: '偏好',
    english: 'preferences',
    description: '用户私有键值偏好，按 key 覆盖更新',
    scope: 'user',
    accent: 'indigo',
    badgeVariant: 'info',
  },
  semantic: {
    label: '长期事实 (Semantic)',
    shortLabel: '长期事实',
    english: 'semantic',
    description: '工作空间共享的事实、决策、约束与契约',
    scope: 'project',
    accent: 'emerald',
    badgeVariant: 'success',
  },
  stm: {
    label: '会话摘要 (STM)',
    shortLabel: '会话摘要',
    english: 'stm',
    description: '按会话组织的对话摘要与关键要点',
    scope: 'conversation',
    accent: 'amber',
    badgeVariant: 'warning',
  },
};

export function isMemoryTier(value: unknown): value is MemoryTier {
  return typeof value === 'string' && (MEMORY_TIERS as readonly string[]).includes(value);
}

export function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function finiteNumber(value: unknown): number | null {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value === 'string' && value.trim() !== '') {
    const parsed = Number(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

export function normalizeTierStat(raw: unknown): TierStatSummary {
  if (isPlainObject(raw)) {
    const count =
      finiteNumber(raw.count) ??
      finiteNumber(raw.entries) ??
      finiteNumber(raw.total) ??
      finiteNumber(raw.size) ??
      0;
    const sizeBytes = finiteNumber(raw.size_bytes) ?? finiteNumber(raw.bytes) ?? 0;
    return { count, size_bytes: sizeBytes };
  }
  const numeric = finiteNumber(raw);
  return { count: numeric ?? 0, size_bytes: 0 };
}

/**
 * Normalizes `/v1/memory/stats` responses regardless of whether tiers are
 * `{count, size_bytes}` objects or plain numbers, and whether they live at the
 * top level or under `by_tier` (or wrapped in `data`).
 * Never reads `wm` or `knowledge_graph`.
 */
export function normalizeMemoryStats(input: unknown): NormalizedMemoryStats {
  const root = isPlainObject(input) && isPlainObject(input.data) ? input.data : isPlainObject(input) ? input : {};
  const byTier = isPlainObject(root.by_tier) ? root.by_tier : {};

  const pick = (tier: MemoryTier): unknown => {
    if (root[tier] !== undefined && root[tier] !== null) return root[tier];
    return byTier[tier];
  };

  const preferences = normalizeTierStat(pick('preferences'));
  const semantic = normalizeTierStat(pick('semantic'));
  const stm = normalizeTierStat(pick('stm'));

  const fileFirst = isPlainObject(root.file_first) ? root.file_first : null;
  const rawIndex = (isPlainObject(root.index) ? root.index : null) ||
    (fileFirst && isPlainObject(fileFirst.index) ? fileFirst.index : null);

  const sumCounts = preferences.count + semantic.count + stm.count;

  return {
    preferences,
    semantic,
    stm,
    totalCount: sumCounts,
    totalSizeBytes: preferences.size_bytes + semantic.size_bytes + stm.size_bytes,
    index: {
      available: rawIndex !== null,
      stale: rawIndex && typeof rawIndex.stale === 'boolean' ? rawIndex.stale : null,
      mtime_s: rawIndex ? finiteNumber(rawIndex.mtime_s) : null,
    },
  };
}

function asString(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}

function asNullableString(value: unknown): string | null | undefined {
  if (value === null) return null;
  return asString(value);
}

function asStringArray(value: unknown): string[] | undefined {
  if (Array.isArray(value)) return value.map((v) => String(v)).filter(Boolean);
  if (typeof value === 'string' && value.trim()) {
    return value.split(',').map((s) => s.trim()).filter(Boolean);
  }
  return undefined;
}

export function normalizeRelationship(value: unknown): MemoryRelationship | null {
  if (!isPlainObject(value)) return null;
  const subject = asString(value.subject)?.trim() ?? '';
  const relation = asString(value.relation)?.trim() ?? '';
  const object = asString(value.object)?.trim() ?? '';
  if (!subject || !relation || !object) return null;
  return { subject, relation, object };
}

export function preferenceValueType(value: unknown): PreferenceValueType {
  if (value === null || value === undefined) return 'null';
  if (Array.isArray(value)) return 'array';
  const t = typeof value;
  if (t === 'string' || t === 'number' || t === 'boolean' || t === 'object') return t;
  return 'string';
}

export function normalizePreferenceData(raw: Record<string, unknown>): PreferenceData {
  const value = 'value' in raw ? raw.value : raw.content ?? null;
  const typeStr = asString(raw.type);
  const validTypes: PreferenceValueType[] = ['string', 'number', 'boolean', 'array', 'object', 'null'];
  return {
    entry_id: asString(raw.entry_id),
    key: asString(raw.key) ?? '',
    value,
    type: validTypes.includes(typeStr as PreferenceValueType) ? (typeStr as PreferenceValueType) : preferenceValueType(value),
    user_id: asNullableString(raw.user_id),
    valid_from: asNullableString(raw.valid_from),
    valid_until: asNullableString(raw.valid_until),
    recorded_at: asNullableString(raw.recorded_at),
    created_at: asNullableString(raw.created_at),
    updated_at: asNullableString(raw.updated_at),
    expires_at: asNullableString(raw.expires_at),
  };
}

const SEMANTIC_CATEGORIES: SemanticCategory[] = ['fact', 'decision', 'constraint', 'contract'];

export function normalizeSemanticData(raw: Record<string, unknown>): SemanticData {
  const cat = asString(raw.category) as SemanticCategory | undefined;
  const importance = finiteNumber(raw.importance);
  return {
    entry_id: asString(raw.entry_id),
    text: asString(raw.text) ?? asString(raw.content) ?? '',
    category: cat && SEMANTIC_CATEGORIES.includes(cat) ? cat : 'fact',
    tags: asStringArray(raw.tags) ?? [],
    importance: importance === null ? 0.5 : Math.min(1, Math.max(0, importance)),
    source: asNullableString(raw.source),
    user_id: asNullableString(raw.user_id),
    occurred_at: asNullableString(raw.occurred_at),
    valid_from: asNullableString(raw.valid_from),
    valid_until: asNullableString(raw.valid_until),
    recorded_at: asNullableString(raw.recorded_at),
    created_at: asNullableString(raw.created_at),
    expires_at: asNullableString(raw.expires_at),
    supersedes: asStringArray(raw.supersedes) ?? [],
    relationship: normalizeRelationship(raw.relationship),
  };
}

export function normalizeStmData(raw: Record<string, unknown>): StmData {
  const summary = asString(raw.summary) ?? asString(raw.content) ?? '';
  return {
    entry_id: asString(raw.entry_id),
    summary,
    content: asString(raw.content) ?? summary,
    covers_from_turn: finiteNumber(raw.covers_from_turn),
    covers_to_turn: finiteNumber(raw.covers_to_turn),
    round_id: raw.round_id === null || raw.round_id === undefined ? null : (raw.round_id as string | number),
    conversation_id: asNullableString(raw.conversation_id),
    key_points: asStringArray(raw.key_points) ?? [],
    occurred_at: asNullableString(raw.occurred_at),
    occurred_from: asNullableString(raw.occurred_from),
    occurred_to: asNullableString(raw.occurred_to),
    recorded_at: asNullableString(raw.recorded_at),
    created_at: asNullableString(raw.created_at),
    expires_at: asNullableString(raw.expires_at),
    relationship: normalizeRelationship(raw.relationship),
  };
}

export function normalizeCanonicalData(tier: MemoryTier, raw: unknown): CanonicalMemoryData {
  const obj = isPlainObject(raw) ? raw : {};
  if (tier === 'preferences') return normalizePreferenceData(obj);
  if (tier === 'semantic') return normalizeSemanticData(obj);
  return normalizeStmData(obj);
}

function inferTierFromData(data: Record<string, unknown>, fallback: unknown): MemoryTier {
  if (isMemoryTier(fallback)) return fallback;
  if ('summary' in data || 'covers_from_turn' in data) return 'stm';
  if ('key' in data && 'value' in data && !('text' in data)) return 'preferences';
  return 'semantic';
}

export function normalizeMemoryHit(raw: unknown, index = 0): MemoryHit {
  const h = isPlainObject(raw) ? raw : {};
  const meta = isPlainObject(h.metadata) ? h.metadata : {};
  const rawData = isPlainObject(h.data) ? h.data : {};
  const tier = inferTierFromData(rawData, h.tier ?? h.memory_type);

  const entryId =
    asString(h.entry_id) ||
    asString(rawData.entry_id) ||
    asString(h.id) ||
    `hit-${index}`;

  const fallbackData: Record<string, unknown> = {
    ...rawData,
    entry_id: rawData.entry_id ?? h.entry_id ?? entryId,
  };
  if (!('text' in fallbackData) && typeof h.snippet === 'string') fallbackData.text = h.snippet;
  if (!('summary' in fallbackData) && typeof h.snippet === 'string') fallbackData.summary = h.snippet;
  if (!('value' in fallbackData) && typeof h.snippet === 'string' && tier === 'preferences') {
    fallbackData.value = h.snippet;
  }

  return {
    entry_id: entryId,
    tier,
    score: finiteNumber(h.score) ?? undefined,
    snippet: asString(h.snippet),
    path: asNullableString(h.path),
    line: finiteNumber(h.line),
    scope: asString(h.scope),
    memory_kind: asString(h.memory_kind),
    created_at: asNullableString(h.created_at) ?? asNullableString(rawData.created_at) ?? null,
    metadata: meta,
    data: normalizeCanonicalData(tier, fallbackData),
  };
}

export function normalizeStmReadItems(input: unknown): StmData[] {
  const root = isPlainObject(input) && input.data !== undefined && input.data !== null ? input.data : input;
  let list: unknown[] = [];
  if (Array.isArray(root)) {
    list = root;
  } else if (isPlainObject(root)) {
    if (Array.isArray(root.items)) list = root.items;
    else if (Array.isArray(root.hits)) list = root.hits;
    else if (Array.isArray(root.entries)) list = root.entries;
  }
  return list.map((item, idx) => {
    const obj = isPlainObject(item) ? item : {};
    const inner = isPlainObject(obj.data) ? obj.data : obj;
    const merged = { ...inner, entry_id: inner.entry_id ?? obj.entry_id ?? `stm-${idx}` };
    return normalizeStmData(merged);
  });
}

export function normalizeContextData(input: unknown): MemoryContextData {
  const root = isPlainObject(input) && isPlainObject(input.data) ? input.data : isPlainObject(input) ? input : {};
  return {
    ...(root as MemoryContextData),
    content: asString(root.content) ?? '',
    messages: Array.isArray(root.messages)
      ? (root.messages.filter(isPlainObject).map((m) => ({
          role: asString(m.role) ?? 'system',
          content: asString(m.content) ?? '',
        })))
      : [],
    stable_prefix: asString(root.stable_prefix),
    dynamic_context: asString(root.dynamic_context),
    prefix_stable: typeof root.prefix_stable === 'boolean' ? root.prefix_stable : undefined,
    prompt_chars: finiteNumber(root.prompt_chars) ?? undefined,
    backend_calls: finiteNumber(root.backend_calls) ?? undefined,
    degraded: typeof root.degraded === 'boolean' ? root.degraded : undefined,
    recall_mode: asString(root.recall_mode),
    state: isPlainObject(root.state) ? root.state : undefined,
  };
}

export function toIsoOrUndefined(localValue?: string): string | undefined {
  if (!localValue || !localValue.trim()) return undefined;
  const trimmed = localValue.trim();
  const d = new Date(trimmed);
  if (Number.isNaN(d.getTime())) return trimmed;
  return d.toISOString();
}

function compactObject(obj: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(obj)) {
    if (v === undefined) continue;
    out[k] = v;
  }
  return out;
}

export interface SearchMemoryParams {
  query: string;
  top_k?: number;
  tiers?: MemoryTier[];
  scopes?: string[];
  as_of?: string;
  valid_at?: string;
  include_superseded?: boolean;
  entity?: string;
  relation?: string;
  conversation_id?: string;
  user_id?: string;
}

export function buildSearchBody(params: SearchMemoryParams): Record<string, unknown> {
  const body: Record<string, unknown> = {
    query: params.query,
    top_k: params.top_k ?? 20,
  };
  if (params.tiers && params.tiers.length > 0) {
    body.tiers = params.tiers.filter(isMemoryTier);
  }
  if (params.scopes && params.scopes.length > 0) body.scopes = params.scopes;
  const asOf = toIsoOrUndefined(params.as_of);
  const validAt = toIsoOrUndefined(params.valid_at);
  if (asOf) body.as_of = asOf;
  if (validAt) body.valid_at = validAt;
  if (params.include_superseded) body.include_superseded = true;
  if (params.entity?.trim()) body.entity = params.entity.trim();
  if (params.relation?.trim()) body.relation = params.relation.trim();
  if (params.conversation_id?.trim()) body.conversation_id = params.conversation_id.trim();
  if (params.user_id?.trim()) body.user_id = params.user_id.trim();
  return body;
}

export interface ReadMemoryParams {
  tier: 'preferences' | 'stm';
  conversation_id?: string;
  user_id?: string;
  key?: string;
  limit?: number;
  top_k?: number;
  scopes?: string[];
  exclude_recent_turns?: number;
}

export function buildReadBody(params: ReadMemoryParams): Record<string, unknown> {
  const body: Record<string, unknown> = { tier: params.tier };
  if (params.conversation_id?.trim()) body.conversation_id = params.conversation_id.trim();
  if (params.user_id?.trim()) body.user_id = params.user_id.trim();
  if (params.key !== undefined && params.key.trim()) body.key = params.key.trim();
  if (params.limit !== undefined && Number.isFinite(params.limit)) body.limit = Math.floor(params.limit);
  if (params.top_k !== undefined && Number.isFinite(params.top_k)) body.top_k = Math.floor(params.top_k);
  if (params.scopes && params.scopes.length > 0) body.scopes = params.scopes;
  if (
    params.exclude_recent_turns !== undefined &&
    Number.isFinite(params.exclude_recent_turns) &&
    params.exclude_recent_turns >= 0
  ) {
    body.exclude_recent_turns = Math.floor(params.exclude_recent_turns);
  }
  return body;
}

export interface WriteMemoryInput {
  tier: MemoryTier;
  scope?: string;
  user_id?: string;
  key?: string;
  value?: unknown;
  text?: string;
  category?: SemanticCategory;
  tags?: string[];
  importance?: number;
  summary?: string;
  conversation_id?: string;
  covers_from_turn?: number | null;
  covers_to_turn?: number | null;
  key_points?: string[];
  occurred_at?: string;
  occurred_from?: string;
  occurred_to?: string;
  valid_from?: string;
  valid_until?: string;
  expires_at?: string;
  ttl_s?: number;
  supersedes?: string[];
  relationship?: MemoryRelationship | null;
  data?: Record<string, unknown>;
  metadata?: Record<string, unknown>;
}

/**
 * Builds a `/v1/memory/write` body that works on both current gateway and the
 * 3-tier JSON backend: sends canonical `data` AND mirrors canonical fields into
 * `metadata`, always includes `scope` and `tier`, never sends privileged
 * `actor_role` / `actor_user_id` fields that JWT gateway rejects.
 */
export function buildWriteBody(input: WriteMemoryInput): Record<string, unknown> {
  const tier = input.tier;
  const defaultScope = TIER_META[tier].scope;
  const scope = input.scope?.trim() || defaultScope;
  const body: Record<string, unknown> = { tier, scope };

  if (input.user_id?.trim()) body.user_id = input.user_id.trim();
  if (input.conversation_id?.trim()) body.conversation_id = input.conversation_id.trim();
  if (input.ttl_s !== undefined && Number.isFinite(input.ttl_s) && input.ttl_s > 0) body.ttl_s = Math.floor(input.ttl_s);
  if (input.expires_at) {
    const exp = toIsoOrUndefined(input.expires_at);
    if (exp) body.expires_at = exp;
  }

  const extraMetadata: Record<string, unknown> = { ...(input.metadata || {}) };

  if (tier === 'preferences') {
    const key = input.key ?? (typeof input.data?.key === 'string' ? input.data.key : '');
    const value = input.value !== undefined ? input.value : input.data?.value;
    body.key = key;
    body.value = value;
    const textValue = typeof value === 'string' ? value : JSON.stringify(value ?? null);
    body.content = textValue;
    const prefData = compactObject({ key, value });
    body.data = { ...(isPlainObject(input.data) ? input.data : {}), ...prefData };
    body.metadata = { ...extraMetadata, key, value };
  } else if (tier === 'semantic') {
    const semanticPayload: Record<string, unknown> = {
      text: input.text ?? (typeof input.data?.text === 'string' ? input.data.text : ''),
      category: input.category || (input.data?.category as SemanticCategory) || 'fact',
      tags: input.tags ?? asStringArray(input.data?.tags) ?? [],
      importance: input.importance ?? finiteNumber(input.data?.importance) ?? 0.5,
      occurred_at: toIsoOrUndefined(input.occurred_at),
      valid_from: toIsoOrUndefined(input.valid_from),
      valid_until: toIsoOrUndefined(input.valid_until),
      supersedes: input.supersedes,
      relationship: input.relationship || undefined,
      ...(isPlainObject(input.data) ? input.data : {}),
    };
    const clean = compactObject(semanticPayload);
    body.content = String(clean.text ?? '');
    body.data = clean;
    body.metadata = { ...extraMetadata, ...clean };
  } else {
    const stmPayload: Record<string, unknown> = {
      summary: input.summary ?? (typeof input.data?.summary === 'string' ? input.data.summary : ''),
      covers_from_turn: input.covers_from_turn ?? undefined,
      covers_to_turn: input.covers_to_turn ?? undefined,
      key_points: input.key_points ?? asStringArray(input.data?.key_points) ?? undefined,
      occurred_at: toIsoOrUndefined(input.occurred_at),
      occurred_from: toIsoOrUndefined(input.occurred_from),
      occurred_to: toIsoOrUndefined(input.occurred_to),
      relationship: input.relationship || undefined,
      conversation_id: input.conversation_id?.trim() || undefined,
      ...(isPlainObject(input.data) ? input.data : {}),
    };
    const clean = compactObject(stmPayload);
    body.content = String(clean.summary ?? '');
    if (input.conversation_id?.trim()) body.conversation_id = input.conversation_id.trim();
    body.data = clean;
    body.metadata = { ...extraMetadata, ...clean };
  }

  if (input.user_id?.trim()) {
    (body.metadata as Record<string, unknown>).user_id = input.user_id.trim();
  }

  return body;
}

export interface ContextMemoryParams {
  query: string;
  preview?: boolean;
  source?: 'memory' | 'documents' | 'auto' | 'both';
  user_id?: string;
  conversation_id?: string;
  include_preferences?: boolean;
  include_semantic?: boolean;
  include_stm?: boolean;
  max_chars?: number;
  exclude_recent_turns?: number;
  top_k?: number;
}

export function buildContextBody(params: ContextMemoryParams): Record<string, unknown> {
  const body: Record<string, unknown> = {
    preview: params.preview ?? true, source: params.source ?? 'memory',
    query: params.query,
    include_preferences: params.include_preferences ?? true,
    include_semantic: params.include_semantic ?? true,
    include_stm: params.include_stm ?? true,
    max_chars: params.max_chars ?? 4000,
  };
  if (params.user_id?.trim()) body.user_id = params.user_id.trim();
  if (params.conversation_id?.trim()) body.conversation_id = params.conversation_id.trim();
  if (params.exclude_recent_turns !== undefined && Number.isFinite(params.exclude_recent_turns) && params.exclude_recent_turns >= 0) {
    body.exclude_recent_turns = Math.floor(params.exclude_recent_turns);
  }
  if (params.top_k !== undefined && Number.isFinite(params.top_k) && params.top_k > 0) {
    body.top_k = Math.floor(params.top_k);
  }
  return body;
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  const k = 1024;
  const sizes = ['B', 'KB', 'MB', 'GB', 'TB'];
  const i = Math.min(sizes.length - 1, Math.floor(Math.log(bytes) / Math.log(k)));
  return `${parseFloat((bytes / Math.pow(k, i)).toFixed(2))} ${sizes[i]}`;
}

export function formatRelationship(rel: MemoryRelationship | null | undefined): string | null {
  if (!rel) return null;
  return `${rel.subject} → ${rel.relation} → ${rel.object}`;
}

export type MemorySearchResult = MemoryHit;

export function normalizeHitList(hits: unknown): MemoryHit[] {
  return Array.isArray(hits) ? hits.map((h, i) => normalizeMemoryHit(h, i)) : [];
}
