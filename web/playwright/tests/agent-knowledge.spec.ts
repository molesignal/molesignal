import type { Page } from '@playwright/test';

import { expect, mountMockRoutes, test } from '../fixtures/mockBackend';

/** Changes a file behind the page's back, as another person would. */
async function changeElsewhere(page: Page, path: string, content: string) {
  await page.evaluate(
    async ([path, content]) => {
      await fetch('/api/v1/agent/knowledge/file', {
        method: 'PUT',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ scope: 'org', path, content }),
      });
    },
    [path, content] as const,
  );
}

async function writeSource(page: Page, path: string, content: string) {
  const editor = page.locator(`[data-agent-knowledge-editor="${path}"]`);
  await editor.getByRole('button', { name: 'Source', exact: true }).click();
  await editor.getByLabel(`Edit the source of ${path}`).fill(content);
  await editor.getByRole('button', { name: 'Save', exact: true }).click();
}

test.describe('Mole Agent knowledge', () => {
  test.beforeEach(async ({ page, mockServer }) => {
    await mountMockRoutes(page, mockServer.port);
  });

  test('the check names what is worth a look and opens the file', async ({ page }) => {
    await page.goto('/agent/knowledge');

    const findings = page.locator('[data-agent-knowledge-findings]');
    await expect(findings).toContainText('The check found 1 thing worth a look');
    await expect(findings.getByRole('button', { name: 'Tidy with AI' })).toBeVisible();
    // A team's base with no MOLE.md carries its mark in the list.
    await expect(
      page.locator('[data-agent-knowledge-base="team:team-payments"] [data-agent-knowledge-base-findings="1"]'),
    ).toHaveCount(1);

    await findings.getByRole('button', { name: /worth a look/ }).click();
    await findings.getByRole('button', { name: 'MOLE.md does not lead to oncall.md' }).click();
    await expect(page.locator('[data-agent-knowledge-editor="oncall.md"]')).toBeVisible();
  });

  test('a file shows what its frontmatter says instead of the block', async ({ page }) => {
    await page.goto('/agent/knowledge?path=services.md');

    const editor = page.locator('[data-agent-knowledge-editor="services.md"]');
    await expect(editor.locator('[data-agent-knowledge-meta]')).toHaveText('What runs where and who owns it');
    await expect(editor.getByRole('heading', { name: 'Services' })).toBeVisible();
    await expect(editor).not.toContainText('description:');
    await expect(page.locator('[data-agent-knowledge-file="services.md"]')).toHaveAttribute(
      'title',
      'What runs where and who owns it',
    );
  });

  test('a save from an old version is refused, and an old version comes back from the history', async ({
    page,
  }) => {
    const path = 'runbooks/api-5xx.md';
    await page.goto(`/agent/knowledge?path=${path}`);
    const editor = page.locator(`[data-agent-knowledge-editor="${path}"]`);
    await expect(editor).toContainText('Check the load balancer.');

    // Someone else changes the file while it is open: the save made from the old version fails.
    await changeElsewhere(page, path, '# API 5xx\n\n1. Page the on-call lead.\n');
    await writeSource(page, path, '# API 5xx\n\n1. Mine.\n');
    await expect(page.getByText('Someone changed this file after you opened it.', { exact: false })).toBeVisible();

    await page.reload();
    await expect(editor).toContainText('Page the on-call lead.');
    await writeSource(page, path, '# API 5xx\n\n1. Drain the bad node.\n');
    await expect(editor).toContainText('Drain the bad node.');

    await editor.getByRole('button', { name: 'History' }).click();
    const history = page.locator(`[data-agent-knowledge-history="${path}"]`);
    const rows = history.locator('[data-agent-knowledge-revision]');
    await expect(rows).toHaveCount(2);
    // The newest is the file as it is: nothing to restore.
    await expect(history.getByRole('button', { name: 'Restore' })).toHaveCount(0);

    await rows.nth(1).click();
    await expect(history.locator('[data-agent-knowledge-revision-content]')).toContainText('Page the on-call lead.');
    await history.getByRole('button', { name: 'Restore' }).click();
    await expect(history).toHaveCount(0);
    await expect(editor).toContainText('Page the on-call lead.');
  });

  test('a deleted file comes back from the deleted files', async ({ page }) => {
    await page.goto('/agent/knowledge?path=oncall.md');

    const editor = page.locator('[data-agent-knowledge-editor="oncall.md"]');
    await editor.getByRole('button', { name: 'Delete', exact: true }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Delete', exact: true }).click();
    await expect(page.locator('[data-agent-knowledge-file="oncall.md"]')).toHaveCount(0);

    await page.getByRole('button', { name: 'Deleted files' }).click();
    const deleted = page.locator('[data-agent-knowledge-history=":deleted"]');
    await expect(deleted.locator('[data-agent-knowledge-revision]')).toHaveCount(1);
    await expect(deleted.locator('[data-agent-knowledge-revision-content]')).toContainText('On-call handover');
    await deleted.getByRole('button', { name: 'Restore' }).click();

    await expect(page.locator('[data-agent-knowledge-file="oncall.md"]')).toBeVisible();
    await expect(page.locator('[data-agent-knowledge-editor="oncall.md"]')).toContainText('On-call handover');
  });

  test('renaming a file rewrites the references to it', async ({ page }) => {
    const path = 'runbooks/api-5xx.md';
    await page.goto(`/agent/knowledge?path=${path}`);

    const editor = page.locator(`[data-agent-knowledge-editor="${path}"]`);
    await editor.getByRole('button', { name: 'Rename' }).click();
    await editor.getByLabel('New path').fill('runbooks/http-5xx.md');
    await editor.getByRole('button', { name: 'Rename' }).click();
    await expect(page.getByText('Renamed; 1 file that pointed to it now points to the new path')).toBeVisible();

    await page.locator('[data-agent-knowledge-file="MOLE.md"]').click();
    await expect(page.locator('[data-agent-knowledge-editor="MOLE.md"]')).toContainText('runbooks/http-5xx.md');
    // Nothing points to a missing file afterwards: the check still finds only the on-call note.
    await expect(page.locator('[data-agent-knowledge-findings]')).toContainText('1 thing worth a look');
  });
});
