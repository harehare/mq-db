import { describe, expect, it } from "vitest";
import type { Relation } from "../protocol";
import { complete } from "./complete";

const schema: Relation[] = [
  { name: "blocks", kind: "built-in", columns: [{ name: "content", type: "text" }] },
  { name: "documents", kind: "built-in", columns: [{ name: "path", type: "text" }] },
];

const labels = (sql: string, before = sql) => complete(sql, before, schema).map((s) => s.label);

describe("complete", () => {
  it("offers tables after FROM", () => {
    expect(labels("SELECT * FROM ")).toEqual(["blocks", "documents"]);
  });

  it("offers the columns of an alias", () => {
    expect(labels("SELECT d. FROM documents d", "SELECT d.")).toEqual(["path"]);
  });

  it("offers block types in a block_type string", () => {
    expect(labels("SELECT * FROM blocks WHERE block_type = '")).toContain("heading");
  });

  it("offers the columns of the tables read, with functions", () => {
    const found = labels("SELECT  FROM blocks", "SELECT ");
    expect(found).toContain("content");
    expect(found).not.toContain("path");
    expect(found).toContain("bm25");
  });
});
