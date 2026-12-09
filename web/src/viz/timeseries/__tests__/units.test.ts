import { describe, expect, it } from 'vitest';

import { formatTimeSeriesAxisValues, formatTimeSeriesValue } from '../formatters';
import { prefixedRate, shortUnit } from '../units';

describe('units', () => {
  it('writes rates as Grafana does', () => {
    expect(shortUnit('operations_per_second')).toBe('ops/s');
    expect(shortUnit('requests_per_second')).toBe('req/s');
    expect(shortUnit('reqps')).toBe('req/s');
    expect(shortUnit('ops')).toBe('ops/s');
    expect(shortUnit('events_per_minute')).toBe('events/min');
    expect(shortUnit('bytes_per_second')).toBe('B/s');
  });

  it('writes no unit for a plain number, and an unknown one as given', () => {
    expect(shortUnit('short')).toBe('');
    expect(shortUnit('none')).toBe('');
    expect(shortUnit(undefined)).toBe('');
    expect(shortUnit('widgets')).toBe('widgets');
  });

  it('tells bytes from bits by case', () => {
    expect(prefixedRate('Bps')).toEqual({ symbol: 'B/s', base: 1000 });
    expect(prefixedRate('bps')).toEqual({ symbol: 'b/s', base: 1000 });
    expect(prefixedRate('binBps')).toEqual({ symbol: 'B/s', base: 1024 });
  });

  it('scales a byte rate with a prefix', () => {
    expect(formatTimeSeriesValue(0, 'operations_per_second')).toBe('0 ops/s');
    expect(formatTimeSeriesValue(12_500_000, 'bytes_per_second')).toBe('12.5 MB/s');
    expect(formatTimeSeriesValue(512, 'bytes_per_second')).toBe('512 B/s');
    expect(formatTimeSeriesAxisValues([0, 5_000_000, 10_000_000], 'bytes_per_second')).toEqual(['0', '5', '10 MB/s']);
    expect(formatTimeSeriesAxisValues([0, 0.5, 1], 'operations_per_second')).toEqual(['0', '0.5', '1 ops/s']);
  });
});
