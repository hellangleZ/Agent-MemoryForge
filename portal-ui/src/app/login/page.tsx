'use client';

import { useEffect, useState } from 'react';
import { useRouter } from 'next/navigation';
import { ArrowRight, LockKeyhole } from 'lucide-react';
import { Brand } from '@/components/console/Brand';
import { ThemeToggleButton } from '@/components/layout/ThemeToggleButton';
import { clearToken, getMe, hasToken, isAuthError, login, logout, parseApiError } from '@/lib/api';

export default function Login() {
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(false);
  const router = useRouter();
  const [account, setAccount] = useState('');
  useEffect(() => {
    if (!hasToken()) return;
    let live = true;
    getMe()
      .then((user) => {
        if (live) setAccount(user.id);
      })
      .catch((error) => {
        if (live && isAuthError(error)) clearToken();
      });
    return () => {
      live = false;
    };
  }, []);
  async function signIn(event: React.FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    setLoading(true);
    setError('');
    try {
      await login(String(form.get('username')).trim(), String(form.get('password')));
      const user = await getMe();
      const next = new URLSearchParams(window.location.search).get('next') || '';
      const admin =
        user.role === 'admin' && /^\/admin\/[\w/-]+$/.test(next) && !next.startsWith('/admin/login');
      router.replace(admin ? next : '/workspace');
    } catch (e) {
      const status = parseApiError(e).status;
      setError(
        status === 401 || status === 400
          ? '账号或密码不正确，请重试。'
          : '登录失败，请检查服务状态和账号权限。',
      );
      setLoading(false);
    }
  }
  return (
    <main className="mf mf-public">
      <header className="mf-top">
        <Brand />
        <ThemeToggleButton />
      </header>
      <div className="mf-login">
        {account ? (
          <section className="mf-panel mf-stack">
            <h1>已登录</h1>
            <p className="mf-note">当前账号 · {account}</p>
            <button className="mf-btn main" onClick={() => router.replace('/workspace')}>
              进入记忆控制台
              <ArrowRight />
            </button>
            <button
              className="mf-link"
              onClick={async () => {
                try {
                  await logout();
                  setAccount('');
                } catch {
                  setError('退出失败，请重试。');
                }
              }}
            >
              退出并切换账号
            </button>
            {error && (
              <p role="alert" className="mf-error">
                {error}
              </p>
            )}
          </section>
        ) : (
          <form className="mf-panel mf-stack" onSubmit={signIn}>
            <LockKeyhole className="text-primary" size={25} />
            <div>
              <h1>登录记忆控制台</h1>
              <p className="mf-note">登录后按账号权限查看当前工作空间。</p>
            </div>
            <label>
              账号
              <input
                id="username"
                autoFocus
                name="username"
                autoComplete="username"
                required
                placeholder="用户名"
              />
            </label>
            <label>
              密码
              <input
                id="password"
                name="password"
                autoComplete="current-password"
                type="password"
                required
                placeholder="输入密码"
              />
            </label>
            {error && (
              <p role="alert" className="mf-error">
                {error}
              </p>
            )}
            <button type="submit" className="mf-btn main" disabled={loading}>
              {loading ? '登录中…' : '登录'}
              <ArrowRight />
            </button>
            <p className="mf-note text-center">需要账号时，请联系团队管理员。</p>
          </form>
        )}
      </div>
    </main>
  );
}
