import { http } from '@/lib/http';
import type { Severity } from '@/types/alerting';

import type { ConditionOperator } from './alertRouting';

export type TicketSystem = 'jira' | 'meegle' | 'servicenow' | 'github' | 'gitlab' | 'linear';

export interface TicketAutoRule {
  enabled: boolean;
  conditions: Array<{ key: string; operator: ConditionOperator; values: string[] }>;
  minSeverity: Severity | null;
}

export interface TicketComments {
  acknowledged: boolean;
  resolved: boolean;
  notes: boolean;
}

/** Jira: Cloud signs in with an email and an API token, Data Center with a personal access token. */
export interface JiraSettings {
  siteUrl: string;
  deployment: 'cloud' | 'data_center';
  email: string;
  projectKey: string;
  issueType: string;
  /** Severity → priority name. */
  priorities: Record<string, string>;
  labels: string[];
  fields?: Record<string, unknown>;
  /** A transition's name or ID; empty takes the first one to a done status. */
  resolveTransition: string;
}

/** Feishu Project in China, Meegle elsewhere: the address follows the platform and is not edited. */
export type MeegleSite = 'feishu' | 'lark';

/** Meegle (Feishu Project): a plugin's ID and secret, acting as `user_key` in space `project_key`. */
export interface MeegleSettings {
  site: MeegleSite;
  pluginId: string;
  userKey: string;
  projectKey: string;
  workItemTypeKey: string;
  priorityField: string;
  priorities: Record<string, string>;
  fields?: Record<string, unknown>;
  resolveTransitionId: number | null;
  resolveNodeId: string;
  /** State keys that count as done. */
  doneStates: string[];
}

/** ServiceNow's Table API: a record in `table`, by basic authentication, OAuth client credentials or an API key. */
export interface ServiceNowSettings {
  instanceUrl: string;
  auth: 'basic' | 'oauth' | 'api_key';
  username: string;
  clientId: string;
  table: string;
  /** `sys_id`s. */
  assignmentGroup: string;
  callerId: string;
  category: string;
  /** Severity or priority → `impact/urgency`, or one number for both. */
  priorities: Record<string, string>;
  fields?: Record<string, unknown>;
  /** The `state` value a resolve writes. */
  resolveState: string;
  closeCode: string;
  /** `state` values that count as done. */
  doneStates: string[];
}

/** GitHub Issues: one repository, by an access token. `apiUrl` is `https://<host>/api/v3` on GitHub Enterprise Server. */
export interface GitHubSettings {
  apiUrl: string;
  owner: string;
  repo: string;
  labels: string[];
  /** Severity or priority → label name. */
  priorities: Record<string, string>;
  /** User names. */
  assignees: string[];
}

/** GitLab Issues: one project (full path or ID), by a personal or project access token. */
export interface GitLabSettings {
  siteUrl: string;
  project: string;
  issueType: 'issue' | 'incident';
  labels: string[];
  /** Severity or priority → label name. */
  priorities: Record<string, string>;
}

/** Linear: one team, by a personal API key. */
export interface LinearSettings {
  teamKey: string;
  /** Names; ones the team and workspace lack are skipped. */
  labels: string[];
  /** Severity or priority → 1 (urgent) to 4 (low). */
  priorities: Record<string, string>;
  /** A state's name; empty takes the team's first completed state. */
  resolveState: string;
}

export type TicketSettings =
  | JiraSettings
  | MeegleSettings
  | ServiceNowSettings
  | GitHubSettings
  | GitLabSettings
  | LinearSettings;

export interface TicketConnector {
  id: string;
  name: string;
  system: TicketSystem;
  settings: TicketSettings;
  /** Which secrets are set: `apiToken`, `webhookSecret`, `pluginSecret`, `password`, `clientSecret`, `apiKey`. */
  secretsSet: string[];
  comments: TicketComments;
  transitionOnResolve: boolean;
  resolveIncidentWhenDone: boolean;
  auto: TicketAutoRule;
  onMajorIncident: boolean;
  enabled: boolean;
  /** Jira only: where Jira sends its webhook. */
  webhookPath?: string;
  createdAt: number;
  updatedAt: number;
}

export type TicketConnectorInput = Omit<TicketConnector, 'id' | 'secretsSet' | 'webhookPath' | 'createdAt' | 'updatedAt'> & {
  /** New secrets; an empty one keeps the saved value. */
  secrets: Record<string, string>;
};

/** What a ticket is made for: an incident, or an issue (an APM error, a RUM error or a log inspection finding). */
export type TicketSubject = 'incident' | 'apm_error' | 'rum_error' | 'log_inspection';

/** A ticket made in a ticket system. */
export interface Ticket {
  id: string;
  subjectKind: TicketSubject;
  /** The incident ID, the APM error group's fingerprint, the RUM issue ID or the log inspection ID. */
  subjectId: string;
  connectorId: string;
  system: TicketSystem;
  externalId: string;
  externalKey: string;
  url: string;
  status: string;
  done: boolean;
  createdBy: string | null;
  createdAt: number;
  syncedAt: number;
  lastError: string;
}

export async function listConnectors(): Promise<TicketConnector[]> {
  const { data } = await http.get<{ connectors: TicketConnector[] }>('/incidents/tickets/connectors');
  return data.connectors;
}

/** The address of each Meegle platform, as the backend lists them. */
export async function listSites(): Promise<{ meegle: Array<{ key: MeegleSite; url: string }> }> {
  const { data } = await http.get<{ meegle: Array<{ key: MeegleSite; url: string }> }>('/incidents/tickets/sites');
  return data;
}

export async function createConnector(input: TicketConnectorInput): Promise<TicketConnector> {
  const { data } = await http.post<TicketConnector>('/incidents/tickets/connectors', input);
  return data;
}

export async function updateConnector(id: string, input: TicketConnectorInput): Promise<TicketConnector> {
  const { data } = await http.put<TicketConnector>(`/incidents/tickets/connectors/${encodeURIComponent(id)}`, input);
  return data;
}

export async function deleteConnector(id: string) {
  await http.delete(`/incidents/tickets/connectors/${encodeURIComponent(id)}`);
}

export async function testConnector(id: string): Promise<{ ok: boolean; detail: string }> {
  const { data } = await http.post<{ ok: boolean; detail: string }>(
    `/incidents/tickets/connectors/${encodeURIComponent(id)}/test`,
  );
  return data;
}

export async function incidentTickets(incidentId: string): Promise<Ticket[]> {
  const { data } = await http.get<{ tickets: Ticket[] }>(
    `/incidents/${encodeURIComponent(incidentId)}/tickets`,
  );
  return data.tickets;
}

export async function createTicket(incidentId: string, connectorId: string): Promise<Ticket> {
  const { data } = await http.post<Ticket>(
    `/incidents/${encodeURIComponent(incidentId)}/tickets`,
    { connectorId: connectorId },
  );
  return data;
}
