import { useMutation, useQueryClient } from '@tanstack/react-query';
import { ChevronDown, ChevronRight, Siren } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router-dom';

import * as issuesApi from '@/api/issues';
import type { Issue, IssueChange } from '@/api/issues';
import { toApiError } from '@/lib/http';
import { formatMicrosActive } from '@/lib/time';
import type { ActionAccess } from '@/product/actionAccess';
import { ChromeButton, IconButton } from '@/shell/chrome';
import { cn } from '@/shell/lib/cn';
import { FittedSelect } from '@/shell/ui/fitted-select';
import { toast } from '@/shell/ui/sonner';

import { IssueTickets } from './IssueTickets';
import { SETTABLE, STATUS_DOT } from './model';

export const ISSUES_KEY = ['issues'];

/**
 * One issue: what it is and where, how it stands and who has it; taking it, setting its status,
 * its tickets, and opening an incident from it.
 */
export function IssueRow({
  issue,
  me,
  nameOf,
  manage,
  canOpenIncident,
  onOpenIncident,
}: {
  issue: Issue;
  me: string;
  nameOf: (id: string) => string;
  manage: ActionAccess;
  canOpenIncident: boolean;
  onOpenIncident: (issue: Issue) => void;
}) {
  const { t } = useTranslation('alerts');
  const queryClient = useQueryClient();
  const [open, setOpen] = React.useState(false);
  const change = useMutation({
    mutationFn: (next: IssueChange) => issuesApi.updateIssue(issue, next),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: ISSUES_KEY }),
    onError: (error) => toast.error(toApiError(error).message),
  });
  const mine = issue.assigneeId === me;
  const busy = manage.disabled || change.isPending;

  return (
    <li data-issue={`${issue.kind}:${issue.id}`} className="flex flex-col gap-2 bg-[var(--functional-surface)] py-[10px] pl-[12px] pr-[20px] font-sans">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <IconButton
          aria-label={open ? t('issues.collapse') : t('issues.expand')}
          aria-expanded={open}
          onClick={() => setOpen((value) => !value)}
        >
          {open ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
        </IconButton>
        <span aria-hidden className={cn('h-2 w-2 shrink-0 rounded-full', STATUS_DOT[issue.status])} />
        <div className="min-w-[240px] flex-1">
          <Link
            to={issuesApi.issueHref(issue)}
            className="block max-w-full truncate text-sm font-strong text-tx-0 underline-offset-4 hover:underline"
          >
            {issue.title || issue.id}
          </Link>
          {issue.detail && <div className="mt-0.5 truncate text-xs text-tx-1">{issue.detail}</div>}
          <div className="mt-0.5 truncate text-xs text-tx-2">
            {[
              t(`issues.kinds.${issue.kind}`),
              issue.scope,
              issue.kind === 'log_inspection' ? t(`issues.levels.${issue.scopeDetail}`, { defaultValue: issue.scopeDetail }) : issue.kind === 'apm_error' ? issue.scopeDetail : '',
              t('issues.last_seen', { value: formatMicrosActive(issue.lastSeenAt, false) }),
            ]
              .filter(Boolean)
              .join(' · ')}
          </div>
        </div>
        <span className="w-[120px] shrink-0 truncate text-xs text-tx-1" data-issue-assignee>
          {issue.assigneeId ? nameOf(issue.assigneeId) : t('issues.unassigned')}
        </span>
        <ChromeButton
          size="sm"
          disabled={busy}
          disabledReason={manage.reason}
          onClick={() => change.mutate({ assigneeId: mine ? null : me })}
        >
          {mine ? t('issues.unassign') : t('issues.assign_me')}
        </ChromeButton>
        <FittedSelect
          value={issue.status}
          onValueChange={(status) => change.mutate({ status: status as (typeof SETTABLE)[number] })}
          options={[
            ...(issue.status === 'regressed' ? [{ value: 'regressed', label: t('issues.status.regressed'), disabled: true }] : []),
            ...SETTABLE.map((status) => ({ value: status, label: t(`issues.status.${status}`) })),
          ]}
          maxWidth={140}
          disabled={busy}
          aria-label={t('issues.status_label')}
        />
        <IconButton
          aria-label={t('issues.open_incident')}
          disabled={!canOpenIncident}
          onClick={() => onOpenIncident(issue)}
        >
          <Siren className="h-3.5 w-3.5" />
        </IconButton>
      </div>
      {open && (
        <div className="pl-[34px]">
          <IssueTickets issue={issue} />
        </div>
      )}
    </li>
  );
}
