import { readSchema } from "./sql/schema";
import type { Request, Response, Table } from "./protocol";
import init, { MqDb } from "./wasm/mq_db_wasm";

const ready = init();
let db: MqDb | null = null;

self.onmessage = async ({ data }: MessageEvent<Request>) => {
  const { id, docs, sql } = data;
  let response: Response;

  let loading = false;

  try {
    await ready;

    if (docs || !db) {
      loading = true;
      db?.free();
      db = new MqDb();
      for (const doc of docs ?? []) db.addMarkdown(doc.path, doc.content);
      loading = false;
    }

    const start = performance.now();
    const table = db.query(sql) as Table;
    const millis = performance.now() - start;
    response = { id, ok: true, table, millis, schema: readSchema(db) };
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
      reload: loading,
    };
  }

  self.postMessage(response);
};
