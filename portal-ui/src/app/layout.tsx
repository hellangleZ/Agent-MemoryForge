import type { Metadata } from 'next';
import './globals.css';
import { ThemeProvider } from '@/lib/theme';

export const metadata: Metadata = {
  title: 'Agent-MemoryForge Portal | Control Plane',
  description:
    'Agent-MemoryForge 控制台：三层 JSON 记忆（preferences / semantic / stm）、双时态检索、Agent 工作台与用户 BY_RAG 同步。',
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
        <ThemeProvider>{children}</ThemeProvider>
      </body>
    </html>
  );
}
