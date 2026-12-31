#!/usr/bin/env node
// Seed Molesignal with representative QA data.
//
// Idempotent: streams upsert on `id`; control-plane objects are timestamped so
// re-runs append rather than collide. Telemetry rows are append-only and walk
// a sliding window relative to `Date.now()`.
//
// Usage:
//   node scripts/seed_backend_data.mjs [--skip-verify]
//   node scripts/seed_backend_data.mjs --telemetry-only
//   node scripts/seed_backend_data.mjs --topology-only
//   node scripts/seed_backend_data.mjs --rum-only
//
// Environment:
//   MS_SEED_API           API base URL                (default: http://127.0.0.1:5080/api/v1)
//   MS_SEED_EMAIL         Login email                 (default: admin@example.com)
//   MS_SEED_PASSWORD      Login password              (default: admin)
//   MS_SEED_TOKEN         API token, instead of signing in (needed for an account with MFA)
//   MS_SEED_DB            Postgres database           (default: molesignal)
//   MS_SEED_PGUSER        Postgres user               (default: molesignal)
//   MS_SEED_PGPASSWORD    Postgres password           (default: molesignal)
//   MS_SEED_PG_CONTAINER  Postgres container          (auto-detected if omitted)
//   MS_SEED_API_ONLY      Skip direct Postgres writes (schema-on-write mode)
//   MS_SEED_SKIP_VERIFY   Set to "1" to skip verify

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import process from 'node:process';

import {
  CLIENTS,
  hexId,
  registerRumApplication,
  sendRumSession,
} from './rum_seed_events.mjs';

// ---------- Config ----------

const ARGS = new Set(process.argv.slice(2));

const API_BASE =(process.env.MS_SEED_API ?? 'http://127.0.0.1:5080/api/v1').replace(/\/$/, '');
const PG_DATABASE = process.env.MS_SEED_DB ?? 'molesignal';
const PG_USER = process.env.MS_SEED_PGUSER ?? 'molesignal';
const PG_PASSWORD = process.env.MS_SEED_PGPASSWORD ?? 'molesignal';
const LOGIN_EMAIL = process.env.MS_SEED_EMAIL ?? 'admin@example.com';
const LOGIN_PASSWORD = process.env.MS_SEED_PASSWORD ?? 'admin';
const API_TOKEN = process.env.MS_SEED_TOKEN;
const API_ONLY = process.env.MS_SEED_API_ONLY === '1';
const SKIP_VERIFY = ARGS.has('--skip-verify') || process.env.MS_SEED_SKIP_VERIFY === '1';

if (ARGS.has('-h') || ARGS.has('--help')) {
  printHelp();
  process.exit(0);
}

const PG_CONTAINER = process.env.MS_SEED_PG_CONTAINER ?? detectPostgresContainer();

const NOW_MS = Date.now();
const NOW_US = NOW_MS * 1000;
const STAMP = new Date(NOW_MS).toISOString().replace(/[-:.TZ]/g, '').slice(0, 14);
const EXEMPLAR_MARKER_FIELD = '__molesignal_exemplar';
const EXEMPLAR_VALUE_FIELD = '__molesignal_exemplar_value';
const EXEMPLAR_LABELS_FIELD = '__molesignal_exemplar_labels';

// ---------- Helpers ----------

function printHelp() {
  console.log(`Usage:
  node scripts/seed_backend_data.mjs [--skip-verify]
  node scripts/seed_backend_data.mjs --telemetry-only
  node scripts/seed_backend_data.mjs --topology-only
  node scripts/seed_backend_data.mjs --rum-only

Seeds streams, logs, metrics, traces, RUM data, service graph edges, and
representative control-plane objects. Use --telemetry-only to append a fresh
logs/metrics/traces window without duplicating control-plane resources. Use
--rum-only to append RUM sessions (views, actions, resources, errors, long tasks,
vitals) and replay payloads plus their linked traces, without creating unrelated
control-plane resources.

Environment:
  MS_SEED_API            API base URL. Default: ${API_BASE}
  MS_SEED_EMAIL          Login email. Default: ${LOGIN_EMAIL}
  MS_SEED_PASSWORD       Login password. Default: ${LOGIN_PASSWORD}
  MS_SEED_TOKEN          API token, instead of signing in. Needed for an account with MFA.
  MS_SEED_DB             Postgres database. Default: ${PG_DATABASE}
  MS_SEED_PGUSER         Postgres user. Default: ${PG_USER}
  MS_SEED_PGPASSWORD     Postgres password. Default: ${PG_PASSWORD}
  MS_SEED_PG_CONTAINER   Postgres container. Auto-detected when omitted.
  MS_SEED_API_ONLY       "1" to use API/schema-on-write without direct Postgres access.
  MS_SEED_SKIP_VERIFY    "1" to skip verification.`);
}

function detectPostgresContainer() {
  try {
    const rows = execFileSync('docker', ['ps', '--format', '{{.Names}}\t{{.Image}}'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    })
      .trim()
      .split('\n')
      .filter(Boolean)
      .map((line) => {
        const [name, image] = line.split('\t');
        return { name, image };
      });
    const preferred = rows.find((r) => /postgres/i.test(r.name) && /molesignal/i.test(r.name));
    if (preferred) return preferred.name;
    const anyPg = rows.find((r) => /postgres/i.test(r.name) || /postgres/i.test(r.image));
    if (anyPg) return anyPg.name;
  } catch {
    // docker not available — fall through to the name the repository's devcontainer gives it.
  }
  return 'molesignal_devcontainer-postgresql-1';
}

const sqlString = (v) => `'${String(v).replaceAll("'", "''")}'`;
const jsonSql = (v) => `${sqlString(JSON.stringify(v))}::jsonb`;
// Microseconds since the epoch as a TIMESTAMPTZ, exact to the microsecond.
const timestampSql = (micros) => `(TIMESTAMPTZ 'epoch' + ${micros} * INTERVAL '1 microsecond')`;
const field = (name, dataType, indexed = false) => ({
  name,
  dataType,
  nullable: true,
  indexed,
});

function psql(sql, { capture = false } = {}) {
  const flags = ['-U', PG_USER, '-d', PG_DATABASE, '-v', 'ON_ERROR_STOP=1', '-q'];
  if (capture) flags.push('-t', '-A');
  return execFileSync(
    'docker',
    ['exec', '-i', '-e', `PGPASSWORD=${PG_PASSWORD}`, PG_CONTAINER, 'psql', ...flags],
    { input: sql, encoding: 'utf8', maxBuffer: 10 * 1024 * 1024 },
  );
}

class ApiClient {
  constructor(baseUrl) {
    this.base = baseUrl;
    this.token = null;
    this.sessionCookie = null;
    this.userId = null;
    this.orgId = null;
  }

  async request(method, path, body, { auth = true, headers: extra = {} } = {}) {
    const headers = { accept: 'application/json', connection: 'close', ...extra };
    if (body !== undefined) headers['content-type'] = 'application/json';
    if (auth && this.token) headers.authorization = `Bearer ${this.token}`;
    if (auth && this.sessionCookie) headers.cookie = this.sessionCookie;
    const resp = await fetch(`${this.base}${path}`, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const accessCookie = resp.headers.getSetCookie().find((c) => c.startsWith('accessToken='));
    if (accessCookie) this.sessionCookie = accessCookie.split(';')[0];
    const text = await resp.text();
    let data = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        data = text;
      }
    }
    if (!resp.ok) {
      const msg =
        (data && typeof data === 'object' && (data.message ?? data.error)) ||
        (typeof data === 'string' && data) ||
        text;
      throw new Error(`${method} ${path} -> ${resp.status} ${msg}`);
    }
    return data;
  }

  get(path) {
    return this.request('GET', path);
  }
  post(path, body, opts) {
    return this.request('POST', path, body, opts);
  }
  put(path, body) {
    return this.request('PUT', path, body);
  }

  async login(email, password) {
    const { login, mfa } = await this.post('/auth/signin', { email, password }, { auth: false });
    if (mfa) {
      throw new Error(
        `${email} has multi-factor authentication on, so this script cannot sign in with a ` +
          'password. Create a token in the organization to seed (Account settings → API ' +
          'tokens) and pass it in MS_SEED_TOKEN.',
      );
    }
    this.#absorb(login);
  }
  async useToken(token) {
    this.token = token;
    this.#absorb(await this.get('/auth/session'));
  }
  async selectOrg(orgId) {
    const data = await this.post(`/orgs/${orgId}/select`, {});
    this.#absorb(data);
  }
  // Only the session can switch organization or issue a token, and a token stays in the
  // organization it was issued in, so this comes after selectOrg.
  async issueToken() {
    const { token } = await this.post('/me/api-tokens', {
      name: `seed-backend-data-${STAMP}`,
      expiresIn: 86_400_000_000, // one day, in microseconds
    });
    this.token = token;
    this.sessionCookie = null;
  }
  #absorb(data) {
    this.userId = data.userId ?? this.userId;
    this.orgId = data.orgId ?? this.orgId;
  }
}

// ---------- Stream schemas ----------

const STREAM_SCHEMAS = {
  app_logs: {
    fields: [
      field('level', 'utf8', true),
      field('message', 'utf8', true),
      field('service', 'utf8', true),
      field('env', 'utf8', true),
      field('region', 'utf8', true),
      field('host', 'utf8', true),
      field('trace_id', 'utf8', true),
      field('span_id', 'utf8'),
      field('path', 'utf8'),
      field('method', 'utf8'),
      field('status_code', 'int64'),
      field('latency_ms', 'float64'),
      field('user_id', 'utf8'),
      field('build', 'utf8'),
      field('error', 'bool'),
    ],
  },
  http_requests_total: {
    fields: [
      field('value', 'float64'),
      field('service', 'utf8', true),
      field('route', 'utf8', true),
      field('method', 'utf8'),
      field('status', 'utf8', true),
      field('env', 'utf8'),
      field('region', 'utf8'),
      field('instance', 'utf8'),
      field(EXEMPLAR_MARKER_FIELD, 'bool'),
      field(EXEMPLAR_VALUE_FIELD, 'float64'),
      field(EXEMPLAR_LABELS_FIELD, 'json'),
    ],
  },
  http_request_duration_ms: {
    fields: [
      field('value', 'float64'),
      field('service', 'utf8', true),
      field('route', 'utf8', true),
      field('quantile', 'utf8'),
      field('env', 'utf8'),
      field('region', 'utf8'),
    ],
  },
  process_cpu_usage: {
    fields: [
      field('value', 'float64'),
      field('service', 'utf8', true),
      field('host', 'utf8', true),
      field('env', 'utf8'),
      field('region', 'utf8'),
    ],
  },
  memory_usage_mb: {
    fields: [
      field('value', 'float64'),
      field('service', 'utf8', true),
      field('host', 'utf8', true),
      field('env', 'utf8'),
      field('region', 'utf8'),
    ],
  },
  traces: {
    fields: [
      field('trace_id', 'utf8', true),
      field('span_id', 'utf8', true),
      field('parent_span_id', 'utf8'),
      field('service_name', 'utf8', true),
      field('operation_name', 'utf8', true),
      field('start_time_unix_nano', 'int64'),
      field('end_time_unix_nano', 'int64'),
      field('status_code', 'utf8'),
      field('duration_us', 'int64'),
      field('http_method', 'utf8'),
      field('http_route', 'utf8'),
      field('http_status_code', 'int64'),
      field('peer_service', 'utf8'),
      field('attributes', 'json'),
      field('events', 'json'),
    ],
  },
  topology_traces: {
    fields: [
      field('trace_id', 'utf8', true),
      field('span_id', 'utf8', true),
      field('parent_span_id', 'utf8'),
      field('service.name', 'utf8', true),
      field('name', 'utf8', true),
      field('kind', 'int64'),
      field('start_time_unix_nano', 'int64'),
      field('end_time_unix_nano', 'int64'),
      field('duration_ns', 'int64'),
      field('status_code', 'utf8'),
      field('http.method', 'utf8'),
      field('http.route', 'utf8'),
      field('http.status_code', 'int64'),
    ],
  },
  app_logs_enriched: {
    fields: [
      field('level', 'utf8'),
      field('message', 'utf8'),
      field('service', 'utf8'),
      field('trace_id', 'utf8'),
      field('customer_tier', 'utf8'),
    ],
  },
};

STREAM_SCHEMAS.http_requests_total_5m = {
  fields: [
    ...STREAM_SCHEMAS.http_requests_total.fields,
    field('window', 'utf8'),
    field('rollup', 'utf8'),
  ],
};
STREAM_SCHEMAS.traces_enriched = {
  fields: [...STREAM_SCHEMAS.traces.fields],
};

// (streamName, streamType) — id 与 name 一致，避免前端误把 id 当 name 时报
// "stream not found"。代价是 streams.id 跨 org 不再独立，dev 单 org 场景足够。
const STREAM_DEFS = [
  ['app_logs', 'logs'],
  ['http_requests_total', 'metrics'],
  ['http_request_duration_ms', 'metrics'],
  ['process_cpu_usage', 'metrics'],
  ['memory_usage_mb', 'metrics'],
  ['http_requests_total_5m', 'metrics'],
  ['traces', 'traces'],
  ['topology_traces', 'traces'],
  ['traces_enriched', 'traces'],
  ['app_logs_enriched', 'logs'],
];

// ---------- Seed: streams ----------

function seedStreams(orgId) {
  // 旧版本脚本用 `seed-stream-<name>` 当 id，跟 (org_id, name, stream_type) unique
  // 索引强绑死。新版用 id = name，先把残留行删掉，否则唯一索引会撞。
  psql(`
    DELETE FROM logical_streams
     WHERE org_id = ${sqlString(orgId)}
       AND id LIKE 'seed-stream-%';
  `);

  const rows = STREAM_DEFS.map(([name, st]) => {
    const schema = STREAM_SCHEMAS[name];
    return `(
      ${sqlString(name)}, ${sqlString(orgId)},
      ${sqlString(name)}, ${sqlString(st)},
      ${jsonSql(schema)}, ${jsonSql({ days: 30 })},
      ${timestampSql(NOW_US)}, ${timestampSql(NOW_US)}
    )`;
  });
  psql(`
    INSERT INTO logical_streams
      (id, org_id, name, stream_type, schema, retention, created_at, updated_at)
    VALUES ${rows.join(',\n')}
    ON CONFLICT (id) DO UPDATE
      SET schema = EXCLUDED.schema,
          retention = EXCLUDED.retention,
          org_id = EXCLUDED.org_id,
          name = EXCLUDED.name,
          stream_type = EXCLUDED.stream_type,
          updated_at = EXCLUDED.updated_at;
  `);
  return `streams: upserted ${rows.length} (${STREAM_DEFS.map(([n]) => n).join(', ')})`;
}

// ---------- Data generators ----------

// Lower-case hex, the shape of a W3C trace id, so that a RUM resource can name the trace it joined.
const traceId = (idx) =>
  createHash('sha256').update(`trace_seed_${STAMP}_${idx}`).digest('hex').slice(0, 32);

// 16 hex characters, the shape the trace intake takes for a span id: span `span` of trace `trace`.
const spanId = (trace, span) => `${String(trace).padStart(8, '0')}${String(span).padStart(8, '0')}`;

function makeLogs() {
  const services = ['gateway', 'checkout', 'payments', 'inventory'];
  const routes = ['/api/checkout', '/api/payments', '/api/cart', '/api/inventory'];
  return Array.from({ length: 80 }, (_, i) => {
    const service = services[i % services.length];
    const isErr = i % 13 === 0;
    const route = routes[i % routes.length];
    const ts = NOW_US - (80 - i) * 30_000_000;
    return {
      _timestamp: ts,
      level: isErr ? 'error' : i % 5 === 0 ? 'warn' : 'info',
      message: isErr
        ? `${service} failed to process ${route} request`
        : `${service} handled ${route} request`,
      service,
      env: 'prod',
      region: i % 2 === 0 ? 'us-east-1' : 'us-west-2',
      host: `ip-10-0-${Math.floor(i / 10)}-${10 + (i % 10)}`,
      trace_id: traceId(i % 6),
      span_id: spanId(i % 6, i % 4),
      path: route,
      method: i % 3 === 0 ? 'POST' : 'GET',
      status_code: isErr ? 500 : i % 7 === 0 ? 429 : 200,
      latency_ms: Number((45 + (i % 9) * 18 + (isErr ? 240 : 0)).toFixed(2)),
      user_id: `user-${1000 + (i % 12)}`,
      build: `2026.05.${20 + (i % 7)}`,
      error: isErr,
    };
  });
}

function makeEnrichedLogs(logs) {
  const tiers = ['pro', 'team', 'growth', 'oss'];
  return logs.map((row, i) => ({
    _timestamp: row._timestamp,
    level: String(row.level).toUpperCase(),
    message: `${row.message} · enriched`,
    service: row.service,
    trace_id: row.trace_id,
    customer_tier: tiers[i % tiers.length],
  }));
}

function counterSeries(metric, service, route, status, startValue) {
  const pointCount = 30;
  return Array.from({ length: pointCount }, (_, i) => ({
    _timestamp: NOW_US - (pointCount - 1 - i) * 120_000_000,
    value: startValue + i * (status === '500' ? 3 : 42) + (i % 3),
    service,
    route,
    method: route.includes('checkout') ? 'POST' : 'GET',
    status,
    env: 'prod',
    region: service === 'gateway' ? 'us-east-1' : 'us-west-2',
    instance: `${metric}-${service}-${status}`,
  }));
}

function gaugeSeries(service, host, baseValue, jitter) {
  const pointCount = 20;
  return Array.from({ length: pointCount }, (_, i) => ({
    _timestamp: NOW_US - (pointCount - 1 - i) * 180_000_000,
    value: Number((baseValue + ((i * 7) % 11) * jitter).toFixed(3)),
    service,
    host,
    env: 'prod',
    region: i % 2 === 0 ? 'us-east-1' : 'us-west-2',
  }));
}

function makeRequestExemplars() {
  // counterSeries 覆盖过去 58 分钟；这 6 个 trace 位于过去 24..4 分钟，
  // 正好落在同一条 gateway series 上。错误 trace 指向 payment 的失败 span。
  return Array.from({ length: 6 }, (_, traceIndex) => {
    const failed = traceIndex === 2;
    const status = failed ? '500' : '200';
    const sampleIndex = 17 + traceIndex * 2;
    const startValue = failed ? 120 : 10_000;
    const increment = failed ? 3 : 42;
    return {
      _timestamp: NOW_US - (6 - traceIndex) * 240_000_000 + (failed ? 16_000 : 0),
      service: 'gateway',
      route: '/api/checkout',
      method: 'POST',
      status,
      env: 'prod',
      region: 'us-east-1',
      instance: `http_requests_total-gateway-${status}`,
      [EXEMPLAR_MARKER_FIELD]: true,
      [EXEMPLAR_VALUE_FIELD]: startValue + sampleIndex * increment + (sampleIndex % 3),
      [EXEMPLAR_LABELS_FIELD]: {
        trace_id: traceId(traceIndex),
        span_id: spanId(traceIndex, failed ? 2 : 0),
      },
    };
  });
}

function makeTraces() {
  const services = ['gateway', 'checkout', 'payments', 'inventory'];
  const rows = [];
  for (let t = 0; t < 6; t += 1) {
    const trace = traceId(t);
    const startUs = NOW_US - (6 - t) * 240_000_000;
    for (let s = 0; s < 4; s += 1) {
      const durationUs = 20_000 + t * 4_000 + s * 15_000;
      const spanStartUs = startUs + s * 8_000;
      const spanEndUs = spanStartUs + durationUs;
      const isErr = t === 2 && s === 2;
      rows.push({
        _timestamp: spanStartUs,
        trace_id: trace,
        span_id: spanId(t, s),
        parent_span_id: s === 0 ? '' : spanId(t, s - 1),
        service_name: services[s],
        operation_name: s === 0 ? 'HTTP POST /api/checkout' : `${services[s]}.call`,
        start_time_unix_nano: spanStartUs * 1000,
        end_time_unix_nano: spanEndUs * 1000,
        status_code: isErr ? 'ERROR' : 'OK',
        duration_us: durationUs,
        http_method: s === 0 ? 'POST' : 'GET',
        http_route: s === 0 ? '/api/checkout' : `/internal/${services[s]}`,
        http_status_code: isErr ? 502 : 200,
        peer_service: services[s + 1] ?? '',
        attributes: {
          env: 'prod',
          region: t % 2 === 0 ? 'us-east-1' : 'us-west-2',
          customer_tier: t % 2 === 0 ? 'pro' : 'team',
        },
        events: isErr
          ? [
              {
                time_unix_nano: spanEndUs * 1000,
                name: 'exception',
                attributes: { message: 'payment provider timeout' },
              },
            ]
          : [],
      });
    }
  }
  return rows;
}

function makeTopologyTraces() {
  const spans = [
    { service: 'api-gateway', parent: null, operation: 'POST /api/checkout', durationMs: 184 },
    { service: 'auth-service', parent: 0, operation: 'auth.verify', durationMs: 18 },
    { service: 'checkout-service', parent: 0, operation: 'checkout.create', durationMs: 151 },
    { service: 'payment-service', parent: 2, operation: 'payment.authorize', durationMs: 93 },
    { service: 'inventory-service', parent: 2, operation: 'inventory.reserve', durationMs: 41 },
    { service: 'bank-gateway', parent: 3, operation: 'POST /v2/charges', durationMs: 67 },
  ];
  const rows = [];
  for (let t = 0; t < 18; t += 1) {
    const trace = `${STAMP}${String(t).padStart(18, '0')}`.slice(0, 32);
    const baseUs = NOW_US - (t + 3) * 60_000_000;
    for (let s = 0; s < spans.length; s += 1) {
      const spec = spans[s];
      const spanId = `${String(t).padStart(8, '0')}${String(s).padStart(8, '0')}`;
      const parentSpanId =
        spec.parent == null
          ? ''
          : `${String(t).padStart(8, '0')}${String(spec.parent).padStart(8, '0')}`;
      const startUs = baseUs + s * 2_000;
      const durationNs = (spec.durationMs + ((t * 11 + s * 7) % 29)) * 1_000_000;
      const isError = (t % 7 === 0 && s === 3) || (t % 11 === 0 && s === 5);
      rows.push({
        _timestamp: startUs,
        trace_id: trace,
        span_id: spanId,
        parent_span_id: parentSpanId,
        'service.name': spec.service,
        name: spec.operation,
        kind: s === 0 ? 2 : 3,
        start_time_unix_nano: startUs * 1000,
        end_time_unix_nano: startUs * 1000 + durationNs,
        duration_ns: durationNs,
        status_code: isError ? 'ERROR' : 'OK',
        'http.method': s === 0 || s === 5 ? 'POST' : 'INTERNAL',
        'http.route': spec.operation,
        'http.status_code': isError ? 502 : 200,
      });
    }
  }
  return rows;
}

// ---------- Seed: telemetry ----------

async function seedTelemetry(api) {
  const logs = makeLogs();
  const enriched = makeEnrichedLogs(logs);
  const traces = makeTraces();
  const topologyTraces = makeTopologyTraces();

  const requestMetrics = [
    ...counterSeries('http_requests_total', 'gateway', '/api/checkout', '200', 10_000),
    ...counterSeries('http_requests_total', 'gateway', '/api/checkout', '500', 120),
    ...counterSeries('http_requests_total', 'checkout', '/api/payments', '200', 8_500),
  ];
  const requestExemplars = makeRequestExemplars();
  const durations = [
    ...gaugeSeries('gateway', 'gw-1', 85, 6).map((x) => ({ ...x, route: '/api/checkout', quantile: 'p95' })),
    ...gaugeSeries('checkout', 'checkout-1', 145, 9).map((x) => ({ ...x, route: '/api/payments', quantile: 'p95' })),
  ];
  const cpu = [
    ...gaugeSeries('gateway', 'gw-1', 0.42, 0.018),
    ...gaugeSeries('checkout', 'checkout-1', 0.55, 0.021),
    ...gaugeSeries('payments', 'payments-1', 0.63, 0.016),
  ];
  const memory = [
    ...gaugeSeries('gateway', 'gw-1', 512, 7),
    ...gaugeSeries('checkout', 'checkout-1', 724, 9),
    ...gaugeSeries('payments', 'payments-1', 834, 11),
  ];

  await api.post('/intake/logs/app_logs', logs);
  await api.post('/intake/logs/app_logs_enriched', enriched);
  await api.post('/intake/metrics/http_requests_total', [
    ...requestMetrics,
    ...requestExemplars,
  ]);
  await api.post('/intake/metrics/http_request_duration_ms', durations);
  await api.post('/intake/metrics/process_cpu_usage', cpu);
  await api.post('/intake/metrics/memory_usage_mb', memory);
  await api.post(
    '/intake/metrics/http_requests_total_5m',
    requestMetrics.slice(-12).map((row) => ({ ...row, window: '5m', rollup: 'rate' })),
  );
  await api.post('/intake/traces/traces', traces);
  await api.post('/intake/traces/topology_traces', topologyTraces);
  await api.post(
    '/intake/traces/traces_enriched',
    traces.slice(0, 12).map((row) => ({
      ...row,
      attributes: {
        ...(row.attributes ?? {}),
        seeded: true,
        owner: 'platform',
      },
    })),
  );

  return [
    `logs: ${logs.length} into app_logs, ${enriched.length} into app_logs_enriched`,
    `metrics: ${requestMetrics.length + requestExemplars.length + durations.length + cpu.length + memory.length + 12} rows across 5 streams (${requestExemplars.length} exemplars)`,
    `traces: ${traces.length + topologyTraces.length + 12} spans across 25 traces`,
  ];
}

// ---------- Seed: profiles ----------

async function seedProfiles(api) {
  const profiles = Array.from({ length: 8 }, (_, i) => {
    const start = NOW_US - (i + 1) * 300_000_000;
    const checkoutWeight = 680 + i * 37;
    const databaseWeight = 410 + ((i * 53) % 190);
    const paymentsWeight = 280 + ((i * 41) % 160);
    const gcWeight = 90 + ((i * 17) % 70);
    return {
      start,
      until: start + 60_000_000,
      name: 'checkout-api.cpu{env=production,region=us-east-1,version=2026.07.25}',
      body: [
        `runtime.main;net/http.(*Server).Serve;checkout.(*Handler).CreateOrder ${checkoutWeight}`,
        `runtime.main;net/http.(*Server).Serve;checkout.(*Handler).CreateOrder;orders.(*Repository).Save;database/sql.(*DB).exec ${databaseWeight}`,
        `runtime.main;net/http.(*Server).Serve;checkout.(*Handler).CreateOrder;payments.(*Client).Authorize;crypto/tls.(*Conn).Read ${paymentsWeight}`,
        `runtime.main;net/http.(*Server).Serve;checkout.(*Handler).CreateOrder;inventory.(*Client).Reserve;encoding/json.Marshal ${220 + i * 19}`,
        `runtime.main;runtime.gcBgMarkWorker;runtime.scanobject ${gcWeight}`,
        `runtime.main;go.opentelemetry.io/otel/sdk/trace.(*batchSpanProcessor).processQueue ${120 + i * 11}`,
      ].join('\n'),
    };
  });

  for (const profile of profiles) {
    const query = new URLSearchParams({
      name: profile.name,
      format: 'folded',
      from: String(profile.start),
      until: String(profile.until),
    });
    const resp = await fetch(`${api.base}/profiles/intake?${query}`, {
      method: 'POST',
      headers: {
        authorization: `Bearer ${api.token}`,
        'content-type': 'text/plain; charset=utf-8',
      },
      body: profile.body,
    });
    if (!resp.ok) {
      throw new Error(`POST /profiles/intake -> ${resp.status} ${await resp.text()}`);
    }
  }

  return [`profiles: ${profiles.length} folded CPU profiles for checkout-api`];
}

// ---------- Seed: RUM ----------

const RUM_APPLICATION = { id: 'checkout-web', name: 'Checkout web' };

async function seedRum(api) {
  const transport = {
    get: (path) => api.get(path),
    post: (path, body, headers) => api.request('POST', path, body, { headers }),
  };
  await registerRumApplication(transport, RUM_APPLICATION);

  const origin = 'https://checkout.example.com';
  const journeys = [
    ['/', '/products', '/checkout'],
    ['/', '/search', '/product/sku-104'],
    ['/campaign/summer', '/product/sku-201', '/checkout'],
    ['/', '/account/orders'],
    ['/', '/products', '/product/sku-316', '/checkout'],
    ['/search', '/product/sku-104'],
  ];
  const desktop = [CLIENTS[0], CLIENTS[5], CLIENTS[1], CLIENTS[3]];
  const mobile = CLIENTS[2];
  const ipAddresses = ['203.0.113.42', '198.51.100.18', '192.0.2.73', '203.0.113.91'];
  const versions = ['v2.4.1', 'v2.4.1', 'v2.4.0', 'v2.3.9'];
  const paymentTimeout = (type) => ({
    type,
    message: 'Payment provider timeout',
    fingerprint: `rum-error-${STAMP}-payment-timeout`,
    frames: [
      { file: 'checkout.js', function: 'submitPayment', line: 42, column: 17 },
      { file: 'api.js', function: 'post', line: 12, column: 3 },
    ],
  });
  // The sessions that fail, by what failed.
  const failures = {
    2: paymentTimeout('NetworkError'),
    6: paymentTimeout('GatewayTimeout'),
    10: {
      type: 'TypeError',
      message: 'TypeError: cannot read total of undefined',
      fingerprint: `rum-error-${STAMP}-undefined-total`,
      frames: [
        { file: 'cart.js', function: 'calculateTotal', line: 86, column: 9 },
        { file: 'checkout.js', function: 'renderSummary', line: 28, column: 4 },
      ],
    },
  };

  let events = 0;
  let errors = 0;

  for (let i = 0; i < 12; i += 1) {
    const journey = journeys[i % journeys.length];
    const client = i % 5 === 0 ? mobile : desktop[i % desktop.length];
    const version = versions[i % versions.length];
    const failure = failures[i];
    // One of the six traces makeTraces writes, the one this request joined.
    const trace = traceId(i % 6);
    const sent = await sendRumSession(transport, {
      application: RUM_APPLICATION.id,
      service: RUM_APPLICATION.id,
      env: i === 11 ? 'staging' : 'production',
      version,
      origin,
      sessionId: `rum_seed_${STAMP}_${i}`,
      userId: `user-${200 + i}`,
      startedMs: NOW_MS - (i + 1) * 210_000,
      client,
      ip: ipAddresses[i % ipAddresses.length],
      journey,
      metrics: (page) => {
        const checkout = page === '/checkout';
        const safari = client.name.startsWith('Safari') ? 650 : 0;
        const badRelease = version === 'v2.4.1' && i % 3 === 2 ? 1_800 : 0;

        return {
          lcp: 1_350 + i * 80 + (checkout ? 1_100 : 0) + safari + badRelease,
          inp: 28 + i * 3 + (client === mobile ? 68 : 0),
          cls: Number((0.018 + i * 0.006 + (checkout ? 0.025 : 0)).toFixed(3)),
          ttfb: 110 + i * 22,
        };
      },
      interaction: i === 1 || i === 5 ? 'rage_click' : i === 7 ? 'dead_click' : 'click',
      request: {
        method: 'POST',
        path: '/api/checkout',
        status: failure ? (i === 6 ? 504 : 500) : 200,
        durationMs: i === 4 || i === 8 ? 1_450 + i * 90 : 180 + i * 35,
        trace: { traceId: trace, spanId: hexId(`${trace}-browser-fetch`) },
      },
      errors: failure ? [failure] : [],
      replay: true,
    });

    events += sent.length;
    errors += sent.filter((event) => event.type === 'error').length;
  }

  return [`rum: 12 sessions, ${events} events (${errors} errors), 12 replay payloads`];
}

// ---------- Seed: service graph ----------

function seedServiceGraph(orgId) {
  const bucket = Math.floor(NOW_US / 60_000_000) * 60_000_000;
  const edges = [
    ['gateway', 'checkout', 640, 6, 42_000, 88_000, 134_000],
    ['checkout', 'payments', 610, 18, 55_000, 145_000, 260_000],
    ['checkout', 'inventory', 490, 2, 30_000, 74_000, 110_000],
    ['payments', 'bank-gateway', 230, 14, 95_000, 220_000, 430_000],
  ];
  const values = edges.map(([client, server, count, errs, p50, p95, p99], i) => `(
    ${sqlString(`seed-sg-${STAMP}-${i}`)}, ${sqlString(orgId)},
    ${sqlString(client)}, ${sqlString(server)},
    ${timestampSql(bucket - i * 60_000_000)}, ${count}, ${errs}, ${p50}, ${p95}, ${p99}
  )`);
  psql(`
    INSERT INTO service_graph_edges
      (id, org_id, client_service, server_service, bucket_at,
       request_count, error_count, p50_us, p95_us, p99_us)
    VALUES ${values.join(',\n')}
    ON CONFLICT (id) DO NOTHING;
  `);
  return `service_graph_edges: ${edges.length} edges`;
}

// ---------- Seed: control plane ----------

async function seedControlPlane(api, { directDb = true } = {}) {
  const escalation = await api.post('/oncall/escalations', {
    name: `seed-escalation-${STAMP}`,
    steps: [
      {
        targets: [{ kind: 'user', userId: api.userId }],
        ackTimeoutSecs: 180,
      },
    ],
    repeat: true,
    maxLoops: 2,
  });
  await api.post('/alerts/rules', {
    name: `seed checkout error rate ${STAMP}`,
    description: 'Seeded alert rule for QA data.',
    enabled: true,
    query: {
      language: 'sql',
      statement: "SELECT COUNT(*) FROM http_requests_total WHERE status = '500'",
      periodSecs: 300,
      stream: { name: 'http_requests_total', streamType: 'metrics' },
    },
    trigger: { operator: 'gt', threshold: 1, forPeriods: 1, silenceSecs: 300 },
    escalationPolicyId: escalation.id,
    labels: { severity: 'warning', service: 'checkout' },
    annotations: { runbook: 'https://example.com/runbooks/checkout-errors' },
  });

  const schedule = await api.post('/oncall/schedules', {
    name: `seed primary on-call ${STAMP}`,
    description: 'Production core alert escalation routing.',
    timezone: 'UTC',
    enabled: true,
    rotations: [
      {
        id: `seed-rotation-${STAMP}`,
        name: 'primary',
        members: [api.userId],
        kind: 'daily',
        startAt: NOW_US - 86_400_000_000,
      },
    ],
    overrides: [],
  });
  await api.post(`/oncall/schedules/${schedule.id}/overrides`, {
    userId: api.userId,
    startAt: NOW_US - 600_000_000,
    endAt: NOW_US + 600_000_000,
    reason: 'Seeded QA override',
  });

  const notifyTeam = await api.post('/teams', {
    name: `seed notify responders ${STAMP}`,
    memberIds: [api.userId],
  });
  const notifyConnector = await api.post('/notify/connectors', {
    name: `seed notify SMTP ${STAMP}`,
    connectorType: 'email_smtp',
    config: {
      host: '127.0.0.1',
      port: 2525,
      username: '',
      password: `seed-notify-secret-${STAMP}`,
      from: 'molesignal@example.com',
      tls: 'none',
      timeoutSecs: 1,
    },
    enabled: true,
  });
  const notifyEndpoint = await api.post(`/users/${api.userId}/notify-endpoints`, {
    connectorId: notifyConnector.id,
    externalIdentity: `seed-owner-${STAMP}@example.com`,
    displayName: 'Seed owner email',
    metadata: { source: 'seed_backend_data' },
    verified: true,
    enabled: true,
  });
  await api.put(`/users/${api.userId}/notify-preferences/alert`, {
    enabled: true,
    endpointIds: [notifyEndpoint.id],
    quietHours: null,
    allowHighUrgencyBypass: true,
  });
  await api.put(`/notify/team-defaults/${notifyTeam.id}/alert`, {
    enabled: true,
    routes: [
      {
        connectorId: notifyConnector.id,
        targetType: 'fixed_address',
        target: `seed-team-${STAMP}@example.com`,
        order: 1,
      },
    ],
  });
  await api.put('/notify/organization-defaults/alert', {
    enabled: true,
    routes: [
      {
        connectorId: notifyConnector.id,
        targetType: 'fixed_address',
        target: `seed-org-${STAMP}@example.com`,
        order: 1,
      },
    ],
  });
  const notifyTemplate = await api.post('/notify/templates', {
    name: `seed notify event ${STAMP}`,
    body:
      '[{{severity}}] {{summary}}\nService: {{labels.service}}\nEvent: {{event.id}}',
    format: 'markdown',
  });
  await api.post('/notify/policies', {
    name: `seed alert routing ${STAMP}`,
    eventType: 'alert.triggered',
    category: 'alert',
    matchers: { severity: 'warning' },
    recipientResolver: 'fixed_users',
    resolverConfig: {
      userIds: [api.userId],
      teamId: notifyTeam.id,
    },
    deliveryMode: 'prefer_user',
    deliveryConfig: { connectorIds: [] },
    templateId: notifyTemplate.id,
    fallbackConfig: {
      useUserFallbacks: true,
      useTeamDefaults: true,
      useOrganizationDefaults: true,
    },
    ackTimeoutSeconds: 300,
    escalationConfig: {
      recipientResolver: 'current_oncall',
      resolverConfig: { scheduleId: schedule.id },
      deliveryMode: 'prefer_user',
      deliveryConfig: { connectorIds: [] },
      fallbackConfig: {
        useUserFallbacks: true,
        useTeamDefaults: true,
        useOrganizationDefaults: true,
      },
    },
    enabled: true,
    priority: 100,
  });

  await api.post('/functions', {
    name: `seed-normalize-level-${STAMP}`,
    language: 'vrl',
    source: '.level = upcase!(.level)\n.customer_tier = "pro"',
    paramsSchema: {},
  });
  const extendTableName = `seed_customers_${STAMP}`;
  await api.post('/extend_tables', {
    tableName: extendTableName,
    description: 'Customer tier, region, and ownership enrichment',
    keyField: 'customer_id',
    valueFields: [
      { name: 'tier', fieldType: 'string', required: true, description: 'Customer plan tier' },
      { name: 'region', fieldType: 'string', required: true, description: 'Customer home region' },
      { name: 'owner', fieldType: 'string', required: true, description: 'Owning team' },
    ],
  });
  await api.put(`/extend_tables/${extendTableName}/rows/customer-1001`, {
    valueJson: { tier: 'pro', region: 'us-east-1', owner: 'platform' },
  });
  await api.post('/invitations', {
    email: `seed-invite-${STAMP}@example.com`,
    role: 'viewer',
  });
  await api.post('/connectors', {
    name: `seed cloudwatch logs ${STAMP}`,
    kind: 'aws_cloudwatch_logs',
    enabled: false,
    configJson: {
      targetStream: 'app_logs',
      logGroup: '/aws/molesignal/seed',
      region: 'us-east-1',
      accessKey: 'seed-access-key',
      secretKey: 'seed-secret-key',
    },
  });

  const pipelines = [];
  const enrichPipeline = await api.post('/scheduled_pipelines', {
    name: `seed enrich app logs ${STAMP}`,
    sourceStream: 'app_logs',
    targetStream: 'app_logs_enriched',
    functionSteps: [{ transformName: `seed-normalize-level-${STAMP}` }],
    cron: 'every:5m',
    lookback: 900_000_000,
    enabled: true,
  });
  pipelines.push(enrichPipeline);
  pipelines.push(
    await api.post('/scheduled_pipelines', {
      name: `seed metrics rollup ${STAMP}`,
      sourceStream: 'http_requests_total',
      targetStream: 'http_requests_total_5m',
      functionSteps: {
        language: 'vrl',
        signalType: 'metrics',
        sources: ['http_requests_total'],
        sinks: ['http_requests_total_5m'],
        script: '.window = "5m"\n.rollup = "rate"',
      },
      cron: 'every:1m',
      lookback: 300_000_000,
      enabled: true,
    }),
  );
  pipelines.push(
    await api.post('/scheduled_pipelines', {
      name: `seed trace normalize ${STAMP}`,
      sourceStream: 'traces',
      targetStream: 'traces_enriched',
      functionSteps: {
        language: 'vrl',
        signalType: 'traces',
        sources: ['traces'],
        sinks: ['traces_enriched'],
        script: '.attributes.seeded = true\n.attributes.owner = "platform"',
      },
      cron: 'every:10m',
      lookback: 1_800_000_000,
      enabled: true,
    }),
  );
  await api.post(`/scheduled_pipelines/${enrichPipeline.id}/backfill`, {
    startTime: NOW_US - 900_000_000,
    endTime: NOW_US,
  });
  if (directDb) {
    seedPipelineRuns(api.orgId, pipelines);
  }

  const roles = await api.get('/roles');
  const provisioned = await api.post('/service-accounts', {
    name: `seed readonly ${STAMP}`,
    roleId: roles.find((role) => role.key === 'viewer').id,
  });
  await api.post('/auth/tokens', {
    name: `seed readonly token ${STAMP}`,
    serviceAccountId: provisioned.serviceAccount.id,
    expiresIn: 30 * 86_400_000_000, // thirty days, in microseconds
  });
  await api.post('/users', {
    email: `seed-user-${STAMP}@example.com`,
    displayName: `Seed User ${STAMP}`,
    password: `Seed-${STAMP}-password`,
  });

  await api.post('/dashboards', {
    folderId: null,
    model: {
      engine: 'molesignal-dashboard',
      id: '',
      uid: `seed-${STAMP}`,
      title: `Seed Telemetry Overview ${STAMP}`,
      tags: ['seed', 'qa', 'telemetry'],
      description: 'Configuration-driven Dashboard Engine seed data.',
      editable: true,
      defaultDashboard: false,
      schemaVersion: 2,
      version: 1,
      timeSettings: {
        defaultFrom: 'now-1h',
        defaultTo: 'now',
        timezone: 'browser',
      },
      refreshSettings: {
        enabled: true,
        mode: 'interval',
        defaultInterval: '30s',
        allowedIntervals: ['off', '5s', '10s', '30s', '1m', '5m'],
      },
      variables: [],
      annotations: [],
      links: [],
      layout: {
        type: 'grid',
        columns: 24,
        rowHeight: 8,
        gap: 8,
      },
      elements: [
        {
          kind: 'panel',
          id: 'seed-request-rate',
          title: 'Request rate',
          gridPos: { x: 0, y: 0, w: 12, h: 24 },
          queryOptions: {},
          queries: [
            {
              refId: 'A',
              enabled: true,
              dataSourceType: 'metrics',
              query: {
                language: 'promql',
                expression: 'rate(http_requests_total[5m])',
              },
            },
          ],
          transformations: [],
          visualization: {
            type: 'time_series',
            schemaVersion: 1,
            options: {},
          },
          fieldConfig: {},
          overrides: [],
          links: [],
        },
        {
          kind: 'panel',
          id: 'seed-error-logs',
          title: 'Checkout errors',
          gridPos: { x: 12, y: 0, w: 12, h: 24 },
          queryOptions: {},
          queries: [
            {
              refId: 'A',
              enabled: true,
              dataSourceType: 'logs',
              query: {
                language: 'sql',
                expression:
                  "SELECT * FROM app_logs WHERE level = 'error' ORDER BY _timestamp DESC LIMIT 50",
                streamName: 'app_logs',
                streamType: 'logs',
              },
            },
          ],
          transformations: [],
          visualization: {
            type: 'logs',
            schemaVersion: 1,
            options: {},
          },
          fieldConfig: {},
          overrides: [],
          links: [],
        },
      ],
      createdAt: new Date().toISOString(),
      updatedAt: new Date().toISOString(),
      createdBy: '',
      updatedBy: '',
    },
  });

  return [
    'control-plane: alert escalation/rule, schedule + override, function, ' +
      'extend table row, invitation, connector, 3 scheduled pipelines + backfill, ' +
      'pipeline runs, service account + api token, user, dashboard, notify connector/endpoint/preference, ' +
      'team + organization fallback, template, and policy',
  ];
}

function seedPipelineRuns(orgId, pipelines) {
  const states = ['succeeded', 'succeeded', 'failed', 'succeeded', 'running'];
  const rows = [];
  for (const [pIdx, pipeline] of pipelines.entries()) {
    for (let i = 0; i < states.length; i += 1) {
      const started = NOW_US - (pIdx * 30 + i * 7 + 3) * 60_000_000;
      const running = states[i] === 'running';
      const failed = states[i] === 'failed';
      const finished = running ? 'NULL' : timestampSql(started + (18 + i * 3) * 1_000_000);
      const scanned = failed ? 0 : 1200 + pIdx * 430 + i * 125;
      const err = failed ? sqlString('seeded transform error: missing customer_tier') : 'NULL';
      rows.push(`(
        ${sqlString(`seed-run-${STAMP}-${pipeline.id}-${i}`)},
        ${sqlString(pipeline.id)},
        ${sqlString(orgId)},
        ${sqlString(states[i])},
        ${timestampSql(started)},
        ${finished},
        ${scanned},
        ${err}
      )`);
    }
  }
  const idsIn = pipelines.map((p) => sqlString(p.id)).join(', ');
  psql(`
    INSERT INTO pipeline_runs
      (id, pipeline_id, org_id, state, started_at, finished_at, scanned_rows, error)
    VALUES ${rows.join(',\n')}
    ON CONFLICT (id) DO NOTHING;

    UPDATE scheduled_pipelines
       SET last_run_at = ${timestampSql(NOW_US - 60_000_000)},
           updated_at = ${timestampSql(NOW_US)}
     WHERE org_id = ${sqlString(orgId)}
       AND id IN (${idsIn});
  `);
}

// ---------- Verify ----------

async function verify(api, { directDb = true } = {}) {
  const timeRange = { start: NOW_US - 4 * 3600 * 1_000_000, end: NOW_US + 60_000_000 };
  const checks = [];

  const logQuery = await api.post('/query', {
    orgId: api.orgId,
    language: 'sql',
    statement: 'SELECT level, service, message, trace_id FROM app_logs ORDER BY _timestamp DESC LIMIT 5',
    timeRange,
    stream: { name: 'app_logs', streamType: 'logs' },
    limit: 5,
  });
  checks.push(['app_logs query rows', logQuery.rows?.length ?? 0]);

  const metricQuery = await api.post('/query', {
    orgId: api.orgId,
    language: 'promql',
    statement: 'rate(http_requests_total[5m])',
    timeRange,
    limit: 20,
  });
  checks.push(['promql rows', metricQuery.rows?.length ?? 0]);

  const trace = await api.get(`/web/trace/${traceId(0)}`);
  checks.push(['web trace spans', trace.spans?.length ?? 0]);

  const graph = await api.get(`/traces/service_graph?from=${timeRange.start}&to=${timeRange.end}`);
  checks.push(['service graph edges', graph.edges?.length ?? 0]);

  let catalogSegments = [];
  if (directDb) {
    const names = STREAM_DEFS.map(([name]) => sqlString(name)).join(', ');
    catalogSegments = psql(
      `
        SELECT ls.stream_type || ':' || ls.name || '=' || COALESCE(SUM(ds.row_count),0)::TEXT
          FROM catalog_segments ds
          JOIN physical_datasets pd
            ON pd.org_id = ds.org_id AND pd.id = ds.dataset_id
          JOIN logical_streams ls
            ON ls.org_id = pd.org_id AND ls.id = pd.logical_stream_id
         WHERE ds.org_id = ${sqlString(api.orgId)}
           AND ds.state IN ('active', 'sealed')
           AND ls.name IN (${names})
         GROUP BY ls.stream_type, ls.name
         ORDER BY ls.stream_type, ls.name;
      `,
      { capture: true },
    )
      .trim()
      .split('\n')
      .filter(Boolean);
  }

  return { checks, catalogSegments };
}

// ---------- Main ----------

async function main() {
  const api = new ApiClient(API_BASE);
  if (API_TOKEN) {
    await api.useToken(API_TOKEN);
  } else {
    await api.login(LOGIN_EMAIL, LOGIN_PASSWORD);
    const orgs = await api.get('/orgs');
    const defaultOrg =
      orgs.find((o) => o.slug === 'default' || o.name === 'default') ??
      orgs.find((o) => !o.system);
    if (defaultOrg && defaultOrg.id !== api.orgId) {
      await api.selectOrg(defaultOrg.id);
    }
    await api.issueToken();
  }

  if (ARGS.has('--topology-only')) {
    const topologyTraces = makeTopologyTraces();
    await api.post('/intake/traces/topology_traces', topologyTraces);
    console.log(
      JSON.stringify(
        {
          stamp: STAMP,
          api_base: API_BASE,
          org_id: api.orgId,
          created: [`traces: ${topologyTraces.length} canonical spans for service graph`],
          note: 'Service graph edges flush on the next 30-second worker tick.',
        },
        null,
        2,
      ),
    );
    return;
  }

  if (ARGS.has('--rum-only')) {
    const linkedTraces = makeTraces();
    await api.post('/intake/traces/traces', linkedTraces);
    const created = [
      `traces: ${linkedTraces.length} spans linked from RUM resources`,
      ...(await seedRum(api)),
    ];
    console.log(
      JSON.stringify(
        {
          stamp: STAMP,
          api_base: API_BASE,
          org_id: api.orgId,
          created,
          note:
            'Fresh RUM sessions, their views, actions, resources and errors, replay payloads, and their linked traces only.',
        },
        null,
        2,
      ),
    );
    return;
  }

  if (ARGS.has('--telemetry-only')) {
    const created = await seedTelemetry(api);
    console.log(
      JSON.stringify(
        {
          stamp: STAMP,
          api_base: API_BASE,
          org_id: api.orgId,
          created,
          note: 'Fresh telemetry only; no control-plane resources were created.',
        },
        null,
        2,
      ),
    );
    return;
  }

  const created = [];
  if (API_ONLY) {
    created.push('streams: schema-on-write through intake APIs');
  } else {
    created.push(seedStreams(api.orgId));
  }
  created.push(...(await seedTelemetry(api)));
  created.push(...(await seedProfiles(api)));
  created.push(...(await seedRum(api)));
  if (API_ONLY) {
    created.push('service_graph_edges: derived from received traces');
  } else {
    created.push(seedServiceGraph(api.orgId));
  }
  created.push(...(await seedControlPlane(api, { directDb: !API_ONLY })));

  await new Promise((resolve) => setTimeout(resolve, 3500));
  const verification = SKIP_VERIFY ? { skipped: true } : await verify(api, { directDb: !API_ONLY });

  console.log(
    JSON.stringify(
      {
        stamp: STAMP,
        api_base: API_BASE,
        org_id: api.orgId,
        database: PG_DATABASE,
        pg_container: API_ONLY ? null : PG_CONTAINER,
        api_only: API_ONLY,
        created,
        verification,
      },
      null,
      2,
    ),
  );
}

main().catch((err) => {
  const msg = err?.message ?? String(err);
  const cause = err?.cause;
  if (cause) {
    const causeMsg = cause.code ? `${cause.code} ${cause.message ?? ''}`.trim() : String(cause);
    console.error(`${msg} (cause: ${causeMsg})`);
  } else {
    console.error(msg);
  }
  process.exitCode = 1;
});
