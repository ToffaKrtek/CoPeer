//! App shell (task 6): sidebar with session controls + peer list, main TipTap
//! editor. Bridges Tauri commands/events from task 5 to the editor adapter.

import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import "./editor/editor.css";
/** Task 6.3 honest split: the whole @tiptap/* + editor module is a separate chunk
 *  loaded only when a session is opened (editor mounts), so the app shell stays light. */
const TipTapEditor = lazy(() => import("./editor/TipTapEditor").then((m) => ({ default: m.TipTapEditor })));

interface SessionInfo {
  sessionId: string;
  title: string;
}

function sessionIdOf(s: SessionInfo): string {
  return s.sessionId;
}

export default function App() {
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [sessions, setSessions] = useState<SessionInfo[]>([]);
  const [joinInput, setJoinInput] = useState("");
  const [titleInput, setTitleInput] = useState("");
  const [peerId, setPeerId] = useState("");
  const [onlinePeers, setOnlinePeers] = useState<Map<string, boolean>>(new Map());
  const [remoteOp, setRemoteOp] = useState<{ session_id: string; op_json: string | null; text: string; author: string } | null>(null);
  // Structured ops this node authored and shipped: their echo on the bus must
  // NOT be re-applied to the editor (the edit is already visible). Matched by
  // the exact `op_json` string Rust forwards verbatim; author check is a backup.
  const pendingEchoes = useRef<Set<string>>(new Set());

  const refreshSessions = useCallback(async () => {
    try {
      const list = (await invoke<[string, string][]>("list_sessions")) ?? [];
      setSessions(list.map(([id, title]) => ({ sessionId: id, title })));
    } catch {
      // no backend yet — keep previous list
    }
  }, []);

  const createSession = useCallback(async () => {
    try {
      const res = await invoke<{ session_id: string }>("create_session", { title: titleInput || "Untitled" });
      setSessionId(res.session_id);
      setTitleInput("");
      void refreshSessions();
    } catch (e) {
      console.error("create_session", e);
    }
  }, [titleInput, refreshSessions]);

  const joinSession = useCallback(async () => {
    if (!joinInput) return;
    try {
      await invoke("join_session", { sessionId: joinInput });
      setSessionId(joinInput);
      setJoinInput("");
      void refreshSessions();
    } catch (e) {
      console.error("join_session", e);
    }
  }, [joinInput, refreshSessions]);

  const leaveSession = useCallback(async () => {
    if (!sessionId) return;
    try {
      await invoke("leave_session", { sessionId: sessionId });
      setSessionId(null);
    } catch (e) {
      console.error("leave_session", e);
    }
  }, [sessionId]);

  const deleteSession = useCallback(
    async (id: string) => {
      if (!window.confirm(`Delete session ${id} and its saved document?`)) return;
      try {
        await invoke("delete_session", { sessionId: id });
        if (sessionId === id) setSessionId(null);
      } catch (e) {
        console.error("delete_session", e);
      }
      void refreshSessions();
    },
    [sessionId, refreshSessions],
  );

  const shipOp = useCallback(
    (opJson: string) => {
      if (!sessionId) return;
      pendingEchoes.current.add(opJson);
      void invoke("apply_local_document_op", { sessionId, opJson });
    },
    [sessionId],
  );

  // Boot: greet peer id + subscribe events.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const id = await invoke<string>("get_peer_info");
        if (!cancelled) setPeerId(id);
      } catch {
        // backend offline
      }
      void refreshSessions();
    })();
    return () => {
      cancelled = true;
    };
  }, [refreshSessions]);

  useEffect(() => {
    const unsubs: Array<() => void> = [];
    void (async () => {
      unsubs.push(
        await listen("session-list-changed", () => void refreshSessions()),
        await listen<{ session_id: string; op_json?: string | null; text?: string; author?: string }>("remote-change", (ev) => {
          const payload = ev.payload as { session_id?: string; op_json?: string | null; text?: string; author?: string };
          if (payload.session_id !== sessionId) return; // not the active session
          const opJson = payload.op_json ?? null;
          if (opJson !== null && pendingEchoes.current.has(opJson)) {
            pendingEchoes.current.delete(opJson);
            return; // this node authored it — already visible in the editor
          }
          if (payload.author && payload.author === peerId) return; // local echo backup
          setRemoteOp({
            session_id: payload.session_id ?? sessionId ?? "",
            op_json: opJson,
            text: payload.text ?? "",
            author: payload.author ?? "",
          });
        }),
        await listen<{ session_id: string; peer_id: string }>("peer-joined", (ev) => {
          setOnlinePeers((prev) => new Map(prev).set(ev.payload.peer_id, true));
        }),
        await listen<{ session_id: string; peer_id: string }>("peer-left", (ev) => {
          setOnlinePeers((prev) => {
            const next = new Map(prev);
            next.set(ev.payload.peer_id, false);
            return next;
          });
        })
      );
    })();
    return () => {
      for (const u of unsubs) u();
    };
  }, [refreshSessions]);

  const activeTitle = sessions.find((s) => s.sessionId === sessionId)?.title;

  return (
    <main className="app-shell">
      <aside className="sidebar">
        <h2>CoPeer</h2>
        <p className="peer-info">{peerId || "no backend"}</p>

        <section className="panel">
          <h3>Sessions</h3>
          <div className="row">
            <input
              value={titleInput}
              placeholder="New session title"
              onChange={(e) => setTitleInput(e.currentTarget.value)}
            />
            <button type="button" onClick={createSession}>
              Create
            </button>
          </div>
          <div className="row">
            <input
              value={joinInput}
              placeholder="Session id to join"
              onChange={(e) => setJoinInput(e.currentTarget.value)}
            />
            <button type="button" onClick={joinSession}>
              Join
            </button>
          </div>
          <ul className="session-list">
            {sessions.map((s) => (
              <li key={sessionIdOf(s)} className={s.sessionId === sessionId ? "active" : ""}>
                <button type="button" onClick={() => setSessionId(s.sessionId)}>
                  {s.title || s.sessionId}
                </button>
                {s.sessionId === sessionId ? (
                  <button type="button" className="danger" onClick={leaveSession}>
                    Leave
                  </button>
                ) : null}
                <button
                  type="button"
                  className="danger"
                  onClick={() => deleteSession(s.sessionId)}
                  title="Delete session and its saved document"
                >
                  Delete
                </button>
              </li>
            ))}
          </ul>
        </section>

        <section className="panel">
          <h3>Peers</h3>
          <ul className="peer-list">
            {Array.from(onlinePeers.entries()).map(([id, online]) => (
              <li key={id}>
                <span className={`dot ${online ? "online" : "offline"}`} aria-hidden="true" />
                <span className="mono">{id}</span>
                <span className="status">{online ? "online" : "offline"}</span>
              </li>
            ))}
            {onlinePeers.size === 0 ? <li className="empty">no peers seen yet</li> : null}
          </ul>
        </section>
      </aside>

      <section className="editor-pane">
        {sessionId ? (
          <>
            <header className="editor-header">
              <h3 className="editor-title">{activeTitle || sessionId}</h3>
              <span className="editor-subtitle mono">{sessionId}</span>
            </header>
            <Suspense fallback={<p className="empty">Loading editor…</p>}>
              <TipTapEditor sessionId={sessionId} remoteOp={remoteOp} onOp={shipOp} />
            </Suspense>
          </>
        ) : (
          <p className="empty">Create or join a session to start editing.</p>
        )}
      </section>
    </main>
  );
}