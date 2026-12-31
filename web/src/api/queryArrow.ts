import type { QueryResult } from '@/types/query';

/**
 * Reads the Arrow IPC stream `/query` answers with when `Accept` asks for
 * `application/vnd.apache.arrow.stream` (`bin/molesignal/src/infra/query/arrow_ipc.rs`).
 *
 * It reads what that encoder writes and nothing more: a little-endian stream
 * without dictionaries or body compression, its columns of the types Null,
 * Bool, 64-bit signed Int, double FloatingPoint and Utf8. Anything else is
 * refused rather than misread. `contracts/query-arrow/` holds streams the
 * server wrote and the results they stand for; both sides are tested on them.
 *
 * What is known of the query besides its rows is JSON under `molesignal.query`:
 * in the schema's metadata, and, for a query sent as it runs, in the custom
 * metadata of an empty record batch just before the end, which adds `duration`
 * (microseconds).
 */

export const ARROW_STREAM = 'application/vnd.apache.arrow.stream';

/** The schema metadata that holds what is known of the query besides its rows. */
const QUERY_METADATA = 'molesignal.query';
/** The field metadata that marks a column of JSON text. */
const JSON_FIELD = 'molesignal.json';

const CONTINUATION = 0xffffffff;
const HEADER_SCHEMA = 1;
const HEADER_RECORD_BATCH = 3;
const TYPE_NULL = 1;
const TYPE_INT = 2;
const TYPE_FLOATING_POINT = 3;
const TYPE_UTF8 = 5;
const TYPE_BOOL = 6;
const PRECISION_DOUBLE = 2;
const ENDIANNESS_BIG = 1;

const utf8 = new TextDecoder();

/** A table of a FlatBuffer, the encoding of an IPC message's metadata. */
class FlatTable {
  private readonly vtable: number;
  private readonly vtableSize: number;

  constructor(
    private readonly view: DataView,
    private readonly position: number,
  ) {
    this.vtable = position - view.getInt32(position, true);
    this.vtableSize = view.getUint16(this.vtable, true);
  }

  static root(view: DataView, start: number): FlatTable {
    return new FlatTable(view, start + view.getUint32(start, true));
  }

  /** Where field `index` is, or 0 when the table does not have it. */
  private at(index: number): number {
    const entry = 4 + 2 * index;
    if (entry >= this.vtableSize) return 0;
    const offset = this.view.getUint16(this.vtable + entry, true);
    return offset === 0 ? 0 : this.position + offset;
  }

  has(index: number): boolean {
    return this.at(index) !== 0;
  }

  uint8(index: number, fallback = 0): number {
    const at = this.at(index);
    return at ? this.view.getUint8(at) : fallback;
  }

  int16(index: number, fallback = 0): number {
    const at = this.at(index);
    return at ? this.view.getInt16(at, true) : fallback;
  }

  int32(index: number, fallback = 0): number {
    const at = this.at(index);
    return at ? this.view.getInt32(at, true) : fallback;
  }

  int64(index: number): number {
    const at = this.at(index);
    return at ? Number(this.view.getBigInt64(at, true)) : 0;
  }

  private target(index: number): number {
    const at = this.at(index);
    return at ? at + this.view.getUint32(at, true) : 0;
  }

  table(index: number): FlatTable | null {
    const at = this.target(index);
    return at ? new FlatTable(this.view, at) : null;
  }

  string(index: number): string | null {
    const at = this.target(index);
    if (!at) return null;
    const length = this.view.getUint32(at, true);
    return utf8.decode(new Uint8Array(this.view.buffer, this.view.byteOffset + at + 4, length));
  }

  tables(index: number): FlatTable[] {
    const at = this.target(index);
    if (!at) return [];
    const length = this.view.getUint32(at, true);
    return Array.from({ length }, (_, item) => {
      const entry = at + 4 + 4 * item;
      return new FlatTable(this.view, entry + this.view.getUint32(entry, true));
    });
  }

  /** The positions of the structs of `size` bytes in vector field `index`. */
  structs(index: number, size: number): number[] {
    const at = this.target(index);
    if (!at) return [];
    const length = this.view.getUint32(at, true);
    return Array.from({ length }, (_, item) => at + 4 + size * item);
  }
}

interface Column {
  name: string;
  type: number;
  json: boolean;
}

function keyValues(table: FlatTable, index: number): Map<string, string> {
  return new Map(table.tables(index).map((entry) => [entry.string(0) ?? '', entry.string(1) ?? '']));
}

function columnOf(field: FlatTable): Column {
  const name = field.string(0) ?? '';
  const type = field.uint8(2);
  const detail = field.table(3);

  if (field.has(4)) throw new Error(`Arrow column "${name}" is dictionary-encoded`);
  if (type === TYPE_INT && (detail?.int32(0) !== 64 || detail.uint8(1) !== 1)) {
    throw new Error(`Arrow column "${name}" is not a 64-bit signed integer`);
  }
  if (type === TYPE_FLOATING_POINT && detail?.int16(0) !== PRECISION_DOUBLE) {
    throw new Error(`Arrow column "${name}" is not a double`);
  }
  if (![TYPE_NULL, TYPE_INT, TYPE_FLOATING_POINT, TYPE_UTF8, TYPE_BOOL].includes(type)) {
    throw new Error(`Arrow column "${name}" has a type this page cannot read (${type})`);
  }

  return { name, type, json: keyValues(field, 6).get(JSON_FIELD) === 'true' };
}

/** Appends the rows of one record batch, whose body starts at `body`. */
function readBatch(view: DataView, batch: FlatTable, body: number, columns: Column[], rows: unknown[][]): void {
  if (batch.has(3)) throw new Error('Arrow record batch is compressed');

  const length = batch.int64(0);
  const nodes = batch.structs(1, 16);
  const buffers = batch.structs(2, 16).map((at) => ({
    start: body + Number(view.getBigInt64(at, true)),
    length: Number(view.getBigInt64(at + 8, true)),
  }));
  const first = rows.length;
  let next = 0;

  for (let row = 0; row < length; row += 1) rows.push(new Array<unknown>(columns.length).fill(null));

  columns.forEach((column, index) => {
    if (column.type === TYPE_NULL) return;

    const nullCount = Number(view.getBigInt64(nodes[index]! + 8, true));
    const validity = buffers[next++]!;
    const valid = (row: number) =>
      nullCount === 0 || validity.length === 0 || ((view.getUint8(validity.start + (row >> 3)) >> (row & 7)) & 1) === 1;
    const values = buffers[next++]!;
    const data = column.type === TYPE_UTF8 ? buffers[next++]! : null;

    for (let row = 0; row < length; row += 1) {
      if (!valid(row)) continue;
      let value: unknown;
      if (column.type === TYPE_BOOL) {
        value = ((view.getUint8(values.start + (row >> 3)) >> (row & 7)) & 1) === 1;
      } else if (column.type === TYPE_INT) {
        value = Number(view.getBigInt64(values.start + 8 * row, true));
      } else if (column.type === TYPE_FLOATING_POINT) {
        value = view.getFloat64(values.start + 8 * row, true);
      } else {
        const from = view.getInt32(values.start + 4 * row, true);
        const to = view.getInt32(values.start + 4 * (row + 1), true);
        const text = utf8.decode(new Uint8Array(view.buffer, view.byteOffset + data!.start + from, to - from));
        value = column.json ? JSON.parse(text) : text;
      }
      rows[first + row]![index] = value;
    }
  });
}

/** The result an Arrow IPC stream from `/query` holds. */
export function decodeQueryArrow(bytes: ArrayBuffer): QueryResult {
  const view = new DataView(bytes);
  const rows: unknown[][] = [];
  let columns: Column[] | null = null;
  let metadata: { scannedRows?: number; duration?: number } = {};
  let position = 0;

  while (position + 4 <= view.byteLength) {
    let size = view.getUint32(position, true);
    position += 4;
    if (size === CONTINUATION) {
      size = view.getInt32(position, true);
      position += 4;
    }
    if (size === 0) break;

    const message = FlatTable.root(view, position);
    position += size;
    const body = position;
    position += message.int64(3);
    const header = message.table(2);
    if (!header) throw new Error('Arrow message has no header');

    const kind = message.uint8(1);
    if (kind === HEADER_SCHEMA) {
      if (header.int16(0) === ENDIANNESS_BIG) throw new Error('Arrow stream is big-endian');
      columns = header.tables(1).map(columnOf);
      metadata = JSON.parse(keyValues(header, 2).get(QUERY_METADATA) ?? '{}') as typeof metadata;
    } else if (kind === HEADER_RECORD_BATCH) {
      if (!columns) throw new Error('Arrow record batch came before the schema');
      readBatch(view, header, body, columns, rows);
      const stats = keyValues(message, 4).get(QUERY_METADATA);
      if (stats) metadata = { ...metadata, ...(JSON.parse(stats) as typeof metadata) };
    } else {
      throw new Error(`Arrow message of a kind this page cannot read (${kind})`);
    }
  }

  if (!columns) throw new Error('Arrow stream has no schema');

  return {
    columns: columns.map((column) => column.name),
    rows,
    scannedRows: metadata.scannedRows ?? 0,
    duration: metadata.duration ?? 0,
  };
}
