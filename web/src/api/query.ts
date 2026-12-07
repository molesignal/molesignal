import type { AxiosRequestConfig, AxiosResponseHeaders, RawAxiosResponseHeaders } from 'axios';

import { getOrPost, http } from '@/lib/http';
import type { QueryProfile, QueryRecommendation, QueryRequest, QueryResult } from '@/types/query';

import { ARROW_STREAM, decodeQueryArrow } from './queryArrow';

export type PromqlCapabilityKind = 'function' | 'aggregation' | 'keyword' | 'operator';

export interface PromqlCapabilityItem {
  label: string;
  insertText: string;
  detail: string;
  documentation: string;
  kind: PromqlCapabilityKind;
}

export interface PromqlCapabilities {
  engine: string;
  version: number;
  functions: PromqlCapabilityItem[];
  aggregations: PromqlCapabilityItem[];
  keywords: PromqlCapabilityItem[];
  operators: PromqlCapabilityItem[];
}

/**
 * How the console asks `/query`: answered at once, as an Arrow IPC stream. A
 * server that answers JSON instead (an error, the mock backend) is read as JSON.
 */
const ARROW_QUERY: AxiosRequestConfig = {
  headers: { Prefer: 'respond-sync', Accept: `${ARROW_STREAM}, application/json;q=0.9` },
  responseType: 'arraybuffer',
  transformResponse: [readAnswer],
};

function contentType(headers: AxiosResponseHeaders | RawAxiosResponseHeaders | undefined): string {
  const raw: unknown =
    headers && typeof (headers as AxiosResponseHeaders).get === 'function'
      ? (headers as AxiosResponseHeaders).get('content-type')
      : headers?.['content-type'];
  return typeof raw === 'string' ? raw.toLowerCase() : '';
}

/** An Arrow answer stays bytes; any other, errors included, is JSON or text as axios reads it. */
function readAnswer(data: unknown, headers?: AxiosResponseHeaders): unknown {
  if (!(data instanceof ArrayBuffer) || contentType(headers).includes(ARROW_STREAM)) return data;
  const text = new TextDecoder().decode(data);
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return text;
  }
}

function resultOf(data: QueryResult | ArrayBuffer): QueryResult {
  return data instanceof ArrayBuffer ? decodeQueryArrow(data) : data;
}

export async function runQuery(req: QueryRequest): Promise<QueryResult> {
  const { data } = await http.post<QueryResult | ArrayBuffer>('/query', req, ARROW_QUERY);
  return resultOf(data);
}

/**
 * `runQuery` for the explorers (Logs, Traces, Metrics): the query asked with
 * GET, its statement and range in the address, while it fits one.
 */
export async function readQuery(req: QueryRequest, signal?: AbortSignal): Promise<QueryResult> {
  const data = await getOrPost<QueryResult | ArrayBuffer>(
    '/query',
    {
      params: {
        language: req.language,
        statement: req.statement,
        start: req.timeRange.start,
        end: req.timeRange.end,
        stream: req.stream?.name,
        streamType: req.stream?.streamType,
        limit: req.limit,
        step: req.step,
      },
      body: req,
    },
    { ...ARROW_QUERY, ...(signal && { signal }) },
  );
  return resultOf(data);
}

export interface PrometheusExemplar {
  labels: Record<string, string>;
  value: number;
  /** Prometheus HTTP API timestamp in epoch seconds. */
  timestamp: number;
}

export interface PrometheusExemplarSeries {
  seriesLabels: Record<string, string>;
  exemplars: PrometheusExemplar[];
}

export interface PrometheusExemplarResponse {
  status: 'success';
  data: PrometheusExemplarSeries[];
  warnings?: string[];
}

export async function fetchPrometheusExemplars(params: {
  query: string;
  startTime: number;
  endTime: number;
}): Promise<PrometheusExemplarResponse> {
  const { data } = await http.get<PrometheusExemplarResponse>(
    '/prometheus/api/v1/query_exemplars',
    {
      params: {
        query: params.query,
        start: params.startTime / 1_000_000,
        end: params.endTime / 1_000_000,
      },
    },
  );
  return data;
}

export async function fetchPromqlCapabilities(): Promise<PromqlCapabilities> {
  const { data } = await http.get<PromqlCapabilities>('/query/promql/capabilities');
  return data;
}

/** SQL 文本检索函数（`MATCH` / `MATCH_TEXT`）能力项，由 `/query/sql/capabilities` 返回。 */
export interface SqlFunctionCapabilityItem {
  label: string;
  /** Monaco snippet 插入文本；`${1:...}` 为 Tab 跳转占位。 */
  insertText: string;
  detail: string;
  documentation: string;
  kind: 'function';
}

export interface SqlQueryCapabilities {
  engine: string;
  version: number;
  functions: SqlFunctionCapabilityItem[];
}

export async function fetchSqlQueryCapabilities(): Promise<SqlQueryCapabilities> {
  const { data } = await http.get<SqlQueryCapabilities>('/query/sql/capabilities');
  return data;
}

/**
 * Advisory query-optimization tips for a query profile. Stateless — it does
 * not re-run the query; pass the stats (`scanned_rows` / `took_ms` / row
 * count / time range) from the previous query response.
 */
export async function recommendations(
  profile: QueryProfile,
): Promise<{ recommendations: QueryRecommendation[] }> {
  const { data } = await http.post<{ recommendations: QueryRecommendation[] }>(
    '/query/recommendations',
    profile,
  );
  return data;
}

/**
 * Build the absolute URL for `GET /api/v1/query/stream`. The endpoint emits
 * an NDJSON stream (one row per line, terminated by a `__meta__` line); the
 * LogStream view consumes it directly via fetch + ReadableStream rather than
 * axios because axios buffers the whole response.
 */
export function streamQueryUrl(params: {
  sql: string;
  stream: string;
  streamType?: 'logs' | 'metrics' | 'traces';
  from: number;
  to: number;
  limit?: number;
}): string {
  const search = new URLSearchParams();
  search.set('sql', params.sql);
  search.set('stream', params.stream);
  if (params.streamType) search.set('streamType', params.streamType);
  search.set('from', String(params.from));
  search.set('to', String(params.to));
  if (params.limit !== undefined) search.set('limit', String(params.limit));
  return `/api/v1/query/stream?${search.toString()}`;
}
