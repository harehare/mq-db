// Runs the built package, as some panics only happen on wasm:
//   wasm-pack build crates/mq-db-wasm --dev --target nodejs --out-dir <dir>
//   node crates/mq-db-wasm/tests/smoke.cjs <dir>/mq_db_wasm.js
// With Deno, copy the .js to .cjs first and use `deno run --allow-read`.
const assert = require("node:assert/strict");
const path = require("node:path");
const { MqDb } = require(path.resolve(process.argv[2]));

const db = new MqDb();
db.addMarkdown("a.md", "# Title\n\nhello parser\n");
const rows = (sql) => db.query(sql).rows;

assert.deepEqual(rows("SELECT content FROM blocks WHERE match(content, 'parser')"), [["hello parser"]]);
assert.deepEqual(rows("SELECT content FROM blocks WHERE content LIKE '%HELLO%'"), [["hello parser"]]);
assert.equal(rows("SELECT now(), julianday('now'), random()").length, 1);
assert.ok(rows("EXPLAIN ANALYZE SELECT count(*) FROM blocks").length > 0);

rows("CREATE TABLE t (id INTEGER PRIMARY KEY)");
rows("BEGIN");
rows("INSERT INTO t VALUES (1)");
rows("ROLLBACK");
assert.deepEqual(rows("SELECT count(*) FROM t"), [["0"]]);
rows("BEGIN");
rows("INSERT INTO t VALUES (2)");
assert.throws(() => db.addMarkdown("b.md", "# B\n"));
rows("COMMIT");
assert.deepEqual(rows("SELECT id FROM t"), [["2"]]);

rows("BEGIN READ ONLY");
assert.equal(db.inTransaction, true);
assert.throws(() => db.addMarkdown("b.md", "# B\n"));
assert.throws(() => db.removeMarkdown("a.md"));
rows("ROLLBACK");
assert.equal(db.inTransaction, false);

assert.throws(() => rows("INSERT INTO t VALUES (3); INSERT INTO t VALUES (4)"), /single statement/);
db.addMarkdown("a.md", "# Changed\n");
assert.deepEqual(rows("SELECT content FROM blocks"), [["Changed"]]);
db.removeMarkdown("a.md");
assert.deepEqual(rows("SELECT count(*) FROM blocks"), [["0"]]);
assert.deepEqual(rows("SELECT id FROM t"), [["2"]]);

assert.deepEqual(rows("SELECT mq('to_text()', '# hi')"), [["hi"]]);

assert.throws(() => rows("SELECT * FROM read_csv('x.csv')"), /not supported/);

console.log("ok");
