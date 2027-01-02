import type { Metadata } from 'next';
import './globals.css';
import './memory-console.css';
import {WorkspaceBoundary} from '@/components/layout/WorkspaceBoundary';
import { ThemeProvider } from '@/lib/theme';

export const metadata: Metadata = {
  title: 'MemoryForge · Agent 记忆控制台',
  description:
    '接入你的 Agent，排查每次记忆召回，纠正过时信息。',
};

const themeInitScript = `
(function() {
  try {
    var stored = localStorage.getItem('portal_theme');
    var prefersDark = window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches;
    var theme = stored === 'dark' || stored === 'light' ? stored : (prefersDark ? 'dark' : 'light');
    var root = document.documentElement;
    root.classList.remove('light-theme', 'dark-theme', 'light', 'dark');
    root.classList.add(theme === 'dark' ? 'dark-theme' : 'light-theme', theme);
  } catch (e) {}
})();
`;

export default function RootLayout({
  children,
}: {
  children: React.ReactNode;
}) {
  return (
    <html lang="zh-CN" suppressHydrationWarning>
      <head>
        <script dangerouslySetInnerHTML={{ __html: themeInitScript }} />
      </head>
      <body className="antialiased">
        <ThemeProvider><WorkspaceBoundary>{children}</WorkspaceBoundary></ThemeProvider>
      </body>
    </html>
  );
}
