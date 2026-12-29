export const editorTheme = window.matchMedia("(prefers-color-scheme: dark)").matches
  ? "mqdb-dark"
  : "mqdb-light";

export const editorOptions = {
  minimap: { enabled: false },
  automaticLayout: true,
  scrollBeyondLastLine: false,
  fontSize: 14,
  padding: { top: 16, bottom: 16 },
  fixedOverflowWidgets: true,
};
