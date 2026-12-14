import { expect, mountMockRoutes, test } from '../fixtures/mockBackend';

const MODULES = [
  {
    title: 'Incidents',
    enters: '/incidents',
    opens: /\/incidents\/list$/,
    tabs: [
      ['Incidents', '/incidents/list'],
      ['Issues', '/incidents/issues'],
      ['Postmortems', '/incidents/postmortems'],
      ['Changes', '/incidents/changes'],
      ['Insights', '/incidents/insights'],
      ['Major incidents', '/incidents/major'],
      ['Remediation', '/incidents/remediation'],
      ['Ticket connectors', '/incidents/tickets'],
    ],
  },
  {
    title: 'Alerts',
    enters: '/alerts',
    opens: /\/alerts\/rules$/,
    tabs: [
      ['Rules', '/alerts/rules'],
      ['Discovery', '/alerts/discovery'],
      ['Sources', '/alerts/sources'],
      ['Noise reduction', '/alerts/noise/groups'],
      ['Routing', '/alerts/routing'],
    ],
  },
  {
    title: 'On-call',
    enters: '/oncall',
    opens: /\/oncall\/schedules$/,
    tabs: [
      ['Schedules', '/oncall/schedules'],
      ['Escalations', '/oncall/escalations'],
    ],
  },
] as const;

test.describe('alerts', () => {
  test.beforeEach(async ({ page, mockServer }) => {
    await mountMockRoutes(page, mockServer.port);
  });

  for (const module of MODULES) {
    test(`keeps one title over every tab of ${module.title}`, async ({ page }) => {
      await page.goto(module.enters);
      await expect(page).toHaveURL(module.opens);

      const tabs = page.getByTestId('alerts-subnav');
      await expect(tabs.getByRole('link')).toHaveCount(module.tabs.length);

      for (const [name, path] of module.tabs) {
        await tabs.getByRole('link', { name, exact: true }).click();
        await expect(page).toHaveURL(new RegExp(`${path}(\\?.*)?$`));
        // The module has one name; the tab that is open is said by the tabs.
        await expect(page.getByRole('heading', { level: 1 })).toHaveText(module.title);
        await expect(tabs.getByRole('link', { name, exact: true })).toHaveAttribute('aria-current', 'page');
      }
    });
  }

  test('the active and all views of incidents are tabs of one page', async ({ page }) => {
    await page.goto('/incidents/list');
    const views = page.locator('[data-module-views="/incidents/list"]');
    await views.getByRole('link', { name: 'All', exact: true }).click();
    await expect(page).toHaveURL(/\/incidents\/list\/all$/);
    await expect(page.getByTestId('alerts-subnav').getByRole('link', { name: 'Incidents', exact: true })).toHaveAttribute(
      'aria-current',
      'page',
    );
  });

  test('opens on what is firing, the worst first, with who has it', async ({ page }) => {
    await page.goto('/incidents/list');

    const standing = page.getByRole('region', { name: 'Incidents now' });
    await expect(standing.getByRole('heading')).toHaveText('3 incidents');
    await expect(standing).toContainText('api-gateway, checkout, web-dashboard');
    // One statement, not a row of number cards.
    await expect(page.locator('[data-statement]')).toHaveCount(1);

    const rows = page.locator('tbody tr');
    await expect(rows).toHaveCount(3);
    await expect(rows.first()).toContainText('Critical');

    // The statement has counted what waits; the view only chooses it.
    await page
      .locator('[data-alert-filter-tabs]')
      .getByRole('button', { name: 'Waiting' })
      .click();
    await expect(rows).toHaveCount(2);
    await expect(rows.first().getByRole('button', { name: 'Acknowledge' })).toBeVisible();
  });

  test('lists the rules with their views at the head of the list', async ({ page }) => {
    await page.goto('/alerts/rules');

    const head = page.locator('[data-list-surface] [data-list-head]');
    await expect(head.getByPlaceholder('Search rules, services, or sources')).toBeVisible();
    const views = head.locator('[data-alert-filter-tabs]');
    await expect(views.getByRole('button', { name: /^All/ })).toContainText('8');
    await expect(page.locator('tbody tr')).toHaveCount(8);

    await views.getByRole('button', { name: /^Disabled/ }).click();
    await expect(page.locator('tbody tr')).toHaveCount(1);
    const actions = page.getByTestId('page-header').getByRole('button');
    await expect(actions).toHaveCount(2);
    await expect(actions.nth(0)).toHaveAccessibleName('Import/export');
    await expect(actions.nth(1)).toHaveAccessibleName('New rule');
  });

  test('says how each silence and each escalation stands', async ({ page }) => {
    await page.goto('/alerts/noise/silences');
    await expect(page.locator('tbody tr').first()).toContainText('Silencing now');

    await page.goto('/oncall/escalations');
    const policy = page.locator('tbody tr').first();
    await expect(policy).toContainText('Platform on-call');
    await expect(policy).toContainText('from Error');
    await expect(policy).toContainText('repeats 3 times');
  });

  test('opens an incident beside the list, and on a page of its own', async ({ page }) => {
    await page.goto('/incidents/list');
    await page.getByRole('row', { name: /Public API answers 16% of requests with 502/ }).click();
    await expect(page.getByRole('dialog')).toContainText(
      'Public API answers 16% of requests with 502',
    );

    // The page is the address an incident is shared by; it opens with how the incident stands.
    await page.goto('/incidents/detail/inc-2291');
    await expect(page.getByRole('heading', { level: 1 })).toHaveText(
      'Public API answers 16% of requests with 502',
    );
    await expect(page.locator('[data-statement]').getByRole('heading')).toHaveText('Firing for 38m');
    await expect(page.getByTestId('incident-resolve')).toBeVisible();
    // The module's tabs belong to the module's pages.
    await expect(page.getByTestId('alerts-subnav')).toHaveCount(0);
  });
});
