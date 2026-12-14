/**
 * Issues: APM errors, RUM errors and log inspection findings in one list, taken and changed where
 * their source keeps them, opened as incidents, and the reader's own shown on Home.
 */
import type { Page } from '@playwright/test';

import { FROZEN_NOW_ISO, expect, mountMockRoutes, test } from '../fixtures/mockBackend';

const NOW = Date.parse(FROZEN_NOW_ISO) * 1000;

const apm = {
  kind: 'apm_error',
  id: 'fp-1',
  title: 'TimeoutError',
  detail: 'upstream payments timed out after 3s',
  scope: 'checkout',
  scopeDetail: 'prod',
  namespace: 'shop',
  status: 'open',
  assigneeId: null,
  teamId: null,
  firstSeenAt: NOW - 3_600_000_000,
  lastSeenAt: NOW - 60_000_000,
};

const inspection = {
  kind: 'log_inspection',
  id: 'insp-1',
  title: 'Nightly gateway check',
  detail: '5xx doubled since 02:00',
  scope: 'gateway_logs',
  scopeDetail: 'abnormal',
  namespace: null,
  status: 'investigating',
  assigneeId: 'dev',
  teamId: null,
  firstSeenAt: NOW - 7_200_000_000,
  lastSeenAt: NOW - 120_000_000,
};

async function serveIssues(page: Page, issues: unknown[]) {
  const asked: URLSearchParams[] = [];
  await page.route(/\/api\/v1\/incidents\/issues(\?.*)?$/, (route) => {
    asked.push(new URL(route.request().url()).searchParams);
    return route.fulfill({ json: { issues } });
  });
  return asked;
}

test('the issues page lists every source, takes an issue and opens an incident from one', async ({ page, mockServer }) => {
  await mountMockRoutes(page, mockServer.port);
  const asked = await serveIssues(page, [apm, inspection]);
  const writes: Array<Record<string, unknown>> = [];
  await page.route(/\/api\/v1\/apm\/errors\/fp-1\/issue$/, (route) => {
    writes.push(route.request().postDataJSON() as Record<string, unknown>);
    return route.fulfill({ json: {} });
  });

  await page.goto('/incidents/issues');

  // It opens on what the reader holds, unresolved.
  await expect.poll(() => asked.at(-1)?.get('assignee')).toBe('me');
  expect(asked.at(-1)?.get('status')).toBe('unresolved');

  const row = page.locator('[data-issue="apm_error:fp-1"]');
  await expect(row).toContainText('TimeoutError');
  await expect(row).toContainText('APM error · checkout · prod');
  await expect(page.locator('[data-issue="log_inspection:insp-1"]')).toContainText('Abnormal');
  await expect(row.getByRole('link', { name: 'TimeoutError' })).toHaveAttribute(
    'href',
    '/apm/errors?namespace=shop&environment=prod&error=fp-1',
  );

  await row.getByRole('button', { name: 'Take it' }).click();
  await expect.poll(() => writes.length).toBe(1);
  expect(writes[0]).toMatchObject({ status: 'open', assigneeId: 'dev' });

  // Everyone's issues are the ones seen in the last week.
  await page.getByRole('combobox', { name: 'Assignee' }).click();
  await page.getByRole('option', { name: 'Anyone' }).click();
  await expect.poll(() => asked.at(-1)?.get('assignee')).toBeNull();
  expect(Number(asked.at(-1)?.get('since'))).toBeLessThan(Date.now() * 1000);

  await row.getByRole('button', { name: 'Open an incident from this issue' }).click();
  await expect(page.getByRole('textbox', { name: 'Title', exact: true })).toHaveValue('TimeoutError');
});

test('Home lists what is assigned to the reader', async ({ page, mockServer }) => {
  await mountMockRoutes(page, mockServer.port);
  await serveIssues(page, [inspection]);

  await page.goto('/home');

  const panel = page.getByTestId('home-assigned');
  await expect(panel).toContainText('Assigned to me');
  await expect(panel.locator('[data-assigned="issue:log_inspection:insp-1"]')).toContainText('Nightly gateway check');
  await expect(panel.locator('[data-assigned="issue:log_inspection:insp-1"]')).toContainText('Investigating');
});
