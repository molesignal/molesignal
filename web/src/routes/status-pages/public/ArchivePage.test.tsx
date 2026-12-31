import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { cleanup, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter } from 'react-router-dom';

import * as statusPagesApi from '@/api/statusPages';
import type {
  IncidentImpact,
  PublicStatusPageIncident,
  PublicStatusPageSnapshot,
} from '@/api/statusPages';
import i18n from '@/i18n';

import {
  PublicStatusHistoryPage,
  PublicStatusUptimePage,
} from './ArchivePage';

vi.mock('@/api/statusPages', () => ({
  getPublic: vi.fn(),
  getPublicByDomain: vi.fn(),
  publicRssUrl: vi.fn(() => '/api/v1/public/status-pages/acme-cloud/feed.rss'),
}));

const getPublicByDomain = vi.mocked(statusPagesApi.getPublicByDomain);

function incident(
  id: string,
  impact: IncidentImpact,
  resolvedAt: number,
): PublicStatusPageIncident {
  return {
    id,
    kind: impact === 'maintenance' ? 'maintenance' : 'incident',
    title: id,
    impact,
    status: 'resolved',
    componentIds: ['api'],
    updates: [],
    startedAt: resolvedAt - 60 * 60 * 1_000_000,
    endedAt: resolvedAt,
  };
}

const snapshot: PublicStatusPageSnapshot = {
  page: {
    name: 'Acme Cloud',
    slug: 'acme-cloud',
    logoUrl: null,
    brandColor: '#4F46E5',
    timezone: 'UTC',
    language: 'en-us',
    languages: ['en-us', 'zh-cn'],
    historyWindow: 90 * 86_400_000_000,
    visibility: 'public',
  },
  overallStatus: 'operational',
  components: [
    {
      id: 'api',
      name: 'API',
      description: 'Customer API',
      status: 'operational',
    },
  ],
  componentStatusEvents: [],
  activeIncidents: [],
  scheduledMaintenance: [],
  history: [
    incident('Critical API outage', 'critical', Date.UTC(2026, 7, 5, 12) * 1_000),
    incident('Major API outage', 'major', Date.UTC(2026, 7, 4, 21) * 1_000),
    incident('Minor API delay', 'minor', Date.UTC(2026, 7, 3, 12) * 1_000),
    incident('API maintenance', 'maintenance', Date.UTC(2026, 7, 2, 12) * 1_000),
    incident('July API delay', 'minor', Date.UTC(2026, 6, 31, 12) * 1_000),
    // July was a busy month: more happened in it than a month lists at first.
    ...Array.from({ length: 7 }, (_, index) =>
      incident(`July incident ${index + 1}`, 'minor', Date.UTC(2026, 6, 10 + index, 12) * 1_000),
    ),
  ],
  updatedAt: Date.UTC(2026, 7, 10, 11, 45) * 1_000,
  generatedAt: Date.UTC(2026, 7, 10, 12) * 1_000,
};

function renderArchive(view: 'history' | 'uptime') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const Component = view === 'history' ? PublicStatusHistoryPage : PublicStatusUptimePage;
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/${view}?lang=en-us`]}>
        <Component source="domain" />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

describe('public status archive pages', () => {
  beforeEach(async () => {
    await i18n.changeLanguage('en-us');
    getPublicByDomain.mockReset();
    getPublicByDomain.mockResolvedValue(snapshot);
  });

  afterEach(() => cleanup());

  it('lists each natural month with the latest first', async () => {
    const user = userEvent.setup();
    renderArchive('history');

    expect(
      await screen.findByRole('heading', { name: 'Incident history' }),
    ).toBeTruthy();
    expect(screen.getByText('June 2026 to August 2026')).toBeTruthy();
    expect(
      (screen.getByRole('button', { name: 'Next month' }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);

    const august = screen.getByRole('region', { name: 'August 2026' });
    expect(within(august).getByText('4 events')).toBeTruthy();
    // A record reads by when things happened, not by how bad they were.
    expect(within(august).getAllByRole('link').map((link) => link.textContent)).toEqual([
      expect.stringContaining('Critical API outage'),
      expect.stringContaining('Major API outage'),
      expect.stringContaining('Minor API delay'),
      expect.stringContaining('API maintenance'),
    ]);
    const row = within(august).getByRole('link', { name: /Major API outage/ });
    expect(row.getAttribute('href')).toBe('/incidents/Major%20API%20outage?lang=en-us');
    expect(row.textContent).toContain('Major impact');
    expect(row.textContent).toContain('Resolved Aug 4, 2026');
    expect(row.textContent).toContain('1 hr');

    // A month nothing happened in is still listed, and says so.
    const june = screen.getByRole('region', { name: 'June 2026' });
    expect(within(june).getByText('No incidents reported this month.')).toBeTruthy();

    await user.click(screen.getByRole('button', { name: 'Previous month' }));
    expect(screen.getByText('May 2026 to July 2026')).toBeTruthy();
    expect(screen.queryByRole('region', { name: 'August 2026' })).toBeNull();
    expect(screen.getByRole('region', { name: 'May 2026' })).toBeTruthy();
    expect(
      (screen.getByRole('button', { name: 'Previous month' }) as HTMLButtonElement)
        .disabled,
    ).toBe(true);
    expect(
      (screen.getByRole('button', { name: 'Next month' }) as HTMLButtonElement)
        .disabled,
    ).toBe(false);
  });

  it('lists the latest of a busy month and offers the rest', async () => {
    const user = userEvent.setup();
    renderArchive('history');

    const july = await screen.findByRole('region', { name: 'July 2026' });
    expect(within(july).getByText('8 events')).toBeTruthy();
    expect(within(july).getAllByRole('link')).toHaveLength(6);
    expect(within(july).getByText('July API delay')).toBeTruthy();
    expect(within(july).queryByText('July incident 1')).toBeNull();

    await user.click(within(july).getByRole('button', { name: 'Show all 8 events' }));
    expect(within(july).getAllByRole('link')).toHaveLength(8);
    expect(within(july).getByText('July incident 1')).toBeTruthy();

    await user.click(within(july).getByRole('button', { name: 'Show fewer' }));
    expect(within(july).getAllByRole('link')).toHaveLength(6);
  });

  it('renders timezone-aligned monthly uptime cells with hover details', async () => {
    const user = userEvent.setup();
    renderArchive('uptime');

    expect(
      await screen.findByRole('heading', { name: 'Uptime history' }),
    ).toBeTruthy();
    expect(screen.getByText('June 2026 to August 2026')).toBeTruthy();
    expect(screen.getByRole('combobox', { name: 'Component' }).textContent).toContain(
      'API',
    );
    // The component as it is now, and what its days add up to, are said once above the months.
    expect(screen.getByText(/% uptime over the past 90 days/)).toBeTruthy();
    expect(screen.getAllByRole('gridcell')).toHaveLength(71);

    const affectedDay = screen.getByRole('gridcell', {
      name: 'August 4, 2026: Partial outage',
    });
    await user.hover(affectedDay);
    expect(
      within(await screen.findByRole('tooltip')).getByText('Major API outage'),
    ).toBeTruthy();
  });

  it('keeps the three places in the header on the custom-domain root', async () => {
    renderArchive('history');

    await screen.findByRole('heading', { name: 'Incident history' });
    const places = screen.getByRole('navigation', { name: 'Status page navigation' });
    expect(within(places).getByRole('link', { name: 'Current status' }).getAttribute('href')).toBe(
      '/?lang=en-us',
    );
    const history = within(places).getByRole('link', { name: 'Incident history' });
    expect(history.getAttribute('href')).toBe('/history?lang=en-us');
    expect(history.getAttribute('aria-current')).toBe('page');
    expect(within(places).getByRole('link', { name: 'Uptime' }).getAttribute('href')).toBe(
      '/uptime?lang=en-us',
    );
    // One navigation, not a second row of tabs saying the same places.
    expect(screen.getAllByRole('link', { name: 'Incident history' })).toHaveLength(1);
  });
});
