import { useQuery } from '@tanstack/react-query';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import type { Issue, IssueFilter, IssueKind } from '@/api/issues';
import * as issuesApi from '@/api/issues';
import { ISSUE_KINDS } from '@/api/issues';
import { useActionAccess } from '@/product/actionAccess';
import type { ProductStateProps } from '@/product/states';
import { FittedSelect } from '@/shell/ui/fitted-select';
import { useUsers } from '@/shell/useUsers';
import { useAuthStore } from '@/stores/auth';

import { ModulePage } from '../Frame';
import { ISSUES_KEY, IssueRow } from './IssueRow';
import { MANAGE_PERMISSION, RECENT_MICROS, incidentDraft } from './model';
import { IncidentCreateDrawer } from '../incidents/CreateDrawer';

type Holder = 'me' | 'none' | 'anyone';
type StatusChoice = NonNullable<IssueFilter['status']>;

const STATUS_CHOICES: StatusChoice[] = ['unresolved', 'open', 'investigating', 'regressed', 'resolved', 'ignored', 'all'];

/**
 * What needs following up without paging anyone: APM errors, RUM errors and log inspection findings
 * in one list, each kept where it comes from. Narrowed to one person, it shows all they hold; for
 * everyone, what was seen in the last week.
 */
export function AlertsIssues() {
  const { t } = useTranslation('alerts');
  const me = useAuthStore((state) => state.ctx?.userId ?? '');
  const users = useUsers();
  const [holder, setHolder] = React.useState<Holder>('me');
  const [status, setStatus] = React.useState<StatusChoice>('unresolved');
  const [kind, setKind] = React.useState<IssueKind | 'all'>('all');
  const [opening, setOpening] = React.useState<Issue | null>(null);
  const incidentAccess = useActionAccess({ permission: 'incidents.create' });
  const manage = {
    apm_error: useActionAccess({ permission: MANAGE_PERMISSION.apm_error }),
    rum_error: useActionAccess({ permission: MANAGE_PERMISSION.rum_error }),
    log_inspection: useActionAccess({ permission: MANAGE_PERMISSION.log_inspection }),
  };
  const filter: IssueFilter = {
    status,
    ...(holder !== 'anyone' ? { assignee: holder } : {}),
    ...(kind !== 'all' ? { kinds: [kind] } : {}),
    // Someone's own issues are all of them; everyone's are the recent ones.
    ...(holder !== 'me' ? { since: Date.now() * 1_000 - RECENT_MICROS } : {}),
  };
  const issues = useQuery({
    queryKey: [...ISSUES_KEY, holder, status, kind],
    queryFn: () => issuesApi.listIssues(filter),
  });
  const draft = React.useMemo(() => (opening ? incidentDraft(opening, window.location.origin) : undefined), [opening]);

  const state: ProductStateProps | null = issues.isLoading
    ? { variant: 'loading' }
    : issues.isError
      ? { variant: 'error', error: issues.error }
      : null;

  return (
    <>
      <ModulePage
        action={
          <div className="flex flex-wrap items-center gap-2" data-issue-filters>
            <FittedSelect
              value={holder}
              onValueChange={(value) => setHolder(value as Holder)}
              options={(['me', 'none', 'anyone'] as const).map((value) => ({ value, label: t(`issues.holders.${value}`) }))}
              maxWidth={180}
              aria-label={t('issues.holder_label')}
            />
            <FittedSelect
              value={status}
              onValueChange={(value) => setStatus(value as StatusChoice)}
              options={STATUS_CHOICES.map((value) => ({ value, label: t(`issues.status.${value}`) }))}
              maxWidth={160}
              aria-label={t('issues.status_label')}
            />
            <FittedSelect
              value={kind}
              onValueChange={(value) => setKind(value as IssueKind | 'all')}
              options={[
                { value: 'all', label: t('issues.kinds.all') },
                ...ISSUE_KINDS.map((value) => ({ value, label: t(`issues.kinds.${value}`) })),
              ]}
              maxWidth={180}
              aria-label={t('issues.kind_label')}
            />
          </div>
        }
        state={state}
        contentSurface={false}
      >
        {(issues.data ?? []).length === 0 ? (
          <p className="bg-[var(--functional-surface)] px-[12px] py-4 font-sans text-sm text-tx-2">
            {holder === 'me' ? t('issues.empty_mine') : t('issues.empty')}
          </p>
        ) : (
          <ul data-issues className="flex flex-col gap-px">
            {(issues.data ?? []).map((issue) => (
              <IssueRow
                key={`${issue.kind}:${issue.id}`}
                issue={issue}
                me={me}
                nameOf={users.nameOf}
                manage={manage[issue.kind]}
                canOpenIncident={!incidentAccess.disabled}
                onOpenIncident={setOpening}
              />
            ))}
          </ul>
        )}
      </ModulePage>
      <IncidentCreateDrawer open={opening !== null} onClose={() => setOpening(null)} initial={draft} />
    </>
  );
}
