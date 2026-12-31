/**
 * Durations in the HTTP API are whole microseconds, and their names carry no unit (`timeout`,
 * `window`, `p95Time`). This module is the one place that turns them into the units people read
 * and type: pages convert with `toMicros` / `fromMicros` and format with `formatDurationMicros`,
 * instead of multiplying by 1000 where they stand.
 */

export const MICROS_PER_MILLISECOND = 1_000;
export const MICROS_PER_SECOND = 1_000_000;
export const MICROS_PER_MINUTE = 60 * MICROS_PER_SECOND;
export const MICROS_PER_HOUR = 60 * MICROS_PER_MINUTE;
export const MICROS_PER_DAY = 24 * MICROS_PER_HOUR;

export type DurationUnit = 'us' | 'ms' | 's' | 'min' | 'h' | 'd';

const MICROS_PER_UNIT: Record<DurationUnit, number> = {
  us: 1,
  ms: MICROS_PER_MILLISECOND,
  s: MICROS_PER_SECOND,
  min: MICROS_PER_MINUTE,
  h: MICROS_PER_HOUR,
  d: MICROS_PER_DAY,
};

/** A value typed or held in `unit`, as the whole microseconds the API takes. */
export function toMicros(value: number, unit: DurationUnit): number {
  return Math.round(value * MICROS_PER_UNIT[unit]);
}

/** Microseconds from the API in `unit`; fractional when it does not divide evenly. */
export function fromMicros(micros: number, unit: DurationUnit): number {
  return micros / MICROS_PER_UNIT[unit];
}

/** `toMicros` for an optional value: `undefined` and `null` pass through as `undefined`. */
export function optionalToMicros(
  value: number | null | undefined,
  unit: DurationUnit,
): number | undefined {
  return value == null ? undefined : toMicros(value, unit);
}

/** `fromMicros` for an optional value: `undefined` and `null` pass through as `undefined`. */
export function optionalFromMicros(
  micros: number | null | undefined,
  unit: DurationUnit,
): number | undefined {
  return micros == null ? undefined : fromMicros(micros, unit);
}

function trim(value: number, digits: number): string {
  return Number(value.toFixed(digits)).toString();
}

/**
 * A duration in the unit that reads best: 42 µs, 1.5 ms, 120 ms, 1.4 s, 3.5 min, 2 h, 7 d.
 * Missing and non-finite values read as an em dash.
 */
export function formatDurationMicros(micros: number | null | undefined): string {
  if (micros == null || !Number.isFinite(micros)) return '—';

  const sign = micros < 0 ? '-' : '';
  const value = Math.abs(micros);

  if (value < MICROS_PER_MILLISECOND) return `${sign}${Math.round(value)} µs`;
  if (value < MICROS_PER_SECOND) {
    const millis = value / MICROS_PER_MILLISECOND;
    return `${sign}${trim(millis, millis < 10 ? 1 : 0)} ms`;
  }
  if (value < MICROS_PER_MINUTE) {
    const seconds = value / MICROS_PER_SECOND;
    return `${sign}${trim(seconds, seconds < 10 ? 2 : 1)} s`;
  }
  if (value < MICROS_PER_HOUR) return `${sign}${trim(value / MICROS_PER_MINUTE, 1)} min`;
  if (value < MICROS_PER_DAY) return `${sign}${trim(value / MICROS_PER_HOUR, 1)} h`;

  return `${sign}${trim(value / MICROS_PER_DAY, 1)} d`;
}
