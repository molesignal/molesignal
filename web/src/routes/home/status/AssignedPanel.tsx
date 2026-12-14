import { useQuery } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router-dom';

import * as incidentsApi from '@/api/incidents';
import * as issuesApi from '@/api/issues';
import * as postmortemsApi from '@/api/postmortems';
import { formatMicrosActive } from '@/lib/time';
import { canAccessProductPath, hasPermission, useProductAccess } from '@/product/access';
import { rowsOf } from '@/shell/notifications/model';
import { useAuthStore } from '@/stores/auth';

import { Panel } from './Panel';
import { HOME_INCIDENTS_QUERY_KEY } from './useHomeStatus';

/** How many of each kind the panel lists before sending the reader to the page. */
const SHOWN = 5;
const REFRESH_MS = 60_000;

interface Entry {
  key: string;
  kind: string;
  title: string;
  to: string;
  meta: string;
}

/**
 * What is the reader's to do: incidents they are assigned, issues they hold, and their open
 * postmortem action items. Each part shows only to whoever may read it; the panel hides when none may.
 */
export function AssignedPanel({ className }: { className?: string }) {
  const { t } = useTranslation('onboarding');
  const { t: ta } = useTranslation('alerts');
  const access = useProductAccess();
  const me = useAuthStore((state) => state.ctx?.userId ?? '');
  const can = {
    incidents: canAccessProductPath('/incidents/list', access) && hasPermission('incidents.read', access),
    issues: canAccessProductPath('/incidents/issues', access),
    actions: canAccessProductPath('/incidents/postmortems', access) && hasPermission('incidents.postmortems.read', access),
  };
  const incidents = useQuery({
    queryKey: HOME_INCIDENTS_QUERY_KEY,
    queryFn: () => incidentsApi.list({ scope: 'active' }),
    enabled: can.incidents,
    refetchInterval: REFRESH_MS,
  });
  const issues = useQuery({
    queryKey: ['issues', 'home', 'mine'],
    queryFn: () => issuesApi.listIssues({ assignee: 'me', status: 'unresolved', limit: SHOWN }),
    enabled: can.issues,
    refetchInterval: REFRESH_MS,
  });
  const actions = useQuery({ queryKey: ['postmortem-actions', 'mine'], queryFn: postmortemsApi.mine, enabled: can.actions });

  if (!can.incidents && !can.issues && !can.actions) return null;

  const mine = incidents.data ? rowsOf(incidents.data).filter((incident) => incident.assignees.includes(me)) : [];
  const entries: Entry[] = [
    ...mine.slice(0, SHOWN).map((incident) => ({
      key: `incident:${incident.id}`,
      kind: t('home.assigned.incident'),
      title: incident.summary,
      to: `/incidents/detail/${encodeURIComponent(incident.id)}`,
      meta: ta(`history.severity.${incident.severity}`),
    })),
    ...(issues.data ?? []).map((issue) => ({
      key: `issue:${issue.kind}:${issue.id}`,
      kind: ta(`issues.kinds.${issue.kind}`),
      title: issue.title || issue.id,
      to: issuesApi.issueHref(issue),
      meta: ta(`issues.status.${issue.status}`),
    })),
    ...(actions.data ?? []).slice(0, SHOWN).map((action) => ({
      key: `action:${action.id}`,
      kind: t('home.assigned.action'),
      title: action.title,
      to: `/incidents/detail/${encodeURIComponent(action.incidentId)}`,
      meta: action.dueAt ? t('home.assigned.due', { value: formatMicrosActive(action.dueAt, false) }) : action.postmortemTitle,
    })),
  ];
  const loading = incidents.isLoading || issues.isLoading || actions.isLoading;

  return (
    <Panel
      title={t('home.assigned.title')}
      count={entries.length}
      className={className}
      action={can.issues ? { label: t('home.assigned.all_issues'), to: '/incidents/issues' } : undefined}
      testId="home-assigned"
    >
      {entries.length === 0 ? (
        <p className="px-[12px] py-[10px] font-sans text-sm text-tx-3">{loading ? t('home.loading') : t('home.assigned.none')}</p>
      ) : (
        <ul className="flex flex-col">
          {entries.map((entry) => (
            <li key={entry.key} data-assigned={entry.key} className="border-b border-[var(--row-rule)] last:border-b-0">
              <Link to={entry.to} className="flex items-center gap-3 px-[12px] py-[8px] font-sans hover:bg-bg-2 focus-visible:bg-bg-2">
                <span className="w-[88px] shrink-0 truncate text-xs text-tx-3">{entry.kind}</span>
                <span className="min-w-0 flex-1 truncate text-sm text-tx-0">{entry.title}</span>
                <span className="shrink-0 text-xs text-tx-2">{entry.meta}</span>
              </Link>
            </li>
          ))}
        </ul>
      )}
    </Panel>
  );
}
