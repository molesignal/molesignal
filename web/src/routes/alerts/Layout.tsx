import { useTranslation } from 'react-i18next';
import { useLocation } from 'react-router-dom';

import { useOpenablePages } from '@/product/moduleAccess';
import { ManagementNav } from '@/shell/ManagementNav';
import { ViewTabs } from '@/shell/tabs/ViewTabs';
import { useAlertsSidebarStore } from '@/stores/sidebarCollapse';

/** A view of a page, opened as a tab above it: the incidents going on and all of them, the kinds of noise rules. */
interface ModuleView {
  to: string;
  labelKey: string;
}

interface ModulePageEntry {
  to: string;
  labelKey: string;
  /** Views of the page, each its own route under `to`; the menu marks the page for any of them. */
  views?: readonly ModuleView[];
}

export type ReliabilityModule = 'incidents' | 'alerts' | 'oncall';

interface ModuleDefinition {
  groups: ReadonlyArray<{ key: string; pages: readonly ModulePageEntry[] }>;
}

const INCIDENT_VIEWS: readonly ModuleView[] = [
  { to: '/incidents/list', labelKey: 'subnav.views.active' },
  { to: '/incidents/list/all', labelKey: 'subnav.views.all' },
];

const NOISE_VIEWS: readonly ModuleView[] = [
  { to: '/alerts/noise/groups', labelKey: 'subnav.groups' },
  { to: '/alerts/noise/inhibitions', labelKey: 'subnav.inhibitions' },
  { to: '/alerts/noise/silences', labelKey: 'subnav.silences' },
];

/**
 * The three reliability modules and their pages by what they are for. Incidents holds what someone
 * handles and how it is run; Alerts what finds incidents and keeps the noise down; On-call who answers.
 */
const MODULES: Record<ReliabilityModule, ModuleDefinition> = {
  incidents: {
    groups: [
      {
        key: 'handle',
        pages: [
          { to: '/incidents/list', labelKey: 'subnav.incidents', views: INCIDENT_VIEWS },
          { to: '/incidents/issues', labelKey: 'subnav.issues' },
        ],
      },
      {
        key: 'review',
        pages: [
          { to: '/incidents/postmortems', labelKey: 'subnav.postmortems' },
          { to: '/incidents/changes', labelKey: 'subnav.changes' },
          { to: '/incidents/insights', labelKey: 'subnav.insights' },
        ],
      },
      {
        key: 'configure',
        pages: [
          { to: '/incidents/major', labelKey: 'subnav.major' },
          { to: '/incidents/remediation', labelKey: 'subnav.remediation' },
          { to: '/incidents/tickets', labelKey: 'subnav.tickets' },
        ],
      },
    ],
  },
  alerts: {
    groups: [
      {
        key: 'detect',
        pages: [
          { to: '/alerts/rules', labelKey: 'subnav.rules' },
          { to: '/alerts/discovery', labelKey: 'subnav.discovery' },
          { to: '/alerts/sources', labelKey: 'subnav.sources' },
        ],
      },
      { key: 'noise', pages: [{ to: '/alerts/noise', labelKey: 'subnav.noise', views: NOISE_VIEWS }] },
      { key: 'notify', pages: [{ to: '/alerts/routing', labelKey: 'subnav.routing' }] },
    ],
  },
  oncall: {
    groups: [
      {
        key: 'oncall',
        pages: [
          { to: '/oncall/schedules', labelKey: 'subnav.schedules' },
          { to: '/oncall/escalations', labelKey: 'subnav.escalations' },
        ],
      },
    ],
  },
};

/** The routes a page of a module opens on: its own, or the first of its views. */
function landingsOf(module: ReliabilityModule): string[] {
  return MODULES[module].groups.flatMap((group) => group.pages.flatMap((page) => (page.views ? page.views.map((view) => view.to) : [page.to])));
}

/** Where each module opens, for whoever may read its first page, and failing that its other pages. */
export const INCIDENT_PAGES = landingsOf('incidents') as [string, ...string[]];
export const ALERT_PAGES = landingsOf('alerts') as [string, ...string[]];
export const ONCALL_PAGES = landingsOf('oncall') as [string, ...string[]];
export const NOISE_PAGES = NOISE_VIEWS.map((view) => view.to) as [string, ...string[]];

/** The module a path belongs to. */
export function moduleOf(pathname: string): ReliabilityModule {
  if (pathname === '/incidents' || pathname.startsWith('/incidents/')) return 'incidents';
  if (pathname === '/oncall' || pathname.startsWith('/oncall/')) return 'oncall';
  return 'alerts';
}

const ALL_ENTRIES = (Object.keys(MODULES) as ReliabilityModule[]).flatMap((module) =>
  MODULES[module].groups.flatMap((group) => group.pages),
);

/**
 * A module's pages in a menu beside the page, grouped by what they are for. A page the reader may
 * not open is not offered; a page with views is offered when any of its views may be opened.
 */
export function ModuleNav({ module }: { module: ReliabilityModule }) {
  const { t } = useTranslation('alerts');
  const { pathname } = useLocation();
  const fold = useAlertsSidebarStore((state) => state.toggle);
  const openable = new Set(useOpenablePages(landingsOf(module), (to) => to));
  const groups = MODULES[module].groups
    .map((group) => ({
      key: group.key,
      label: t(`subnav.group_${group.key}`),
      sections: group.pages
        .filter((page) => (page.views ? page.views.some((view) => openable.has(view.to)) : openable.has(page.to)))
        .map((page) => ({ to: page.to, label: t(page.labelKey) })),
    }))
    .filter((group) => group.sections.length > 0);

  return (
    <div data-testid="alerts-subnav" data-module={module}>
      <ManagementNav
        ariaLabel={t(`modules.${module}.nav`)}
        currentPath={pathname}
        groups={groups}
        searchPlaceholder={t('subnav.search_placeholder')}
        searchAriaLabel={t('subnav.search_aria')}
        noResultsLabel={t('subnav.no_results')}
        collapseGroupLabel={(group) => t('subnav.collapse_group', { group })}
        expandGroupLabel={(group) => t('subnav.expand_group', { group })}
        collapsibleGroups={false}
        onCollapse={fold}
        collapseNavigationLabel={t('subnav.collapse_navigation')}
        mobilePresentation="drawer"
        mobileTriggerLabel={t('subnav.open_navigation')}
      />
    </div>
  );
}

/** The views of the page being read as tabs, when it has more than one the reader may open. */
export function ModuleViews() {
  const { t } = useTranslation('alerts');
  const { pathname } = useLocation();
  const entry = ALL_ENTRIES.find((page) => page.views?.some((view) => pathname === view.to || pathname.startsWith(`${view.to}/`)));
  const views = useOpenablePages(entry?.views ?? [], (view) => view.to);

  if (!entry || views.length < 2) return null;

  return (
    <ViewTabs
      label={t(entry.labelKey)}
      items={views.map((view) => ({ key: view.to, label: t(view.labelKey), to: view.to, end: true }))}
      dataAttributes={{ 'data-module-views': entry.to }}
    />
  );
}
