import { useEffect, useState } from 'react';
import {
  ArrowRight,
  Check,
  ChevronRight,
  Code2,
  Copy,
  FlaskConical,
  LockKeyhole,
  RefreshCw,
  Users,
} from 'lucide-react';
import { getWorkspace } from '@/lib/api';
import { api, describeError, tiers, type Caps, type Selection, type Ask } from './client';

type DemoResult = { lin: Selection[]; chen: Selection[]; revised: Selection[] };
function Demo() {
  const [example, setExample] = useState<DemoResult>();
  const [step, setStep] = useState<keyof DemoResult>('lin');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const start = async () => {
    setBusy(true);
    setError('');
    try {
      setExample(await api<DemoResult>('demo'));
      setStep('lin');
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="mf-panel mf-stack">
      <div className="mf-between">
        <h3 className="mf-label">
          <FlaskConical size={18} className="text-primary" />
          试一次跨会话记忆
        </h3>
        <span className="mf-pill">隔离示例</span>
      </div>
      {!example ? (
        <>
          <div className="mf-stack">
            <p className="mf-note">
              临时空间里，小林交给 Agent 两条信息。试试看另一个会话和另一位同事分别能用到什么。
            </p>
            <div className="mf-example">
              <LockKeyhole />
              <div>
                <b>仅小林可用</b>
                <p>先给结论，再列依据。</p>
              </div>
            </div>
            <div className="mf-example">
              <Users />
              <div>
                <b>整个团队可用</b>
                <p>OrcaPay 的发布回滚窗口为 15 分钟。</p>
              </div>
            </div>
          </div>
          <button type="button" className="mf-btn main" disabled={busy} onClick={start}>
            {busy ? '正在写入临时空间…' : '运行隔离示例'}
            <ArrowRight />
          </button>
        </>
      ) : (
        <>
          <div className="mf-tabs">
            {(
              [
                ['lin', '小林 · 新会话'],
                ['chen', '同事 · 陈宇'],
                ['revised', '更正后'],
              ] as const
            ).map(([key, label]) => (
              <button key={key} type="button" aria-pressed={step === key} onClick={() => setStep(key)}>
                {label}
              </button>
            ))}
          </div>
          <div className="mf-bubble">OrcaPay 的回滚窗口是多久？</div>
          <div aria-live="polite" className="mf-stack">
            {example[step]
              .filter((s) => s.reason === 'included')
              .map((item) => (
                <div key={item.tier} className="mf-example">
                  {item.tier === 'preferences' ? <LockKeyhole /> : <Users />}
                  <div>
                    <b>{tiers[item.tier]}</b>
                    <p>{item.line?.replace(/^- (reply_style: )?/, '')}</p>
                  </div>
                </div>
              ))}
            <p className="mf-good">
              {step === 'lin'
                ? '换了会话，仍能读到小林的偏好和团队决定。'
                : step === 'chen'
                  ? '陈宇只能用团队决定，小林的偏好保持私有。'
                  : '同一个问题，新版 30 分钟生效。旧版不再参与当前回答。'}
            </p>
          </div>
          <button
            className="mf-btn"
            onClick={() => setStep(step === 'lin' ? 'chen' : step === 'chen' ? 'revised' : 'lin')}
          >
            {step === 'lin' ? '换同事试查' : step === 'chen' ? '查看更正为 30 分钟的结果' : '对比原结果'}
            <ChevronRight />
          </button>
        </>
      )}
      {error && (
        <p className="mf-error" role="alert">
          {error}
        </p>
      )}
      <p className="mf-note text-xs">使用本地临时存储，结束即清理。不会改动当前空间，也不计入真实调用。</p>
    </section>
  );
}

function sample(c: Caps, language: string) {
  const example = {
    tenant_id: c.tenant_id,
    workspace_id: getWorkspace(),
    actor_user_id: c.actor_user_id,
    actor_role: 'user',
  };
  const query = '发布摘要应该怎么写？';
  const event = 'first-style-01';
  const write = {
    tier: 'preferences',
    scope: 'user',
    content: '结论优先',
    data: { key: 'release_style', value: '结论优先' },
    idempotency_key: event,
  };
  if (language === 'Python')
    return [
      'import os',
      'from agent_memory_lib.client import MemoryClient',
      '',
      'amf = MemoryClient(',
      '    os.environ["AMF_URL"],',
      '    api_key=os.environ["AMF_SERVICE_KEY"],',
      ...Object.entries(example).map(([k, v]) => '    ' + k + '=' + JSON.stringify(v) + ','),
      ')',
      '',
      '# 用户确认后，保存一条个人偏好',
      'amf.memory_write(',
      '    tier="preferences", scope="user", content="结论优先",',
      '    data={"key":"release_style", "value":"结论优先"},',
      '    idempotency_key="' + event + '",',
      ')',
      '',
      '# 新会话中，在调用模型前取上下文',
      'ctx = amf.context(query="' + query + '",',
      '                  conversation_id="session-02")',
      'print(ctx["trace_id"], ctx["selections"])',
      'messages = ctx["messages"]',
      ...(c.documents ? ['passages = ctx.get("documents", {}).get("items", [])'] : []),
    ].join('\n');
  const request = (endpoint: string, payload: object) =>
    [
      'curl -sS "$AMF_URL/v1/memory/' + endpoint + '" ' + String.fromCharCode(92),
      '  -H "x-agent-memory-service-key: $AMF_SERVICE_KEY" ' + String.fromCharCode(92),
      '  -H "Content-Type: application/json" ' + String.fromCharCode(92),
      "  --data '" +
        JSON.stringify({ ...example, ...payload }, null, 2).replaceAll(
          "'",
          "'" + String.fromCharCode(92) + "''",
        ) +
        "'",
    ].join('\n');
  return (
    request('write', write) +
    '\n\n' +
    request('context', { query, conversation_id: 'session-02', source: 'auto' })
  );
}

type Props = {
  caps: Caps;
  connected: boolean;
  onRefresh: () => void;
  onTry: (a: Ask) => void;
  onLibrary: () => void;
};
export function Connect({ caps, connected, onRefresh, onTry, onLibrary }: Props) {
  const [language, setLanguage] = useState('Python');
  const [copy, setCopy] = useState('复制');
  const [checking, setChecking] = useState(false);
  const code = sample(caps, language);
  useEffect(() => {
    if (connected) return;
    const id = window.setInterval(() => {
      if (document.visibilityState === 'visible') onRefresh();
    }, 10000);
    return () => window.clearInterval(id);
  }, [connected, onRefresh]);
  return (
    <>
      <div className="mf-heading">
        <div>
          <h2>接入 Agent</h2>
          <p>回合结束后写入确认的信息。下一次提问时，取回适用的记忆。</p>
        </div>
        <div className="mf-row">
          <span className={'mf-pill ' + (connected ? 'ok' : '')}>
            <i />
            {connected ? '已收到上下文调用' : '等待首次调用'}
          </span>
          <button
            className="mf-btn icon"
            title="检查接入状态"
            onClick={() => {
              setChecking(true);
              onRefresh();
              setTimeout(() => setChecking(false), 650);
            }}
          >
            <RefreshCw className={checking ? 'animate-spin' : ''} />
          </button>
        </div>
      </div>
      <div className="mf-columns connect">
        <div className="mf-stack">
          <Demo />
          <section className="mf-panel mf-stack">
            <h3>当前工作空间</h3>
            <dl className="mf-kv">
              <dt>记忆存储</dt>
              <dd>
                {{ simple: 'AMF 本地存储', byrag: 'BY_RAG 记忆服务', upstream: '远程 AMF' }[caps.profile]}
              </dd>
              <dt>文档证据</dt>
              <dd>{caps.documents ? '已配置 BY_RAG' : '未启用'}</dd>
              {caps.publish_facts && (
                <>
                  <dt>发布事实</dt>
                  <dd>需通过租户本体校验</dd>
                </>
              )}
            </dl>
            <button className="mf-link" onClick={() => onLibrary()}>
              打开记忆库 <ArrowRight size={14} />
            </button>
            <button
              className="mf-link"
              onClick={() => onTry({ query: '发布摘要应该怎么写？', source: 'memory' })}
            >
              用当前账号试查 <ArrowRight size={14} />
            </button>
          </section>
        </div>
        <section className="mf-panel mf-stack">
          <h3 className="mf-label">
            <Code2 size={18} className="text-primary" />
            连接你的服务
          </h3>
          <p className="mf-note">
            在业务服务端设置 <code>AMF_URL</code> 和 <code>AMF_SERVICE_KEY</code>
            。以下示例使用当前账号和空间，会写入偏好 <code>release_style</code>
            。接入真实业务时，用已验证的用户 ID 和每个事件唯一的幂等键。
          </p>
          <div className="mf-between">
            <div className="mf-tabs compact">
              {['Python', 'cURL'].map((v) => (
                <button key={v} aria-pressed={language === v} onClick={() => setLanguage(v)}>
                  {v}
                </button>
              ))}
            </div>
            <button
              className="mf-link"
              onClick={async () => {
                try {
                  await navigator.clipboard.writeText(code);
                  setCopy('已复制');
                } catch {
                  setCopy('请手动复制');
                }
                setTimeout(() => setCopy('复制'), 2000);
              }}
            >
              {copy === '已复制' ? <Check size={14} /> : <Copy size={14} />}
              {copy}
            </button>
          </div>
          <pre className="mf-code">{code}</pre>
          <details>
            <summary>如何记录模型实际收到的记忆？</summary>
            <p>
              模型调用成功后，向 <code>/v1/memory/receipt</code> 提交相同身份、<code>trace_id</code>{' '}
              和实际发送的 <code>sent_entry_ids</code>
              。服务只接受本次已组装的版本。调用方未上报的内容会保留“未报告”标记。
            </p>
          </details>
          <details>
            <summary>回合结束时，哪些内容可以自动提取？</summary>
            <p>
              对用户允许保留的一句话调用 <code>/v1/memory/observe</code>，传入 <code>event_id</code>、
              <code>text</code>、<code>author=&quot;user&quot;</code> 和 <code>consent=true</code>
              。个人候选可在记忆库中确认或丢弃。团队共享需另行确认。
            </p>
          </details>
        </section>
      </div>
    </>
  );
}
