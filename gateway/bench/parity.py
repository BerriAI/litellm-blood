#!/usr/bin/env python3
"""Sends the same requests to both gateways and fails on any difference.

Starts bin/mock-provider and both gateways itself. Compares status, the response headers the
gateway is responsible for, and the body (as JSON when it parses, else as bytes).
"""
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
MOCK, BLOOD, RUST = 9100, 4101, 4102
MASTER = "sk-bench-master"
HEADERS = ["content-type", "request-id", "x-request-id", "mcp-session-id", "mcp-protocol-version"]


def env(port):
    e = dict(os.environ)
    e.update(
        PORT=str(port),
        GATEWAY_CONFIG=os.path.join(ROOT, "gateway", "config.yaml"),
        ANTHROPIC_UPSTREAM_KEY="ant-up",
        OPENAI_UPSTREAM_KEY="oai-up",
        PROVIDER_BASE_URL=f"http://127.0.0.1:{MOCK}",
        MCP_UPSTREAM_URL=f"http://127.0.0.1:{MOCK}/mcp",
        STREAM_CHUNKS="5",
        REACTORS="1",
    )
    return e


def call(port, method, path, headers=None, body=None):
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            status, got, raw = r.status, r.headers, r.read()
    except urllib.error.HTTPError as e:
        status, got, raw = e.code, e.headers, e.read()
    kept = {h: got.get(h) for h in HEADERS if got.get(h) is not None}
    if "content-type" in kept:
        kept["content-type"] = kept["content-type"].split(";")[0].strip().lower()
    try:
        parsed = json.loads(raw)
    except ValueError:
        parsed = raw.decode("utf-8", "replace")
    return status, kept, parsed


def scrub(value):
    """Blanks the fields that are random or time based in both gateways."""
    if isinstance(value, dict):
        out = {}
        for k, v in value.items():
            if k in ("id", "key") and isinstance(v, str) and (v.startswith("key_") or v.startswith("sk-")):
                out[k] = f"<{k}:{len(v)}>"
            elif k in ("created_at", "last_used_at") and isinstance(v, int):
                out[k] = "<ts>"
            elif k == "headers" and isinstance(v, dict):
                out[k] = {h: x for h, x in v.items() if h not in ("accept", "accept-encoding", "user-agent", "host", "content-length", "connection")}
            elif k == "message" and isinstance(v, str) and v.startswith("invalid request json: "):
                # The parser's own wording follows the prefix and differs by JSON library.
                out[k] = "invalid request json: <detail>"
            else:
                out[k] = scrub(v)
        return out
    if isinstance(value, list):
        return [scrub(v) for v in value]
    return value


def cases():
    auth = {"x-api-key": MASTER}
    bearer = {"authorization": f"Bearer {MASTER}"}
    j = {"content-type": "application/json"}
    msg = {"model": "claude-sonnet", "max_tokens": 64, "echo": True, "messages": [{"role": "user", "content": "hi"}]}
    resp = {"model": "gpt-5", "echo": True, "input": "hi"}
    yield "health", "GET", "/health", {}, None
    yield "messages unary", "POST", "/v1/messages", {**auth, **j}, msg
    yield "messages bearer", "POST", "/v1/messages", {**bearer, **j}, msg
    yield "messages version+beta", "POST", "/v1/messages", {**auth, **j, "anthropic-version": "2024-01-01", "anthropic-beta": "tools-1"}, msg
    yield "messages stream", "POST", "/v1/messages", {**auth, **j}, {**msg, "echo": False, "stream": True}
    yield "messages wildcard", "POST", "/v1/messages", {**auth, **j}, {**msg, "model": "anthropic/claude-opus-4"}
    yield "messages unknown model", "POST", "/v1/messages", {**auth, **j}, {**msg, "model": "nope"}
    yield "messages missing model", "POST", "/v1/messages", {**auth, **j}, {"messages": []}
    yield "messages bad json", "POST", "/v1/messages", {**auth, **j}, b"{not json"
    yield "messages no key", "POST", "/v1/messages", j, msg
    yield "messages wrong key", "POST", "/v1/messages", {"x-api-key": "sk-wrong", **j}, msg
    yield "messages upstream 529", "POST", "/v1/messages", {**auth, **j}, {**msg, "model": "fail-529"}
    yield "responses unary", "POST", "/v1/responses", {**bearer, **j, "originator": "codex_cli", "session-id": "s1", "x-codex-window-id": "w1", "x-not-forwarded": "x"}, resp
    yield "responses stream", "POST", "/v1/responses", {**bearer, **j}, {**resp, "echo": False, "stream": True}
    yield "responses no key", "POST", "/v1/responses", j, resp
    yield "models", "GET", "/v1/models", auth, None
    yield "models no key", "GET", "/v1/models", {}, None
    yield "capabilities", "GET", "/api/capabilities", auth, None
    yield "keys empty", "GET", "/api/keys", auth, None
    yield "keys delete missing", "DELETE", "/api/keys/key_missing", auth, None
    yield "mcp by query", "POST", "/mcp?server=tools", {**bearer, **j, "x-trace-id": "t1", "mcp-session-id": "abc", "x-litellm-secret": "no"}, {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
    yield "mcp by header", "POST", "/mcp", {**bearer, **j, "x-litellm-mcp-server": "plain"}, {"jsonrpc": "2.0", "id": 2, "method": "ping"}
    yield "mcp by path", "POST", "/mcp/tools", {**bearer, **j}, {"jsonrpc": "2.0", "id": 3, "method": "ping"}
    yield "mcp get", "GET", "/mcp/plain", bearer, None
    yield "mcp delete", "DELETE", "/mcp/plain", bearer, None
    yield "mcp no selection", "POST", "/mcp", {**bearer, **j}, {"jsonrpc": "2.0", "id": 4}
    yield "mcp unknown server", "POST", "/mcp/nope", {**bearer, **j}, {"jsonrpc": "2.0", "id": 5}
    yield "mcp no key", "POST", "/mcp/tools", j, {"jsonrpc": "2.0", "id": 6}


def key_flow(port):
    """Create, use, list and delete a gateway key. Returns the scrubbed transcript."""
    auth = {"x-api-key": MASTER, "content-type": "application/json"}
    out = []
    s, h, created = call(port, "POST", "/api/keys", auth, {"label": "  ci  "})
    out.append(("create", s, h, scrub(created)))
    s2, h2, unlabeled = call(port, "POST", "/api/keys", auth, {})
    out.append(("create unlabeled", s2, h2, scrub(unlabeled)))
    key = created.get("key", "") if isinstance(created, dict) else ""
    msg = {"model": "claude-sonnet", "max_tokens": 8, "messages": []}
    out.append(("use on messages",) + tuple(scrub(x) for x in call(port, "POST", "/v1/messages", {"x-api-key": key, "content-type": "application/json"}, msg)))
    out.append(("use on responses",) + tuple(scrub(x) for x in call(port, "POST", "/v1/responses", {"authorization": f"Bearer {key}", "content-type": "application/json"}, {"model": "gpt-5"})))
    s, h, listed = call(port, "GET", "/api/keys", auth)
    labels = sorted(str(k.get("label")) + ":" + str(k.get("last_used_at") is not None) + ":" + str("key" in k) for k in listed.get("keys", []))
    out.append(("list", s, h, labels))
    out.append(("delete",) + call(port, "DELETE", f"/api/keys/{created.get('id')}", auth))
    out.append(("delete again",) + call(port, "DELETE", f"/api/keys/{created.get('id')}", auth))
    out.append(("deleted key rejected",) + call(port, "POST", "/v1/messages", {"x-api-key": key, "content-type": "application/json"}, msg))
    return out


def wait(port):
    for _ in range(100):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=1).read()
            return
        except Exception:
            time.sleep(0.1)
    raise SystemExit(f"port {port} did not come up")


def main():
    procs = [
        subprocess.Popen([os.path.join(ROOT, "bin", "mock-provider")], env=env(MOCK), stderr=subprocess.DEVNULL),
        subprocess.Popen([os.path.join(ROOT, "bin", "lite-blood")], env=env(BLOOD), stderr=subprocess.DEVNULL),
        subprocess.Popen([os.path.join(ROOT, "bin", "lite-rust")], env=env(RUST), stderr=subprocess.DEVNULL),
    ]
    failed = 0
    total = 0
    try:
        for port in (MOCK, BLOOD, RUST):
            wait(port)
        for name, method, path, headers, body in cases():
            total += 1
            b = tuple(scrub(x) for x in call(BLOOD, method, path, headers, body))
            r = tuple(scrub(x) for x in call(RUST, method, path, headers, body))
            if b != r:
                failed += 1
                print(f"DIFF {name}\n  blood: {b}\n  rust:  {r}")
            elif "-v" in sys.argv:
                print(f"same {name}: {b[0]} {b[1]}")
        for b, r in zip(key_flow(BLOOD), key_flow(RUST)):
            total += 1
            if b != r:
                failed += 1
                print(f"DIFF keys/{b[0]}\n  blood: {b}\n  rust:  {r}")
            elif "-v" in sys.argv:
                print(f"same keys/{b[0]}: {b[1]}")
    finally:
        for p in procs:
            p.terminate()
    print(f"parity: {total - failed}/{total} identical")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
