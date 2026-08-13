import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: './tests/browser',
  workers: 1,
  fullyParallel: false,
  reporter: 'line',
  use: {
    browserName: 'chromium',
    headless: true,
  },
});
