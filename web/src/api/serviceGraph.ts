import { toMicros } from '@/lib/duration';
import { http } from '@/lib/http';

export interface TopologyNode {
  id: string;
  name: string;
  errorRate: number;
  /** Microseconds. */
  p95Time: number;
  rps: number;
  spanCount: number;
}

export interface TopologyEdge {
  source: string;
  target: string;
  rps: number;
  errRate: number;
  /** Microseconds. */
  p95Time: number;
}

export interface TopologySnapshot {
  nodes: TopologyNode[];
  edges: TopologyEdge[];
}

/** The service graph of `[fromIso, toIso)`; the API takes the range in epoch microseconds. */
export async function get(fromIso: string, toIso: string): Promise<TopologySnapshot> {
  const { data } = await http.get<TopologySnapshot>('/web/topology', {
    params: { from: toMicros(Date.parse(fromIso), 'ms'), to: toMicros(Date.parse(toIso), 'ms') },
  });
  return data;
}
