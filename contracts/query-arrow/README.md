# Query result as Arrow IPC

`/api/v1/query` answers with an Arrow IPC stream when `Accept` asks for `application/vnd.apache.arrow.stream`. The web console asks for it; every other caller gets JSON. Two sides must agree on the stream:

- the server, which writes it from a query result (`bin/molesignal/src/infra/query/arrow_ipc.rs`);
- the web, which reads it back into the same result (`web/src/api/queryArrow.ts`). It reads only what the server writes: no dictionaries, no compression, and columns of the types `Null`, `Bool`, `Int64`, `Float64` and `Utf8`. Objects, arrays and columns of mixed kinds are `Utf8` JSON text marked with the field metadata `molesignal.json = "true"`; the schema metadata `molesignal.query` holds `{ scannedRows, duration, federation? }` as JSON.

A SQL query is written a record batch at a time as the engine produces it. Its columns then take their type from the Arrow type, by the rules the JSON answer follows (`bin/molesignal/src/infra/query/arrow_json.rs`): timestamps as microseconds in `Int64`, other numbers in `Float64`, text, dates and times in `Utf8`, and decimals, lists, structs, maps and masked columns as JSON text. Its schema metadata holds `scannedRows`; an empty record batch just before the end carries `{ scannedRows, duration }` in its message's custom metadata under the same key.

`sample.json` is a query result and `sample.arrows` the stream the server writes for it. The server's tests check that it still writes exactly these bytes, and `web/src/api/queryArrow.test.ts` that the web reads them back into `sample.json`. `batches.arrows` is the stream the server writes for one record batch with a column of each type the engine produces, and `batches.json` the JSON answer for the same batch; the web test checks that it reads the one into the other, and the server's tests that the stream still reads the same. A change to the stream changes both readers and these files in the same change; rewrite them with:

```bash
MS_WRITE_ARROW_SAMPLE=1 scripts/verify/verify.py --run -- cargo test -p molesignal --lib infra::query::arrow_ipc
```
