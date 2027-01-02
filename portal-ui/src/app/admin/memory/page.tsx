import { redirect } from 'next/navigation';

export default async function MemoryPage({ searchParams }: { searchParams: Promise<{ tab?: string }> }) {
  const { tab } = await searchParams;
  if (tab) redirect('/admin/memory/advanced?tab=' + encodeURIComponent(tab));
  redirect('/workspace?view=library');
}
