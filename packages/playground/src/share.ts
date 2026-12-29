import LZString from "lz-string";
import type { Doc } from "./protocol";

export type State = { docs: Doc[]; sql: string };

export const toHash = (state: State): string =>
  LZString.compressToEncodedURIComponent(JSON.stringify(state));

/** The state in a shared URL, or `null` if there is none or it is broken. */
export function fromHash(hash: string): State | null {
  try {
    const value: unknown = JSON.parse(LZString.decompressFromEncodedURIComponent(hash.slice(1)));
    return isState(value) ? value : null;
  } catch {
    return null;
  }
}

function isState(value: unknown): value is State {
  const state = value as Partial<State> | null;
  return (
    typeof state?.sql === "string" &&
    Array.isArray(state.docs) &&
    state.docs.length > 0 &&
    state.docs.every((d) => typeof d?.path === "string" && typeof d.content === "string")
  );
}
