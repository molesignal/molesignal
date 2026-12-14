import { http } from '@/lib/http';

/** Whose knowledge: the organization has one, every team one of its own. */
export interface KnowledgeScope {
  scope: 'org' | 'team';
  teamId?: string | null;
}

export interface KnowledgeBase extends KnowledgeScope {
  teamName?: string | null;
  files: number;
  bytes: number;
  /** MOLE.md is there: every chat of the scope reads it. */
  entry: boolean;
  entryUpdatedAt?: number | null;
  /** How many things the base's check found worth a look. */
  findings: number;
  updatedAt?: number | null;
  canEdit: boolean;
}

export interface KnowledgeLimits {
  maxFileBytes: number;
  maxTotalBytes: number;
  maxFiles: number;
}

export interface KnowledgeOverview {
  bases: KnowledgeBase[];
  entryFile: string;
  limits: KnowledgeLimits;
}

export interface KnowledgeFileMeta {
  path: string;
  sizeBytes: number;
  /** The frontmatter's description, else the first heading. */
  description?: string | null;
  /** The frontmatter's `verified` day. */
  verifiedAt?: number | null;
  updatedBy: string;
  updatedAt: number;
}

export interface KnowledgeFile extends KnowledgeFileMeta {
  content: string;
  /** The version read: a save made from it is refused when the file changed since. */
  contentHash: string;
}

export type KnowledgeFindingKind =
  | 'entry_missing'
  | 'broken_reference'
  | 'conflicts'
  | 'stale'
  | 'large'
  | 'no_description'
  | 'not_in_entry';

/** Something in a base worth a look: a lead, not a fault in itself. */
export interface KnowledgeFinding {
  kind: KnowledgeFindingKind;
  path?: string;
  /** The missing file a reference points to. */
  target?: string;
  /** How many lines are marked as conflicts. */
  count?: number;
  /** When a stale file was last verified or changed. */
  at?: number;
}

export type KnowledgeRevisionAction = 'created' | 'updated' | 'deleted' | 'renamed' | 'restored';

/** One change of a file: its content after the change, or for a deletion what was deleted. */
export interface KnowledgeRevision {
  id: string;
  path: string;
  action: KnowledgeRevisionAction;
  sizeBytes: number;
  contentHash: string;
  previousPath?: string | null;
  /** The Mole Agent chat the change was made in. */
  chatId?: string | null;
  createdBy: string;
  createdAt: number;
  content?: string;
}

export const ENTRY_FILE = 'MOLE.md';

function params(scope: KnowledgeScope, path?: string): Record<string, string> {
  const result: Record<string, string> = { scope: scope.scope };
  if (scope.scope === 'team' && scope.teamId) result.teamId = scope.teamId;
  if (path !== undefined) result.path = path;
  return result;
}

export function scopeKey(scope: KnowledgeScope): string {
  return scope.scope === 'team' ? `team:${scope.teamId ?? ''}` : 'org';
}

export async function knowledgeOverview(): Promise<KnowledgeOverview> {
  const { data } = await http.get<KnowledgeOverview>('/agent/knowledge');
  return data;
}

export interface KnowledgeFileList {
  files: KnowledgeFileMeta[];
  findings: KnowledgeFinding[];
  canEdit: boolean;
}

export async function listKnowledgeFiles(scope: KnowledgeScope): Promise<KnowledgeFileList> {
  const { data } = await http.get<KnowledgeFileList>('/agent/knowledge/files', {
    params: params(scope),
  });
  return { files: data.files ?? [], findings: data.findings ?? [], canEdit: data.canEdit };
}

export async function readKnowledgeFile(scope: KnowledgeScope, path: string): Promise<KnowledgeFile> {
  const { data } = await http.get<KnowledgeFile>('/agent/knowledge/file', {
    params: params(scope, path),
  });
  return data;
}

export interface WriteOptions {
  /** The version the change was made from: refused with 409 when the file changed since. */
  baseHash?: string | undefined;
  /** A new file: refused with 409 when the path is taken. */
  create?: boolean | undefined;
}

export async function writeKnowledgeFile(
  scope: KnowledgeScope,
  path: string,
  content: string,
  options: WriteOptions = {},
): Promise<void> {
  await http.put('/agent/knowledge/file', { ...params(scope), path, content, ...options });
}

/** Delete a file, or a folder with everything in it; the files stay in the history. */
export async function deleteKnowledgePath(scope: KnowledgeScope, path: string): Promise<string[]> {
  const { data } = await http.delete<{ paths?: string[] }>('/agent/knowledge/file', {
    params: params(scope, path),
  });
  return data.paths ?? [];
}

/** Rename or move a file; the other files' `@from` are rewritten, and named here. */
export async function moveKnowledgeFile(
  scope: KnowledgeScope,
  from: string,
  to: string,
): Promise<string[]> {
  const { data } = await http.post<{ relinked?: string[] }>('/agent/knowledge/move', {
    ...params(scope),
    from,
    to,
  });
  return data.relinked ?? [];
}

/** The revisions of a file, newest first, without their content. */
export async function knowledgeHistory(
  scope: KnowledgeScope,
  path: string,
): Promise<KnowledgeRevision[]> {
  const { data } = await http.get<{ revisions?: KnowledgeRevision[] }>('/agent/knowledge/history', {
    params: params(scope, path),
  });
  return data.revisions ?? [];
}

export async function knowledgeRevision(scope: KnowledgeScope, id: string): Promise<KnowledgeRevision> {
  const { data } = await http.get<KnowledgeRevision>('/agent/knowledge/revision', {
    params: { ...params(scope), id },
  });
  return data;
}

/** The files deleted from a base, each with its last revision, newest first. */
export async function deletedKnowledgeFiles(scope: KnowledgeScope): Promise<KnowledgeRevision[]> {
  const { data } = await http.get<{ files?: KnowledgeRevision[] }>('/agent/knowledge/deleted', {
    params: params(scope),
  });
  return data.files ?? [];
}

/** Write a revision's content back at its path; returns the path. */
export async function restoreKnowledgeRevision(scope: KnowledgeScope, id: string): Promise<string> {
  const { data } = await http.post<{ path: string }>('/agent/knowledge/restore', { ...params(scope), id });
  return data.path;
}

export interface UploadOutcome {
  written: number;
  skipped: { path: string; reason: 'hidden_or_invalid_path' | 'too_large' | 'not_text' }[];
}

/** Upload text files, or a whole folder: each file's name is its path in the folder. */
export async function uploadKnowledge(
  scope: KnowledgeScope,
  files: readonly { path: string; file: File }[],
  dir = '',
): Promise<UploadOutcome> {
  const form = new FormData();
  form.append('scope', scope.scope);
  if (scope.scope === 'team' && scope.teamId) form.append('teamId', scope.teamId);
  if (dir) form.append('dir', dir);
  for (const { path, file } of files) form.append('file', file, path);
  const { data } = await http.post<UploadOutcome>('/agent/knowledge/upload', form);
  return data;
}
