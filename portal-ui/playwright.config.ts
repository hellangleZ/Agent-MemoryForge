import { defineConfig, devices, type Project } from '@playwright/test';

const e2eHost = process.env.E2E_HOST || '127.0.0.1';
const e2ePort = process.env.E2E_PORT || '19200';
const baseURL = process.env.E2E_BASE_URL || `http://${e2eHost}:${e2ePort}`;
const reuseExistingServer = process.env.E2E_REUSE_EXISTING_SERVER === '1';
const skipWebServer = process.env.E2E_SKIP_WEB_SERVER === '1';
const useDevServer = process.env.E2E_USE_DEV_SERVER === '1';

// Default projects cover real Chromium (desktop + mobile) and WebKit (desktop + mobile Safari).
// Firefox can be enabled via `E2E_FIREFOX=1 npx playwright test --project=firefox`.
const projects: Project[] = [
  {
    name: 'chromium',
    use: { ...devices['Desktop Chrome'] },
  },
  {
    name: 'mobile-chrome',
    use: { ...devices['Pixel 5'] },
  },
  {
    name: 'webkit',
    use: { ...devices['Desktop Safari'] },
  },
  {
    name: 'mobile-safari',
    use: { ...devices['iPhone 12'] },
  },
];

if (process.env.E2E_FIREFOX === '1') {
  projects.push({ name: 'firefox', use: { ...devices['Desktop Firefox'] } });
}

/**
 * Playwright configuration for Agent-MemoryForge Portal E2E tests.
 *
 * Defaults to 127.0.0.1:19200 so it never collides with port 3000 or live demo ports.
 * By default runs `next start` against the production build (run `npm run build` first);
 * set E2E_USE_DEV_SERVER=1 to run against `next dev` instead.
 *
 * @see https://playwright.dev/docs/test-configuration
 */
export default defineConfig({
  testDir: './e2e',
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 2 : 0,
  workers: process.env.CI ? 1 : undefined,
  reporter: [
    ['html', { outputFolder: 'playwright-report' }],
    ['list'],
  ],
  use: {
    baseURL,
    trace: 'on-first-retry',
    screenshot: 'only-on-failure',
    video: 'on-first-retry',
  },
  projects,
  webServer: skipWebServer
    ? undefined
    : {
        command: useDevServer
          ? `npx next dev -H ${e2eHost} -p ${e2ePort}`
          : `npx next start -H ${e2eHost} -p ${e2ePort}`,
        url: baseURL,
        reuseExistingServer: reuseExistingServer || !process.env.CI,
        timeout: 120 * 1000,
      },
});
