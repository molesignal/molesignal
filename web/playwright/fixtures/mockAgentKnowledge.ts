/**
 * Mock Mole Agent knowledge, memory, @ references and the start of an
 * investigation from an incident.
 *
 * The organization's knowledge has MOLE.md, services.md (with frontmatter), a
 * runbook MOLE.md points to and an on-call note it does not (a finding); the
 * Platform team's is empty and Payments' has one file and no MOLE.md. Every
 * change keeps a revision, deletions included, and a save made from an old
 * version is refused with 409. The signed-in `dev` user may change all of
 * them (they hold agent.manage). Their own memory holds a preference and a
 * fact; memory distillation is off. Kept per test.
 */
import { Buffer } from 'node:buffer';
import { createHash } from 'node:crypto';

import express, { type Express } from 'express';

import type {
  KnowledgeFile,
  KnowledgeFinding,
  KnowledgeRevision,
  KnowledgeRevisionAction,
} from '../../src/api/agent/knowledge';
import type { Memory } from '../../src/api/agent/memory';

const MINUTE = 60_000_000;
const ENTRY = 'MOLE.md';

const hashOf = (content: string) => createHash('sha256').update(content).digest('hex');

/** The frontmatter's description, else the first heading, as the backend reads them. */
function describe(content: string): string | null {
  const front = /^---\n([\s\S]*?)\n---\n/.exec(content);
  const described = front?.[1]?.match(/^description:\s*(.+)$/m)?.[1]?.trim();
  if (described) return described;
  return /^#{1,6}\s+(.+?)\s*#*$/m.exec(content)?.[1] ?? null;
}

/** The `@path` references: a `.` or a `/` in them, not after a name. */
function references(content: string): string[] {
  return [...content.matchAll(/(?:^|[^\w.@-])@([\w./-]*[./][\w./-]*)/g)].map((match) =>
    (match[1] ?? '').replace(/[./]+$/, ''),
  );
}

/** The findings of a base: what the backend's check names that these files can show. */
function findingsOf(files: readonly KnowledgeFile[]): KnowledgeFinding[] {
  if (files.length === 0) return [];
  const paths = new Set(files.map((file) => file.path));
  const findings: KnowledgeFinding[] = [];
  if (!paths.has(ENTRY)) findings.push({ kind: 'entry_missing' });
  for (const file of files) {
    for (const target of new Set(references(file.content))) {
      if (!paths.has(target)) findings.push({ kind: 'broken_reference', path: file.path, target });
    }
  }
  const entry = files.find((file) => file.path === ENTRY);
  if (entry) {
    const reached = new Set([ENTRY, ...references(entry.content)]);
    for (const file of files) {
      if (!reached.has(file.path)) findings.push({ kind: 'not_in_entry', path: file.path });
    }
  }
  return findings;
}

export function registerAgentKnowledgeRoutes(app: Express, nowIso: string) {
  const now = Date.parse(nowIso) * 1000;
  let clock = now;
  const file = (path: string, content: string, ago: number): KnowledgeFile => ({
    path,
    content,
    contentHash: hashOf(content),
    sizeBytes: Buffer.byteLength(content),
    description: describe(content),
    verifiedAt: null,
    updatedBy: 'dev',
    updatedAt: now - ago,
  });
  const bases = new Map<string, KnowledgeFile[]>([
    [
      'org',
      [
        file('MOLE.md', '# Acme\n\n- @services.md - what runs where\n- @runbooks/api-5xx.md - when the API answers 5xx\n', 90 * MINUTE),
        file(
          'services.md',
          '---\ndescription: What runs where and who owns it\n---\n# Services\n\n| Service | Owner |\n|---|---|\n| checkout | Payments |\n',
          90 * MINUTE,
        ),
        file('runbooks/api-5xx.md', '# API 5xx\n\n1. Check the load balancer.\n2. Roll back the last deploy.\n', 10 * MINUTE),
        file('oncall.md', '# On-call handover\n', 20 * MINUTE),
      ],
    ],
    ['team:team-platform', []],
    ['team:team-payments', [file('runbooks/declines.md', '# Card declines\n', 30 * MINUTE)]],
  ]);
  const keyOf = (scope: unknown, teamId: unknown) =>
    scope === 'team' ? `team:${String(teamId ?? '')}` : 'org';
  const teams: Record<string, string> = { 'team-platform': 'Platform', 'team-payments': 'Payments' };
  const revisions = new Map<string, (KnowledgeRevision & { content: string })[]>();
  let revisionCount = 0;

  const record = (
    key: string,
    path: string,
    action: KnowledgeRevisionAction,
    content: string,
    previousPath: string | null = null,
  ) => {
    clock += 1_000_000;
    revisionCount += 1;
    const list = revisions.get(key) ?? [];
    list.unshift({
      id: `rev-${revisionCount}`,
      path,
      action,
      sizeBytes: Buffer.byteLength(content),
      contentHash: hashOf(content),
      previousPath,
      chatId: null,
      createdBy: 'dev',
      createdAt: clock,
      content,
    });
    revisions.set(key, list);
  };
  const write = (key: string, path: string, content: string, action?: KnowledgeRevisionAction) => {
    const files = bases.get(key) ?? [];
    const before = files.find((item) => item.path === path);
    if (before?.contentHash === hashOf(content)) return;
    bases.set(key, [
      ...files.filter((item) => item.path !== path),
      { ...file(path, content, 0), updatedAt: clock + 1_000_000 },
    ]);
    record(key, path, action ?? (before ? 'updated' : 'created'), content);
  };
  const meta = ({ content: _content, contentHash: _hash, ...rest }: KnowledgeFile) => rest;

  app.get('/api/v1/agent/knowledge', (_req, res) => {
    const summary = (key: string) => {
      const files = bases.get(key) ?? [];
      const entry = files.find((item) => item.path === ENTRY);
      return {
        scope: key === 'org' ? 'org' : 'team',
        teamId: key === 'org' ? null : key.slice('team:'.length),
        teamName: key === 'org' ? null : teams[key.slice('team:'.length)],
        files: files.length,
        bytes: files.reduce((total, item) => total + item.sizeBytes, 0),
        entry: Boolean(entry),
        entryUpdatedAt: entry?.updatedAt ?? null,
        findings: findingsOf(files).length,
        updatedAt: files.length ? Math.max(...files.map((item) => item.updatedAt)) : null,
        canEdit: true,
      };
    };
    res.json({
      bases: ['org', 'team:team-payments', 'team:team-platform'].map(summary),
      entryFile: ENTRY,
      limits: { maxFileBytes: 1_048_576, maxTotalBytes: 5_242_880, maxFiles: 200 },
    });
  });

  app.get('/api/v1/agent/knowledge/files', (req, res) => {
    const files = bases.get(keyOf(req.query.scope, req.query.teamId)) ?? [];
    res.json({
      files: [...files].sort((a, b) => a.path.localeCompare(b.path)).map(meta),
      findings: findingsOf(files),
      canEdit: true,
    });
  });

  app.get('/api/v1/agent/knowledge/file', (req, res) => {
    const files = bases.get(keyOf(req.query.scope, req.query.teamId)) ?? [];
    const found = files.find((item) => item.path === req.query.path);
    if (!found) {
      res.status(404).json({ error: 'not_found', message: 'knowledge file not found' });
      return;
    }
    res.json(found);
  });

  app.put('/api/v1/agent/knowledge/file', (req, res) => {
    const key = keyOf(req.body?.scope, req.body?.teamId);
    const files = bases.get(key) ?? [];
    const path = String(req.body?.path ?? '').replace(/^\/+/, '');
    if (!path || path.split('/').some((part) => part.startsWith('.') || !part)) {
      res.status(400).json({ error: 'invalid', message: `\`${path}\` is not a knowledge path` });
      return;
    }
    const current = files.find((item) => item.path === path);
    if (req.body?.create && current) {
      res.status(409).json({ error: 'conflict', message: `\`${path}\` already exists` });
      return;
    }
    if (req.body?.baseHash && current?.contentHash !== req.body.baseHash) {
      res.status(409).json({ error: 'conflict', message: `\`${path}\` changed since it was read; read it again` });
      return;
    }
    write(key, path, String(req.body?.content ?? ''));
    res.json({ written: true });
  });

  app.delete('/api/v1/agent/knowledge/file', (req, res) => {
    const key = keyOf(req.query.scope, req.query.teamId);
    const path = String(req.query.path ?? '');
    const files = bases.get(key) ?? [];
    const gone = files.filter((item) => item.path === path || item.path.startsWith(`${path}/`));
    bases.set(key, files.filter((item) => !gone.includes(item)));
    for (const item of gone) record(key, item.path, 'deleted', item.content);
    res.json({ deleted: gone.length > 0, paths: gone.map((item) => item.path) });
  });

  app.post('/api/v1/agent/knowledge/move', (req, res) => {
    const key = keyOf(req.body?.scope, req.body?.teamId);
    const files = bases.get(key) ?? [];
    const from = String(req.body?.from ?? '');
    const to = String(req.body?.to ?? from);
    const found = files.find((item) => item.path === from);
    if (!found) {
      res.status(404).json({ error: 'not_found', message: 'knowledge file not found' });
      return;
    }
    found.path = to;
    found.updatedAt = now;
    for (const revision of revisions.get(key) ?? []) if (revision.path === from) revision.path = to;
    record(key, to, 'renamed', found.content, from);
    const relinked: string[] = [];
    for (const other of [...files]) {
      if (other.path === to || !references(other.content).includes(from)) continue;
      write(key, other.path, other.content.split(`@${from}`).join(`@${to}`));
      relinked.push(other.path);
    }
    res.json({ moved: true, relinked });
  });

  app.get('/api/v1/agent/knowledge/history', (req, res) => {
    const key = keyOf(req.query.scope, req.query.teamId);
    const list = (revisions.get(key) ?? []).filter((revision) => revision.path === req.query.path);
    res.json({ revisions: list.map(({ content: _content, ...rest }) => rest) });
  });

  app.get('/api/v1/agent/knowledge/revision', (req, res) => {
    const key = keyOf(req.query.scope, req.query.teamId);
    const found = (revisions.get(key) ?? []).find((revision) => revision.id === req.query.id);
    if (!found) {
      res.status(404).json({ error: 'not_found', message: 'knowledge revision not found' });
      return;
    }
    res.json(found);
  });

  app.get('/api/v1/agent/knowledge/deleted', (req, res) => {
    const key = keyOf(req.query.scope, req.query.teamId);
    const present = new Set((bases.get(key) ?? []).map((item) => item.path));
    const latest = new Map<string, KnowledgeRevision & { content: string }>();
    for (const revision of revisions.get(key) ?? []) {
      if (!latest.has(revision.path)) latest.set(revision.path, revision);
    }
    res.json({
      files: [...latest.values()]
        .filter((revision) => revision.action === 'deleted' && !present.has(revision.path))
        .map(({ content: _content, ...rest }) => rest),
    });
  });

  app.post('/api/v1/agent/knowledge/restore', (req, res) => {
    const key = keyOf(req.body?.scope, req.body?.teamId);
    const found = (revisions.get(key) ?? []).find((revision) => revision.id === req.body?.id);
    if (!found) {
      res.status(404).json({ error: 'not_found', message: 'knowledge revision not found' });
      return;
    }
    write(key, found.path, found.content, 'restored');
    res.json({ restored: true, path: found.path });
  });

  // Only the file names and the scope matter here; every file is taken as a short text.
  app.post(
    '/api/v1/agent/knowledge/upload',
    express.raw({ type: 'multipart/form-data', limit: '8mb' }),
    (req, res) => {
      const text = Buffer.isBuffer(req.body) ? req.body.toString('utf8') : '';
      const field = (name: string) => new RegExp(`name="${name}"\\r\\n\\r\\n([^\\r]*)`).exec(text)?.[1];
      const key = keyOf(field('scope'), field('teamId'));
      const names = [...text.matchAll(/name="file"; filename="([^"]+)"/g)].map((match) => match[1] ?? '');
      const written = names.filter((name) => !name.split('/').some((part) => part.startsWith('.')));
      const skipped = names
        .filter((name) => !written.includes(name))
        .map((path) => ({ path, reason: 'hidden_or_invalid_path' }));
      for (const path of written) write(key, path, `# ${path}\n`);
      res.json({ written: written.length, skipped });
    },
  );

  // ── Memory ──
  const memory = (
    id: string,
    kind: Memory['kind'],
    name: string,
    description: string,
    body: string,
    ago: number,
    source: { id: string; title: string } | null = null,
  ): Memory => ({
    id,
    scope: 'personal',
    teamId: null,
    kind,
    name,
    description,
    body,
    sourceChatId: source?.id ?? null,
    sourceChatTitle: source?.title ?? null,
    createdBy: 'dev',
    updatedBy: 'dev',
    createdAt: now - ago,
    updatedAt: now - ago,
    forgottenAt: null,
  });
  const memories: Memory[] = [
    memory('memory-time-zone', 'preference', 'Time zone', 'When writing times in answers', 'Write times in UTC+8.', 20 * MINUTE),
    memory(
      'memory-payments-db',
      'fact',
      'Payments database',
      'When payments look slow',
      'Payments runs on the primary Postgres in eu-west-1.',
      2 * 60 * MINUTE,
      { id: 'chat-payments-latency', title: 'Payments latency in eu-west-1' },
    ),
  ];
  let distill = false;

  app.get('/api/v1/agent/memories', (req, res) => {
    const team = req.query.scope === 'team' ? String(req.query.teamId ?? '') : null;
    res.json({
      memories: memories.filter(
        (item) => !item.forgottenAt && (team ? item.teamId === team : item.scope === 'personal'),
      ),
    });
  });
  app.patch('/api/v1/agent/memories/:id', (req, res) => {
    const found = memories.find((item) => item.id === req.params.id);
    if (!found) {
      res.status(404).json({ error: 'not_found', message: 'memory not found' });
      return;
    }
    Object.assign(found, {
      kind: req.body?.kind ?? found.kind,
      name: req.body?.name ?? found.name,
      description: req.body?.description ?? found.description,
      body: req.body?.body ?? found.body,
      updatedAt: now,
    });
    res.json(found);
  });
  app.delete('/api/v1/agent/memories/:id', (req, res) => {
    const index = memories.findIndex((item) => item.id === req.params.id);
    if (index >= 0) memories.splice(index, 1);
    res.json({ deleted: index >= 0 });
  });
  app.post('/api/v1/agent/memories/:id/restore', (req, res) => {
    const found = memories.find((item) => item.id === req.params.id);
    if (!found) {
      res.status(404).json({ error: 'not_found', message: 'memory not found' });
      return;
    }
    found.forgottenAt = null;
    res.json(found);
  });
  app.get('/api/v1/agent/memory-settings', (_req, res) =>
    res.json({ distillAfterChat: distill, canEdit: true, updatedAt: null }),
  );
  app.put('/api/v1/agent/memory-settings', (req, res) => {
    distill = Boolean(req.body?.distillAfterChat);
    res.json({ distillAfterChat: distill, canEdit: true, updatedAt: now });
  });

  // ── @ references ──
  const candidates = [
    { kind: 'incident', id: 'inc-2291', label: 'Public API answers 16% of requests with 502', detail: 'Critical · Acknowledged' },
    { kind: 'incident', id: 'inc-2292', label: 'Checkout p95 at 2.4 s, three times its usual', detail: 'Error · Open' },
    { kind: 'alert_rule', id: 'rule-api-5xx', label: 'API 5xx rate', detail: 'enabled' },
    { kind: 'service', id: 'checkout', label: 'checkout', detail: '' },
    { kind: 'dashboard', id: 'dash-service-health', label: 'Service health', detail: 'sre' },
    { kind: 'stream', id: 'stream-logs-default', label: 'logs/default', detail: 'logs' },
  ];
  app.get('/api/v1/agent/references', (req, res) => {
    const q = String(req.query.q ?? '').toLowerCase();
    res.json({
      results: candidates.filter(
        (item) =>
          (!req.query.kind || item.kind === req.query.kind) &&
          (!q || item.label.toLowerCase().includes(q) || item.id.toLowerCase().includes(q)),
      ),
    });
  });

  // ── Investigations started from an incident ──
  app.get('/api/v1/agent/investigate/incident/:id', (req, res) => {
    const found = candidates.find((item) => item.kind === 'incident' && item.id === req.params.id);
    res.json({
      incident: {
        id: req.params.id,
        summary: found?.label ?? 'Incident',
        severity: 'critical',
        status: 'acknowledged',
        createdAt: now - 38 * MINUTE,
      },
      team: { id: 'team-platform', name: 'Platform' },
    });
  });
  app.post('/api/v1/agent/chat/:id/rca', (req, res) =>
    res.json({ incidentId: 'inc-2291', updatedAt: now, messageId: req.body?.messageId }),
  );
}
