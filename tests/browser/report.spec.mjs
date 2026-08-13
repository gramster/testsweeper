import { test, expect } from '@playwright/test';
import { pathToFileURL } from 'node:url';
import path from 'node:path';

const reportPath = process.env.TESTSWEEPER_REPORT
  ?? path.resolve('target/testsweeper/test-report/index.html');

test.beforeEach(async ({ page }) => {
  await page.goto(pathToFileURL(reportPath).href);
});

test('10,000-test report handles its first tab click within two seconds of navigation start', async ({ page }) => {
  await page.getByRole('tab', { name: 'Tests' }).click();
  await expect(page.getByRole('tabpanel', { name: 'Tests' })).toBeVisible();

  expect(await page.evaluate(() => performance.now())).toBeLessThan(2_000);
});

test('offline explorer switches views, filters and sorts tests without network access', async ({ page }) => {
  await expect(page.getByRole('tabpanel', { name: 'Overview' })).toBeVisible();
  await page.getByRole('tab', { name: 'Tests' }).click();
  await page.getByRole('searchbox', { name: 'Filter tests' }).fill('parser');
  await expect(page.locator('[data-test-row]:visible')).toHaveCount(1);
  await expect(page.locator('[data-test-row]:visible')).toContainText('parser_handles_valid_syntax');

  await page.getByRole('searchbox', { name: 'Filter tests' }).fill('');
  await page.getByRole('button', { name: /^Duration/ }).click();
  await expect(page.locator('[data-test-row]').first()).toContainText('parser_handles_valid_syntax');
  await page.locator('[data-test-row]').first().click();
  await expect(page.locator('#test-detail')).toContainText('Exact');

  expect(await page.evaluate(() => performance.getEntriesByType('resource').length)).toBe(0);
});

test('portfolio selection and directly labeled Pareto chart remain usable at 320 px', async ({ page }) => {
  await expect(page.locator('#overview-pareto svg')).toHaveAttribute('aria-labelledby', 'pareto-title pareto-description');
  await expect(page.locator('#overview-pareto .chart-label')).toHaveCount(2);

  await page.getByRole('tab', { name: 'Portfolios' }).click();
  await page.getByRole('button', { name: /95%/ }).click();
  await expect(page.locator('#portfolio-detail')).toContainText('portfolio-p95.json');

  await page.setViewportSize({ width: 320, height: 720 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(320);
});

test('vertical tabs support arrow-key navigation', async ({ page }) => {
  const overview = page.getByRole('tab', { name: 'Overview' });
  await overview.focus();
  await overview.press('ArrowDown');

  await expect(page.getByRole('tab', { name: 'Portfolios' })).toBeFocused();
  await expect(page.getByRole('tabpanel', { name: 'Portfolios' })).toBeVisible();
});
