'use client';

import { useState } from 'react';
import { Check, ChevronDown, ChevronRight, Copy } from 'lucide-react';
import { cn } from '@/lib/utils';

interface JsonViewProps {
  data: unknown;
  defaultExpanded?: boolean;
  maxDepth?: number;
  maxHeight?: string;
  label?: string;
  className?: string;
}

function PrimitiveValue({ value }: { value: unknown }) {
  if (value === null || value === undefined) return <span className="text-text-muted italic">null</span>;
  if (typeof value === 'boolean') return <span className="text-amber-700 dark:text-amber-300">{String(value)}</span>;
  if (typeof value === 'number') return <span className="text-emerald-700 dark:text-emerald-300">{String(value)}</span>;
  return <span className="text-emerald-800 dark:text-emerald-200">&quot;{String(value)}&quot;</span>;
}

function JsonNode({ label: keyLabel, value, depth, defaultExpanded, maxDepth }: {
  label?: string;
  value: unknown;
  depth: number;
  defaultExpanded: boolean;
  maxDepth: number;
}) {
  const [open, setOpen] = useState(defaultExpanded && depth < maxDepth);
  const isObj = value !== null && typeof value === 'object';
  const entries = isObj
    ? Array.isArray(value)
      ? value.map((v, i) => [String(i), v] as const)
      : Object.entries(value as Record<string, unknown>)
    : [];

  if (!isObj) {
    return (
      <div className="flex flex-wrap items-start gap-1.5 pl-4 leading-6">
        {keyLabel !== undefined && (
          <span className="text-indigo-700 dark:text-indigo-300">&quot;{keyLabel}&quot;: </span>
        )}
        <PrimitiveValue value={value} />
      </div>
    );
  }

  const isArr = Array.isArray(value);
  const preview = isArr ? `Array(${entries.length})` : `{${entries.length} keys}`;

  return (
    <div className="leading-6">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="inline-flex max-w-full items-center gap-1 rounded px-1 text-left hover:bg-muted/70"
      >
        {open ? <ChevronDown className="h-3 w-3 shrink-0 text-text-muted" /> : <ChevronRight className="h-3 w-3 shrink-0 text-text-muted" />}
        {keyLabel !== undefined && (
          <span className="mr-1 text-indigo-700 dark:text-indigo-300">&quot;{keyLabel}&quot;:</span>
        )}
        <span className="font-mono text-xs text-text-muted">{open ? (isArr ? '[' : '{') : `${preview} ${isArr ? ']' : '}'}`}</span>
      </button>
      {open && (
        <div className="ml-3 border-l border-border/70 pl-2">
          {entries.length === 0 ? (
            <div className="pl-4 text-xs text-text-muted">{isArr ? '[]' : '{}'}</div>
          ) : (
            entries.map(([k, v]) => (
              <JsonNode
                key={k}
                label={k}
                value={v}
                depth={depth + 1}
                defaultExpanded={defaultExpanded}
                maxDepth={maxDepth}
              />
            ))
          )}
        </div>
      )}
      {open && <div className="pl-2 font-mono text-xs text-text-muted">{isArr ? ']' : '}'}</div>}
    </div>
  );
}

export function JsonView({
  data,
  defaultExpanded = false,
  maxDepth = 3,
  maxHeight = '20rem',
  label,
  className,
}: JsonViewProps) {
  const [mode, setMode] = useState<'tree' | 'raw'>('tree');
  const [copied, setCopied] = useState(false);
  const raw = (() => {
    try {
      return JSON.stringify(data, null, 2);
    } catch {
      return String(data);
    }
  })();

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(raw);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {
      // Clipboard may be unavailable in non-secure contexts.
    }
  };

  return (
    <div className={cn('overflow-hidden rounded-lg border bg-muted/30', className)}>
      <div className="flex items-center justify-between border-b bg-muted/50 px-3 py-1.5">
        <span className="font-mono text-[11px] font-medium text-text-muted">{label || 'JSON'}</span>
        <div className="flex items-center gap-1">
          <button
            type="button"
            onClick={() => setMode(mode === 'tree' ? 'raw' : 'tree')}
            className="rounded px-2 py-0.5 text-[11px] font-medium text-text-secondary hover:bg-muted hover:text-text-primary"
          >
            {mode === 'tree' ? '原始文本' : '树形视图'}
          </button>
          <button
            type="button"
            onClick={handleCopy}
            aria-label="复制 JSON"
            className="rounded p-1 text-text-muted hover:bg-muted hover:text-text-primary"
          >
            {copied ? <Check className="h-3.5 w-3.5 text-emerald-600" /> : <Copy className="h-3.5 w-3.5" />}
          </button>
        </div>
      </div>
      {mode === 'tree' ? (
        <div className="overflow-auto p-2.5 font-mono text-xs" style={{ maxHeight }}>
          <JsonNode value={data} depth={0} defaultExpanded={defaultExpanded} maxDepth={maxDepth} />
        </div>
      ) : (
        <pre className="overflow-auto p-3 font-mono text-xs leading-5 text-text-secondary" style={{ maxHeight }}>
          {raw}
        </pre>
      )}
    </div>
  );
}
