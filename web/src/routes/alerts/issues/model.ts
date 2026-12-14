import type { Issue, IssueKind, IssueStatus } from '@/api/issues';
import { issueHref } from '@/api/issues';

import type { IncidentDraft } from '../incidents/CreateDrawer';

/** The permission that changes an issue's status or assignee, per source. */
export const MANAGE_PERMISSION: Record<IssueKind, `${string}.${string}`> = {
  apm_error: 'apm.errors.manage',
  rum_error: 'rum.issues.manage',
  log_inspection: 'inspections.manage',
};

/** The statuses a person can set: regressed is only ever judged by the source. */
export const SETTABLE: Array<Exclude<IssueStatus, 'regressed'>> = ['open', 'investigating', 'resolved', 'ignored'];

/** A status's dot: what needs somebody stands out, what is settled recedes. */
export const STATUS_DOT: Record<IssueStatus, string> = {
  regressed: 'bg-red',
  open: 'bg-yellow',
  investigating: 'bg-blue',
  resolved: 'bg-green',
  ignored: 'bg-tx-3',
};

/** How long back the list looks when it is not narrowed to someone: a week. */
export const RECENT_MICROS = 7 * 24 * 3_600 * 1_000_000;

/** A new incident started from an issue: its title, what it says, where it is, and a label that leads back. */
export function incidentDraft(issue: Issue, origin: string): IncidentDraft {
  const link = `${origin}${issueHref(issue)}`;
  const where = [issue.scope, issue.scopeDetail].filter(Boolean).join(' · ');

  return {
    title: issue.title,
    description: [issue.detail, where, link].filter(Boolean).join('\n\n'),
    services: issue.kind === 'apm_error' ? issue.scope : '',
    labels: `issue=${issue.kind}:${issue.id}`,
  };
}
