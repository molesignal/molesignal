import * as React from 'react';
import { useTranslation } from 'react-i18next';
import { useLocation } from 'react-router-dom';

import type { ProductStateProps } from '@/product/states';
import { ListPage } from '@/product/templates';
import { useAlertsSidebarStore } from '@/stores/sidebarCollapse';

import { ModuleNav, ModuleViews, moduleOf } from './Layout';

/**
 * The frame every page of the reliability modules (Incidents, Alerts, On-call) stands in.
 *
 * A module has one name. Which page is open is said by the menu of its pages beside it, so the
 * title above does not change from page to page, and the actions in the header are the ones that
 * belong to the page being read. A page with views shows them as tabs above what it lists.
 */
export function ModulePage({
  action,
  lead,
  listHead,
  state,
  contentSurface,
  children,
}: {
  /** The page's own actions: the thing that can be added to what it lists, what it is looking at. */
  action?: React.ReactNode;
  lead?: React.ReactNode;
  listHead?: React.ReactNode;
  state?: ProductStateProps | null;
  contentSurface?: boolean;
  children?: React.ReactNode;
}) {
  const { t } = useTranslation('alerts');
  const { pathname } = useLocation();
  const module = moduleOf(pathname);
  // A wide page (a timetable, a table of many columns) is read with the menu folded away.
  const folded = useAlertsSidebarStore((store) => store.collapsed);
  const unfold = useAlertsSidebarStore((store) => store.toggle);
  const views = <ModuleViews />;

  return (
    <ListPage
      appearance="surface"
      title={t(`modules.${module}.title`)}
      subtitle={t(`modules.${module}.subtitle`)}
      sections={<ModuleNav module={module} />}
      sectionNavigation={{ collapsed: folded, onExpand: unfold, expandLabel: t('subnav.expand_navigation') }}
      toolbar={action}
      lead={
        lead ? (
          <>
            {views}
            {lead}
          </>
        ) : (
          views
        )
      }
      listHead={listHead}
      state={state}
      {...(contentSurface !== undefined ? { contentSurface } : {})}
    >
      {children}
    </ListPage>
  );
}
