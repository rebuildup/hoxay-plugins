#!/usr/bin/env python3
"""Minimal herdr socket stub for TUI spike evidence.

Speaks the herdr-client JSON-lines protocol: one request per line
(`{"id","method","params"}`), one response per line
(`{"id","result":...}` or `{"id","error":{...}}`). `session.snapshot`
(and `agent.list`) are answered from a fixture document; every other
method gets an honest `unsupported` RPC error so plugins fail closed
rather than pretending.

Usage:
  python3 spikes/socket-stub.py <socket-path> [snapshot-json-file]

The snapshot fixture defaults to an empty session. Keep the socket
path inside the isolated XDG root, e.g.
$XDG_CONFIG_HOME/herdr/sessions/<name>/herdr.sock.
"""
import json
import os
import socket
import sys
import threading


def load_snapshot(path):
    if path and os.path.exists(path):
        with open(path) as f:
            doc = json.load(f)
        # Accept either a bare snapshot object or a {"snapshot": {...}}
        # result envelope.
        return doc.get("snapshot", doc)
    return {"session": {"name": "stub"}, "panes": [], "agents": []}


def result_for(method, params, snapshot):
    if method == "session.snapshot":
        return {"snapshot": snapshot}
    if method == "agent.list":
        agents = snapshot.get("agents", [])
        if isinstance(agents, dict):
            agents = [
                dict(v, pane_id=k) if isinstance(v, dict) else {"pane_id": k}
                for k, v in agents.items()
            ]
        return {"agents": agents}
    if method == "agent.get":
        target = (params or {}).get("target", "")
        agents = snapshot.get("agents", {})
        items = agents.items() if isinstance(agents, dict) else (
            (a.get("pane_id"), a) for a in agents if isinstance(a, dict)
        )
        for pane_id, agent in items:
            if pane_id == target or (
                isinstance(agent, dict)
                and agent.get("pane_id") == target
            ):
                body = dict(agent) if isinstance(agent, dict) else {}
                body.setdefault("pane_id", pane_id)
                return {"agent": body}
        return {"agent": None}
    if method in ("pane.read", "agent.read"):
        return {
            "read": {
                "text": "stub scrollback line 1\nstub scrollback line 2\n",
                "truncated": False,
            }
        }
    return None


def handle(conn, snapshot):
    buf = b""
    try:
        while True:
            data = conn.recv(65536)
            if not data:
                return
            buf += data
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                line = line.strip()
                if not line:
                    continue
                try:
                    req = json.loads(line)
                except ValueError:
                    continue
                rid = req.get("id")
                method = req.get("method", "")
                result = result_for(method, req.get("params"), snapshot)
                if result is None:
                    resp = {
                        "id": rid,
                        "error": {
                            "code": "unsupported",
                            "message": f"socket-stub: {method} not served",
                        },
                    }
                else:
                    resp = {"id": rid, "result": result}
                conn.sendall(json.dumps(resp).encode() + b"\n")
    except OSError:
        pass
    finally:
        conn.close()


def main():
    if len(sys.argv) < 2:
        sys.exit("usage: socket-stub.py <socket-path> [snapshot-json-file]")
    path = sys.argv[1]
    snapshot = load_snapshot(sys.argv[2] if len(sys.argv) > 2 else None)
    if os.path.exists(path):
        os.unlink(path)
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(path)
    srv.listen(16)
    print(f"socket-stub listening on {path}", flush=True)
    while True:
        conn, _ = srv.accept()
        threading.Thread(target=handle, args=(conn, snapshot), daemon=True).start()


if __name__ == "__main__":
    main()
