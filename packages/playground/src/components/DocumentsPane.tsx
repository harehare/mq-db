import Editor from "@monaco-editor/react";
import { useState } from "react";
import { editorOptions, editorTheme } from "../editor";
import type { Doc } from "../protocol";

type Props = { docs: Doc[]; onChange: (docs: Doc[]) => void };

export function DocumentsPane({ docs, onChange }: Props) {
  const [active, setActive] = useState(0);
  const doc = docs[Math.min(active, docs.length - 1)];

  function add() {
    let n = docs.length + 1;
    while (docs.some((d) => d.path === `doc${n}.md`)) n++;
    onChange([...docs, { path: `doc${n}.md`, content: `# Document ${n}\n` }]);
    setActive(docs.length);
  }

  function remove() {
    onChange(docs.filter((d) => d !== doc));
    setActive(0);
  }

  return (
    <section className="documents">
      <nav>
        {docs.map((d, i) => (
          <button key={d.path} aria-pressed={d === doc} onClick={() => setActive(i)}>
            {d.path}
          </button>
        ))}
        <span className="actions">
          <button onClick={add}>+ Add</button>
          <button onClick={remove} disabled={docs.length === 1}>
            Remove
          </button>
        </span>
      </nav>
      <Editor
        path={doc.path}
        language="markdown"
        theme={editorTheme}
        options={{ ...editorOptions, wordWrap: "on" }}
        value={doc.content}
        onChange={(content = "") => onChange(docs.map((d) => (d === doc ? { ...d, content } : d)))}
      />
    </section>
  );
}
