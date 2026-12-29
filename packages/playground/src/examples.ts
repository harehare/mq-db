import type { Doc } from "./protocol";

export const DOCS: Doc[] = [
  {
    path: "guide.md",
    content: `# Guide

mq-db queries Markdown with SQL.

## Install

\`\`\`sh
cargo install mq-db
\`\`\`

## Usage

See the [book](https://github.com/harehare/mq-db) for details.
`,
  },
  {
    path: "notes.md",
    content: `# Notes

## Parser

The parser builds blocks from Markdown.

\`\`\`rust
fn main() {}
\`\`\`
`,
  },
];

export type Example = { name: string; description: string; sql: string };
export type Category = { name: string; examples: Example[] };

export const CATEGORIES: Category[] = [
  {
    name: "Basics",
    examples: [
      {
        name: "Headings",
        description: "Every heading, in document order",
        sql: "SELECT document_id, depth, content\nFROM blocks\nWHERE block_type = 'heading'\nORDER BY document_id, pre",
      },
      {
        name: "Documents",
        description: "One row for each Markdown file",
        sql: "SELECT id, path, title, block_count, code_languages\nFROM documents",
      },
      {
        name: "Code blocks",
        description: "Code with its language and file",
        sql: "SELECT d.path, b.lang, b.content\nFROM blocks b\nJOIN documents d ON d.id = b.document_id\nWHERE b.block_type = 'code'",
      },
      {
        name: "Links",
        description: "Where the documents point",
        sql: "SELECT document_id, kind, text, url\nFROM links",
      },
    ],
  },
  {
    name: "Search",
    examples: [
      {
        name: "Full-text search",
        description: "Ranked by BM25",
        sql: "SELECT content, bm25(content, 'markdown') AS score\nFROM blocks\nWHERE match(content, 'markdown')\nORDER BY score DESC",
      },
      {
        name: "Highlighted matches",
        description: "Marks the words that matched",
        sql: "SELECT highlight(content, 'blocks') AS found\nFROM blocks\nWHERE match(content, 'blocks')",
      },
      {
        name: "Pattern",
        description: "LIKE ignores case",
        sql: "SELECT block_type, content\nFROM blocks\nWHERE content LIKE '%sql%'",
      },
    ],
  },
  {
    name: "Sections",
    examples: [
      {
        name: "Inside a section",
        description: "Blocks under the Usage heading",
        sql: "SELECT b.block_type, b.content\nFROM blocks h\nJOIN blocks b ON b.document_id = h.document_id\n  AND under(b.pre, b.post, h.pre, h.post)\nWHERE h.block_type = 'heading' AND h.content = 'Usage'",
      },
      {
        name: "Section path",
        description: "The headings each block is under",
        sql: "SELECT section_path, block_type, content\nFROM blocks\nWHERE block_type = 'code'",
      },
    ],
  },
  {
    name: "Analysis",
    examples: [
      {
        name: "Blocks per document",
        description: "Join and group",
        sql: "SELECT d.path, count(*) AS blocks\nFROM blocks b\nJOIN documents d ON d.id = b.document_id\nGROUP BY d.path",
      },
      {
        name: "Block types",
        description: "How often each type occurs",
        sql: "SELECT block_type, count(*) AS n\nFROM blocks\nGROUP BY block_type\nORDER BY n DESC",
      },
      {
        name: "Longest blocks",
        description: "A window function over each document",
        sql: "SELECT document_id, content,\n  row_number() OVER (PARTITION BY document_id ORDER BY length(content) DESC) AS rank\nFROM blocks\nORDER BY document_id, rank",
      },
    ],
  },
  {
    name: "Tables",
    examples: [
      {
        name: "Create from a query",
        description: "Run once, then query the table",
        sql: "CREATE TABLE headings AS\nSELECT document_id, content FROM blocks WHERE block_type = 'heading'",
      },
      {
        name: "Show tables",
        description: "Built-in and custom tables",
        sql: "SHOW TABLES",
      },
    ],
  },
];
