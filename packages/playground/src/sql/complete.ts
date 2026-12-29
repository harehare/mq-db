import type { Relation } from "../protocol";
import { BLOCK_TYPES, FUNCTIONS, KEYWORDS } from "./vocabulary";

export type Suggestion = {
  label: string;
  kind: "keyword" | "function" | "table" | "column" | "value";
  detail?: string;
};

/** What can follow `before`, the text of `sql` up to the cursor. */
export function complete(sql: string, before: string, schema: Relation[]): Suggestion[] {
  if (/\bblock_type\s*(=|!=|<>|\bIN\s*\([^)]*)\s*'\w*$/i.test(before)) {
    return BLOCK_TYPES.map((label) => ({ label, kind: "value" }));
  }

  const qualifier = /(\w+)\.\w*$/.exec(before)?.[1];

  if (qualifier) {
    const name = aliases(sql).get(qualifier.toLowerCase()) ?? qualifier;
    return columnsOf(schema.filter((r) => same(r.name, name)));
  }

  if (expectsTable(before)) {
    return tablesOf(schema);
  }

  const used = new Set([...aliases(sql).values()].map((n) => n.toLowerCase()));
  const read = schema.filter((r) => used.has(r.name.toLowerCase()));

  return [
    ...columnsOf(read.length ? read : schema),
    ...tablesOf(schema),
    ...FUNCTIONS.map((label): Suggestion => ({ label, kind: "function" })),
    ...KEYWORDS.map((label): Suggestion => ({ label, kind: "keyword" })),
  ];
}

/** Whether a table name comes next. */
export const expectsTable = (before: string) =>
  /\b(FROM|JOIN|INTO|UPDATE|TABLE|DESC)\s+\w*$/i.test(before);

const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();

/** Each table name or alias in `FROM` and `JOIN`, in lower case, with its table. */
function aliases(sql: string): Map<string, string> {
  const found = new Map<string, string>();
  const relation = /\b(?:FROM|JOIN|UPDATE|INTO)\s+(\w+)(?=(?:\s+(?:AS\s+)?(\w+))?)/gi;

  for (const [, table, alias] of sql.matchAll(relation)) {
    found.set(table.toLowerCase(), table);

    if (alias && !KEYWORDS.includes(alias.toUpperCase())) {
      found.set(alias.toLowerCase(), table);
    }
  }

  return found;
}

const tablesOf = (schema: Relation[]): Suggestion[] =>
  schema.map((r) => ({ label: r.name, kind: "table", detail: r.kind }));

function columnsOf(relations: Relation[]): Suggestion[] {
  const columns = new Map<string, string[]>();

  for (const relation of relations) {
    for (const { name, type } of relation.columns) {
      columns.set(name, [...(columns.get(name) ?? []), `${relation.name}: ${type}`]);
    }
  }

  return [...columns].map(([label, from]) => ({ label, kind: "column", detail: from.join(", ") }));
}
