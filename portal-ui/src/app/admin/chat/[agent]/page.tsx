'use client';

import { useParams } from 'next/navigation';
import { AppShell } from '@/components/layout/AppShell';
import { ChatWindow } from '@/components/ChatWindow';

export default function AdminChatPage() {
  const params = useParams();
  const agentId = (params?.agent as string) || 'code-assistant';

  return (
    <AppShell variant="admin" title={`Agent 工作台 · ${agentId}`}>
      <ChatWindow agentId={agentId} />
    </AppShell>
  );
}
