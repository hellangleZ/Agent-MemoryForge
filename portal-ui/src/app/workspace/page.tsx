'use client';

import { Suspense, useCallback, useEffect, useState } from 'react';
import { useRouter, useSearchParams } from 'next/navigation';
import { CircleAlert, RefreshCw } from 'lucide-react';
import { AppShell } from '@/components/layout/AppShell';
import { clearToken, getMe, isAuthError } from '@/lib/api';
import { api, describeError, type Ask, type Caps, type Trace } from '@/components/console/client';
import { Calls } from '@/components/console/Calls';
import { Library } from '@/components/console/Library';
import { Connect } from '@/components/console/Connect';

function Console() {
  const router = useRouter();
  const params = useSearchParams();
  const view = params.get('view');
  const [admin, setAdmin] = useState(false);
  const [caps, setCaps] = useState<Caps>();
  const [traces, setTraces] = useState<Trace[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState('');
  const [team, setTeam] = useState(false);
  const [entry, setEntry] = useState<string>();
  const [current, setCurrent] = useState<Trace>();
  const [before, setBefore] = useState<Trace>();
  const [busy, setBusy] = useState(false);
  const [draft, setDraft] = useState<Ask>({ query: '', source: 'auto', max_chars: 6000 });
  const [refresh, setRefresh] = useState(0);
  const reload = useCallback(() => setRefresh((n) => n + 1), []);
  const go = useCallback((next: string, replace = false) => {
    const url = '/workspace?view=' + next;
    if (replace) window.history.replaceState(null, '', url);
    else window.history.pushState(null, '', url);
  }, []);
  useEffect(() => {
    let alive = true;
    setError('');
    async function load() {
      try {
        const user = await getMe();
        if (!alive) return;
        setAdmin(user.role === 'admin');
        const [cap, log] = await Promise.all([
          api<Caps>('capabilities'),
          api<{ items: Trace[] }>('traces', { team }),
        ]);
        if (!alive) return;
        setCaps(cap);
        setTraces(log.items);
        setLoaded(true);
      } catch (e) {
        if (!alive) return;
        if (isAuthError(e)) {
          clearToken();
          router.replace('/login');
          return;
        }
        setError(describeError(e));
      }
    }
    void load();
    return () => {
      alive = false;
    };
  }, [refresh, team, router]);
  const connected = traces.some((t) => t.delivery !== 'preview' && t.state !== 'degraded');
  useEffect(() => {
    if (loaded && !['library', 'calls', 'connect'].includes(view || ''))
      go(connected ? 'calls' : 'connect', true);
  }, [loaded, view, connected, go]);
  const select = (trace: Trace) => {
    setCurrent(trace);
    setBefore(undefined);
    setDraft({ source: 'auto', max_chars: 6000, query: '', ...trace.request });
  };
  const preview = async (request: Ask, compare?: Trace) => {
    go('calls');
    setDraft(request);
    if (!request.query?.trim()) {
      setError('原调用未保存问题。请重新输入，再用当前版本试查。');
      return;
    }
    setBusy(true);
    setError('');
    try {
      const result = await api<Trace>('context', { ...request, preview: true });
      const trial = {
        ...result,
        request,
        delivery: 'preview' as const,
        actor: caps?.actor_user_id || '',
        created_at: new Date().toISOString(),
        passages: result.documents?.items,
        document_reason: result.documents?.reason,
      };
      setBefore(compare);
      setCurrent(trial);
      setTraces((rows) => [trial, ...rows.filter((t) => t.trace_id !== trial.trace_id)]);
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  const [origin, setOrigin] = useState<Trace>();
  useEffect(() => {
    if (view !== 'library') setOrigin(undefined);
  }, [view]);
  const open = (id?: string, from?: Trace) => {
    setOrigin(from);
    setEntry(id);
    go('library');
  };
  const focus = current || traces[0];
  return (
    <AppShell variant={admin ? 'admin' : 'customer'} title="记忆控制台">
      <div className="mf">
        {error && (
          <div className="mf-error mf-row mb-4" role="alert">
            <CircleAlert size={16} />
            {error}
            <button className="mf-link" onClick={reload}>
              <RefreshCw size={14} />
              刷新
            </button>
          </div>
        )}
        {!caps && !error && (
          <div className="mf-empty" role="status">
            读取工作空间…
          </div>
        )}
        {caps && view === 'connect' && (
          <Connect caps={caps} connected={connected} onRefresh={reload} onTry={preview} onLibrary={open} />
        )}
        {caps && view === 'calls' && (
          <Calls
            caps={caps}
            draft={draft}
            onDraft={setDraft}
            onTry={preview}
            traces={traces}
            current={focus}
            before={before}
            select={select}
            busy={busy}
            onOpen={open}
            onRefresh={reload}
            team={team}
            onTeam={(on) => {
              setCurrent(undefined);
              setBefore(undefined);
              setTraces([]);
              setTeam(on);
            }}
          />
        )}
        {caps && view === 'library' && (
          <Library
            caps={caps}
            entryId={entry}
            onSelect={setEntry}
            onTest={(query) =>
              void preview(
                origin?.request?.query && origin.actor === caps.actor_user_id
                  ? origin.request
                  : { query, source: 'memory' },
                origin?.actor === caps.actor_user_id ? origin : undefined,
              )
            }
            original={origin?.actor === caps.actor_user_id ? origin : undefined}
            onRemoved={() => {
              setOrigin(undefined);
              setBefore(undefined);
              setCurrent(undefined);
              setTraces([]);
              setDraft({ query: '', source: 'auto', max_chars: 6000 });
              reload();
            }}
          />
        )}
      </div>
    </AppShell>
  );
}
export default function Workspace() {
  return (
    <Suspense>
      <Console />
    </Suspense>
  );
}
