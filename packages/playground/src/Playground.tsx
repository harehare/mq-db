import Editor from "@monaco-editor/react";
import { useState } from "react";
import { DocumentsPane } from "./components/DocumentsPane";
import { ExamplesDialog } from "./components/ExamplesDialog";
import { Header } from "./components/Header";
import { ResultPane } from "./components/ResultPane";
import { editorOptions, editorTheme } from "./editor";
import { CATEGORIES, DOCS } from "./examples";
import { fromHash, toHash, type State } from "./share";
import { useQuery } from "./useQuery";

export function Playground() {
  const [initial] = useState<State>(() => fromHash(location.hash) ?? { docs: DOCS, sql: CATEGORIES[0].examples[0].sql });
  const [docs, setDocs] = useState(initial.docs);
  const [sql, setSql] = useState(initial.sql);
  const { result, schema, error, running, run, stop } = useQuery(docs, sql);
  const [browsing, setBrowsing] = useState(false);

  const [notice, setNotice] = useState("");

  function share() {
    const local = schema.filter((r) => r.kind !== "built-in").map((r) => r.name);
    setNotice(
      local.length ? `The link holds the documents and query only, not: ${local.join(", ")}` : "",
    );
    history.replaceState(null, "", `#${toHash({ docs, sql })}`);
    navigator.clipboard?.writeText(location.href);
  }

  return (
    <main>
      <Header
        running={running}
        onExamples={() => setBrowsing(true)}
        onRun={run}
        onStop={stop}
        onShare={share}
        notice={notice}
      />
      {browsing && <ExamplesDialog onSelect={setSql} onClose={() => setBrowsing(false)} />}
      <DocumentsPane docs={docs} onChange={setDocs} />
      <section className="query">
        <Editor
          path="query.sql"
          language="sql"
          theme={editorTheme}
          options={editorOptions}
          value={sql}
          onChange={(value = "") => setSql(value)}
          onMount={(editor, monaco) =>
            editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter, run)
          }
        />
      </section>
      <ResultPane result={result} error={error} running={running} />
    </main>
  );
}
