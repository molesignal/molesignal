import { http } from '@/lib/http';

export type PostmortemStatus = 'draft' | 'in_review' | 'published';

/** An incident's internal postmortem: one per incident, written in Markdown. */
export interface Postmortem {
  id: string;
  incidentId: string;
  title: string;
  status: PostmortemStatus;
  body: string;
  ownerId: string | null;
  reviewerIds: string[];
  createdBy: string | null;
  createdAt: number;
  updatedAt: number;
  publishedAt: number | null;
}

export interface ActionItem {
  id: string;
  postmortemId: string;
  incidentId: string;
  title: string;
  ownerId: string | null;
  dueAt: number | null;
  status: 'open' | 'done';
  ticketId: string | null;
  ticketKey: string;
  ticketUrl: string;
  createdAt: number;
  updatedAt: number;
}

export interface PostmortemSummary extends Postmortem {
  incidentSummary: string;
  openActions: number;
  overdueActions: number;
}

export interface PostmortemDetail {
  postmortem: Postmortem | null;
  actions: ActionItem[];
}

/** An action item of the caller's, with the title of its postmortem. */
export interface OwnedActionItem extends ActionItem {
  postmortemTitle: string;
}

/** The caller's open action items, the ones due soonest first. */
export async function mine(): Promise<OwnedActionItem[]> {
  const { data } = await http.get<{ actions: OwnedActionItem[] }>('/incidents/postmortem-actions/mine');
  return data.actions;
}

export async function list(): Promise<PostmortemSummary[]> {
  const { data } = await http.get<{ postmortems: PostmortemSummary[] }>('/incidents/postmortems');
  return data.postmortems;
}

export async function forIncident(incidentId: string): Promise<PostmortemDetail> {
  const { data } = await http.get<PostmortemDetail>(`/incidents/${encodeURIComponent(incidentId)}/postmortem`);
  return data;
}

export async function create(incidentId: string, input: { title: string; body: string }): Promise<PostmortemDetail> {
  const { data } = await http.post<PostmortemDetail>(`/incidents/${encodeURIComponent(incidentId)}/postmortem`, input);
  return data;
}

export async function update(
  id: string,
  patch: { title?: string; body?: string; status?: PostmortemStatus; ownerId?: string | null },
): Promise<PostmortemDetail> {
  const { data } = await http.put<PostmortemDetail>(`/incidents/postmortems/${encodeURIComponent(id)}`, patch);
  return data;
}

export async function addAction(id: string, input: { title: string; ownerId?: string | null; dueAt?: number | null }): Promise<ActionItem> {
  const { data } = await http.post<ActionItem>(`/incidents/postmortems/${encodeURIComponent(id)}/actions`, input);
  return data;
}

export async function updateAction(
  id: string,
  actionId: string,
  patch: { title?: string; ownerId?: string | null; dueAt?: number | null; status?: 'open' | 'done' },
): Promise<ActionItem> {
  const { data } = await http.put<ActionItem>(
    `/incidents/postmortems/${encodeURIComponent(id)}/actions/${encodeURIComponent(actionId)}`,
    patch,
  );
  return data;
}

export async function deleteAction(id: string, actionId: string) {
  await http.delete(`/incidents/postmortems/${encodeURIComponent(id)}/actions/${encodeURIComponent(actionId)}`);
}

export async function actionTicket(id: string, actionId: string, connectorId: string): Promise<ActionItem> {
  const { data } = await http.post<ActionItem>(
    `/incidents/postmortems/${encodeURIComponent(id)}/actions/${encodeURIComponent(actionId)}/ticket`,
    { connectorId: connectorId },
  );
  return data;
}
