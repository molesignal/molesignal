import { http } from '@/lib/http';

import type { Ticket } from './tickets';

/** Where an issue comes from. */
export type IssueKind = 'apm_error' | 'rum_error' | 'log_inspection';

export type IssueStatus = 'open' | 'investigating' | 'regressed' | 'resolved' | 'ignored';

export const ISSUE_KINDS: IssueKind[] = ['apm_error', 'rum_error', 'log_inspection'];

/** One issue: an APM error group, a RUM issue or a log inspection's finding, each with the state its source keeps. */
export interface Issue {
  kind: IssueKind;
  /** The error group's fingerprint, the RUM issue ID or the log inspection ID. */
  id: string;
  /** The error type, or the inspection's name. */
  title: string;
  /** A representative message, or the inspection's one-line conclusion. */
  detail: string;
  /** The APM service, the RUM application or the inspected stream. */
  scope: string;
  /** The APM environment; the RUM application ID; the inspection's level. */
  scopeDetail: string;
  /** The APM service's namespace. */
  namespace: string | null;
  status: IssueStatus;
  assigneeId: string | null;
  teamId: string | null;
  firstSeenAt: number;
  lastSeenAt: number;
}

export interface IssueFilter {
  kinds?: IssueKind[];
  /** `unresolved` (open, investigating, regressed) by default. */
  status?: IssueStatus | 'unresolved' | 'all';
  /** `me`, `none` or a user ID; anyone when left out. */
  assignee?: string;
  /** Microseconds: only issues seen since. */
  since?: number;
  limit?: number;
}

export async function listIssues(filter: IssueFilter = {}): Promise<Issue[]> {
  const params: Record<string, string> = {};
  if (filter.kinds?.length) params.kind = filter.kinds.join(',');
  if (filter.status) params.status = filter.status;
  if (filter.assignee) params.assignee = filter.assignee;
  if (filter.since != null) params.since = String(filter.since);
  if (filter.limit != null) params.limit = String(filter.limit);
  const { data } = await http.get<{ issues: Issue[] }>('/incidents/issues', { params });
  return data.issues;
}

/** What a change of status or assignee says; a field left out stays, an assignee of `null` hands it back. */
export interface IssueChange {
  status?: Exclude<IssueStatus, 'regressed'>;
  assigneeId?: string | null;
}

/** Changes an issue where its source keeps it: APM and RUM through their own endpoints, inspections through `/incidents/issues`. */
export async function updateIssue(issue: Issue, change: IssueChange): Promise<void> {
  switch (issue.kind) {
    case 'apm_error':
      await http.put(`/apm/errors/${encodeURIComponent(issue.id)}/issue`, {
        status: change.status ?? (issue.status === 'regressed' ? 'open' : issue.status),
        assigneeId: change.assigneeId === undefined ? issue.assigneeId : change.assigneeId,
        teamId: issue.teamId,
        lastSeenAt: issue.lastSeenAt,
      });
      return;
    case 'rum_error':
      await http.patch(`/rum/issues/${encodeURIComponent(issue.id)}`, change);
      return;
    case 'log_inspection':
      await http.patch(`/incidents/issues/log_inspection/${encodeURIComponent(issue.id)}`, change);
  }
}

export async function issueTickets(issue: Issue): Promise<Ticket[]> {
  const { data } = await http.get<{ tickets: Ticket[] }>(
    `/incidents/issues/${issue.kind}/${encodeURIComponent(issue.id)}/tickets`,
  );
  return data.tickets;
}

export async function createIssueTicket(issue: Issue, connectorId: string): Promise<Ticket> {
  const { data } = await http.post<Ticket>(`/incidents/issues/${issue.kind}/${encodeURIComponent(issue.id)}/tickets`, { connectorId });
  return data;
}

/** Where the issue opens: its APM error page, RUM error page or inspection. */
export function issueHref(issue: Issue): string {
  switch (issue.kind) {
    case 'apm_error':
      return `/apm/errors?${new URLSearchParams({ namespace: issue.namespace ?? '', environment: issue.scopeDetail, error: issue.id })}`;
    case 'rum_error':
      return `/rum/errors?${new URLSearchParams({ app: issue.scopeDetail, issue: issue.id })}`;
    case 'log_inspection':
      return `/logs/inspections/${encodeURIComponent(issue.id)}`;
  }
}
