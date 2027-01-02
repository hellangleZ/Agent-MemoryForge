'use client';
import { useEffect, useState } from 'react';
import { useRouter } from 'next/navigation';
import Link from 'next/link';
import {
  ArrowRight,
  ArrowRightLeft,
  Check,
  CornerDownRight,
  FileSearch2,
  History,
  Library,
  LockKeyhole,
  Users,
} from 'lucide-react';
import { Brand } from '@/components/console/Brand';
import { ThemeToggleButton } from '@/components/layout/ThemeToggleButton';
import { clearToken, getMe, isAuthError, setToken } from '@/lib/api';

export default function Home() {
  const router = useRouter();
  const [team, setTeam] = useState(false);
  const [edited, setEdited] = useState(false);
  useEffect(() => {
    let live = true;
    getMe()
      .then(() => {
        if (live) {
          setToken('1');
          router.replace('/workspace');
        }
      })
      .catch((error) => {
        if (isAuthError(error)) clearToken();
      });
    return () => {
      live = false;
    };
  }, [router]);
  return (
    <main className="mf mf-public">
      <header className="mf-top">
        <Brand />
        <div className="mf-row">
          <ThemeToggleButton />
          <Link className="mf-btn" href="/login">
            登录 <ArrowRight />
          </Link>
        </div>
      </header>
      <section className="mf-hero">
        <div className="mf-hero-copy">
          <p className="mf-kicker">
            <span className="mf-dot" /> Agent-MemoryForge
          </p>
          <h1>
            换个会话，
            <br />
            你的 Agent <em>还记得。</em>
          </h1>
          <p>为已有的 Agent 保存个人偏好与团队决定。回答有偏差时，查清用到了哪条记忆，改完再试一次。</p>
          <div className="mf-row">
            <Link href="/login" className="mf-btn main">
              进入控制台 <ArrowRight />
            </Link>
            <a href="#integration" className="mf-btn bare">
              查看接入方式
            </a>
          </div>
        </div>
        <section aria-label="交互示例" className="mf-panel mf-sample">
          <div className="mf-between">
            <span className="mf-label">
              <History size={16} />
              跨会话示例
            </span>
            <span className="mf-note">浏览器内演示 · 不写入</span>
          </div>
          <div className="mf-tabs" aria-label="切换示例用户">
            {['小林 · 新会话', '同事 · 陈宇'].map((s, i) => (
              <button type="button" key={s} aria-pressed={team === !!i} onClick={() => setTeam(!!i)}>
                {s}
              </button>
            ))}
          </div>
          <div className="mf-bubble">支付服务的回滚窗口是多久？</div>
          <div className="mf-label">
            <CornerDownRight size={16} /> 可用记忆
          </div>
          <div aria-live="polite">
            <div className="mf-sample-item">
              <LockKeyhole size={17} />
              <div>
                <b>个人偏好</b>
                <p>{team ? '小林的偏好对同事不可见' : '先给结论，再列依据。'}</p>
              </div>
              {team ? (
                <span className="mf-note">已隔离</span>
              ) : (
                <Check className="text-emerald-600" size={17} />
              )}
            </div>
            <div className="mf-sample-item">
              <Users size={17} />
              <div>
                <b>团队决定</b>
                <p>
                  回滚窗口为 {edited && <del>15</del>} <strong>{edited ? '30' : '15'} 分钟</strong>。
                </p>
              </div>
              <button className="mf-link" onClick={() => setEdited(!edited)}>
                {edited ? '重置' : '改为 30 分钟'}
              </button>
            </div>
          </div>
          <div className="mf-between">
            <span className="mf-pill ok">{team ? 1 : 2} 条可用</span>
            <button className="mf-link" onClick={() => setTeam(!team)}>
              <ArrowRightLeft size={14} />
              换人试试
            </button>
          </div>
        </section>
      </section>
      <section className="mf-intro" id="integration">
        <div>
          <Library size={20} />
          <h2>回合结束，写入确认的信息</h2>
          <p>只交回允许记住的内容。偏好按人隔离，团队决定在工作空间共享。</p>
          <code>POST /v1/memory/write</code>
        </div>
        <div>
          <History size={20} />
          <h2>下一次提问，取回有效记忆</h2>
          <p>一次调用获得当前适用的内容、版本和选择原因。保留你的模型和工具。</p>
          <code>POST /v1/memory/context</code>
        </div>
        <div>
          <FileSearch2 size={20} />
          <h2>需要核对原文时，再接文档</h2>
          <p>AMF 可以独立运行。连上 BY_RAG 后，还可返回手册和合同中的可引用原文。</p>
          <Link className="mf-link" href="/login">
            查看工作空间示例 <ArrowRight size={14} />
          </Link>
        </div>
      </section>
    </main>
  );
}
