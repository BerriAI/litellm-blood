"""Sends the same requests through both gateways and fails on any difference.

The upstream here is a recording mock that recomputes the SigV4 signature independently, so a
request either gateway signs wrongly comes back as 403.
"""
import hashlib, hmac, http.client, json, os, struct, subprocess, sys, threading, time, urllib.request, urllib.error, zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import quote

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ACCESS, SECRET, REGION = "AKIDPARITY", "parity-secret", "us-east-1"
TOOL_REPLY = {"output": {"message": {"role": "assistant", "content": [{"text": "Checking."}, {"toolUse": {"toolUseId": "tu_1", "name": "get_weather", "input": {"city": "Paris"}}}]}}, "stopReason": "tool_use", "usage": {"inputTokens": 300, "outputTokens": 25, "cacheReadInputTokens": 1000, "cacheWriteInputTokens": 200}}
TEXT_REPLY = {"output": {"message": {"role": "assistant", "content": [{"text": "Hello \"there\"\n\u00e9"}]}}, "stopReason": "end_turn", "usage": {"inputTokens": 120, "outputTokens": 40}}
seen = []

def frame(kind, payload):
    headers = b"".join(bytes([len(n)]) + n.encode() + b"\x07" + struct.pack(">H", len(v)) + v.encode() for n, v in ((":event-type", kind), (":content-type", "application/json"), (":message-type", "event")))
    body = json.dumps(payload).encode()
    prelude = struct.pack(">II", 16 + len(headers) + len(body), len(headers))
    out = prelude + struct.pack(">I", zlib.crc32(prelude)) + headers + body
    return out + struct.pack(">I", zlib.crc32(out))

def stream_frames(tools):
    frames = [frame("messageStart", {"role": "assistant"})]
    frames += [frame("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": t}}) for t in ("Hello ", "\"there\"\n", "\u00e9")]
    frames.append(frame("contentBlockStop", {"contentBlockIndex": 0}))
    if tools:
        frames.append(frame("contentBlockStart", {"contentBlockIndex": 1, "start": {"toolUse": {"toolUseId": "tu_1", "name": "get_weather"}}}))
        frames += [frame("contentBlockDelta", {"contentBlockIndex": 1, "delta": {"toolUse": {"input": t}}}) for t in ('{"city": ', '"Paris"}')]
        frames.append(frame("contentBlockStop", {"contentBlockIndex": 1}))
    frames.append(frame("messageStop", {"stopReason": "tool_use" if tools else "end_turn"}))
    frames.append(frame("metadata", {"usage": {"inputTokens": 300, "outputTokens": 25, "cacheReadInputTokens": 1000, "cacheWriteInputTokens": 200}, "metrics": {"latencyMs": 5}}))
    return b"".join(frames)

def sign(key, msg):
    return hmac.new(key, msg.encode(), hashlib.sha256).digest()

def expected_signature(path, headers, body):
    amz_date = headers["x-amz-date"]
    payload_hash = hashlib.sha256(body).hexdigest()
    canonical_path = "/".join(quote(part, safe="-_.~") for part in path.split("/"))
    canonical = "\n".join(["POST", canonical_path, "", "content-type:application/json", "host:" + headers["host"], "x-amz-content-sha256:" + payload_hash, "x-amz-date:" + amz_date, "", "content-type;host;x-amz-content-sha256;x-amz-date", payload_hash])
    scope = f"{amz_date[:8]}/{REGION}/bedrock/aws4_request"
    to_sign = "\n".join(["AWS4-HMAC-SHA256", amz_date, scope, hashlib.sha256(canonical.encode()).hexdigest()])
    key = sign(sign(sign(sign(("AWS4" + SECRET).encode(), amz_date[:8]), REGION), "bedrock"), "aws4_request")
    return f"AWS4-HMAC-SHA256 Credential={ACCESS}/{scope}, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature={hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest()}"

class Mock(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        headers = {k.lower(): v for k, v in self.headers.items()}
        ok = headers.get("authorization") == expected_signature(self.path, headers, body) and headers.get("x-amz-content-sha256") == hashlib.sha256(body).hexdigest()
        parsed = json.loads(body)
        seen.append((self.path, parsed))
        reply = TOOL_REPLY if "toolConfig" in parsed else TEXT_REPLY
        status, out = (200, json.dumps(reply).encode()) if ok else (403, b'{"message":"bad signature"}')
        if any(m["content"] == [{"text": "fail upstream"}] for m in parsed["messages"]):
            status, out = 429, b'{"message":"throttled"}'
        if ok and status == 200 and self.path.endswith("/converse-stream"):
            return self.stream(parsed)
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)
    def stream(self, parsed):
        """Sends the frames in 7 byte pieces so every frame arrives split across reads."""
        data = stream_frames("toolConfig" in parsed)
        mode = parsed["messages"][0]["content"][0]["text"]
        if mode == "truncate upstream":
            data = data[:len(data) * 2 // 3]
        if mode == "corrupt upstream":
            data = data[:200] + bytes([data[200] ^ 1]) + data[201:]
        self.send_response(200)
        self.send_header("content-type", "application/vnd.amazon.eventstream")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()
        for i in range(0, len(data), 7):
            piece = data[i:i + 7]
            self.wfile.write(b"%x\r\n%s\r\n" % (len(piece), piece))
            self.wfile.flush()
            time.sleep(0.0005)
        if mode != "truncate upstream":
            self.wfile.write(b"0\r\n\r\n")
        self.close_connection = True
    def log_message(self, *a):
        pass

BIG = {"model": "claude-sonnet", "max_tokens": 512, "temperature": 0.5, "top_p": 0.9, "top_k": 40, "stop_sequences": ["END"],
       "system": [{"type": "text", "text": "You are terse.", "cache_control": {"type": "ephemeral"}}],
       "tools": [{"name": "get_weather", "description": "Weather by city", "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}, "cache_control": {"type": "ephemeral"}}],
       "tool_choice": {"type": "tool", "name": "get_weather"},
       "messages": [
           {"role": "user", "content": [{"type": "text", "text": "Weather in Paris? \u00e9\"\n"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGk="}}]},
           {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_0", "name": "get_weather", "input": {"city": "Paris"}}]},
           {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_0", "content": [{"type": "text", "text": "18C"}], "is_error": True}, {"type": "tool_result", "tool_use_id": "tu_9", "content": "plain"}]}]}
SIMPLE = {"model": "claude-sonnet", "max_tokens": 100, "system": "be brief", "messages": [{"role": "user", "content": "hi"}]}
CASES = [
    ("simple text", "bench-key", SIMPLE),
    ("bearer header", "Bearer bench-key", SIMPLE),
    ("tools, images, cache points", "bench-key", BIG),
    ("tool_choice any", "bench-key", {**BIG, "tool_choice": {"type": "any"}}),
    ("missing key", None, SIMPLE),
    ("unknown key", "nope", SIMPLE),
    ("blocked key", "blocked-key", SIMPLE),
    ("model not allowed for key", "bench-key", {**SIMPLE, "model": "claude-haiku"}),
    ("unknown model", "tiny-budget-key", {**SIMPLE, "model": "gpt-9"}),
    ("invalid JSON", "bench-key", b"{nope"),
    ("missing max_tokens", "bench-key", {"model": "claude-sonnet", "messages": []}),
    ("unsupported block", "bench-key", {**SIMPLE, "messages": [{"role": "user", "content": [{"type": "video"}]}]}),
    ("stream text", "bench-key", {**SIMPLE, "stream": True}),
    ("stream tools", "Bearer bench-key", {**BIG, "stream": True}),
    ("stream upstream 429", "bench-key", {**SIMPLE, "stream": True, "messages": [{"role": "user", "content": "fail upstream"}]}),
    ("stream truncated by upstream", "bench-key", {**SIMPLE, "stream": True, "messages": [{"role": "user", "content": "truncate upstream"}]}),
    ("stream with a corrupt frame", "bench-key", {**SIMPLE, "stream": True, "messages": [{"role": "user", "content": "corrupt upstream"}]}),
    ("stream blocked key", "blocked-key", {**SIMPLE, "stream": True}),
    ("upstream 429", "bench-key", {**SIMPLE, "messages": [{"role": "user", "content": "fail upstream"}]}),
    ("budget 1 of 3", "tiny-budget-key", SIMPLE),
    ("budget 2 of 3", "tiny-budget-key", SIMPLE),
    ("budget 3 of 3", "tiny-budget-key", SIMPLE),
    ("budget exceeded", "tiny-budget-key", SIMPLE),
]
EXPECTED = [200, 200, 200, 200, 401, 401, 403, 403, 404, 400, 400, 400, 200, 200, 429, 200, 200, 403, 429, 200, 200, 200, 400]

def sse_events(r):
    """The stream as (event name, data) pairs, ending in "cut short" when the gateway aborted it."""
    raw, complete = b"", True
    try:
        while piece := r.read(64):
            raw += piece
    except (http.client.HTTPException, OSError):
        complete = False
    events = []
    for block in raw.decode().split("\n\n"):
        if not block.endswith("}"):
            continue
        name, data = block.split("\n")
        data = json.loads(data.removeprefix("data: "))
        data.get("message", {}).pop("id", None)
        events.append([name.removeprefix("event: "), data])
    return {"events": events, "complete": complete}

def call(port, key, body):
    data = body if isinstance(body, bytes) else json.dumps(body).encode()
    headers = {"content-type": "application/json"}
    if key and key.startswith("Bearer "):
        headers["authorization"] = key
    elif key:
        headers["x-api-key"] = key
    try:
        with urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{port}/v1/messages", data=data, headers=headers)) as r:
            if r.headers.get("content-type") == "text/event-stream":
                return r.status, sse_events(r), None, None
            return r.status, json.loads(r.read()), r.headers.get("x-litellm-response-cost"), r.headers.get("x-litellm-key-spend")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read()), None, None

def run(name, binary, port, log):
    if os.path.exists(log):
        os.remove(log)
    env = {**os.environ, "PORT": str(port), "BEDROCK_BASE_URL": "http://127.0.0.1:9100", "AWS_ACCESS_KEY_ID": ACCESS, "AWS_SECRET_ACCESS_KEY": SECRET, "AWS_REGION": REGION, "GATEWAY_CONFIG": os.path.join(ROOT, "config.json"), "LOG_FILE": log}
    proc = subprocess.Popen([os.path.join(ROOT, "bin", binary)], env=env, stderr=subprocess.DEVNULL)
    time.sleep(1)
    seen.clear()
    results = []
    try:
        for _, key, body in CASES:
            status, out, cost, spend = call(port, key, body)
            out.pop("id", None)
            results.append((status, out, float(cost) if cost else None, round(float(spend), 9) if spend else None))
        time.sleep(0.5)
    finally:
        proc.terminate()
        proc.wait()
    logs = [json.loads(line) for line in open(log)]
    for entry in logs:
        for volatile in ("id", "startTime", "endTime"):
            assert entry.pop(volatile), f"{name}: log line lacks {volatile}"
    return results, list(seen), logs

def main():
    server = ThreadingHTTPServer(("127.0.0.1", 9100), Mock)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    blood = run("blood", "gateway-blood", 8180, "/tmp/parity-blood.jsonl")
    rust = run("rust", "gateway-rust", 8181, "/tmp/parity-rust.jsonl")
    failed = 0
    for i, (label, _, _) in enumerate(CASES):
        same = blood[0][i] == rust[0][i] and blood[0][i][0] == EXPECTED[i]
        failed += not same
        print(f"{'ok  ' if same else 'DIFF'} {blood[0][i][0]} {label}")
        if not same:
            print("  blood:", blood[0][i], "\n  rust: ", rust[0][i])
    for what, b, r in (("upstream requests", blood[1], rust[1]), ("log lines", blood[2], rust[2])):
        same = b == r and len(b) > 0
        failed += not same
        print(f"{'ok  ' if same else 'DIFF'} {len(b)} {what} identical")
        if not same:
            for x, y in zip(b, r):
                if x != y:
                    print("  blood:", json.dumps(x), "\n  rust: ", json.dumps(y))
    sys.exit(1 if failed else 0)

main()
