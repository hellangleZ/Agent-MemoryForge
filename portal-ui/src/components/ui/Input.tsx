'use client';

import {
  forwardRef,
  useId,
  type InputHTMLAttributes,
  type ReactNode,
  type SelectHTMLAttributes,
  type TextareaHTMLAttributes,
} from 'react';
import { cn } from '@/lib/utils';

export const inputClassName =
  'w-full rounded-lg border border-input bg-card px-3 text-sm text-text-primary shadow-sm transition-colors placeholder:text-text-muted focus:border-ring/60 focus:outline-none focus:ring-2 focus:ring-ring/15 disabled:cursor-not-allowed disabled:opacity-60';

interface FieldWrapperProps {
  label?: ReactNode;
  hint?: ReactNode;
  error?: string;
  required?: boolean;
  htmlFor?: string;
  className?: string;
}

function FieldWrapper({ label, hint, error, required, htmlFor, className, children }: FieldWrapperProps & { children: ReactNode }) {
  return (
    <div className={cn('space-y-1.5', className)}>
      {label && (
        <label htmlFor={htmlFor} className="block text-xs font-medium text-text-secondary sm:text-sm">
          {label}
          {required && <span className="ml-1 text-red-500">*</span>}
        </label>
      )}
      {children}
      {hint && !error && <p className="text-xs leading-5 text-text-muted">{hint}</p>}
      {error && <p className="text-xs text-red-600 dark:text-red-400">{error}</p>}
    </div>
  );
}

interface InputProps extends InputHTMLAttributes<HTMLInputElement> {
  label?: ReactNode;
  hint?: ReactNode;
  error?: string;
}

export const Input = forwardRef<HTMLInputElement, InputProps>(
  ({ className, label, hint, error, id, required, ...props }, ref) => {
    const generatedId = useId();
    const inputId = id || (label ? generatedId : undefined);
    return (
      <FieldWrapper label={label} hint={hint} error={error} required={required} htmlFor={inputId}>
        <input
          ref={ref}
          id={inputId}
          required={required}
          className={cn(inputClassName, 'h-9', error && 'border-red-400 focus:ring-red-500/15', className)}
          {...props}
        />
      </FieldWrapper>
    );
  }
);
Input.displayName = 'Input';

interface TextareaProps extends TextareaHTMLAttributes<HTMLTextAreaElement> {
  label?: ReactNode;
  hint?: ReactNode;
  error?: string;
}

export const Textarea = forwardRef<HTMLTextAreaElement, TextareaProps>(
  ({ className, label, hint, error, id, required, ...props }, ref) => {
    const generatedId = useId();
    const textareaId = id || (label ? generatedId : undefined);
    return (
      <FieldWrapper label={label} hint={hint} error={error} required={required} htmlFor={textareaId}>
        <textarea
          ref={ref}
          id={textareaId}
          required={required}
          className={cn(
            inputClassName,
            'min-h-[100px] resize-y py-2 leading-6',
            error && 'border-red-400 focus:ring-red-500/15',
            className
          )}
          {...props}
        />
      </FieldWrapper>
    );
  }
);
Textarea.displayName = 'Textarea';

interface SelectProps extends SelectHTMLAttributes<HTMLSelectElement> {
  label?: ReactNode;
  hint?: ReactNode;
  error?: string;
}

export const Select = forwardRef<HTMLSelectElement, SelectProps>(
  ({ className, label, hint, error, id, required, children, ...props }, ref) => {
    const generatedId = useId();
    const selectId = id || generatedId;
    return (
      <FieldWrapper label={label} hint={hint} error={error} required={required} htmlFor={selectId}>
        <select
          ref={ref}
          id={selectId}
          required={required}
          className={cn(inputClassName, 'h-9 pr-8', error && 'border-red-400')}
          {...props}
        >
          {children}
        </select>
      </FieldWrapper>
    );
  }
);
Select.displayName = 'Select';

export function Label({ children, className, htmlFor }: { children: ReactNode; className?: string; htmlFor?: string }) {
  return (
    <label htmlFor={htmlFor} className={cn('block text-xs font-medium text-text-secondary sm:text-sm', className)}>
      {children}
    </label>
  );
}
