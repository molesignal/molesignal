import { expect, mountMockRoutes, test } from '../fixtures/mockBackend';

// A role that holds the permission of one page of a module gets in, on that page, and is offered no
// tab that could only say "no permission".
const MODULES = [
  {
    name: 'Incidents',
    permissions: ['incidents.ticket_connectors.read'],
    enters: '/incidents',
    opens: /\/incidents\/tickets$/,
    tabs: '[data-testid="alerts-subnav"]',
    offered: ['Ticket connectors'],
    absent: ['Incidents', 'Postmortems', 'Remediation'],
  },
  {
    name: 'Alerts',
    permissions: ['alerts.routing.read'],
    enters: '/alerts',
    opens: /\/alerts\/routing$/,
    tabs: '[data-testid="alerts-subnav"]',
    offered: ['Routing'],
    absent: ['Rules', 'Sources', 'Noise reduction'],
  },
  {
    name: 'On-call',
    permissions: ['oncall.schedules.read'],
    enters: '/oncall',
    opens: /\/oncall\/schedules$/,
    tabs: '[data-testid="alerts-subnav"]',
    offered: ['Schedules'],
    absent: ['Escalations'],
  },
  {
    name: 'Synthetics',
    permissions: ['synthetics.locations.read'],
    enters: '/synthetics',
    opens: /\/synthetics\/locations$/,
    tabs: '[data-testid="synthetics-subnav"]',
    offered: ['Locations', 'Agents'],
    absent: ['Overview', 'Checks', 'Results', 'Variables'],
  },
  {
    name: 'APM',
    permissions: ['apm.errors.read'],
    enters: '/apm',
    opens: /\/apm\/errors$/,
    tabs: '[data-apm-navigation="surface"]',
    offered: ['Errors'],
    absent: ['Overview', 'Services', 'SLOs'],
  },
  {
    name: 'RUM',
    permissions: ['rum.playlists.read'],
    enters: '/rum',
    opens: /\/rum\/playlists$/,
    tabs: '[data-rum-navigation="surface"]',
    offered: ['Playlists'],
    absent: ['Overview', 'Explorer', 'Applications'],
  },
] as const;

for (const module of MODULES) {
  test(`${module.name} opens on the page a role may read`, async ({ page, mockServer }) => {
    await mountMockRoutes(page, mockServer.port, { capabilityPermissions: [...module.permissions] });

    await page.goto(module.enters);

    await expect(page).toHaveURL(module.opens);
    const tabs = page.locator(module.tabs);

    for (const tab of module.offered) {
      await expect(tabs.getByRole('link', { name: tab, exact: true })).toBeVisible();
    }

    for (const tab of module.absent) {
      await expect(tabs.getByRole('link', { name: tab, exact: true })).toHaveCount(0);
    }
  });
}

test('a page without the permission still says so at its own address', async ({ page, mockServer }) => {
  await mountMockRoutes(page, mockServer.port, { capabilityPermissions: ['oncall.schedules.read'] });

  await page.goto('/alerts/routing');

  await expect(page.getByText("You don't have access to this page")).toBeVisible();
  await expect(page).toHaveURL(/\/alerts\/routing$/);
});

test('a role holding every permission is offered every tab', async ({ page, mockServer }) => {
  await mountMockRoutes(page, mockServer.port);

  for (const [enters, opens, offered] of [
    ['/incidents', /\/incidents\/list$/, ['Incidents', 'Issues', 'Postmortems', 'Changes', 'Insights', 'Major incidents', 'Remediation', 'Ticket connectors']],
    ['/alerts', /\/alerts\/rules$/, ['Rules', 'Discovery', 'Sources', 'Noise reduction', 'Routing']],
    ['/oncall', /\/oncall\/schedules$/, ['Schedules', 'Escalations']],
  ] as const) {
    await page.goto(enters);
    await expect(page).toHaveURL(opens);
    const tabs = page.getByTestId('alerts-subnav');

    for (const tab of offered) {
      await expect(tabs.getByRole('link', { name: tab, exact: true })).toBeVisible();
    }
  }
});
