import type { Relation, Table } from "../protocol";

type Database = { query(sql: string): unknown };

/** The tables and views of `db`, with the columns of those it can describe. */
export function readSchema(db: Database): Relation[] {
  const run = (sql: string) => (db.query(sql) as Table).rows;

  return run("SHOW TABLES").map(([name, kind]) => {
    let columns: Relation["columns"] = [];

    try {
      columns = run(`DESC ${name}`).map(([column, type]) => ({ name: column, type }));
    } catch {
      // A name that needs quoting, or a view of a dropped table, is listed bare.
    }

    return { name, kind, columns };
  });
}
