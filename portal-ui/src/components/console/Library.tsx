import { useEffect, useState } from 'react';
import {
  CircleCheck,
  Clock,
  FilePenLine,
  FlaskConical,
  Inbox,
  LibraryBig,
  Plus,
  RefreshCw,
  Search,
  Trash2,
} from 'lucide-react';
import {
  active,
  api,
  date,
  describeError,
  excerpt,
  lookup,
  tiers,
  type Caps,
  type Entry,
  type Observation,
  type Trace,
  type Tier,
} from './client';
import { Editor } from './Editor';
import { FactPromotion } from './FactPromotion';

type Maintenance = {
  forget: { job_id: string; created_at: string; pending: string[]; graph_pending: string[] }[];
  retractions: string[];
};

function PendingActions({ tasks, onDone }: { tasks: Maintenance; onDone: () => void }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  if (!tasks.forget.length && !tasks.retractions.length) return null;
  async function retry(op: 'forget' | 'graph/retract', id: string) {
    setError('');
    setBusy(true);
    try {
      const result = await api<{ complete?: boolean }>(op, {
        confirm: true,
        ...(op === 'forget' ? { job_id: id } : { entry_id: id }),
      });
      if (result.complete === false) setError('仍有操作未完成，请检查存储或图谱服务。');
      onDone();
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  }
  return (
    <section className="mf-panel mf-stack mb-4">
      <h3>尚未完成的清理</h3>
      {tasks.forget.map((job) => (
        <div key={job.job_id} className="mf-between">
          <span>
            已确认遗忘 · {date(job.created_at)} · 记忆 {job.pending.length} 条 · 图谱{' '}
            {job.graph_pending.length} 条
          </span>
          <button className="mf-btn" disabled={busy} onClick={() => retry('forget', job.job_id)}>
            重试剩余清理
          </button>
        </div>
      ))}
      {tasks.retractions.map((id) => (
        <div key={id} className="mf-between">
          <span>
            已更正或删除的记忆 · <code>{id.slice(0, 12)}</code>
          </span>
          <button className="mf-btn" disabled={busy} onClick={() => retry('graph/retract', id)}>
            重试撤回图谱来源
          </button>
        </div>
      ))}
      {error && (
        <p role="alert" className="mf-error">
          {error}
        </p>
      )}
    </section>
  );
}

type Impact = { plan: string; preview: { entry_id: string; tier: Tier }[] };
type Props = {
  caps: Caps;
  entryId?: string;
  onSelect: (v?: string) => void;
  onTest: (q: string) => void;
  original?: Trace;
  onRemoved: () => void;
};
const label = (e: Entry) =>
  e.tier === 'preferences'
    ? e.data.key || '偏好'
    : e.tier === 'stm'
      ? '会话摘要'
      : { decision: '团队决定', fact: '团队事实', contract: '团队约定', constraint: '团队限制' }[
          e.data.category || ''
        ] || '团队事实';

function Review({ job, onDone }: { job: Observation; onDone: (id?: string) => void }) {
  const [text, setText] = useState(job.text || '');
  const [key, setKey] = useState(job.key || '');
  const [confirm, setConfirm] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const shared = job.tier === 'semantic';
  async function action(action: string) {
    setBusy(true);
    setError('');
    try {
      const saved = await api<Observation>('review', {
        job_id: job.job_id,
        action,
        text,
        key,
        confirm_share: confirm,
      });
      onDone(saved.entry_id);
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="mf-panel mf-stack">
      <div className="mf-between">
        <h3>核对候选内容</h3>
        <span className="mf-pill warn">尚未写入</span>
      </div>
      <p className="mf-note">
        {date(job.created_at, true)} · 来源事件 <code>{job.event_id}</code>
      </p>
      {!shared && (
        <label>
          偏好名称
          <input value={key} onChange={(e) => setKey(e.target.value)} />
        </label>
      )}
      <label>
        {shared ? '团队事实' : '个人偏好'}
        <textarea rows={3} value={text} onChange={(e) => setText(e.target.value)} />
      </label>
      {shared && (
        <label className="mf-check">
          <input type="checkbox" checked={confirm} onChange={(e) => setConfirm(e.target.checked)} />
          已确认内容，并允许在当前工作空间共享
        </label>
      )}
      <div className="mf-row">
        <button
          className="mf-btn main"
          disabled={busy || !text.trim() || (shared ? !confirm : !key.trim())}
          onClick={() => action('approve')}
        >
          确认写入
        </button>
        <button className="mf-btn" disabled={busy} onClick={() => action('dismiss')}>
          丢弃
        </button>
      </div>
      {error && <p className="mf-error">{error}</p>}
    </div>
  );
}

function RecordPanel({
  row: r,
  caps,
  onEdit,
  onChange,
  onTest,
  onSelect,
  original,
}: Props & { row: Entry; onEdit: () => void; onChange: (note: string) => void }) {
  const [impact, setImpact] = useState<Impact>();
  const [deleting, setDeleting] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const m = r.metadata;
  const id = r.entry_id;
  const shared = r.tier === 'semantic';
  const canDelete = caps.can_manage;
  const canForget = !shared || canDelete;
  const status = active(r);
  async function remove(op: 'delete' | 'forget') {
    setBusy(true);
    setError('');
    try {
      if (op === 'delete') {
        const receipt = await api<{ graph_cleanup?: string }>('delete', { entry_id: id });
        onChange('所选记录已删除。' + (receipt.graph_cleanup ? '图谱撤回仍需重试。' : ''));
      } else if (!impact) {
        setImpact(await api<Impact>('forget', { entry_id: id }));
        setDeleting(false);
      } else {
        const out = await api<{ deleted: string[]; pending: string[]; graph_pending: string[] }>('forget', {
          entry_id: id,
          confirm: true,
          plan: impact.plan,
        });
        onChange(
          '已清除 ' +
            out.deleted.length +
            ' 条，待处理 ' +
            out.pending.length +
            ' 条，图谱待撤回 ' +
            out.graph_pending.length +
            ' 条。',
        );
      }
    } catch (e) {
      setError(describeError(e));
      setImpact(undefined);
    } finally {
      setBusy(false);
    }
  }
  const links = m.supersedes || r.data.supersedes || [];
  return (
    <section className="mf-panel mf-stack">
      <div className="mf-between">
        <div className="mf-row">
          <h3>{label(r)}</h3>
          <span className={'mf-pill ' + (status === '当前' ? 'ok' : '')}>{status}</span>
        </div>
        {status === '当前' && (
          <button className="mf-btn" onClick={onEdit}>
            <FilePenLine />
            更正记忆
          </button>
        )}
      </div>
      <div className="mf-fact">
        <p>{excerpt(r)}</p>
        {r.data.relationship && (
          <div className="mf-note mt-2">
            <code>
              {r.data.relationship.subject} → {r.data.relationship.relation} → {r.data.relationship.object}
            </code>
          </div>
        )}
      </div>
      <div className="mf-row">
        <button
          className="mf-btn main"
          onClick={() => onTest(r.tier === 'preferences' ? '我偏好怎样的回复？' : excerpt(r).slice(0, 100))}
        >
          <FlaskConical />
          {original?.request.query ? '用原问题复测' : '用这条记忆试查'}
        </button>
        {original?.request.query && <span className="mf-note">原问题　{original.request.query}</span>}
      </div>
      <dl className="mf-kv">
        <dt>谁能用</dt>
        <dd>{shared ? '当前工作空间成员' : '个人 · ' + (m.user_id || '本人')}</dd>
        <dt>来源</dt>
        <dd>
          {m.source || r.data.source || '未注明'} {m.source_event_id && <code> · {m.source_event_id}</code>}
        </dd>
        {m.conversation_id && (
          <>
            <dt>会话</dt>
            <dd>{m.conversation_id}</dd>
          </>
        )}
        <dt>记录时间</dt>
        <dd>{date(m.recorded_at || r.created_at, true)}</dd>
        <dt>有效期</dt>
        <dd>
          {m.valid_from ? date(m.valid_from, true) : '立即生效'} 至{' '}
          {m.superseded_from
            ? date(m.superseded_from, true)
            : m.valid_until
              ? date(m.valid_until, true)
              : m.superseded_by
                ? '更正时'
                : '未指定'}
        </dd>
        {m.expires_at && (
          <>
            <dt>清理时间</dt>
            <dd>{date(m.expires_at, true)}</dd>
          </>
        )}
        <dt>存储位置</dt>
        <dd>
          <code>
            {r.path} · {r.line}
          </code>
        </dd>
        <dt>记录 ID</dt>
        <dd>
          <code>{id}</code>
        </dd>
        {m.fact_key && (
          <>
            <dt>单值事项</dt>
            <dd>
              <code>{m.fact_key}</code> · 第 {m.revision || 1} 版
            </dd>
          </>
        )}
        {m.derived_from?.length && (
          <>
            <dt>派生自</dt>
            <dd>
              {m.derived_from.map((k) => (
                <button key={k} className="mf-link" onClick={() => onSelect(k)}>
                  {k}
                </button>
              ))}
            </dd>
          </>
        )}
      </dl>
      {(m.superseded_by || links.length > 0 || !!m._versions?.length) && (
        <div className="mf-stack tight">
          <h3 className="mf-label">
            <Clock size={15} />
            版本记录
          </h3>
          {m.superseded_by && (
            <button className="mf-link" onClick={() => onSelect(m.superseded_by)}>
              查看后续版本 · {m.superseded_by.slice(0, 12)}
            </button>
          )}
          {links.map((k) => (
            <button key={k} className="mf-link" onClick={() => onSelect(k)}>
              查看此前版本 · {k.slice(0, 12)}
            </button>
          ))}
          {m._versions
            ?.slice()
            .reverse()
            .map((v, i) => (
              <div key={i}>
                <small>{date(v.recorded_at, true)}</small>
                <p>{typeof v.value === 'string' ? v.value : JSON.stringify(v.value)}</p>
              </div>
            ))}
        </div>
      )}
      {shared && caps.publish_facts && <FactPromotion entry={r} />}
      {canForget && (
        <details>
          <summary>删除与遗忘</summary>
          <div className="mf-stack mt-3">
            <p>
              单条删除不清除其他记录。同名偏好的历史随该偏好一起删除。关联遗忘会查找可管理的同源记录、修订及派生摘要。外部
              Agent 已收到的消息无法撤回。
            </p>
            {!impact && !deleting ? (
              <div className="mf-row">
                {canDelete && (
                  <button className="mf-btn" onClick={() => setDeleting(true)}>
                    <Trash2 />
                    删除这一条
                  </button>
                )}
                <button className="mf-btn" disabled={busy} onClick={() => remove('forget')}>
                  预览关联遗忘
                </button>
              </div>
            ) : (
              <>
                {impact && (
                  <div className="mf-hint">
                    将清除 {impact.preview.length}{' '}
                    条记录，阻止同一来源的延迟任务写回。无关联标识的旧摘要需另行核对。
                    {impact.preview.map((p) => (
                      <p key={p.entry_id}>
                        {tiers[p.tier]} · <code>{p.entry_id.slice(0, 12)}</code>
                      </p>
                    ))}
                  </div>
                )}
                <div className="mf-row">
                  <button
                    className="mf-btn danger"
                    disabled={busy}
                    onClick={() => remove(impact ? 'forget' : 'delete')}
                  >
                    {impact ? '确认遗忘关联内容' : '确认删除此条'}
                  </button>
                  <button
                    className="mf-btn"
                    onClick={() => {
                      setImpact(undefined);
                      setDeleting(false);
                    }}
                  >
                    取消
                  </button>
                </div>
              </>
            )}
            {error && (
              <p className="mf-error" role="alert">
                {error}
              </p>
            )}
          </div>
        </details>
      )}
    </section>
  );
}

export function Library(props: Props) {
  const { entryId, onSelect, caps } = props;
  const [rev, setRev] = useState(0);
  const [page, setPage] = useState(0);
  const [tier, setTier] = useState('');
  const [text, setText] = useState('');
  const [rows, setRows] = useState<Entry[]>([]);
  const [total, setTotal] = useState(0);
  const [jobs, setJobs] = useState<Observation[]>([]);
  const [tasks, setTasks] = useState<Maintenance>({ forget: [], retractions: [] });
  const [mode, setMode] = useState<'read' | 'new' | 'edit' | 'jobs'>('read');
  const [message, setMessage] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(true);
  const [selected, setSelected] = useState<Entry>();
  const [tab, setTab] = useState('all');
  const reload = () => setRev((n) => n + 1);
  useEffect(() => {
    let alive = true;
    setBusy(true);
    setError('');
    const id = setTimeout(
      async () => {
        try {
          const [result, obs, cleanup] = await Promise.all([
            api<{ items: Entry[]; total: number }>('list', {
              query: text,
              lifecycle: tab,
              ...(tier ? { tier } : {}),
              offset: page * 30,
              limit: 30,
            }),
            api<{ items: Observation[] }>('observations'),
            api<Maintenance>('maintenance'),
          ]);
          if (!alive) return;
          setRows(result.items);
          setTotal(result.total);
          setJobs(obs.items);
          setTasks(cleanup);
        } catch (e) {
          if (alive) setError(describeError(e));
        } finally {
          if (alive) setBusy(false);
        }
      },
      text ? 200 : 0,
    );
    return () => {
      alive = false;
      clearTimeout(id);
    };
  }, [rev, page, text, tier, tab]);
  const shown = rows;
  const first = shown[0];
  useEffect(() => {
    let live = true;
    const local = entryId ? rows.find((r) => r.entry_id === entryId) : first;
    setSelected(local);
    if (!busy && entryId && !local) {
      lookup(entryId)
        .then((r) => {
          if (!live) return;
          setSelected(r);
          if (!r) setError('该版本已清除或当前账号无权查看。');
        })
        .catch((e) => {
          if (live) setError(describeError(e));
        });
    }
    return () => {
      live = false;
    };
  }, [entryId, rows, first, busy]);
  const update = (id?: string, note = '') => {
    setMode('read');
    setMessage(note);
    setPage(0);
    setText('');
    setTier('');
    setTab('all');
    onSelect(id);
    reload();
  };
  const pending = jobs.filter((o) => o.state === 'awaiting_confirmation');
  return (
    <>
      <div className="mf-heading">
        <div>
          <h2>记忆库</h2>
          <p>检查记忆的来源、归属和有效期。更正后可以用原问题复测。</p>
        </div>
        <div className="mf-row">
          <button className="mf-btn icon" onClick={reload} title="刷新记忆库">
            <RefreshCw />
          </button>
          <button
            className={'mf-btn ' + (mode === 'jobs' ? 'picked' : '')}
            onClick={() => setMode(mode === 'jobs' ? 'read' : 'jobs')}
          >
            <Inbox />
            待确认 {pending.length}
          </button>
          <button
            className="mf-btn main"
            onClick={() => {
              setMode('new');
              setMessage('');
            }}
          >
            <Plus />
            新建记忆
          </button>
        </div>
      </div>
      {error && (
        <div className="mf-error mb-4" role="alert">
          {error}
        </div>
      )}
      {message && (
        <div className="mf-good mf-row mb-4" role="status">
          <CircleCheck size={15} />
          {message}
        </div>
      )}
      <PendingActions tasks={tasks} onDone={reload} />
      {mode === 'jobs' ? (
        <section className="mf-stack">
          <div className="mf-between">
            <h3>个人候选 · 未确认前不参与召回</h3>
            <button className="mf-link" onClick={() => setMode('read')}>
              返回记忆库
            </button>
          </div>
          {!pending.length && (
            <div className="mf-panel mf-empty">
              <Inbox size={25} />
              <h3>没有待确认的内容</h3>
              <p>业务回合结束后，可用 observe 接口提交用户允许保留的内容。</p>
            </div>
          )}
          {pending.map((job) => (
            <Review
              key={job.job_id}
              job={job}
              onDone={(id) => update(id, id ? '已确认写入。' : '已丢弃。')}
            />
          ))}
          {jobs
            .filter((j) => j.state !== 'awaiting_confirmation')
            .map((j) => (
              <div className="mf-panel mf-between" key={j.job_id}>
                <span>
                  <code>{j.event_id}</code> · {date(j.created_at)}
                </span>
                {j.entry_id ? (
                  <button className="mf-link" onClick={() => update(j.entry_id)}>
                    查看写入
                  </button>
                ) : (
                  <span>{j.state === 'skipped' ? '已跳过 · ' + j.reason : '处理中'}</span>
                )}
              </div>
            ))}
        </section>
      ) : (
        <div className="mf-columns">
          <aside className="mf-panel list">
            <div className="mf-stack pad">
              <div className="mf-between">
                <h3>全部记忆</h3>
                <small>{busy ? '加载中…' : total + ' 条'}</small>
              </div>
              <div className="mf-field-icon">
                <Search />
                <input
                  placeholder="按内容或记录 ID 筛选"
                  aria-label="筛选记忆库"
                  value={text}
                  onChange={(e) => {
                    onSelect(undefined);
                    setText(e.target.value);
                    setPage(0);
                    setMode('read');
                  }}
                />
              </div>
              <div className="mf-row nowrap">
                <select
                  aria-label="记忆类别"
                  value={tier}
                  onChange={(e) => {
                    setTier(e.target.value);
                    onSelect(undefined);
                    setMode('read');
                    setPage(0);
                  }}
                >
                  <option value="">全部类别</option>
                  {Object.entries(tiers).map(([k, v]) => (
                    <option value={k} key={k}>
                      {v}
                    </option>
                  ))}
                </select>
                <select
                  aria-label="版本状态"
                  value={tab}
                  onChange={(e) => {
                    setTab(e.target.value);
                    setPage(0);
                    onSelect(undefined);
                    setMode('read');
                  }}
                >
                  <option value="all">全部状态</option>
                  <option value="current">当前有效</option>
                  <option value="archive">计划与历史</option>
                </select>
              </div>
            </div>
            <div className="mf-scroll">
              {!busy && !shown.length && <div className="mf-empty">没有匹配的记录</div>}
              {shown.map((r) => (
                <button
                  className="mf-listrow"
                  aria-current={selected?.entry_id === r.entry_id && mode !== 'new'}
                  key={r.entry_id}
                  onClick={() => {
                    setMessage('');
                    setError('');
                    setMode('read');
                    onSelect(r.entry_id);
                  }}
                >
                  <div className="mf-between">
                    <small>{label(r)}</small>
                    <span className={'mf-pill ' + (active(r) === '当前' ? 'ok' : '')}>{active(r)}</span>
                  </div>
                  <b>{excerpt(r)}</b>
                  <small>
                    {r.tier === 'semantic' ? '空间共享' : r.metadata.user_id || '本人'} ·{' '}
                    {date(r.metadata.recorded_at || r.created_at)}
                  </small>
                </button>
              ))}
            </div>
            {total > 30 && (
              <div className="mf-between p-3">
                <button
                  disabled={!page}
                  className="mf-link"
                  onClick={() => {
                    setPage(page - 1);
                    onSelect(undefined);
                  }}
                >
                  上一页
                </button>
                {page + 1} / {Math.ceil(total / 30)}
                <button
                  disabled={(page + 1) * 30 >= total}
                  className="mf-link"
                  onClick={() => {
                    setPage(page + 1);
                    onSelect(undefined);
                  }}
                >
                  下一页
                </button>
              </div>
            )}
          </aside>
          {mode === 'new' || mode === 'edit' ? (
            <Editor
              key={mode + (entryId || '')}
              entry={mode === 'edit' ? selected : undefined}
              onCancel={() => setMode('read')}
              onSaved={update}
            />
          ) : selected ? (
            <RecordPanel
              {...props}
              caps={caps}
              key={selected.entry_id}
              row={selected}
              onEdit={() => setMode('edit')}
              onChange={(message) => {
                props.onRemoved();
                update(undefined, message);
              }}
            />
          ) : (
            <div className="mf-panel mf-empty">
              <LibraryBig size={28} />
              <h3>{busy ? '正在读取记忆…' : '还没有可展示的记忆'}</h3>
              {!busy && <p>点击上方「新建记忆」，记下一条个人偏好，再换个会话验证它是否生效。</p>}
            </div>
          )}
        </div>
      )}
    </>
  );
}
