import { useEffect, useRef, useState } from "react";
import { CATEGORIES } from "../examples";
import "./ExamplesDialog.css";

type Props = { onSelect: (sql: string) => void; onClose: () => void };

export function ExamplesDialog({ onSelect, onClose }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [active, setActive] = useState(0);

  useEffect(() => {
    if (!dialog.current?.open) dialog.current?.showModal();
  }, []);

  return (
    <dialog
      ref={dialog}
      className="examples"
      aria-labelledby="examples-title"
      onClose={onClose}
      // Only the backdrop reports the dialog itself as the target.
      onClick={(e) => e.target === dialog.current && onClose()}
    >
      <div className="examples-frame">
        <header>
          <h2 id="examples-title">Examples</h2>
          <button onClick={onClose} aria-label="Close">
            ✕
          </button>
        </header>
        <nav>
          {CATEGORIES.map((category, i) => (
            <button key={category.name} aria-pressed={i === active} onClick={() => setActive(i)}>
              {category.name}
            </button>
          ))}
        </nav>
        <ul>
          {CATEGORIES[active].examples.map((example) => (
            <li key={example.name}>
              <button
                onClick={() => {
                  onSelect(example.sql);
                  onClose();
                }}
              >
                <strong>{example.name}</strong>
                <span>{example.description}</span>
                <code>{example.sql}</code>
              </button>
            </li>
          ))}
        </ul>
      </div>
    </dialog>
  );
}
