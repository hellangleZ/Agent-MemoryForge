import Link from 'next/link';

export function Brand({ href = '/', onClick }: { href?: string; onClick?: () => void }) {
  return (
    <Link
      href={href}
      onClick={onClick}
      className="inline-flex items-center gap-2.5 text-[17px] font-semibold tracking-[-.035em] text-text-primary"
    >
      <svg aria-hidden="true" width="32" height="32" viewBox="0 0 32 32" fill="none">
        <rect width="32" height="32" rx="9" fill="#5546dc" />
        <path d="m6 13 10-6 10 6-10 6z" fill="white" />
        <path d="m6 17 10 6 10-6M6 21l10 6 10-6" stroke="white" strokeWidth="1.65" strokeLinejoin="round" />
      </svg>
      MemoryForge
    </Link>
  );
}
