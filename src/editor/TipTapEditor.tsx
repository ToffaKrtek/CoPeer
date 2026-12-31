//! TipTap ↔ CRDT adapter (task 6 + task 1 delta-apply).
//!
//! The editor is a *view* over the authoritative Rust document: local edits are
//! turned into fine-grained JSON document-operation descriptors (insert/delete/
//! format/unformat) and shipped to `apply_local_document_op`; remote changes are
//! applied to ProseMirror **point-wise via a transaction** parsed from the
//! structured `op_json` descriptor carried on the `remote-change` event — never
//! via `setContent`, which would wipe marks and jump the caret (task 1).
//! The built-in history extension is disabled — the CRDT is the history.

import { useCallback, useEffect, useRef, useState } from "react";
import { Editor, EditorContent, useEditor } from "@tiptap/react";
import { clampPm, plainIndexOfPmPos, pmPosOfPlainIndex } from "./position-mapper";
import StarterKit from "@tiptap/starter-kit";
import Link from "@tiptap/extension-link";
import Placeholder from "@tiptap/extension-placeholder";
import Underline from "@tiptap/extension-underline";

import { invoke } from "@tauri-apps/api/core";
import { save } from "@tauri-apps/plugin-dialog";

type DocOp =
  | { kind: "set_text"; text: string }
  | { kind: "insert"; pos: number; text: string; attrs: Record<string, string> }
  | { kind: "delete"; pos: number; len: number }
  | { kind: "format"; pos: number; len: number; attrs: Record<string, string> }
  | { kind: "unformat"; pos: number; len: number; keys: string[] }
  /** Task 2.5: wrap a plain range in a bullet/ordered list (plain-text coords). */
  | { kind: "wrap_list"; pos: number; len: number; list_kind: "bullet" | "ordered" }
  /** Task 2.5: remove the list attribute from a range (plain-text coords). */
  | { kind: "unwrap_list"; pos: number; len: number; list_kind: "bullet" | "ordered" };

interface RemoteOp {
  session_id: string;
  op_json: string | null;
  text: string;
  author: string;
}

interface Props {
  /** Active session id, or null when no session is joined. */
  sessionId: string | null;
  /** Structured remote op descriptor to apply point-wise (task 1). */
  remoteOp: RemoteOp | null;
  /** Ship a local edit to Rust. */
  onOp: (opJson: string) => void;
}

const commonPrefixLen = (a: string, b: string): number => {
  const ac = Array.from(a);
  const bc = Array.from(b);
  const n = Math.min(ac.length, bc.length);
  let i = 0;
  while (i < n && ac[i] === bc[i]) i++;
  return i;
};

const commonSuffixLen = (a: string, b: string, prefix: number): number => {
  const ac = Array.from(a);
  const bc = Array.from(b);
  const max = Math.min(ac.length, bc.length) - prefix;
  let i = 0;
  while (i < max && ac[ac.length - 1 - i] === bc[bc.length - 1 - i]) i++;
  return i;
};

/** Emit fine-grained insert/delete ops for a text change (task 1.2; exported for unit tests 1.4).
 *
 * Positions are Unicode scalar (char) indices in the document's plain-text coordinate
 * (Loro `get_text` coords, task 1.5): iterate code points, not UTF-16 units — astral
 * chars (emoji) count as one position unit and don't shift later indices.
 */
export function diffOps(oldText: string, newText: string): DocOp[] {
  const oldChars = Array.from(oldText);
  const newChars = Array.from(newText);
  if (oldChars.length === newChars.length && oldChars.every((c, i) => c === newChars[i])) return [];
  const prefix = commonPrefixLen(oldText, newText);
  const suffix = commonSuffixLen(oldText, newText, prefix);
  const removed = oldChars.slice(prefix, oldChars.length - suffix);
  const inserted = newChars.slice(prefix, newChars.length - suffix).join("");
  const ops: DocOp[] = [];
  if (removed.length > 0) ops.push({ kind: "delete", pos: prefix, len: removed.length });
  if (inserted.length > 0)
    ops.push({ kind: "insert", pos: prefix, text: inserted, attrs: {} });
  return ops;
}

/** Marks the toolbar can toggle (task 2.2). */
const MARK_KEYS = ["bold", "italic", "underline", "strike", "code"] as const;
type MarkKey = (typeof MARK_KEYS)[number];

/** Which formats are active at the caret/selection (task 2.2). */
interface ActiveState {
  bold: boolean;
  italic: boolean;
  underline: boolean;
  strike: boolean;
  code: boolean;
  link: boolean;
  /** Active heading level, 0 when the node is not a heading. */
  heading: number;
  bulletList: boolean;
  orderedList: boolean;
}

const EMPTY_ACTIVE: ActiveState = {
  bold: false,
  italic: false,
  underline: false,
  strike: false,
  code: false,
  link: false,
  heading: 0,
  bulletList: false,
  orderedList: false,
};

function readActive(editor: Editor): ActiveState {
  return {
    bold: editor.isActive("bold"),
    italic: editor.isActive("italic"),
    underline: editor.isActive("underline"),
    strike: editor.isActive("strike"),
    code: editor.isActive("code"),
    link: editor.isActive("link"),
    heading: editor.isActive("heading") ? Number(editor.getAttributes("heading").level ?? 0) : 0,
    bulletList: editor.isActive("bulletList"),
    orderedList: editor.isActive("orderedList"),
  };
}

const sameActive = (a: ActiveState, b: ActiveState): boolean =>
  a.bold === b.bold &&
  a.italic === b.italic &&
  a.underline === b.underline &&
  a.strike === b.strike &&
  a.code === b.code &&
  a.link === b.link &&
  a.heading === b.heading &&
  a.bulletList === b.bulletList &&
  a.orderedList === b.orderedList;

export function TipTapEditor({ sessionId, remoteOp, onOp }: Props) {  const lastTextRef = useRef<string>("");
  const lastAppliedRef = useRef<string>("");
  const dispatchingRef = useRef<boolean>(false);
  // Toolbar highlight lives in state, not a ref: a ref write never re-renders,
  // so the active-button styling would go stale (known project pitfall).
  const [active, setActive] = useState<ActiveState>(EMPTY_ACTIVE);
  // Keyboard shortcuts are routed through these handlers so a shortcut ships
  // the same op as the matching toolbar button (task 2.2).
  const shortcutHandlers = useRef<Partial<Record<MarkKey, () => void>>>({});

  const ship = useCallback(
    (op: DocOp) => {
      if (!sessionId) return;
      onOp(JSON.stringify(op));
    },
    [sessionId, onOp],
  );

  const editor = useEditor(
    {
      extensions: [
        // StarterKit already ships heading/bulletList/orderedList/listItem,
        // strike and code marks; only `history` is disabled (the CRDT log is
        // the history) and heading levels are capped at 3 (task 2.1).
        StarterKit.configure({
          history: false,
          heading: { levels: [1, 2, 3] },
        }),
        Underline,
        Placeholder.configure({ placeholder: "Начните печатать…" }),
        Link.configure({ openOnClick: false, autolink: true }),
      ],
      content: "",
      onUpdate: ({ editor }) => {
        if (!sessionId || dispatchingRef.current) return;
        const text = editor.getText();
        if (text === lastTextRef.current) return; // toolbar action; handled separately
        const ops = diffOps(lastTextRef.current, text);
        lastTextRef.current = text;
        for (const op of ops) ship(op);
      },
      // Keep the toolbar highlight in sync with caret/selection moves.
      onTransaction: ({ editor: ed }) => {
        const next = readActive(ed);
        setActive((prev) => (sameActive(prev, next) ? prev : next));
      },
      editorProps: {
        attributes: { class: "editor-content" },
        // editorProps.handleKeyDown is consulted before extension keymaps, so
        // Ctrl+B/I/U route through our handlers (and ship an op) instead of the
        // built-in toggle commands that would only touch the local view.
        handleKeyDown: (_view, event) => {
          if (!(event.metaKey || event.ctrlKey) || event.altKey) return false;
          const handler =
            event.key === "b" || event.key === "B"
              ? shortcutHandlers.current.bold
              : event.key === "i" || event.key === "I"
                ? shortcutHandlers.current.italic
                : event.key === "u" || event.key === "U"
                  ? shortcutHandlers.current.underline
                  : undefined;
          if (!handler) return false;
          event.preventDefault();
          handler();
          return true;
        },
      },
    },
    [sessionId],
  );

  const markType = useCallback(
    (name: string) => editor?.state.schema.marks[name] ?? null,
    [editor],
  );

  // Initial sync: pull authoritative text when a session becomes active.
  useEffect(() => {
    if (!editor || !sessionId) return;
    let cancelled = false;
    void (async () => {
      try {
        const text = (await invoke<string>("get_document_text", {
          sessionId: sessionId as string,
        })) ?? "";
        if (!cancelled && editor) {
          lastTextRef.current = text;
          editor.commands.setContent(text, false);
        }
      } catch {
        // no session yet / command failed — keep empty
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [editor, sessionId]);

  // Delta-apply a remote structured op (task 1.2). Never re-syncs full text.
  useEffect(() => {
    if (!editor || !remoteOp) return;
    const key = remoteOp.op_json ?? remoteOp.text;
    if (lastAppliedRef.current === key) return; // already applied (echo/dup)
    lastAppliedRef.current = key;

    const text = editor.getText();
    let projected = text;
    const tr = editor.state.tr;
    const doc = editor.state.doc;
    /** Plain-text (Loro char) index → PM position in the live doc (task 1.5). */
    const toPm = (plainIdx: number): number => clampPm(doc, pmPosOfPlainIndex(doc, plainIdx));
    const pmEndOf = (plainPos: number, plainLen: number): number =>
      Math.max(toPm(plainPos), clampPm(doc, pmPosOfPlainIndex(doc, plainPos + plainLen)));

    // `heading` is a block node; every other key is a mark (task 2.3).
    const applyAttr = (
      target: typeof tr,
      from: number,
      len: number,
      key: string,
      value: string,
    ) => {
      if (key === "heading") {
        const headingType = editor.state.schema.nodes.heading;
        if (headingType) {
          target.setBlockType(from, from + len, headingType, {
            level: Number(value) || 1,
          });
        }
        return;
      }
      const mt = markType(key);
      if (!mt) return;
      target.addMark(from, from + len, mt.create(key === "link" ? { href: value } : {}));
    };

    try {
      if (remoteOp.op_json) {
        const op: DocOp = JSON.parse(remoteOp.op_json) as DocOp;
        switch (op.kind) {
          case "set_text": {
            // Fallback for coarse/legacy descriptors: clear + re-insert.
            tr.delete(0, editor.state.doc.content.size);
            tr.insertText(op.text, 0);
            projected = op.text;
            break;
          }
          case "insert": {
            const pos = toPm(op.pos);
            tr.insertText(op.text, pos);
            projected = text.slice(0, op.pos) + op.text + text.slice(op.pos);
            if (op.attrs && Object.keys(op.attrs).length > 0) {
              for (const [k, v] of Object.entries(op.attrs)) {
                applyAttr(tr, pos, op.text.length, k, v);
              }
            }
            break;
          }
          case "delete": {
            const pos = toPm(op.pos);
            const end = pmEndOf(op.pos, op.len);
            if (end > pos) tr.delete(pos, end);
            projected = text.slice(0, op.pos) + text.slice(op.pos + op.len);
            break;
          }
          case "format": {
            const pos = toPm(op.pos);
            const end = pmEndOf(op.pos, op.len);
            if (end > pos)
              for (const [k, v] of Object.entries(op.attrs)) {
                applyAttr(tr, pos, end - pos, k, v);
              }
            break;
          }
          case "unformat": {
            const pos = toPm(op.pos);
            const end = pmEndOf(op.pos, op.len);
            if (end > pos)
              for (const k of op.keys) {
                if (k === "heading") {
                  const paragraph = editor.state.schema.nodes.paragraph;
                  if (paragraph) tr.setBlockType(pos, end, paragraph);
                  continue;
                }
                if (k === "list") {
                  // Task 2.5: best-effort remote unwrap — toggle removes the list
                  // node when the range is wrapped (PM has no mark to unmark).
                  editor.chain().focus().setTextSelection({ from: pos, to: end }).toggleBulletList().run();
                  continue;
                }
                const mt = markType(k);
                if (!mt) continue;
                tr.removeMark(pos, end, mt);
              }
            break;
          }
          case "wrap_list": {
            // Task 2.5: wrap a plain-text range in a list block (PM node wrap).
            const pos = toPm(op.pos);
            const end = pmEndOf(op.pos, op.len);
            if (end > pos) {
              editor
                .chain()
                .focus()
                .setTextSelection({ from: pos, to: end })
                [op.list_kind === "ordered" ? "toggleOrderedList" : "toggleBulletList"]()
                .run();
            }
            break;
          }
          case "unwrap_list": {
            // Task 2.5 (best-effort remote side): `list` is a PM block node, not a
            // mark — the toggle command removes the wrapping list node when active.
            const pos = toPm(op.pos);
            const end = pmEndOf(op.pos, op.len);
            if (end > pos) {
              editor.chain().focus().setTextSelection({ from: pos, to: end }).toggleBulletList().run();
            }
            break;
          }
        }
      } else {
        // No structured descriptor (legacy/raw path): full-text fallback.
        const clean = (s: string) => s.replace(/\n+$/, "");
        if (clean(remoteOp.text) === clean(text)) return;
        tr.delete(0, editor.state.doc.content.size);
        tr.insertText(remoteOp.text, 0);
        projected = remoteOp.text;
      }
    } catch {
      // unparseable descriptor — fall back to full text to stay consistent.
      if (remoteOp.text && remoteOp.text !== text) {
        tr.delete(0, editor.state.doc.content.size);
        tr.insertText(remoteOp.text, 0);
        projected = remoteOp.text;
      } else {
        return;
      }
    }

    // Suppress the onUpdate echo this dispatch would otherwise re-ship.
    lastTextRef.current = projected;
    dispatchingRef.current = true;
    editor.view.dispatch(tr);
    dispatchingRef.current = false;
  }, [editor, remoteOp, markType]);

  /** Toggle a mark and ship the matching format/unformat op (task 2.2). */
  const toggleMark = useCallback(
    (mark: MarkKey) => {
      if (!editor || !sessionId) return;
      const wasActive = editor.isActive(mark);
      const { from, to } = editor.state.selection;
      const pos = plainIndexOfPmPos(editor.state.doc, from);
      const len = Math.max(0, plainIndexOfPmPos(editor.state.doc, to) - pos);
      editor.chain().focus().toggleMark(mark).run();
      if (len === 0) return;
      if (wasActive) {
        ship({ kind: "unformat", pos, len, keys: [mark] });
      } else {
        ship({ kind: "format", pos, len, attrs: { [mark]: "true" } });
      }
    },
    [editor, sessionId, ship],
  );

  // Route Ctrl+B / Ctrl+I / Ctrl+U through the same handlers as the buttons so
  // a shortcut ships an op instead of only changing the local view.
  useEffect(() => {
    shortcutHandlers.current = {
      bold: () => toggleMark("bold"),
      italic: () => toggleMark("italic"),
      underline: () => toggleMark("underline"),
    };
  }, [toggleMark]);

  /**
   * Toggle a heading level. Headings are block nodes, but the level travels as
   * the `heading` attribute so it survives the wire and snapshots (task 2.3).
   */
  const toggleHeading = useCallback(
    (level: number) => {
      if (!editor || !sessionId) return;
      const wasActive = editor.isActive("heading", { level });
      const { from, to } = editor.state.selection;
      const pos = plainIndexOfPmPos(editor.state.doc, from);
      const len = Math.max(0, plainIndexOfPmPos(editor.state.doc, to) - pos);
      editor.chain().focus().toggleHeading({ level: level as 1 | 2 | 3 }).run();
      if (len === 0) return;
      if (wasActive) {
        ship({ kind: "unformat", pos, len, keys: ["heading"] });
      } else {
        ship({ kind: "format", pos, len, attrs: { heading: String(level) } });
      }
    },
    [editor, sessionId, ship],
  );

  /** Toggle a list; lists are nodes — ship wrap/unwrap in plain-text coords (task 2.5). */
  const toggleList = useCallback(
    (kind: "bulletList" | "orderedList") => {
      if (!editor || !sessionId) return;
      const listKind = kind === "bulletList" ? "bullet" : "ordered";
      const wasActive = editor.isActive(kind);
      const { from, to } = editor.state.selection;
      const pos = plainIndexOfPmPos(editor.state.doc, from);
      const len = Math.max(0, plainIndexOfPmPos(editor.state.doc, to) - pos);
      editor
        .chain()
        .focus()
        .setTextSelection({ from: pos, to: len + pos })
        [kind === "bulletList" ? "toggleBulletList" : "toggleOrderedList"]()
        .run();
      if (len === 0) return;
      if (wasActive) {
        ship({ kind: "unwrap_list", pos, len, list_kind: listKind });
      } else {
        ship({ kind: "wrap_list", pos, len, list_kind: listKind });
      }
    },
    [editor, sessionId, ship],
  );

  /** Strip every mark from the selection (task 2.2). */
  const clearMarks = useCallback(() => {
    if (!editor || !sessionId) return;
    const { from, to } = editor.state.selection;
    const pos = plainIndexOfPmPos(editor.state.doc, from);
    const len = Math.max(0, plainIndexOfPmPos(editor.state.doc, to) - pos);
    editor.chain().focus().unsetAllMarks().run();
    if (len === 0) return;
    ship({ kind: "unformat", pos, len, keys: [...MARK_KEYS, "link", "heading"] });
  }, [editor, sessionId, ship]);

  const toggleLink = useCallback(() => {
    if (!editor || !sessionId) return;
    const currentHref: string = editor.getAttributes("link").href ?? "";
    const answer = window.prompt("Link URL", currentHref || "https://example.com");
    if (answer === null) return;
    const url = answer.trim();
    if (url) {
      editor.chain().focus().extendMarkRange("link").toggleLink({ href: url }).run();
    } else {
      editor.chain().focus().extendMarkRange("link").unsetLink().run();
    }
    const { from, to } = editor.state.selection;
    const pos = plainIndexOfPmPos(editor.state.doc, from);
    const len = Math.max(0, plainIndexOfPmPos(editor.state.doc, to) - pos);
    if (len === 0) return;
    if (url) {
      ship({ kind: "format", pos, len, attrs: { link: url } });
    } else {
      ship({ kind: "unformat", pos, len, keys: ["link"] });
    }
  }, [editor, sessionId, ship]);

  /** Export the document to disk via the save dialog (task 3.2/3.3). */
  const handleExport = useCallback(async () => {
    if (!sessionId) return;
    try {
      const path = await save({
        defaultPath: "document.txt",
        filters: [
          { name: "Text", extensions: ["txt"] },
          { name: "HTML", extensions: ["html"] },
        ],
      });
      if (!path) return; // cancelled
      const format = path.endsWith(".html") ? "html" : "text";
      const content = (await invoke<string>("export_document", { sessionId, format })) ?? "";
      await invoke("save_file", { path, content });
    } catch (e) {
      console.error("export", e);
    }
  }, [sessionId]);

  if (!editor) return null;

  const markButton = (mark: MarkKey, label: string, title: string) => (
    <button
      type="button"
      className={active[mark] ? "is-active" : ""}
      aria-pressed={active[mark]}
      onClick={() => toggleMark(mark)}
      title={title}
    >
      {label}
    </button>
  );

  return (
    <div className="tiptap-editor">
      <div className="toolbar" role="toolbar" aria-label="Formatting">
        {markButton("bold", "B", "Bold (Ctrl+B)")}
        {markButton("italic", "I", "Italic (Ctrl+I)")}
        {markButton("underline", "U", "Underline (Ctrl+U)")}
        {markButton("strike", "S", "Strikethrough")}
        {markButton("code", "&lt;/&gt;", "Inline code")}
        <span className="toolbar-sep" aria-hidden="true" />
        {[1, 2, 3].map((level) => (
          <button
            key={level}
            type="button"
            className={active.heading === level ? "is-active" : ""}
            aria-pressed={active.heading === level}
            onClick={() => toggleHeading(level)}
            title={`Heading ${level}`}
          >
            H{level}
          </button>
        ))}
        <span className="toolbar-sep" aria-hidden="true" />
        <button
          type="button"
          className={active.bulletList ? "is-active" : ""}
          aria-pressed={active.bulletList}
          onClick={() => toggleList("bulletList")}
          title="Bullet list"
        >
          &#8226; list
        </button>
        <button
          type="button"
          className={active.orderedList ? "is-active" : ""}
          aria-pressed={active.orderedList}
          onClick={() => toggleList("orderedList")}
          title="Numbered list"
        >
          1. list
        </button>
        <span className="toolbar-sep" aria-hidden="true" />
        <button
          type="button"
          className={active.link ? "is-active" : ""}
          aria-pressed={active.link}
          onClick={toggleLink}
          title="Link"
        >
          &#128279;
        </button>
        <button type="button" onClick={clearMarks} title="Clear formatting">
          Tx
        </button>
        <span className="toolbar-sep" aria-hidden="true" />
        <button type="button" onClick={handleExport} title="Export document as text or HTML">
          Export…
        </button>
      </div>
      <EditorContent editor={editor} />
    </div>
  );
}

export default TipTapEditor;