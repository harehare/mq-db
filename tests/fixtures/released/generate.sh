#!/bin/sh
# Writes the fixture of one release: generate.sh <mq-db binary> <format version>
# Run it once per format version, with the last release that wrote it. What that
# release answers to the queries below is saved as what later builds must answer.
set -eu

bin=$1
format=$2
here=$(cd "$(dirname "$0")" && pwd)
out=$here/v$format
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp -R "$here/docs" "$work/docs"
mkdir "$out"
cd "$work"

sql() { "$bin" sql --db store.mq-db "$1" >/dev/null; }

# Releases before 0.4 left line breaks in JSON strings unescaped.
answer() {
    "$bin" sql --db store.mq-db --format json "$1" | python3 -c \
        'import json, sys; json.dump(json.load(sys.stdin, strict=False), sys.stdout, ensure_ascii=False, indent=1)'
}

"$bin" index --output store.mq-db docs/guide.md docs/long.md docs/notes.md >/dev/null
sql "CREATE TABLE emb (name TEXT, v TEXT)"
sql "INSERT INTO emb VALUES ('x', '[1,0]'), ('y', '[0,1]'), ('日本', NULL)"

if [ "$format" -ge 5 ]; then
    sql "CREATE VIEW titles AS SELECT content FROM blocks WHERE block_type = 'heading'"
fi

if [ "$format" -ge 8 ]; then
    sql "CREATE INDEX emb_v ON emb USING hnsw (v)"
fi

answer "SELECT document_id, pre, post, depth, block_type, content FROM blocks" >"$out/blocks.json"
answer "SELECT id, path FROM documents" >"$out/documents.json"
answer "SELECT name, v FROM emb" >"$out/emb.json"
cp store.mq-db "$out/store.mq-db"

if [ "$format" -ge 9 ]; then
    "$bin" wal enable --db store.mq-db >/dev/null
    "$bin" backup --db store.mq-db --to backup >/dev/null
    sql "INSERT INTO emb VALUES ('logged', '[1,1]')"
    "$bin" wal archive --db store.mq-db --to backup >/dev/null
    rm -f backup/wal/.*.lock
    cp -R backup "$out/backup"
    cp store.mq-db "$out/logged.mq-db"
    cp store.mq-db.wal "$out/logged.mq-db.wal"
fi
