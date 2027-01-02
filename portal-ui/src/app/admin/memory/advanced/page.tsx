'use client';

import { Suspense, useCallback, useEffect, useState } from 'react';
import { useSearchParams } from 'next/navigation';
import { BrainCircuit, FlaskConical, History, PlusSquare, Search } from 'lucide-react';
import { AppShell, PageHeader } from '@/components/layout/AppShell';
import { Tabs, type TabItem } from '@/components/ui/Tabs';
import { getMe } from '@/lib/api';
import { MemoryOverviewSearch } from '@/components/memory/MemoryOverviewSearch';
import { StmBrowser } from '@/components/memory/StmBrowser';
import { WriteMemoryPanel } from '@/components/memory/WriteMemoryPanel';
import { ContextPreviewPanel } from '@/components/memory/ContextPreviewPanel';

type MemoryTab = 'browse' | 'stm' | 'write' | 'context';

const VALID_TABS: MemoryTab[] = ['browse', 'stm', 'write', 'context'];

function isMemoryTab(value: string | null): value is MemoryTab {
  return value !== null && (VALID_TABS as string[]).includes(value);
}

function MemoryCenterContent() {
  const searchParams = useSearchParams();
  const initialTab = isMemoryTab(searchParams.get('tab')) ? (searchParams.get('tab') as MemoryTab) : 'browse';
  const [activeTab, setActiveTab] = useState<MemoryTab>(initialTab);
  const [currentUserId, setCurrentUserId] = useState('');
  const [externalQuery, setExternalQuery] = useState<{ query: string; nonce: number } | null>(null);

  useEffect(() => {
    let cancelled = false;
    getMe()
      .then((me) => {
        if (!cancelled) setCurrentUserId(me.id || '');
      })
      .catch(() => {
        // Ignore — gateway falls back to JWT identity.
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    const q = searchParams.get('tab');
    if (isMemoryTab(q)) setActiveTab(q);
  }, [searchParams]);

  const handleTabChange = useCallback((next: MemoryTab) => {
    setActiveTab(next);
  }, []);

  const handleJumpToSearch = useCallback((query: string) => {
    setActiveTab('browse');
    setExternalQuery({ query, nonce: Date.now() });
  }, []);

  const tabs: TabItem<MemoryTab>[] = [
    { value: 'browse', label: '概览与检索', icon: Search },
    { value: 'stm', label: '会话记忆浏览', icon: History },
    { value: 'write', label: '写入记忆', icon: PlusSquare },
    { value: 'context', label: '上下文预览', icon: FlaskConical },
  ];

  return (
    <AppShell variant="admin" title="记忆中心 · Memory Center">
      <PageHeader
        icon={BrainCircuit}
        title={
          <span>
            记忆中心 <span className="text-base font-normal text-text-muted">Memory Management</span>
          </span>
        }
        description="面向三层 JSON 记忆模型（preferences 用户偏好 · semantic 长期事实 · stm 会话摘要）的检索、写入与上下文模拟工作台。"
      />

      <div className="mb-6">
        <Tabs tabs={tabs} value={activeTab} onChange={handleTabChange} ariaLabel="记忆中心功能标签" />
      </div>

      {activeTab === 'browse' && <MemoryOverviewSearch externalQuery={externalQuery} />}
      {activeTab === 'stm' && <StmBrowser defaultUserId={currentUserId} />}
      {activeTab === 'write' && (
        <WriteMemoryPanel defaultUserId={currentUserId} onJumpToSearch={handleJumpToSearch} />
      )}
      {activeTab === 'context' && <ContextPreviewPanel defaultUserId={currentUserId} />}
    </AppShell>
  );
}

export default function AdminMemoryPage() {
  return (
    <Suspense
      fallback={
        <div className="flex min-h-screen items-center justify-center text-sm text-text-muted">
          正在加载记忆中心...
        </div>
      }
    >
      <MemoryCenterContent />
    </Suspense>
  );
}
