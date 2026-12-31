import { describe, expect, it } from "vitest";
import { diffOps } from "./TipTapEditor";

type OpLike = { kind: string; pos?: number; len?: number; text?: string };

describe("diffOps (task 1.4): plain-text (Loro-char) position coordinates", () => {
  /** Apply emitted ops in order (delete before insert at shared `pos`) to `s`.
   *  Ops carry char (code-point) indices, so slicing is char-based too — astral
   *  chars (emoji, 2 UTF-16 units) must not shift positions. */
  const applyOps = (s: string, ops: OpLike[]): string => {
    const chars = Array.from(s);
    for (const op of ops) {
      const pos = Math.min(op.pos ?? 0, chars.length);
      if (op.kind === "delete") chars.splice(pos, Math.min(op.len ?? 0, chars.length - pos));
      else if (op.kind === "insert") chars.splice(pos, 0, ...Array.from(op.text ?? ""));
    }
    return chars.join("");
  };

  it("returns empty when texts are equal", () => {
    expect(diffOps("abc", "abc")).toEqual([]);
  });

  it("emits a pure insert at the shared-prefix position", () => {
    expect(diffOps("abc", "abXYZc")).toEqual([
      { kind: "insert", pos: 2, text: "XYZ", attrs: {} },
    ]);
  });

  it("emits delete+insert for a mid-string replacement", () => {
    expect(diffOps("abc", "aXYZc")).toEqual([
      { kind: "delete", pos: 1, len: 1 },
      { kind: "insert", pos: 1, text: "XYZ", attrs: {} },
    ]);
  });

  it("emits a pure deletion from the common-prefix position", () => {
    expect(diffOps("abc", "ac")).toEqual([
      { kind: "delete", pos: 1, len: 1 },
    ]);
  });

  it("handles a full-text replacement as delete-then-insert at 0", () => {
    expect(diffOps("abc", "xyz")).toEqual([
      { kind: "delete", pos: 0, len: 3 },
      { kind: "insert", pos: 0, text: "xyz", attrs: {} },
    ]);
  });

  it("truncation: keeps prefix, deletes the tail", () => {
    expect(diffOps("hello", "hel")).toEqual([
      { kind: "delete", pos: 3, len: 2 },
    ]);
  });

  it("clear all text", () => {
    expect(diffOps("hi", "")).toEqual([{ kind: "delete", pos: 0, len: 2 }]);
  });

  it("append at end", () => {
    expect(diffOps("ab", "abcd")).toEqual([
      { kind: "insert", pos: 2, text: "cd", attrs: {} },
    ]);
  });

  it("positions use char counts, not UTF-16 units (emoji)", () => {
    // Emoji are astral: 1 char === 2 UTF-16 units. Edit at char index 1.
    const oldText = "🐱🐶 мир";
    expect(Array.from(oldText).length).not.toBe(oldText.length); // 6 chars vs 10 UTF-16 units
    const newText = Array.from(oldText).slice(0, 1).join("") + "XX" + Array.from(oldText).slice(2).join("");
    const out = diffOps(oldText, newText);
    expect(out.length).toBeGreaterThan(0);
    // The inserted span begins at char index 1 — never at UTF-16 unit 2.
    expect(out.some((o) => o.kind === "insert" && (o as OpLike).pos === 1)).toBe(true);
    expect(applyOps(oldText, out)).toBe(newText);
  });

  it("DBG emoji output", () => {
    const oldText = "🐱🐱 мир";
    const newText = Array.from(oldText).slice(0, 1).join("") + "XX" + Array.from(oldText).slice(2).join("");
    const out = diffOps(oldText, newText);
    // eslint-disable-next-line no-console
    console.log("DBG newText=", JSON.stringify(newText), "out=", JSON.stringify(out), "apply=", JSON.stringify(applyOps(oldText, out)));
    expect(out.length).toBeGreaterThan(0);
    expect(out.some((o) => o.kind === "insert" && (o as OpLike).pos === 1)).toBe(true);
    expect(applyOps(oldText, out)).toBe(newText);
  });

  it("astral chars round-trip through emitted ops", () => {
    const oldText = "привет 🐱 мир";
    const newText = "привет 🐱🐱 мир"; // append emoji char at the char-index end
    const out = diffOps(oldText, newText);
    expect(out.every((o) => Number.isInteger((o as OpLike).pos) && (o as OpLike).pos! >= 0)).toBe(true);
    expect(applyOps(oldText, out)).toBe(newText);
  });

  it("replacement inside a multi-byte span keeps insert pos at plain-text index", () => {
    const oldText = "Привет мир";
    const newText = "ПриветXX мир";
    const out = diffOps(oldText, newText);
    expect(out.some((o) => o.kind === "insert" && (o as OpLike).pos === 6 && o.text === "XX")).toBe(true);
    expect(applyOps(oldText, out)).toBe(newText);
  });
});
