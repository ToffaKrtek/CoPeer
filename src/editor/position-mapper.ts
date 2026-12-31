/** PM (TipTap/ProseMirror) position ↔ plain-text (Loro char) position mapper — task 1.5.
 *
 * The Rust side (`DocumentOp.pos/len`) and the Loro plain-text coordinate count Unicode
 * scalar values (chars). PM text nodes size themselves by JS string length (UTF-16 units),
 * so an emoji (2 UTF-16 units, 1 char) shifts PM indices away from plain indices the moment
 * any astral char is in the document. This module maps one to the other by walking the doc.
 *
 * Both directions truncate consistently: when a PM position splits a surrogate pair or lands
 * on a block boundary, the result is the floor char index (the same truncation the legacy
 * plain-text fallback applies). Plain indices past the end map to the end of the last text
 * node; an empty doc maps plain 0 to PM 1 (the doc's content start).
 */
import { Node as ProseMirrorNode } from "@tiptap/pm/model";

interface TextSeg {
  /** Absolute PM position of the text node's first content unit. */
  pmStart: number;
  /** The raw text (may contain astral chars). */
  text: string;
  /** Char count that this text node contributes to the plain stream. */
  charCount: number;
  /** PM unit count that this text node contributes (JS `.length`, UTF-16 units). */
  pmLen: number;
}

function textSegments(node: ProseMirrorNode, pmBase: number): TextSeg[] {
  const segs: TextSeg[] = [];
  if (node.isText) {
    const text = node.textContent ?? "";
    // Text content starts one PM unit after the text node's start token.
    return [{ pmStart: pmBase + 1, text, charCount: Array.from(text).length, pmLen: text.length }];
  }
  let cursor = pmBase;
  for (const child of node.content.content) {
    const childStart = cursor + 1; // child's open token sits right after `cursor`
    if (child.isText) {
      const text = child.textContent ?? "";
      segs.push({ pmStart: childStart, text, charCount: Array.from(text).length, pmLen: text.length });
    } else {
      segs.push(...textSegments(child, childStart));
    }
    cursor += child.nodeSize;
  }
  return segs;
}

/** Plain-text (char) index → PM position in `doc`. */
export function pmPosOfPlainIndex(doc: ProseMirrorNode, plainIdx: number): number {
  const segs = textSegments(doc, 0);
  if (segs.length === 0) return 1;
  let plainCursor = 0;
  let lastEnd = 1;
  for (const seg of segs) {
    const nextCursor = plainCursor + seg.charCount;
    if (plainIdx <= nextCursor) {
      const charOffset = Math.max(0, Math.min(seg.charCount, plainIdx - plainCursor));
      const pmOffset = charOffset <= 0 ? 0 : Array.from(seg.text).slice(0, charOffset).join("").length;
      return seg.pmStart + pmOffset;
    }
    plainCursor = nextCursor;
    lastEnd = seg.pmStart + seg.pmLen;
  }
  return lastEnd;
}

/** PM position → plain-text (char) index in `doc`. */
export function plainIndexOfPmPos(doc: ProseMirrorNode, pmPos: number): number {
  const segs = textSegments(doc, 0);
  if (segs.length === 0) return 0;
  let plainCursor = 0;
  for (const seg of segs) {
    const segEnd = seg.pmStart + seg.pmLen;
    if (pmPos <= segEnd) {
      const pmOffset = Math.max(0, Math.min(seg.pmLen, pmPos - seg.pmStart));
      return plainCursor + Array.from(seg.text.slice(0, pmOffset)).length;
    }
    plainCursor += seg.charCount;
  }
  return plainCursor;
}

/** Clamp a PM position into the live content range [0, doc.content.size + 1].
 *  The +1 covers the doc root's insertion cursor on an empty document (PM pos 1). */
export function clampPm(doc: ProseMirrorNode, pos: number): number {
  return Math.max(0, Math.min(doc.content.size + 1, pos));
}
