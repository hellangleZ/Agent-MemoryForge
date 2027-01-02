import { useRef, useState } from 'react';
import { ArrowRight, CalendarClock, Check, X } from 'lucide-react';
import { api, describeError, excerpt, tiers, type Entry, type Tier } from './client';

interface Props {
  entry?: Entry;
  onCancel: () => void;
  onSaved: (id: string, note: string) => void;
}
export function Editor({ entry, onCancel, onSaved }: Props) {
  const [tier, setTier] = useState<Tier>(entry?.tier || 'preferences');
  const [text, setText] = useState(entry ? excerpt(entry) : '');
  const [key, setKey] = useState(entry?.data.key || '');
  const [slot, setSlot] = useState(entry?.metadata.fact_key || '');
  const [category, setCategory] = useState(entry?.data.category || 'decision');
  const [when, setWhen] = useState('now');
  const [start, setStart] = useState('');
  const [share, setShare] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [relation, setRelation] = useState(
    entry?.data.relationship || { subject: '', relation: '', object: '' },
  );
  const [event, setEvent] = useState('');
  const request = useRef({ body: '', id: '' });
  async function submit(e: React.FormEvent) {
    e.preventDefault();
    setError('');
    setBusy(true);
    try {
      const value = text.trim();
      if (!value) throw new Error('请填写记忆内容。');
      const body: Record<string, unknown> = {
        tier,
        scope: tier === 'preferences' ? 'user' : tier === 'semantic' ? 'project' : 'conversation',
        content: value,
      };
      const data: Record<string, unknown> = { source: 'manual' };
      if (tier === 'semantic') {
        if (!share) throw new Error('请先确认团队共享范围。');
        data.category = category;
        data.text = value;
        if (slot.trim()) body.fact_key = slot.trim();
        if (Object.values(relation).some((s) => s.trim())) {
          if (!Object.values(relation).every((s) => s.trim()))
            throw new Error('请同时填写关系的起点、关系名与终点。');
          data.relationship = relation;
        }
      } else if (tier === 'preferences') {
        data.key = key.trim();
        if (!data.key) throw new Error('请填写偏好名称。');
        const typed = entry && typeof entry.data.value !== 'string';
        if (typed)
          try {
            data.value = JSON.parse(value);
          } catch {
            throw new Error('此偏好保存的是结构化数据，请输入有效 JSON。');
          }
        else data.value = value;
        if (entry) {
          body.expected_revision_id = entry.metadata.revision_id || entry.entry_id;
          if (entry.metadata.user_id) body.user_id = entry.metadata.user_id;
        }
      } else if (entry) {
        Object.assign(data, { ...entry.data, summary: value, source: 'manual' });
        delete data.entry_id;
        delete data.created_at;
        delete data.recorded_at;
        delete data.supersedes;
        body.conversation_id = entry.data.conversation_id;
        body.user_id = entry.metadata.user_id;
      }
      if (when === 'scheduled') {
        if (!start || new Date(start).getTime() <= Date.now()) throw new Error('请选择将来的生效时间。');
        data.valid_from = new Date(start).toISOString();
      }
      if (entry?.metadata.valid_until) data.valid_until = entry.metadata.valid_until;
      if (entry?.metadata.expires_at) data.expires_at = entry.metadata.expires_at;
      if (entry && tier !== 'preferences') body.expected_entry_id = entry.entry_id;
      if (event.trim()) body.source_event_id = event.trim();
      body.data = data;
      const signature = JSON.stringify(body);
      if (request.current.body !== signature)
        request.current = {
          body: signature,
          id: Array.from(crypto.getRandomValues(new Uint32Array(4))).join('-'),
        };
      const written = await api<{ entry_id: string; summary_review?: unknown[]; graph_cleanup?: string }>(
        'write',
        { ...body, idempotency_key: request.current.id },
      );
      const notes = [
        when === 'scheduled' ? '新版本已安排，生效前仍使用原版。' : '已写入。',
        written.summary_review?.length ? '有关联摘要待核对。' : '',
        written.graph_cleanup ? '图谱撤回待重试。' : '',
      ];
      onSaved(written.entry_id, notes.join(''));
    } catch (err) {
      setError(describeError(err));
    } finally {
      setBusy(false);
    }
  }
  return (
    <form className="mf-panel mf-stack" onSubmit={submit}>
      <div className="mf-between">
        <h3>{entry ? '更正记忆' : '新建记忆'}</h3>
        <button type="button" className="mf-btn icon" aria-label="取消编辑" onClick={onCancel}>
          <X />
        </button>
      </div>
      {entry ? (
        <div className="mf-hint">
          原版本 · <code>{entry.entry_id.slice(0, 10)}</code>
          <p>{excerpt(entry)}</p>
        </div>
      ) : (
        <div className="mf-tabs">
          {(['preferences', 'semantic'] as const).map((k) => (
            <button key={k} type="button" aria-pressed={k === tier} onClick={() => setTier(k)}>
              {tiers[k]}
            </button>
          ))}
        </div>
      )}
      {tier === 'preferences' && (
        <label>
          偏好名称
          <input
            required
            value={key}
            disabled={!!entry}
            onChange={(e) => setKey(e.target.value)}
            placeholder="例如 reply_style"
          />
          <small>同一用户的同名偏好会更新，其他用户看不到这条偏好。</small>
        </label>
      )}
      {tier === 'semantic' && (
        <div className="mf-fields">
          <label>
            类别
            <select value={category} onChange={(e) => setCategory(e.target.value)}>
              {Object.entries({ decision: '决定', fact: '事实', constraint: '限制', contract: '约定' }).map(
                ([v, l]) => (
                  <option value={v} key={v}>
                    {l}
                  </option>
                ),
              )}
            </select>
          </label>
          <label>
            单值事项标识 · 可选
            <input
              value={slot}
              disabled={!!entry?.metadata.fact_key}
              placeholder="例如 orders.rollback"
              onChange={(e) => setSlot(e.target.value)}
            />
          </label>
        </div>
      )}
      <label>
        {entry ? '更正后的内容' : '内容'}
        <textarea
          required
          rows={4}
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder={
            tier === 'preferences' ? '例如先给结论，再列依据。' : '例如订单服务的回滚窗口为 15 分钟。'
          }
        />
      </label>
      {tier === 'semantic' && (
        <details open={!!entry?.data.relationship}>
          <summary>结构化关系 · 可选</summary>
          <p className="mf-note">保存为共享记忆。发布到图谱需要另行校验与确认。</p>
          <div className="mf-query triple mt-3">
            {(['subject', 'relation', 'object'] as const).map((k, i) => (
              <label key={k}>
                {['起点', '关系', '终点'][i]}
                <input
                  placeholder={['orders', 'deployed_in', 'east'][i]}
                  value={relation[k]}
                  onChange={(e) => setRelation({ ...relation, [k]: e.target.value })}
                />
              </label>
            ))}
          </div>
        </details>
      )}
      <label>
        来源事件 ID · 可选
        <input
          value={event}
          onChange={(e) => setEvent(e.target.value)}
          placeholder="会话、工单或会议中的唯一事件标识"
        />
      </label>
      <div className="mf-row">
        <button
          type="button"
          className={'mf-btn ' + (when === 'now' ? 'picked' : '')}
          onClick={() => setWhen('now')}
        >
          <Check />
          立即生效
        </button>
        <button
          type="button"
          className={'mf-btn ' + (when === 'scheduled' ? 'picked' : '')}
          onClick={() => setWhen('scheduled')}
        >
          <CalendarClock />
          定时生效
        </button>
      </div>
      {when === 'scheduled' && (
        <label>
          生效时间 · 本地时区
          <input type="datetime-local" required value={start} onChange={(e) => setStart(e.target.value)} />
        </label>
      )}
      {tier === 'semantic' && (
        <label className="mf-check">
          <input type="checkbox" checked={share} required onChange={(e) => setShare(e.target.checked)} />
          确认这条内容可在当前工作空间共享
        </label>
      )}
      {error && (
        <p className="mf-error" role="alert">
          {error}
        </p>
      )}
      <div className="mf-row">
        <button className="mf-btn main" disabled={busy}>
          {busy ? '写入中…' : entry ? '保存更正' : '写入记忆'}
          <ArrowRight />
        </button>
        <button className="mf-btn" type="button" onClick={onCancel}>
          取消
        </button>
      </div>
    </form>
  );
}
