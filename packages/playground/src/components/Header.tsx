type Props = {
  running: boolean;
  onExamples: () => void;
  onRun: () => void;
  onStop: () => void;
  onShare: () => void;
  notice: string;
};

export function Header({ running, onExamples, onRun, onStop, onShare, notice }: Props) {
  return (
    <header>
      <img src="./logo.svg" alt="mq-db" width="32" height="32" />
      <h1>Playground</h1>
      <span className="summary" role="status">
        {notice}
      </span>
      <button onClick={onExamples}>Examples</button>
      <button onClick={onShare}>Copy share URL</button>
      {running ? (
        <button onClick={onStop}>Stop</button>
      ) : (
        <button className="primary" onClick={onRun} title="⌘/Ctrl+Enter">
          ▶ Run
        </button>
      )}
    </header>
  );
}
