//! TipTap ↔ CRDT adapter (task 6).
//!
//! The editor is a *view* over the authoritative Rust document: local edits are
//! turned into JSON document-operation descriptors and shipped to
//! `apply_local_document_op`; remote changes are applied to ProseMirror by
//! re-syncing the visible text (`remote-change.text`) when it actually differs
//! (task 6.2). The built-in history extension is disabled — the CRDT is the
//! history.

import { useCallback, useEffect, useRef } from "react";
import { EditorContent, useEditor } from "@tiptap/react";
import StarterKit from "@tiptap/starter-kit";
import Link from "@tiptap/extension-link";

import { invoke } from "@tauri-apps/api/core";

type DocOp =
  | { kind: "set_text"; text: string }
  | { kind: "format"; pos: number; len: number; attrs: Record<string, string> }
  | { kind: "unformat"; pos: number; len: number; keys: string[] };

interface Props {
  /** Active session id, or null when no session is joined. */
  sessionId: string | null;
  /** Authoritative text from a remote change; editor re-syncs when it differs. */
  remoteText: string | null;
  /** Ship a local edit to Rust. */
  onOp: (opJson: string) => void;
}

export function TipTapEditor({ sessionId, remoteText, onOp }: Props) {
  const lastTextRef = useRef<string>("");
  const lastRemoteProp = useRef<string | null>(null);

  const ship = useCallback(
    (op: DocOp) => {
      if (!sessionId) return;
      onOp(JSON.stringify(op));
    },
    [sessionId, onOp]
  );

  const editor = useEditor(
    {
      extensions: [
        StarterKit.configure({ history: false }),
        Link.configure({ openOnClick: false, autolink: true }),
      ],
      content: "",
      onUpdate: ({ editor }) => {
        if (!sessionId) return;
        const text = editor.getText();
        if (text === lastTextRef.current) return; // toolbar action; handled separately
        lastTextRef.current = text;
        ship({ kind: "set_text", text });
      },
      editorProps: {
        attributes: { class: "editor-content" },
      },
    },
    [sessionId]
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

  // Re-sync on remote text change (preserve cursor best-effort: only rewrite
  // when the underlying text actually differs; edits "elsewhere" still rewrite
  // for correctness — fine-grained diff is a follow-up).
  useEffect(() => {
    if (!editor || remoteText == null) return;
    if (lastRemoteProp.current === remoteText) return;
    lastRemoteProp.current = remoteText;
    const clean = (s: string) => s.replace(/\n+$/, "");
    if (clean(remoteText) === clean(editor.getText())) return;
    lastTextRef.current = remoteText;
    editor.commands.setContent(remoteText, false);
  }, [editor, remoteText]);

  const toggleMark = useCallback(
    (mark: "bold" | "italic") => {
      if (!editor || !sessionId) return;
      const active = editor.isActive(mark);
      const { from, to } = editor.state.selection;
      const pos = from;
      const len = Math.max(0, to - from);
      editor.chain().focus()[mark === "bold" ? "toggleBold" : "toggleItalic"]().run();
      if (len === 0) return;
      if (active) {
        ship({ kind: "unformat", pos, len, keys: [mark] });
      } else {
        ship({ kind: "format", pos, len, attrs: { [mark]: "true" } });
      }
    },
    [editor, sessionId, ship]
  );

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
    const len = Math.max(0, to - from);
    if (len === 0) return;
    if (url) {
      ship({ kind: "format", pos: from, len, attrs: { link: url } });
    } else {
      ship({ kind: "unformat", pos: from, len, keys: ["link"] });
    }
  }, [editor, sessionId, ship]);

  if (!editor) return null;
  return (
    <div className="tiptap-editor">
      <div className="toolbar" role="toolbar" aria-label="Formatting">
        <button type="button" onClick={() => toggleMark("bold")} title="Bold (Ctrl+B)">
          B
        </button>
        <button type="button" onClick={() => toggleMark("italic")} title="Italic (Ctrl+I)">
          I
        </button>
        <button type="button" onClick={toggleLink} title="Link">
          &#128279;
        </button>
      </div>
      <EditorContent editor={editor} />
    </div>
  );
}