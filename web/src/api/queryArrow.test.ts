import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { describe, expect, it } from 'vitest';

import batchSample from '../../../contracts/query-arrow/batches.json';
import sample from '../../../contracts/query-arrow/sample.json';

import { decodeQueryArrow } from './queryArrow';

const CONTRACT = resolve(dirname(fileURLToPath(import.meta.url)), '../../../contracts/query-arrow');

function bytes(name: string): ArrayBuffer {
  const file = readFileSync(resolve(CONTRACT, name));
  return file.buffer.slice(file.byteOffset, file.byteOffset + file.byteLength) as ArrayBuffer;
}

describe('decodeQueryArrow', () => {
  // The server's tests check that it writes exactly these bytes for `sample.json`.
  it('reads the stream the server writes back into the result it stands for', () => {
    expect(decodeQueryArrow(bytes('sample.arrows'))).toEqual(sample);
  });

  // A query sent as it runs: the engine's own column types, and `duration` at the
  // end. `batches.json` is the JSON answer for the same rows.
  it('reads a stream of record batches into what the JSON answer has', () => {
    expect(decodeQueryArrow(bytes('batches.arrows'))).toEqual(batchSample);
  });

  it('refuses what is not a stream from /query', () => {
    expect(() => decodeQueryArrow(new Uint8Array([0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]).buffer)).toThrow(
      'Arrow stream has no schema',
    );
  });
});
