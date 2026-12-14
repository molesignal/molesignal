import { describe, expect, it } from 'vitest';

import { withoutFrontmatter } from './frontmatter';

describe('withoutFrontmatter', () => {
  it('drops a closed block at the top', () => {
    expect(withoutFrontmatter('---\ndescription: API\nverified: 2026-11-02\n---\n# API\n')).toBe('# API\n');
    expect(withoutFrontmatter('\uFEFF---\r\na: 1\r\n...\r\nbody')).toBe('body');
    expect(withoutFrontmatter('---\n---\nbody')).toBe('body');
  });

  it('keeps text that only looks like one', () => {
    expect(withoutFrontmatter('# API\n---\na: 1\n---\n')).toBe('# API\n---\na: 1\n---\n');
    expect(withoutFrontmatter('---\nnever closed\n')).toBe('---\nnever closed\n');
  });
});
