import { readSchema } from "./sql/schema";
import type { Doc, Request, Response, Table } from "./protocol";
import init, { MqDb } from "./wasm/mq_db_wasm";

const ready = init();
let db: MqDb | null = null;
/** The documents in `db`, by path. */
const loaded = new Map<string, string>();

/** Applies document edits to `db`, or returns `true` if a transaction holds them back. */
function sync(db: MqDb, docs: Doc[]): boolean {
  const next = new Map(docs.map((d) => [d.path, d.content]));
  const removed = [...loaded.keys()].filter((path) => !next.has(path));
  const changed = [...next].filter(([path, content]) => loaded.get(path) !== content);
  if (db.inTransaction) return removed.length + changed.length > 0;

  for (const path of removed) {
    db.removeMarkdown(path);
    loaded.delete(path);
  }
  for (const [path, content] of changed) {
    db.addMarkdown(path, content);
    loaded.set(path, content);
  }
  return false;
}

self.onmessage = async ({ data }: MessageEvent<Request>) => {
  const { id, docs, sql } = data;
  let response: Response;

  try {
    await ready;
    db ??= new MqDb();
    const stale = sync(db, docs);

    const start = performance.now();
    const table = db.query(sql) as Table;
    const millis = performance.now() - start;
    response = { id, ok: true, table, millis, schema: readSchema(db), stale };
  } catch (error) {
    // A panic leaves the instance unusable.
    const crashed = error instanceof WebAssembly.RuntimeError;
    response = {
      id,
      ok: false,
      error: crashed
        ? "the query crashed the engine; the database was reset"
        : error instanceof Error
          ? error.message
          : String(error),
      crashed,
    };
  }

  self.postMessage(response);
};
