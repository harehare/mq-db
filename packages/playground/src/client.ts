import type { Doc, Relation, Request, Response, Table } from "./protocol";

export type Result = { table: Table; millis: number; schema: Relation[] };

/** Runs queries in a worker, which is replaced to cancel one. */
export class Client {
  private worker: Worker | null = null;
  private loaded: Doc[] | null = null;
  private pending: { id: number; reject: (e: Error) => void } | null = null;
  private nextId = 0;

  run(docs: Doc[], sql: string): Promise<Result> {
    this.worker ??= new Worker(new URL("./worker.ts", import.meta.url), {
      type: "module",
    });
    const worker = this.worker;
    const id = ++this.nextId;
    // The database is rebuilt only when the documents change.
    const changed = this.loaded !== docs;
    this.loaded = docs;

    return new Promise((resolve, reject) => {
      this.pending = { id, reject };
      worker.onerror = (e) => this.stop(e.message || "the worker failed");
      worker.onmessage = ({ data }: MessageEvent<Response>) => {
        if (data.id !== id) return;
        this.pending = null;

        if (data.ok) {
          resolve(data);
          return;
        }

        // Half-loaded documents are loaded again next time.
        if (data.reload) this.loaded = null;
        if (data.crashed) this.dispose();
        reject(new Error(data.error));
      };
      worker.postMessage({ id, docs: changed ? docs : null, sql } satisfies Request);
    });
  }

  stop(reason = "cancelled; the database was reset") {
    this.pending?.reject(new Error(reason));
    this.pending = null;
    this.dispose();
  }

  private dispose() {
    this.worker?.terminate();
    this.worker = null;
    this.loaded = null;
  }
}
