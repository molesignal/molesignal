/**
 * Units as a value is written: the short forms Grafana writes (`ops/s`, `req/s`, `B/s`), not the
 * names a panel stores (`operations_per_second`, `bytes_per_second`).
 */

/** Words a rate names its thing by, written as Grafana writes them. */
const SHORT_WORDS: Record<string, string> = {
  operations: 'ops',
  requests: 'req',
  reads: 'rd',
  writes: 'wr',
  io: 'io',
};

const PER: Record<string, string> = { second: 's', minute: 'min', hour: 'h' };

/** Grafana's own unit ids, and their short forms. */
const GRAFANA_IDS: Record<string, string> = {
  ops: 'ops/s',
  opm: 'ops/min',
  reqps: 'req/s',
  reqpm: 'req/min',
  rps: 'rd/s',
  wps: 'wr/s',
  iops: 'io/s',
};

/**
 * The short form of a unit, or `''` for a plain number (`none`, `short`, no unit). A unit this
 * does not know is written as it was given.
 */
export function shortUnit(unit?: string): string {
  const given = unit?.trim() ?? '';
  const normalized = given.toLowerCase();
  if (!given || normalized === 'none' || normalized === 'short') return '';

  const rate = prefixedRate(given);
  if (rate) return rate.symbol;
  if (GRAFANA_IDS[normalized]) return GRAFANA_IDS[normalized];

  const perUnit = /^(.+?)_per_(second|minute|hour)$/.exec(normalized);
  if (perUnit) {
    const word = perUnit[1] ?? '';
    return `${SHORT_WORDS[word] ?? word.replaceAll('_', ' ')}/${PER[perUnit[2] ?? 'second']}`;
  }
  return given;
}

/** A rate of bytes or bits: written with a prefix that scales it (`12.5 MB/s`), as Grafana does. */
export interface PrefixedRate {
  symbol: string;
  base: 1000 | 1024;
}

/**
 * Bytes and bits a second. `Bps` (bytes) and `bps` (bits) differ only in case, as in Grafana, so the
 * unit is read as given before it is lowered.
 */
export function prefixedRate(unit?: string): PrefixedRate | null {
  const given = unit?.trim() ?? '';
  if (given === 'Bps' || given === 'decBps') return { symbol: 'B/s', base: 1000 };
  if (given === 'bps' || given === 'decbps') return { symbol: 'b/s', base: 1000 };
  if (given === 'binBps') return { symbol: 'B/s', base: 1024 };
  if (given === 'binbps') return { symbol: 'b/s', base: 1024 };

  const normalized = given.toLowerCase();
  if (normalized === 'bytes_per_second') return { symbol: 'B/s', base: 1000 };
  if (normalized === 'bits_per_second') return { symbol: 'b/s', base: 1000 };
  return null;
}

const DECIMAL_PREFIXES = ['', 'k', 'M', 'G', 'T', 'P'];
const BINARY_PREFIXES = ['', 'Ki', 'Mi', 'Gi', 'Ti', 'Pi'];

/** The power of the rate's base the largest value reads best in, and its prefix. */
export function ratePrefix(largest: number, rate: PrefixedRate): { factor: number; prefix: string } {
  const prefixes = rate.base === 1000 ? DECIMAL_PREFIXES : BINARY_PREFIXES;
  let index = 0;
  while (Math.abs(largest) / rate.base ** index >= rate.base && index < prefixes.length - 1) index += 1;
  return { factor: 1 / rate.base ** index, prefix: prefixes[index] ?? '' };
}
