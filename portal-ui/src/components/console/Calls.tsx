import { useEffect, useState } from 'react';
import {
  ArrowRight,
  ChevronRight,
  Clock3,
  Filter,
  FlaskConical,
  RefreshCw,
  Search,
  SlidersHorizontal,
} from 'lucide-react';
import {
  sources,
  tiers,
  date,
  resultTitle,
  excerpt,
  lookup,
  api,
  type Passage,
  type Trace,
  type Caps,
  type Selection,
  type Ask,
  type Source,
} from './client';

const delivery = {
  reported: '调用方已回报',
  preview: '试查 · 未发送',
  unreported: '调用方未报告',
  built_in: '内置对话 · 模型已响应',
};
const reasons: Record<string, string> = {
  included: '已组装',
  duplicate: '重复内容',
  budget: '预算不足',
  inactive: '当时无效',
  review_summary: '摘要待核对',
  superseded_origin: '来源已更正',
};
const why: Record<string, string> = {
  explicit: '调用方指定',
  continuity: '延续上次决定或个人偏好',
  reference: '核对外部原文',
  compare: '对照记忆与原文',
  standalone: '独立模式',
  required: '必须核对原文',
  open_question: '开放问题，两路检索',
  batch: '批量读取',
};
const docReason: Record<string, string> = {
  not_configured: '当前空间未配置文档服务',
  deadline: '取证超过本次时间预算',
  channel_failure: '部分检索通道异常',
  timeout: '文档服务超时',
  unreachable: '无法连接文档服务',
  invalid_evidence: '文档响应不完整',
};

function SelectionText({ row }: { row: Selection }) {
  const [text, setText] = useState<string>();
  useEffect(() => {
    let live = true;
    setText(undefined);
    if (row.entry_id && !row.line) {
      lookup(row.entry_id)
        .then((r) => {
          if (!live) return;
          if (!r) {
            setText('原版本已不可用');
            return;
          }
          if (row.revision_id && row.revision_id !== r.metadata.revision_id) {
            const old = r.metadata._versions?.find((v) => v.revision_id === row.revision_id);
            setText(
              !old ? '原版本已不可用' : typeof old.value === 'string' ? old.value : JSON.stringify(old.value),
            );
          } else setText(excerpt(r));
        })
        .catch(() => {
          if (live) setText('当前无法读取原版本');
        });
    }
    return () => {
      live = false;
    };
  }, [row]);
  return (
    <p>
      {row.line?.replace(/^- /, '') ||
        text ||
        row.key ||
        (row.entry_id ? '正在读取版本…' : '此记录未保存内容')}
    </p>
  );
}

function Line({ row, onOpen, trace }: { row: Selection; onOpen: (id?: string) => void; trace: Trace }) {
  const sent = trace.sent_entry_ids?.includes(row.entry_id || '');
  return (
    <div className="mf-result">
      <div>
        <div className="mf-row">
          <b>{tiers[row.tier]}</b>
          <small>{row.tier === 'semantic' ? '空间共享' : '仅个人'}</small>
        </div>
        <SelectionText row={row} />
        <small>
          {row.entry_id && <code title={row.entry_id}>{row.entry_id.slice(0, 10)}</code>}
          {row.recorded_at && ' · ' + date(row.recorded_at, true)}
          {row.valid_from && ' · ' + date(row.valid_from, true) + ' 生效'}
        </small>
      </div>
      <div className="mf-stack tight items-end">
        <span className={'mf-pill ' + (row.reason === 'included' ? 'ok' : 'warn')}>
          {reasons[row.reason] || row.reason}
        </span>
        {(trace.delivery === 'reported' || trace.delivery === 'built_in') && (
          <small>{row.entry_id ? (sent ? '报告已发送' : '未在回执中') : '无版本回执'}</small>
        )}
        {row.entry_id ? (
          <button type="button" className="mf-link" onClick={() => onOpen(row.entry_id)}>
            查看来源
            <ChevronRight size={13} />
          </button>
        ) : (
          <small>无版本定位</small>
        )}
      </div>
    </div>
  );
}

function Citation({
  passage,
  traceId,
  index,
  own,
}: {
  passage: Passage;
  traceId: string;
  index: number;
  own: boolean;
}) {
  const [loaded, setLoaded] = useState<Passage>();
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const d = loaded || passage;
  async function verify() {
    setBusy(true);
    setFailed(false);
    try {
      setLoaded(await api<Passage>('passage', { trace_id: traceId, index }));
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="mf-result">
      <div>
        <b>{d.source || passage.document_id || d.id}</b>
        {d.text && <p>{d.text}</p>}
        <small>
          片段 {passage.chunk_index ?? d.id} ·{' '}
          {d.passage_revision ? '原文版本 ' + d.passage_revision.slice(0, 12) : '未返回版本'}
        </small>
        {failed && (
          <p className="mf-note">暂时无法核验该版本。原文可能已更新或删除，也可能是文档服务不可用。</p>
        )}
      </div>
      {!d.text && d.passage_revision && own && (
        <button className="mf-link" disabled={busy} onClick={verify}>
          {busy ? '正在核验…' : '核验原文'}
          <ChevronRight size={13} />
        </button>
      )}
    </div>
  );
}

function Detail({
  trace: t,
  previous,
  onOpen,
  onTry,
  own,
}: {
  trace: Trace;
  previous?: Trace;
  onOpen: (id?: string) => void;
  onTry: (a: Ask, b?: Trace) => void;
  own: boolean;
}) {
  const docs = t.passages || [];
  const selected = t.selections || [];
  return (
    <div className="mf-panel mf-stack">
      <div className="mf-between">
        <div className="mf-row">
          <span
            className={
              'mf-pill ' + (t.state === 'degraded' || t.truncated ? 'warn' : t.state === 'ok' ? 'ok' : '')
            }
          >
            {t.truncated ? '有内容被截断' : resultTitle(t.state)}
          </span>
          <span className="mf-note">{delivery[t.delivery]}</span>
        </div>
        <button className="mf-btn" onClick={() => onTry(t.request, own ? t : undefined)}>
          <RefreshCw />
          {own ? '用当前版本复测' : '用我的身份试查'}
        </button>
      </div>
      <div>
        <h3 className="mf-question">{t.request?.query || '未保存问题原文'}</h3>
        <p className="mf-note">
          {date(t.created_at, true)} · {t.actor || '服务调用'} · {t.request?.conversation_id || '无会话'}{' '}
        </p>
        <p className="mf-note">
          <code>{t.trace_id}</code>
        </p>
      </div>
      <div className="mf-summary">
        <div>
          <small>查询范围</small>
          <b>{sources[t.route.source]}</b>
        </div>
        <div>
          <small>组装记忆</small>
          <b>{t.assembled_items ?? 0} 条</b>
        </div>
        <div>
          <small>文档片段</small>
          <b>{docs.length} 段</b>
        </div>
        <div>
          <small>总耗时</small>
          <b>{t.elapsed_ms ?? '—'} ms</b>
        </div>
      </div>
      <p className="mf-note">
        {why[t.route.reason] || '按任务选择'} · 返回 {t.prompt_chars} 字符
        {t.truncated ? '，部分条目超出预算，已从消息中整条移除。' : '。'}
        {t.delivery === 'unreported' && '可确认服务返回，模型实际收到的内容尚未回报。'}
      </p>
      {previous && previous.trace_id !== t.trace_id && (
        <section className="mf-diff">
          <b>复测对照</b>
          <div className="mf-compare">
            {[previous, t].map((r, i) => (
              <div key={i}>
                <small>
                  {i ? '本次试查' : '原调用'} · {r.assembled_items} 条
                </small>
                {r.selections
                  ?.filter((s) => s.reason === 'included')
                  .map((s, n) => (
                    <SelectionText key={r.trace_id + n} row={s} />
                  ))}
              </div>
            ))}
          </div>
        </section>
      )}
      {t.memory_state !== 'skipped' && (
        <section>
          <div className="mf-between">
            <h3>记忆依据</h3>
            <small>{resultTitle(t.memory_state)}</small>
          </div>
          {!selected.length && (
            <div className="mf-hint">
              {t.memory_state === 'degraded'
                ? '记忆服务未完整返回，请检查服务与时间预算。'
                : '本次没有召回记忆。请检查是否已写入、归属账号和生效时间。'}{' '}
              <button type="button" className="mf-link" onClick={() => onOpen()}>
                查记忆库
                <ArrowRight size={14} />
              </button>
            </div>
          )}
          {selected.map((row, i) => (
            <Line row={row} key={t.trace_id + i} trace={t} onOpen={onOpen} />
          ))}
        </section>
      )}
      {t.document_state !== 'skipped' && (
        <section>
          <div className="mf-between">
            <h3>文档原文</h3>
            <span className={'mf-pill ' + (t.document_state === 'complete' ? 'ok' : 'warn')}>
              {resultTitle(t.document_state)}
            </span>
          </div>
          {t.document_reason && (
            <div className="mf-hint">
              {docReason[t.document_reason] || t.document_reason}。此时无法确认现行条款。
            </div>
          )}
          {docs.map((d, i) => (
            <Citation key={d.id || i} passage={d} traceId={t.trace_id} index={i} own={own} />
          ))}
          {!docs.length && !t.document_reason && (
            <p className="mf-note mt-3">没有匹配的引用，不能据此断言文档中没有相关规定。</p>
          )}
        </section>
      )}
      {t.content && (
        <details>
          <summary>查看本次返回的记忆消息</summary>
          <pre className="mf-code wrap">{t.content}</pre>
        </details>
      )}
    </div>
  );
}

interface Props {
  caps: Caps;
  draft: Ask;
  onDraft: (a: Ask) => void;
  onTry: (a: Ask, b?: Trace) => void;
  current?: Trace;
  before?: Trace;
  traces: Trace[];
  select: (t: Trace) => void;
  busy: boolean;
  onOpen: (id?: string, from?: Trace) => void;
  onRefresh: () => void;
  team: boolean;
  onTeam: (value: boolean) => void;
}
export function Calls({
  caps,
  draft,
  onDraft,
  onTry,
  current,
  before,
  traces,
  select,
  busy,
  onOpen,
  onRefresh,
  team,
  onTeam,
}: Props) {
  const [more, setMore] = useState(false);
  const [filter, setFilter] = useState('');
  const [only, setOnly] = useState('all');
  const shown = traces.filter(
    (t) =>
      [t.actor, t.trace_id, t.request?.query, t.request?.conversation_id]
        .join(' ')
        .toLowerCase()
        .includes(filter.trim().toLowerCase()) &&
      (only === 'all' ||
        (only === 'live' && t.delivery !== 'preview') ||
        (only === 'issues' && (t.truncated || t.state !== 'ok')) ||
        only === t.delivery),
  );
  const selected = shown.find((t) => t.trace_id === current?.trace_id) || shown[0];
  const set = (x: Partial<Ask>) => onDraft({ ...draft, ...x });
  return (
    <>
      <div className="mf-heading">
        <div>
          <h2>调用排查</h2>
          <p>从一次请求看清哪些记忆被选中、哪些被跳过，再用当前版本复测。</p>
        </div>
        <button type="button" className="mf-btn" onClick={onRefresh}>
          <RefreshCw />
          刷新记录
        </button>
      </div>
      <form
        className="mf-panel mf-stack mb-5"
        onSubmit={(e) => {
          e.preventDefault();
          setFilter('');
          setOnly('all');
          onTry(draft);
        }}
      >
        <div className="mf-query">
          <input
            aria-label="试查问题"
            placeholder="输入 Agent 收到的问题，例如上次约定的回滚窗口是多久？"
            required
            value={draft.query || ''}
            onChange={(e) => set({ query: e.target.value })}
          />
          <select
            aria-label="依据范围"
            value={draft.source || 'auto'}
            onChange={(e) => set({ source: e.target.value as Source, require_documents: false })}
          >
            {Object.entries(sources)
              .filter(([k]) => caps.documents || k === 'auto' || k === 'memory')
              .map(([k, label]) => (
                <option value={k} key={k}>
                  {label}
                </option>
              ))}
          </select>
          <button
            type="button"
            className="mf-btn icon"
            title="会话、时间与字符预算"
            aria-expanded={more}
            onClick={() => setMore(!more)}
          >
            <SlidersHorizontal />
          </button>
          <button className="mf-btn main" disabled={busy}>
            <FlaskConical />
            {busy ? '试查中…' : '试查'}
          </button>
        </div>
        {more && (
          <div className="mf-fields">
            <label>
              会话 ID
              <input
                value={draft.conversation_id || ''}
                placeholder="留空时跳过会话摘要"
                onChange={(e) => set({ conversation_id: e.target.value })}
              />
            </label>
            <label>
              最大字符数
              <input
                type="number"
                min="1"
                max="100000"
                value={draft.max_chars ?? 6000}
                onChange={(e) => set({ max_chars: Number(e.target.value) })}
              />
            </label>
            {(['valid_at', 'as_of'] as const).map((k) => (
              <label key={k}>
                {k === 'valid_at' ? '规则适用时间' : '截至何时的记录'}
                <input
                  type="datetime-local"
                  value={
                    draft[k]
                      ? new Date(Date.parse(draft[k] || '') - new Date().getTimezoneOffset() * 60000)
                          .toISOString()
                          .slice(0, 16)
                      : ''
                  }
                  onChange={(e) =>
                    set({ [k]: e.target.value ? new Date(e.target.value).toISOString() : undefined })
                  }
                />
              </label>
            ))}
            {caps.documents && draft.source !== 'memory' && (
              <label className="mf-check">
                <input
                  type="checkbox"
                  checked={!!draft.require_documents}
                  onChange={(e) => set({ require_documents: e.target.checked })}
                />
                必须取得完整文档证据
              </label>
            )}
          </div>
        )}
        {more && <small>试查使用你的身份，不会发送给模型。时间使用本地时区。原问题只在当前页面暂存。</small>}
      </form>
      <div className="mf-columns">
        <aside className="mf-panel list">
          <div className="mf-stack pad">
            <div className="mf-between">
              <h3 className="mf-label">
                <Clock3 size={16} />
                最近调用
              </h3>
              <small>{shown.length} 条</small>
            </div>
            {caps.team_traces && (
              <div className="mf-tabs">
                <button aria-pressed={!team} onClick={() => onTeam(false)}>
                  我的调用
                </button>
                <button aria-pressed={team} onClick={() => onTeam(true)}>
                  团队调用
                </button>
              </div>
            )}
            <div className="mf-field-icon">
              <Search />
              <input
                aria-label="筛选调用"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder="用户、会话或调用 ID"
              />
            </div>
            <label className="mf-filter">
              <Filter size={13} />
              <select aria-label="调用类型" value={only} onChange={(e) => setOnly(e.target.value)}>
                <option value="all">全部调用</option>
                <option value="live">业务调用</option>
                <option value="preview">手动试查</option>
                <option value="issues">需排查</option>
              </select>
            </label>
          </div>
          {!shown.length && <div className="mf-empty">暂无匹配的调用</div>}
          <div className="mf-scroll">
            {shown.map((t) => (
              <button
                key={t.trace_id}
                aria-current={selected?.trace_id === t.trace_id}
                className="mf-listrow"
                onClick={() => select(t)}
              >
                <div className="mf-between">
                  <small>{date(t.created_at)}</small>
                  <span className={'mf-pill ' + (t.state === 'degraded' || t.truncated ? 'warn' : '')}>
                    {t.truncated ? '预算不足' : resultTitle(t.state)}
                  </span>
                </div>
                <b>{t.request?.query || t.request?.conversation_id || t.trace_id.slice(0, 12)}</b>
                <small>
                  {t.actor || '服务'} · {t.delivery === 'preview' ? '试查' : '调用'} · {t.assembled_items}{' '}
                  条记忆
                </small>
              </button>
            ))}
          </div>
        </aside>
        {selected ? (
          <Detail
            key={selected.trace_id}
            trace={selected}
            previous={selected.trace_id === current?.trace_id ? before : undefined}
            onOpen={(id) => onOpen(id, selected)}
            onTry={onTry}
            own={selected.actor === caps.actor_user_id}
          />
        ) : (
          <div className="mf-panel mf-empty">
            <FlaskConical size={28} />
            <h3>从一次试查开始</h3>
            <p>输入问题，查看当前账号和工作空间能召回什么。</p>
            <button className="mf-btn" onClick={() => onOpen()}>
              查看记忆库 <ArrowRight />
            </button>
          </div>
        )}
      </div>
    </>
  );
}
