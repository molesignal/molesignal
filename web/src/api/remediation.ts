import { http } from '@/lib/http';

import type { NotifyTargetType } from './notify';

export type RemediationRisk = 'l2' | 'l3';
export type ParameterKind = 'text' | 'number' | 'select';
export type HttpVerb = 'GET' | 'POST' | 'PUT' | 'PATCH';
export type KubernetesOperation = 'restart' | 'scale' | 'rollback';
export type WorkloadKind = 'Deployment' | 'StatefulSet' | 'DaemonSet';
export type VerifyBy = 'incident_resolved' | 'rule_healthy';

export interface RemediationParameter {
  key: string;
  label: string;
  kind: ParameterKind;
  options: string[];
  required: boolean;
  default?: string | null;
}

export interface HttpTarget {
  kind: 'http';
  method: HttpVerb;
  url: string;
  /** Header names; their values never come back, and an empty value keeps the saved one. */
  headers?: Record<string, string>;
  body: string;
  /** Not given back; send one to set it, an empty one to clear it, none to keep it. */
  signingSecret?: string | null;
}

export interface KubernetesTarget {
  kind: 'kubernetes';
  clusterId: string;
  operation: KubernetesOperation;
  namespace: string;
  workloadKind: WorkloadKind;
  workloadName: string;
  replicas?: string | null;
}

export type RemediationTarget = HttpTarget | KubernetesTarget;

/** Where the notice after a pre-approved run goes: a connector and a group or address on it. */
export interface PreapprovalChannel {
  connectorId: string;
  targetType: Extract<NotifyTargetType, 'fixed_group' | 'fixed_address'>;
  target: string;
}

/**
 * Lets an action run without waiting on the incidents of some services, a few times in a window,
 * until an expiry. An L3 action needs a second person to confirm it.
 */
export interface RemediationPreapproval {
  services: string[];
  maxRuns: number;
  windowSecs: number;
  expiresAt: number | null;
  channels: PreapprovalChannel[];
  approvers: { userId: string; at: number }[];
  setBy: string;
  setAt: number;
}

export type RemediationPreapprovalInput = Pick<
  RemediationPreapproval,
  'services' | 'maxRuns' | 'windowSecs' | 'expiresAt' | 'channels'
>;

/** Where a pre-approval stands, as the backend reads it now. */
export type PreapprovalState = 'off' | 'expired' | 'awaiting_approver' | 'used_up' | 'active';

/** The organization's switch, and per action with a pre-approval the runs used in its window. */
export interface PreapprovalOverview {
  enabled: boolean;
  actions: Record<string, { used: number; state: PreapprovalState }>;
}

/** An action set up beforehand and run on an incident once approved. */
export interface RemediationAction {
  id: string;
  name: string;
  description: string;
  target: RemediationTarget;
  parameters: RemediationParameter[];
  services: string[];
  teamIds: string[];
  risk: RemediationRisk;
  /** Microseconds after running to check it worked; 0 checks nothing. */
  verifyAfter: number;
  verifyBy: VerifyBy;
  enabled: boolean;
  /** Which secrets are set: `signing_secret`, `header:<name>`. */
  secretsSet: string[];
  /** Set on its own route; the action's form leaves it alone. */
  preapproval?: RemediationPreapproval | null;
  createdAt: number;
  updatedAt: number;
}

export type RemediationActionInput = Omit<
  RemediationAction,
  'id' | 'secretsSet' | 'preapproval' | 'createdAt' | 'updatedAt'
>;

export interface KubernetesCluster {
  id: string;
  name: string;
  apiServer: string;
  caCert: string;
  createdAt: number;
  updatedAt: number;
}

export interface KubernetesClusterInput {
  name: string;
  apiServer: string;
  caCert: string;
  /** Empty keeps the saved token. */
  token: string;
}

export type RemediationRunStatus =
  | 'awaiting_approval'
  | 'running'
  | 'succeeded'
  | 'failed'
  | 'declined'
  | 'verifying'
  | 'verified'
  | 'verification_failed';

/** An action started on an incident: its approval, what it did and how it was checked. */
export interface RemediationRun {
  id: string;
  incidentId: string;
  actionId: string;
  actionName: string;
  approvalId: string;
  inputs: Record<string, string>;
  status: RemediationRunStatus;
  output: string;
  verifyAt: number | null;
  verification: string;
  requestedBy: string;
  executedBy: string | null;
  /** Approved by a pre-approval, without waiting. */
  preapproved?: boolean;
  createdAt: number;
  updatedAt: number;
}

export async function listActions(): Promise<RemediationAction[]> {
  const { data } = await http.get<{ actions: RemediationAction[] }>('/incidents/remediation/actions');
  return data.actions;
}

export async function createAction(input: RemediationActionInput): Promise<RemediationAction> {
  const { data } = await http.post<RemediationAction>('/incidents/remediation/actions', input);
  return data;
}

export async function updateAction(id: string, input: RemediationActionInput): Promise<RemediationAction> {
  const { data } = await http.put<RemediationAction>(`/incidents/remediation/actions/${encodeURIComponent(id)}`, input);
  return data;
}

export async function deleteAction(id: string) {
  await http.delete(`/incidents/remediation/actions/${encodeURIComponent(id)}`);
}

export async function listClusters(): Promise<KubernetesCluster[]> {
  const { data } = await http.get<{ clusters: KubernetesCluster[] }>('/incidents/remediation/clusters');
  return data.clusters;
}

export async function createCluster(input: KubernetesClusterInput): Promise<KubernetesCluster> {
  const { data } = await http.post<KubernetesCluster>('/incidents/remediation/clusters', input);
  return data;
}

export async function updateCluster(id: string, input: KubernetesClusterInput): Promise<KubernetesCluster> {
  const { data } = await http.put<KubernetesCluster>(`/incidents/remediation/clusters/${encodeURIComponent(id)}`, input);
  return data;
}

export async function deleteCluster(id: string) {
  await http.delete(`/incidents/remediation/clusters/${encodeURIComponent(id)}`);
}

export async function testCluster(id: string): Promise<{ ok: boolean; version: string }> {
  const { data } = await http.post<{ ok: boolean; version: string }>(
    `/incidents/remediation/clusters/${encodeURIComponent(id)}/test`,
  );
  return data;
}

/** The actions an incident can run and those started on it. */
export async function incidentRemediations(
  incidentId: string,
): Promise<{ actions: RemediationAction[]; runs: RemediationRun[] }> {
  const { data } = await http.get<{ actions: RemediationAction[]; runs: RemediationRun[] }>(
    `/incidents/${encodeURIComponent(incidentId)}/remediations`,
  );
  return data;
}

/**
 * Starts an action on an incident: it waits for approval, then runs; when a pre-approval covers it,
 * it runs at once (`preapproved`).
 */
export async function requestRemediation(
  incidentId: string,
  input: { actionId: string; inputs: Record<string, string>; reason: string },
): Promise<{
  run: RemediationRun | null;
  approval: { id: string; requiredApprovals: number };
  preapproved?: boolean;
}> {
  const { data } = await http.post<{
    run: RemediationRun | null;
    approval: { id: string; requiredApprovals: number };
    preapproved?: boolean;
  }>(`/incidents/${encodeURIComponent(incidentId)}/remediations`, input);
  return data;
}

export async function preapprovalOverview(): Promise<PreapprovalOverview> {
  const { data } = await http.get<PreapprovalOverview>('/incidents/remediation/preapproval');
  return data;
}

export async function setPreapprovalEnabled(enabled: boolean): Promise<{ enabled: boolean }> {
  const { data } = await http.put<{ enabled: boolean }>('/incidents/remediation/preapproval', { enabled });
  return data;
}

/** Sets an action's pre-approval; whoever sets it is its first approver. */
export async function setPreapproval(
  actionId: string,
  input: RemediationPreapprovalInput,
): Promise<RemediationPreapproval> {
  const { data } = await http.put<{ preapproval: RemediationPreapproval }>(
    `/incidents/remediation/actions/${encodeURIComponent(actionId)}/preapproval`,
    input,
  );
  return data.preapproval;
}

export async function clearPreapproval(actionId: string) {
  await http.delete(`/incidents/remediation/actions/${encodeURIComponent(actionId)}/preapproval`);
}

/** Another person confirms a pre-approval (an L3 action needs two). */
export async function confirmPreapproval(actionId: string): Promise<RemediationPreapproval> {
  const { data } = await http.post<{ preapproval: RemediationPreapproval }>(
    `/incidents/remediation/actions/${encodeURIComponent(actionId)}/preapproval/confirm`,
  );
  return data.preapproval;
}
