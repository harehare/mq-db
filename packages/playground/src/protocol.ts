export type Doc = { path: string; content: string };
export type Table = { columns: string[]; rows: string[][] };
export type Column = { name: string; type: string };
/** A table or view that a query can read. */
export type Relation = { name: string; kind: string; columns: Column[] };

export type Request = { id: number; docs: Doc[] | null; sql: string };
export type Response =
  | { id: number; ok: true; table: Table; millis: number; schema: Relation[] }
  | { id: number; ok: false; error: string; crashed: boolean; reload: boolean };
