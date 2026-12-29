import { useEffect, useRef, useState } from "react";
import { Client, type Result } from "./client";
import { setSchema } from "./monaco";
import type { Doc } from "./protocol";

/** Runs `sql` over `docs` in the worker, once on load and then on request. */
export function useQuery(docs: Doc[], sql: string) {
  const [client] = useState(() => new Client());
  const [result, setResult] = useState<Result | null>(null);
  const [error, setError] = useState("");
  // Outlives a failed run, unlike `result`.
  const [schema, setRelations] = useState<Result["schema"]>([]);
  const [running, setRunning] = useState(false);
  // The editor keeps the first `run` it is given, so it must read the latest text.
  const input = useRef({ docs, sql });
  input.current = { docs, sql };
  const busy = useRef(false);

  async function run() {
    if (busy.current) return;
    busy.current = true;
    setRunning(true);
    setError("");

    try {
      const next = await client.run(input.current.docs, input.current.sql);
      setSchema(next.schema);
      setRelations(next.schema);
      setResult(next);
    } catch (e) {
      setResult(null);
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      busy.current = false;
      setRunning(false);
    }
  }

  const started = useRef(false);
  useEffect(() => {
    if (started.current) return;
    started.current = true;
    run();
  });

  return { result, schema, error, running, run, stop: () => client.stop() };
}
