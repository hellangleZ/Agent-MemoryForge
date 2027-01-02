'use client';
import { Fragment, useEffect, useState, type ReactNode } from 'react';
import { getWorkspace } from '@/lib/api';

// Reset drafts, histories, previews and pending responses together, even across browser tabs.
export function WorkspaceBoundary({ children }: { children: ReactNode }) {
  const [session, setSession] = useState(0);
  useEffect(() => {
    let current = getWorkspace();
    const reset = () => {
      const next = getWorkspace();
      if (next !== current) {
        current = next;
        setSession((key) => key + 1);
      }
    };
    window.addEventListener('portal:workspace-change', reset);
    window.addEventListener('storage', reset);
    return () => {
      window.removeEventListener('portal:workspace-change', reset);
      window.removeEventListener('storage', reset);
    };
  }, []);
  return <Fragment key={session}>{children}</Fragment>;
}
