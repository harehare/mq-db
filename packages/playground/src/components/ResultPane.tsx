import type { Result } from "../client";

const MAX_SHOWN_ROWS = 1000;

type Props = { result: Result | null; error: string; running: boolean };

export function ResultPane({ result, error, running }: Props) {
  return (
    <section className="result" aria-live="polite">
      {running && <p>Running…</p>}
      {error && <p className="error">{error}</p>}
      {!running && result && <Rows {...result} />}
    </section>
  );
}

function Rows({ table, millis, stale }: Result) {
  const shown = table.rows.slice(0, MAX_SHOWN_ROWS);

  return (
    <>
      {stale && (
        <p className="error">
          Document edits are waiting for the transaction to end. Run again after COMMIT or ROLLBACK.
        </p>
      )}
      <p className="summary">
        {table.rows.length} row(s) in {millis.toFixed(1)} ms
        {shown.length < table.rows.length && `, showing the first ${shown.length}`}
      </p>
      <table>
        <thead>
          <tr>
            {table.columns.map((column, i) => (
              <th key={i}>{column}</th>
            ))}
          </tr>
        </thead>
        <tbody>
          {shown.map((row, i) => (
            <tr key={i}>
              {row.map((cell, j) => (
                <td key={j}>{cell}</td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}
