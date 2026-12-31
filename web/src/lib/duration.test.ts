import { describe, expect, it } from 'vitest';

import { formatDurationMicros, fromMicros, toMicros } from './duration';

describe('duration', () => {
  it('converts between microseconds and the units people type', () => {
    expect(toMicros(1.5, 's')).toBe(1_500_000);
    expect(toMicros(7, 'd')).toBe(604_800_000_000);
    expect(fromMicros(90_000_000, 'min')).toBe(1.5);
  });

  it('formats each duration in the unit that reads best', () => {
    expect(formatDurationMicros(42)).toBe('42 µs');
    expect(formatDurationMicros(1_500)).toBe('1.5 ms');
    expect(formatDurationMicros(120_000)).toBe('120 ms');
    expect(formatDurationMicros(1_400_000)).toBe('1.4 s');
    expect(formatDurationMicros(210_000_000)).toBe('3.5 min');
    expect(formatDurationMicros(7_200_000_000)).toBe('2 h');
    expect(formatDurationMicros(604_800_000_000)).toBe('7 d');
    expect(formatDurationMicros(undefined)).toBe('—');
  });
});
