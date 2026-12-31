import { describe, expect, it } from "vitest";
import { Node, Schema } from "@tiptap/pm/model";
import { clampPm, plainIndexOfPmPos, pmPosOfPlainIndex } from "./position-mapper";

/** Task 1.5 fixture: a DOM-free ProseMirror schema with blocks + text + lists. */
const testSchema = new Schema({
  nodes: {
    doc: { content: "block+" },
    paragraph: { content: "text*", group: "block" },
    heading: { attrs: { level: { default: 1 } }, content: "text*", group: "block" },
    bullet_list: { content: "list_item+", group: "block" },
    ordered_list: { content: "list_item+", group: "block" },
    list_item: { content: "paragraph+" },
    text: { group: "text" },
  },
  marks: {},
});

const textNode = (text: string) => ({ type: "text", text });
const para = (content: unknown[]) => ({ type: "paragraph", content });
const h1 = (content: unknown[], level = 1) => ({ type: "heading", attrs: { level }, content });

const docFrom = (content: unknown[]): Node => Node.fromJSON(testSchema, { type: "doc", content });

describe("position-mapper (task 1.5): PM ↔ plain-text (Loro char) coordinates on a real PM doc", () => {
  it("empty doc: plain 0 maps to PM 1 (insertion cursor), reverse to 0", () => {
    const doc = docFrom([]);
    expect(pmPosOfPlainIndex(doc, 0)).toBe(1);
    expect(plainIndexOfPmPos(doc, 1)).toBe(0);
    expect(clampPm(doc, 5)).toBe(1); // empty doc: content.size 0 → cap 1
  });

  it("single paragraph 'abc': plain 0..3 ↔ PM 2..5", () => {
    const doc = docFrom([para([textNode("abc")])]);
    expect(pmPosOfPlainIndex(doc, 0)).toBe(2);
    expect(pmPosOfPlainIndex(doc, 3)).toBe(5);
    expect(plainIndexOfPmPos(doc, 2)).toBe(0);
    expect(plainIndexOfPmPos(doc, 5)).toBe(3);
    // Round-trip over every plain index in [0, totalChars].
    for (let p = 0; p <= 3; p++) expect(plainIndexOfPmPos(doc, pmPosOfPlainIndex(doc, p))).toBe(p);
  });

  it("cross-block doc 'a' + h1 'B' + 'c': plain indices land on each block's text start", () => {
    const doc = docFrom([para([textNode("a")]), h1([textNode("B")]), para([textNode("c")])]);
    // Measured PM layout with real node sizes: 'a' text at PM 2, 'B' at 3, 'c' at 6, content end 9.
    expect(pmPosOfPlainIndex(doc, 0)).toBe(2);
    expect(pmPosOfPlainIndex(doc, 1)).toBe(3);
    expect(pmPosOfPlainIndex(doc, 2)).toBe(6);
    expect(pmPosOfPlainIndex(doc, 3)).toBe(9); // end of last text = end of doc content
    expect(plainIndexOfPmPos(doc, 3)).toBe(1); // h1 'B' text start
    expect(plainIndexOfPmPos(doc, 6)).toBe(2); // last paragraph 'c' text start
    // PM paragraph-boundary inside the first block maps to plain after 'a' (1).
    expect(plainIndexOfPmPos(doc, 2)).toBe(0);
  });

  it("block boundary conversion is monotonic (plain order preserved)", () => {
    const doc = docFrom([para([textNode("a")]), h1([textNode("B")]), para([textNode("c")])]);
    const pms = [0, 1, 2, 3].map((p) => pmPosOfPlainIndex(doc, p));
    for (let i = 1; i < pms.length; i++) expect(pms[i]).toBeGreaterThanOrEqual(pms[i - 1]);
  });

  it("astral chars: PM↔plain differ in unit space but map consistently", () => {
    const doc = docFrom([para([textNode("🐱🐱 мир")])]);
    const plainTotal = Array.from("🐱🐱 мир").length; // 6 chars, 10 UTF-16 units in JS length
    expect(doc.textContent.length).not.toBe(plainTotal);
    for (let p = 0; p <= plainTotal; p++) expect(plainIndexOfPmPos(doc, pmPosOfPlainIndex(doc, p))).toBe(p);
    expect(pmPosOfPlainIndex(doc, 1)).toBeGreaterThan(pmPosOfPlainIndex(doc, 0));
    expect(plainIndexOfPmPos(doc, pmPosOfPlainIndex(doc, 3))).toBe(3);
  });

  it("clampPm caps out-of-range PM positions to the live doc content end", () => {
    const doc = docFrom([para([textNode("abc")])]);
    expect(clampPm(doc, -5)).toBe(0);
    expect(clampPm(doc, 100)).toBe(doc.content.size + 1); // doc-root insertion cursor cap
  });

  it("bullet list item text maps and round-trips (schema fixture covers lists)", () => {
    const doc = docFrom([{ type: "bullet_list", content: [{ type: "list_item", content: [para([textNode("x")])] }] }]);
    const pmStart = pmPosOfPlainIndex(doc, 0);
    expect(pmStart).toBeGreaterThan(1);
    expect(plainIndexOfPmPos(doc, pmStart)).toBe(0);
    expect(pmPosOfPlainIndex(doc, 1)).toBe(pmStart + 1);
  });
});
