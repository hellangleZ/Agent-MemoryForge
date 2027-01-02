'use client';

import { useEffect, useState } from 'react';
import { cn } from '@/lib/utils';
import { inputClassName } from './Input';

export type JsonEditorType = 'string' | 'number' | 'boolean' | 'json';

interface JsonValueEditorProps {
  value: unknown;
  onChange: (value: unknown) => void;
  type?: JsonEditorType;
  onTypeChange?: (type: JsonEditorType) => void;
  ariaLabel?: string;
  typeAriaLabel?: string;
  placeholder?: string;
}

export function inferEditorType(value: unknown): JsonEditorType {
  if (typeof value === 'number') return 'number';
  if (typeof value === 'boolean') return 'boolean';
  if (value !== null && typeof value === 'object') return 'json';
  return 'string';
}

export function stringifyForType(value: unknown, type: JsonEditorType): string {
  if (type === 'string') return value === null || value === undefined ? '' : String(value);
  if (type === 'number') return typeof value === 'number' ? String(value) : value === '' || value == null ? '' : String(value);
  if (type === 'boolean') return typeof value === 'boolean' ? String(value) : 'true';
  if (value === undefined) return '{}';
  try {
    return typeof value === 'string' ? value : JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

export function JsonValueEditor({
  value,
  onChange,
  type: controlledType,
  onTypeChange,
  ariaLabel = '偏好值 value',
  typeAriaLabel = '值类型',
  placeholder,
}: JsonValueEditorProps) {
  const [internalType, setInternalType] = useState<JsonEditorType>(() => controlledType || inferEditorType(value));
  const type = controlledType || internalType;
  const [text, setText] = useState<string>(() => stringifyForType(value, controlledType || inferEditorType(value)));
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const nextType = controlledType || internalType;
    setText(stringifyForType(value, nextType));
    setError(null);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [controlledType]);

  const handleTypeChange = (nextType: JsonEditorType) => {
    setInternalType(nextType);
    onTypeChange?.(nextType);
    setError(null);
    let nextValue: unknown;
    let nextText = '';
    if (nextType === 'string') {
      nextValue = typeof value === 'string' ? value : value === null || value === undefined ? '' : JSON.stringify(value);
      nextText = String(nextValue);
    } else if (nextType === 'number') {
      const n = Number(value);
      nextValue = value !== '' && value !== null && value !== undefined && Number.isFinite(n) ? n : 0;
      nextText = String(nextValue);
    } else if (nextType === 'boolean') {
      nextValue = value === true || value === 'true' ? true : value === false || value === 'false' ? false : true;
      nextText = String(nextValue);
    } else {
      nextValue = value !== null && typeof value === 'object' ? value : {};
      nextText = JSON.stringify(nextValue, null, 2);
    }
    setText(nextText);
    onChange(nextValue);
  };

  const handleText = (raw: string) => {
    setText(raw);
    if (type === 'string') {
      setError(null);
      onChange(raw);
      return;
    }
    if (type === 'number') {
      if (raw.trim() === '') {
        setError('请输入数字');
        return;
      }
      const n = Number(raw);
      if (!Number.isFinite(n)) {
        setError('无效的数字格式');
        return;
      }
      setError(null);
      onChange(n);
      return;
    }
    try {
      const parsed = JSON.parse(raw);
      setError(null);
      onChange(parsed);
    } catch (e) {
      setError(`JSON 格式错误: ${(e as Error).message}`);
    }
  };

  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label={typeAriaLabel}>
        {(
          [
            { id: 'string', label: '字符串 string' },
            { id: 'number', label: '数字 number' },
            { id: 'boolean', label: '布尔 boolean' },
            { id: 'json', label: 'JSON (数组/对象)' },
          ] as const
        ).map((opt) => (
          <button
            key={opt.id}
            type="button"
            aria-pressed={type === opt.id}
            onClick={() => handleTypeChange(opt.id)}
            className={cn(
              'rounded-md border px-2.5 py-1 text-xs font-medium transition-colors',
              type === opt.id
                ? 'border-primary bg-primary/10 text-primary dark:bg-primary/20'
                : 'border-border bg-card text-text-secondary hover:bg-muted'
            )}
          >
            {opt.label}
          </button>
        ))}
      </div>

      {type === 'boolean' ? (
        <select
          aria-label={ariaLabel}
          className={cn(inputClassName, 'h-9')}
          value={text === 'true' ? 'true' : 'false'}
          onChange={(e) => handleText(e.target.value)}
        >
          <option value="true">true</option>
          <option value="false">false</option>
        </select>
      ) : type === 'json' ? (
        <textarea
          aria-label={ariaLabel}
          rows={5}
          value={text}
          onChange={(e) => handleText(e.target.value)}
          placeholder={placeholder || '{"theme": "dark", "fontSize": 14}'}
          className={cn(inputClassName, 'resize-y py-2 font-mono text-xs leading-5')}
        />
      ) : (
        <input
          type={type === 'number' ? 'number' : 'text'}
          aria-label={ariaLabel}
          value={text}
          onChange={(e) => handleText(e.target.value)}
          placeholder={placeholder || (type === 'number' ? '例如 20' : '输入偏好值，例如 dark')}
          className={cn(inputClassName, 'h-9')}
        />
      )}
      {error && <p className="text-xs text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}
