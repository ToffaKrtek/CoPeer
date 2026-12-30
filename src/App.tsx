//! App shell (task 6): sidebar with session controls + peer list, main TipTap
//! editor. Bridges Tauri commands/events from task 5 to the editor adapter.

import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import "./editor/editor.css";
import { TipTapEditor } from "./editor/TipTapEditor";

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
  const [remoteText, setRemoteText] = useState<string | null>(null);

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

  const shipOp = useCallback((opJson: string) => {
    if (!sessionId) return;
    void invoke("apply_local_document_op", { sessionId, opJson });
  }, [sessionId]);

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
        await listen<{ session_id: string; text: string; author: string }>("remote-change", (ev) => {
          const text: string | undefined = (ev.payload as { text?: string }).text;
          if (text !== undefined) setRemoteText(text);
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

      <section className="editor-pane">{sessionId ? <TipTapEditor sessionId={sessionId} remoteText={remoteText} onOp={shipOp} /> : <p className="empty">Create or join a session to start editing.</p>}</section>
    </main>
  );
}