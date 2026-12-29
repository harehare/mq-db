import { loader } from "@monaco-editor/react";
import * as monaco from "monaco-editor/editor.js";
import EditorWorker from "monaco-editor/editor/editor.worker.js?worker";
import "monaco-editor/features/register.all.js";
import "monaco-editor/languages/definitions/markdown/register.js";
import "monaco-editor/languages/definitions/sql/register.js";
import type { Relation } from "./protocol";
import { complete, expectsTable, type Suggestion } from "./sql/complete";

// Serves Monaco from this build instead of a CDN.
self.MonacoEnvironment = { getWorker: () => new EditorWorker() };
loader.config({ monaco });

let schema: Relation[] = [];

/** Sets the tables that completion offers. */
export const setSchema = (next: Relation[]) => {
  schema = next;
};

const { CompletionItemKind: Kind, CompletionItemInsertTextRule: Rule } = monaco.languages;
const KINDS: Record<Suggestion["kind"], number> = {
  keyword: Kind.Keyword,
  function: Kind.Function,
  table: Kind.Struct,
  column: Kind.Field,
  value: Kind.Value,
};
// Columns and tables come before the long lists of functions and keywords.
const ORDER: Record<Suggestion["kind"], string> = {
  value: "0",
  column: "1",
  table: "2",
  function: "3",
  keyword: "4",
};

monaco.languages.registerCompletionItemProvider("sql", {
  triggerCharacters: [".", "'", " "],
  provideCompletionItems(model, position, context) {
    const word = model.getWordUntilPosition(position);
    const range = {
      startLineNumber: position.lineNumber,
      endLineNumber: position.lineNumber,
      startColumn: word.startColumn,
      endColumn: word.endColumn,
    };
    const before = model.getValue().slice(0, model.getOffsetAt(position));

    // A space opens the list only where a table name comes next.
    if (context.triggerCharacter === " " && !expectsTable(before)) {
      return { suggestions: [] };
    }

    return {
      suggestions: complete(model.getValue(), before, schema).map(({ label, kind, detail }) => ({
        label,
        detail,
        range,
        kind: KINDS[kind],
        sortText: ORDER[kind] + label,
        insertText: kind === "function" ? `${label}($0)` : label,
        insertTextRules: kind === "function" ? Rule.InsertAsSnippet : undefined,
      })),
    };
  },
});

const orange = (base: "vs" | "vs-dark", accent: string, selection: string) => ({
  base,
  inherit: true,
  rules: [{ token: "keyword", foreground: accent.slice(1), fontStyle: "bold" }],
  colors: {
    "editorCursor.foreground": accent,
    "editor.selectionBackground": selection,
    "editorSuggestWidget.highlightForeground": accent,
  },
});

monaco.editor.defineTheme("mqdb-light", orange("vs", "#c2410c", "#fed7aa"));
monaco.editor.defineTheme("mqdb-dark", orange("vs-dark", "#fb923c", "#7c2d12"));
