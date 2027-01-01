'use client';

import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { AlertTriangle, CheckCircle2, Info, X, XCircle } from 'lucide-react';
import { cn } from '@/lib/utils';

type ToastType = 'success' | 'error' | 'warning' | 'info';

interface ToastItem {
  id: string;
  message: string;
  type: ToastType;
}

interface ToastContextValue {
  toasts: ToastItem[];
  addToast: (message: string, type?: ToastType) => void;
  removeToast: (id: string) => void;
}

// Module-level store so toasts work regardless of whether a component sits above or below ToastProvider.
let globalToasts: ToastItem[] = [];
let counter = 0;
const listeners = new Set<() => void>();

function emit() {
  for (const listener of listeners) listener();
}

function removeGlobalToast(id: string) {
  globalToasts = globalToasts.filter((t) => t.id !== id);
  emit();
}

function addGlobalToast(message: string, type: ToastType = 'info') {
  counter += 1;
  const id = `toast-${Date.now()}-${counter}`;
  globalToasts = [...globalToasts.slice(-4), { id, message, type }];
  emit();
  if (typeof window !== 'undefined') {
    const ttl = type === 'error' ? 6500 : 4500;
    window.setTimeout(() => removeGlobalToast(id), ttl);
  }
}

const globalApi: ToastContextValue = {
  toasts: [],
  addToast: addGlobalToast,
  removeToast: removeGlobalToast,
};

const ToastContext = createContext<ToastContextValue>(globalApi);

export function useToast() {
  return useContext(ToastContext);
}

const toastStyles: Record<ToastType, { wrapper: string; icon: typeof Info }> = {
  success: {
    wrapper:
      'border-emerald-200 bg-emerald-50 text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-950/95 dark:text-emerald-100',
    icon: CheckCircle2,
  },
  error: {
    wrapper: 'border-red-200 bg-red-50 text-red-900 dark:border-red-500/30 dark:bg-red-500/10 dark:text-red-100',
    icon: XCircle,
  },
  warning: {
    wrapper:
      'border-amber-200 bg-amber-50 text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-100',
    icon: AlertTriangle,
  },
  info: {
    wrapper: 'border-border bg-card text-text-primary',
    icon: Info,
  },
};

export function ToastViewport({ toasts, onDismiss }: { toasts: ToastItem[]; onDismiss: (id: string) => void }) {
  return (
    <div
      aria-live="polite"
      className="pointer-events-none fixed bottom-4 right-4 z-[100] flex w-[min(420px,calc(100vw-32px))] flex-col gap-2"
    >
      {toasts.map((toast) => {
        const style = toastStyles[toast.type];
        const Icon = style.icon;
        return (
          <div
            key={toast.id}
            role={toast.type === 'error' ? 'alert' : 'status'}
            className={cn(
              'pointer-events-auto flex items-start gap-2.5 rounded-xl border px-3.5 py-3 shadow-lg backdrop-blur transition-all',
              style.wrapper
            )}
          >
            <Icon className="mt-0.5 h-4 w-4 shrink-0" />
            <span className="min-w-0 flex-1 break-words text-sm leading-5">{toast.message}</span>
            <button
              type="button"
              aria-label="关闭提示"
              onClick={() => onDismiss(toast.id)}
              className="rounded p-0.5 opacity-70 transition-opacity hover:opacity-100"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        );
      })}
    </div>
  );
}

export function ToastProvider({ children }: { children: ReactNode }) {
  const [toasts, setToasts] = useState<ToastItem[]>(globalToasts);
  const mountedRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    const sync = () => setToasts(globalToasts);
    listeners.add(sync);
    sync();
    return () => {
      listeners.delete(sync);
      mountedRef.current = false;
    };
  }, []);

  const removeToast = useCallback((id: string) => removeGlobalToast(id), []);
  const value = useMemo<ToastContextValue>(
    () => ({ toasts, addToast: addGlobalToast, removeToast }),
    [toasts, removeToast]
  );

  return (
    <ToastContext.Provider value={value}>
      {children}
      <ToastViewport toasts={toasts} onDismiss={removeToast} />
    </ToastContext.Provider>
  );
}
