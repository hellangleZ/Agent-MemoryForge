'use client';

import { useParams } from 'next/navigation';
import { AppShell } from '@/components/layout/AppShell';
import { ChatWindow } from '@/components/ChatWindow';

export default function ChatPage() {
  const params = useParams();
  const agentId = (params?.agent as string) || 'code-assistant';

  return (
    <AppShell variant="customer" title={`Agent 工作台 · ${agentId}`}>
      <ChatWindow agentId={agentId} />
    </AppShell>
  );
}
