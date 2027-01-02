import { useState } from 'react';
import { GitBranch } from 'lucide-react';
import { api, describeError, type Entry } from './client';

interface Schema {
  name: string;
  version: string;
  schema_revision: string;
  relation_types: { name: string; label: string; source_types: string[]; target_types: string[] }[];
  publications: { entry_id: string; state: string }[];
}
export function FactPromotion({ entry }: { entry: Entry }) {
  const [schema, setSchema] = useState<Schema>();
  const [mapping, setMapping] = useState({ relation: '', subject_type: '', object_type: '' });
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [error, setError] = useState('');
  const [retract, setRetract] = useState(false);
  const triple = entry.data.relationship;
  if (!triple) return null;
  const load = async () => {
    setChecked(false);
    setError('');
    setMessage('');
    setBusy(true);
    setSchema(undefined);
    try {
      const latest = await api<Schema>('graph/schema');
      setMapping({ relation: '', subject_type: '', object_type: '' });
      setSchema(latest);
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  const existing = schema?.publications.find((p) => p.entry_id === entry.entry_id);
  const matches = schema?.relation_types.filter(
    (r) => r.name.toLowerCase().replace(/[- ]/g, '_') === triple.relation,
  );
  const chosen = matches?.find((r) => r.name === mapping.relation);
  const act = async (op: 'check' | 'publish' | 'retract') => {
    if (!schema) return;
    setBusy(true);
    setMessage('');
    setError('');
    try {
      if (op === 'retract') {
        await api('graph/retract', { entry_id: entry.entry_id, confirm: true });
        await load();
        setMessage('已撤回此记录的图谱来源。');
        setRetract(false);
      } else {
        await api('graph/publish', {
          entry_id: entry.entry_id,
          schema_revision: schema.schema_revision,
          ...mapping,
          confirm_tenant_share: op === 'publish',
        });
        if (op === 'publish') {
          await load();
          setMessage('已发布到租户事实图谱。');
        } else {
          setChecked(true);
          setMessage('本体校验通过。请确认这条事实可以在整个租户内共享。');
        }
      }
    } catch (e) {
      setChecked(false);
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <details>
      <summary>发布到 BY_RAG 事实图谱</summary>
      <div className="mf-stack mt-4">
        <p>只有文档检索会用到图谱。发布后，此条关系将从工作空间共享扩大到租户共享。记忆召回不查图。</p>
        <button className="mf-btn" onClick={load} disabled={busy}>
          <GitBranch />
          {schema ? '更新本体' : '读取租户本体'}
        </button>
        {schema && (
          <>
            <small>
              {schema.name} · {schema.version} · <code>{schema.schema_revision.slice(0, 12)}</code>
            </small>
            {existing ? (
              <>
                <p>
                  发布状态　
                  {existing.state === 'published'
                    ? '已发布'
                    : existing.state === 'pending'
                      ? '待核实'
                      : '撤回待重试'}
                </p>
                <button
                  className="mf-btn danger"
                  disabled={busy}
                  onClick={() => (retract ? void act('retract') : setRetract(true))}
                >
                  {retract ? '确认撤回' : '撤回图谱来源'}
                </button>
              </>
            ) : matches?.length ? (
              <>
                <label>
                  本体关系
                  <select
                    value={mapping.relation}
                    onChange={(e) => {
                      setChecked(false);
                      setMessage('');
                      setMapping({ relation: e.target.value, subject_type: '', object_type: '' });
                    }}
                  >
                    <option value="">选择与原记忆一致的关系</option>
                    {matches.map((r) => (
                      <option key={r.name} value={r.name}>
                        {r.label} · {r.name}
                      </option>
                    ))}
                  </select>
                </label>
                {chosen && (
                  <div className="mf-fields">
                    {(['subject', 'object'] as const).map((k) => {
                      const field = k === 'subject' ? 'subject_type' : 'object_type';
                      return (
                        <label key={k}>
                          {k === 'subject' ? '起点' : '终点'} · {triple[k]}
                          <select
                            value={mapping[field]}
                            onChange={(e) => {
                              setChecked(false);
                              setMessage('');
                              setMapping({ ...mapping, [field]: e.target.value });
                            }}
                          >
                            <option value="">请选择类型</option>
                            {(k === 'subject' ? chosen.source_types : chosen.target_types).map((v) => (
                              <option key={v}>{v}</option>
                            ))}
                          </select>
                        </label>
                      );
                    })}
                  </div>
                )}
                <button
                  className="mf-btn"
                  disabled={busy || !mapping.object_type || !mapping.subject_type}
                  onClick={() => act(checked ? 'publish' : 'check')}
                >
                  {checked ? '确认共享到租户图谱' : '只校验，暂不发布'}
                </button>
              </>
            ) : (
              <p className="mf-hint">
                当前本体不含匹配的关系或端点约束。请先在 BY_RAG 定义关系，再更新本体。
              </p>
            )}
          </>
        )}
        {error && (
          <p className="mf-error" role="alert">
            {error}
          </p>
        )}
        {message && (
          <p className="mf-good" role="status">
            {message}
          </p>
        )}
      </div>
    </details>
  );
}
