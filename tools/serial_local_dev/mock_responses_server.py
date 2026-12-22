#!/usr/bin/env python3
"""mock_responses_server.py - localhost-only mock of the Responses API this fork speaks.

Serves just enough of `POST <base_url>/responses` (streaming SSE) for the VS Code
panel to complete a turn, plus scripted N-parallel `spawn_agent` calls, and logs
every request to JSONL so request boundaries and peak concurrency are provable
afterwards (see verify_backend.ps1).

Wire contract verified against THIS fork (not against OpenAI docs):
  * Request: POST /responses relative to the provider base_url, Accept:
    text/event-stream  -- codex-api/src/endpoint/responses.rs:180-190.
  * Request body is plain JSON for a custom provider: zstd request compression is
    only used for the built-in openai provider with a codex-backend token
    -- core/src/client.rs:2269-2278. gzip/zstd is still tolerated here anyway.
  * The client's SSE layer forwards only `data:` frames and the parser dispatches
    on the JSON `type` field, so `event:` names are cosmetic
    -- codex-client/src/sse.rs:22-27, codex-api/src/common.rs:200 (ResponseEvent).
  * A stream must end with `response.completed`, otherwise the client reports
    "stream closed before response.completed" -- core/src/client.rs:3561-3563.
  * Tool call output item shape (function_call + optional namespace)
    -- core/tests/common/responses.rs:1094-1110 (ev_function_call_with_namespace).
  * Native spawn tool namespace/name: V1 = ("multi_agent_v1", "spawn_agent")
    -- core/src/tools/handlers/multi_agents_spec.rs:14 and
    core/src/tools/handlers/multi_agents/spawn.rs:34; V2 namespace default is
    "collaboration" -- core/src/tools/spec_plan.rs:1051-1075. V1 args are
    {message|items, agent_type?, ...} -- core/src/tools/handlers/multi_agents/spawn.rs:245-254;
    V2 args require {message, task_name}
    -- core/src/tools/handlers/multi_agents_v2/spawn.rs:211-222.
  * The repo's own mock (core/tests/common/responses.rs:864-877) formats frames the
    same way; this file mirrors that shape.

Usage:
  python mock_responses_server.py --port 55599 --log logs/mock.jsonl \
      --mode auto --tools-on-request 1 --tool-calls 3 --multi-agent v1
  python mock_responses_server.py --self-test      # starts, self-requests, prints log
  curl.exe -N -sS -X POST http://127.0.0.1:55599/v1/responses \
       -H "content-type: application/json" --data-binary @body.json

Nothing here leaves 127.0.0.1, no credentials are read or logged, and the only
non-/responses paths served are /health and /shutdown.

The JSONL log is truncated when a server starts (one mock run = one log) so
successive runs do not stack; verify_backend.ps1 additionally bounds its sweep
at the staging timestamp. Only POST .../responses is counted as an active
generation; /health and rejected POSTs are logged but never enter/leave a
generation, and every generation's try/finally writes exactly one stream_end.
"""

from __future__ import annotations

import argparse
import gzip
import io
import json
import os
import sys
import threading
import time
import urllib.request
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from datetime import datetime, timezone

REDACTED_HEADERS = {"authorization", "proxy-authorization", "cookie", "x-api-key", "openai-authorization"}


def utc_now() -> tuple[str, float]:
    now = time.time()
    return datetime.fromtimestamp(now, timezone.utc).isoformat(timespec="milliseconds"), now


class Logger:
    """JSONL log, truncated at server start (one run = one log). One line per phase,
    monotonic `id` per request. `active`/`peak` count /responses generations only."""

    def __init__(self, path: str) -> None:
        self._fh = open(path, "w", encoding="utf-8", newline="\n") if path else None
        self._lock = threading.Lock()
        self.next_id = 0
        self.responses_seen = 0
        self.active = 0
        self.peak = 0

    def next_request_id(self) -> int:
        with self._lock:
            self.next_id += 1
            return self.next_id

    def next_response_seq(self) -> int:
        """Counts only /v1/responses calls, so scenario selection is not shifted by
        health checks or rejected paths."""
        with self._lock:
            self.responses_seen += 1
            return self.responses_seen

    def enter(self) -> int:
        with self._lock:
            self.active += 1
            self.peak = max(self.peak, self.active)
            return self.active

    def leave(self) -> int:
        with self._lock:
            self.active -= 1
            return self.active

    def write(self, record: dict) -> None:
        record.setdefault("peak_concurrent_requests", self.peak)
        line = json.dumps(record, ensure_ascii=False, separators=(",", ":"))
        with self._lock:
            if self._fh:
                self._fh.write(line + "\n")
                self._fh.flush()
        if not self._fh:
            print(line, flush=True)


def summarize_body(raw: bytes, encoding: str | None) -> dict:
    """Parse the request body defensively; the mock must never crash on an odd body."""
    out: dict = {"request_bytes": len(raw)}
    body = raw
    try:
        if (encoding or "").lower() in ("gzip", "x-gzip"):
            body = gzip.decompress(raw)
        elif (encoding or "").lower() == "deflate":
            body = zlib.decompress(raw)
    except Exception as exc:  # noqa: BLE001 - logging helper, report and move on
        out["body_decode_error"] = f"content-encoding {encoding}: {exc}"
        return out
    try:
        data = json.loads(body.decode("utf-8"))
    except Exception as exc:  # noqa: BLE001
        out["body_parse_error"] = str(exc)
        return out
    if not isinstance(data, dict):
        out["body_shape"] = type(data).__name__
        return out
    items = data.get("input") if isinstance(data.get("input"), list) else []
    types: dict[str, int] = {}
    for item in items:
        key = str(item.get("type")) if isinstance(item, dict) else type(item).__name__
        types[key] = types.get(key, 0) + 1
    tools: list[str] = []
    for tool in data.get("tools") or []:
        if not isinstance(tool, dict):
            continue
        name = str(tool.get("name"))
        if tool.get("type") == "namespace":
            children = [str(child.get("name")) for child in tool.get("tools") or [] if isinstance(child, dict)]
            tools.append(f"{name}[{','.join(children)}]")
        else:
            tools.append(name)
    out.update(
        {
            "model": data.get("model"),
            "store": data.get("store"),
            "parallel_tool_calls": data.get("parallel_tool_calls"),
            "stream": data.get("stream"),
            "previous_response_id": data.get("previous_response_id"),
            "input_item_count": len(items),
            "input_item_types": types,
            # tool_names is the mechanical way to learn which multi-agent surface
            # the session really exposed (multi_agent_v1[...] vs collaboration[...]).
            "tool_names": tools,
            "instruction_chars": len(str(data.get("instructions") or "")),
        }
    )
    # Record the calls already in the conversation so parent/child turns can be matched.
    calls = [
        f"{item.get('namespace', '')}:{item.get('name')}#{item.get('call_id')}"
        for item in items
        if isinstance(item, dict) and item.get("type") == "function_call"
    ]
    if calls:
        out["prior_function_calls"] = calls
    return out


def frame(event: dict) -> bytes:
    """Match the frame format the fork's own mock emits (responses.rs:864-877)."""
    kind = event.get("type", "message")
    if len(event) == 1:
        return f"event: {kind}\n\n".encode("utf-8")
    return f"event: {kind}\ndata: {json.dumps(event, ensure_ascii=False, separators=(',', ':'))}\n\n".encode("utf-8")


def function_call_item(index: int, cfg: argparse.Namespace) -> dict:
    if cfg.multi_agent == "v2":
        namespace, args = "collaboration", {"message": cfg.worker_prompt, "task_name": f"serialw{index}"}
    else:
        namespace, args = "multi_agent_v1", {"message": cfg.worker_prompt}
    if cfg.namespace:
        namespace = cfg.namespace
    if cfg.tool_args:
        args = json.loads(cfg.tool_args)
    return {
        "type": "function_call",
        "call_id": f"call_{cfg.tool_name}_{index}",
        "namespace": namespace,
        "name": cfg.tool_name,
        "arguments": json.dumps(args, ensure_ascii=False),
    }


def build_events(request_id: int, cfg: argparse.Namespace, scenario: str) -> list[dict]:
    response_id = f"resp-serial-{request_id}"
    events: list[dict] = [{"type": "response.created", "response": {"id": response_id}}]
    if scenario == "tools":
        for index in range(1, cfg.tool_calls + 1):
            item = function_call_item(index, cfg)
            events.append({"type": "response.output_item.added", "item": item})
            events.append({"type": "response.output_item.done", "item": item})
    elif scenario == "silent":
        pass
    else:
        text = f"{cfg.reply} (mock request #{request_id})"
        item = {
            "type": "message",
            "role": "assistant",
            "id": f"msg-serial-{request_id}",
            # phase=final_answer is what the fork's own fixtures use for the answer
            # shown to the user -- core/tests/common/responses.rs:87-95 and
            # core/tests/suite/agent_execution.rs (answer["item"]["phase"]).
            "phase": "final_answer",
            "content": [{"type": "output_text", "text": text}],
        }
        events.append({"type": "response.output_item.added", "item": item})
        events.append({"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0, "text": text})
        events.append({"type": "response.output_item.done", "item": item})
    events.append(
        {
            "type": "response.completed",
            "response": {
                "id": response_id,
                "usage": {
                    "input_tokens": 0,
                    "input_tokens_details": None,
                    "output_tokens": 0,
                    "output_tokens_details": None,
                    "total_tokens": 0,
                },
            },
        }
    )
    return events


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "serial-local-dev-mock/1"

    # --- plumbing -----------------------------------------------------------
    def log_message(self, fmt: str, *args: object) -> None:  # silence BaseHTTPRequestHandler
        return

    def _read_body(self) -> bytes:
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except (TypeError, ValueError):
            return b""
        if length <= 0:
            return b""
        parts: list[bytes] = []
        remaining = length
        while remaining > 0:
            chunk = self.rfile.read(remaining)
            if not chunk:  # EOF / client closed mid-body: stop instead of spinning forever
                break
            parts.append(chunk)
            remaining -= len(chunk)
        return b"".join(parts)

    def _log_headers(self) -> dict:
        out: dict[str, object] = {}
        for key, value in self.headers.items():
            lowered = key.lower()
            if lowered in REDACTED_HEADERS:
                out[lowered] = f"<redacted {len(value)} chars>"
            else:
                out[lowered] = value
        return out

    def _schedule_shutdown(self) -> None:
        self.server.stop_event.set()
        threading.Timer(0.2, self.server.shutdown).start()

    def _text(self, status: int, payload: str) -> None:
        raw = payload.encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)
        self.close_connection = True

    # --- scenario selection -------------------------------------------------
    def _scenario(self, request_id: int) -> str:
        cfg: argparse.Namespace = self.server.cfg
        if cfg.mode == "text":
            return "text"
        if cfg.mode == "tools":
            return "tools"
        if cfg.mode == "silent":
            return "silent"
        # auto: the `--tools-on-request`th request emits the parallel tool batch and
        # every later one answers with text, so child threads finish instead of
        # recursing into more spawns.
        return "tools" if request_id == cfg.tools_on_request else "text"

    # --- verbs --------------------------------------------------------------
    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        log: Logger = self.server.log
        request_id = log.next_request_id()
        log.write(
            {
                "id": request_id,
                "t": utc_now()[0],
                "ts": utc_now()[1],
                "phase": "request",
                "method": "GET",
                "path": self.path,
                "headers": self._log_headers(),
            }
        )
        if self.path.rstrip("/") in ("/health", "/v1/health"):
            self._text(200, json.dumps({"ok": True, "pid": os.getpid(), "requests": log.next_id, "active": log.active, "peak": log.peak}))
        elif self.path.rstrip("/") in ("/shutdown", "/v1/shutdown"):
            self._text(200, json.dumps({"shutting_down": True}))
            self._schedule_shutdown()
        else:
            self._text(404, json.dumps({"error": "unsupported path", "path": self.path}))

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        log: Logger = self.server.log
        cfg: argparse.Namespace = self.server.cfg
        request_id = log.next_request_id()
        started_iso, started = utc_now()
        raw = self._read_body()
        is_responses = self.path.rstrip("/").endswith("/responses")
        seq = log.next_response_seq() if is_responses else None
        # Only generation requests are counted and balanced; /health, /shutdown and
        # rejected POSTs never enter, so they cannot leak or inflate the peak.
        active = log.enter() if is_responses else None
        error: str | None = None
        scenario: str | None = None
        sent = 0
        try:
            record = {
                "id": request_id,
                "t": started_iso,
                "ts": started,
                "phase": "request",
                "method": "POST",
                "path": self.path,
                "headers": self._log_headers(),
            }
            if active is not None:
                record["active_requests"] = active
            if seq is not None:
                record["response_seq"] = seq
            record.update(summarize_body(raw, self.headers.get("Content-Encoding")))
            log.write(record)

            if not is_responses:
                if self.path.rstrip("/").endswith("/shutdown"):
                    self._text(200, json.dumps({"shutting_down": True}))
                    self._schedule_shutdown()
                else:
                    self._text(403, json.dumps({"error": "only /v1/responses is served", "path": self.path}))
                return

            scenario = self._scenario(seq)
            events = build_events(seq, cfg, scenario)
            # Headers are sent inside the try so a disconnect anywhere still reaches
            # the single finally and balances enter/leave.
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("X-Accel-Buffering", "no")
            self.send_header("Connection", "close")
            self.end_headers()
            for index, event in enumerate(events):
                self.wfile.write(frame(event))
                self.wfile.flush()
                sent += 1
                # Hold the stream open exactly once, mid-flight, so two overlapping
                # generations are observable as an interval overlap in the JSONL.
                if index == 0 and cfg.hold_seconds > 0:
                    time.sleep(cfg.hold_seconds)
        except OSError as exc:  # BrokenPipe/ConnectionReset/Aborted on disconnect, etc.
            error = f"connection failed: {exc}"
        finally:
            if is_responses:
                ended_iso, ended = utc_now()
                log.write(
                    {
                        "id": request_id,
                        "t": ended_iso,
                        "ts": ended,
                        "phase": "stream_end",
                        "response_seq": seq,
                        "scenario": scenario,
                        "events_sent": sent,
                        "duration_ms": round((ended - started) * 1000, 1),
                        "active_requests": log.leave(),
                        "error": error,
                    }
                )
            self.close_connection = True


def serve(cfg: argparse.Namespace) -> tuple[ThreadingHTTPServer, threading.Thread, Logger]:
    log = Logger(cfg.log)
    httpd = ThreadingHTTPServer((cfg.host, cfg.port), Handler)
    httpd.cfg = cfg
    httpd.log = log
    # /shutdown stops serve_forever; this event is what lets the main thread return.
    httpd.stop_event = threading.Event()
    thread = threading.Thread(target=httpd.serve_forever, name="mock-http", daemon=True)
    thread.start()
    return httpd, thread, log


# --- self test --------------------------------------------------------------
def _post(port: int, body: dict, marker: str) -> tuple[int, str]:
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/responses",
        data=json.dumps({"model": "gpt-serial-test", "input": [{"type": "message", "role": "user", "content": "hi"}], "tools": [{"type": "namespace", "name": "multi_agent_v1", "tools": [{"name": "spawn_agent"}]}]}).encode("utf-8"),
        headers={"content-type": "application/json", "accept": "text/event-stream", "x-serial-dev-marker": marker},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=15) as response:
            return response.status, response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", "replace")


def self_test() -> int:
    import tempfile
    import os

    log_path = os.path.join(tempfile.mkdtemp(prefix="serial-mock-selftest-"), "mock.jsonl")
    cfg = argparse.Namespace(
        host="127.0.0.1", port=0, log=log_path, mode="auto", tools_on_request=1, tool_calls=3,
        multi_agent="v1", namespace="", tool_name="spawn_agent", tool_args="",
        reply="serial-local-dev self test", worker_prompt="report the marker file contents",
        hold_seconds=0.2,
    )
    httpd, _thread, log = serve(cfg)
    port = httpd.server_address[1]
    print(f"[self-test] mock listening on http://127.0.0.1:{port}/v1  log={log_path}")
    failures: list[str] = []
    try:
        for label in ("tools", "text"):
            status, body = _post(port, {}, "self-test-marker")
            print(f"[self-test] POST /v1/responses -> HTTP {status}")
            print("\n".join("            " + line for line in body.splitlines()[:6]))
            if status != 200:
                failures.append(f"{label}: HTTP {status}")
            call_ids = {part for part in body.split('"') if part.startswith("call_spawn_agent_")}
            if label == "tools" and len(call_ids) != cfg.tool_calls:
                failures.append(f"tools: expected {cfg.tool_calls} distinct call ids, got {sorted(call_ids)}")
            if label == "text" and "serial-local-dev self test" not in body:
                failures.append("text: expected reply text missing")
        # Two streams held open at once must show up as an overlap in the JSONL, which
        # is the same measurement verify_backend.ps1 reads back for real generations.
        cfg.hold_seconds = 1.0
        pair = [threading.Thread(target=_post, args=(port, {}, "parallel")) for _ in range(2)]
        for thread in pair:
            thread.start()
        for thread in pair:
            thread.join()
        if log.peak < 2:
            failures.append(f"parallel probe: peak concurrency stayed at {log.peak}")
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/nope", timeout=5) as probe:
            failures.append(f"GET /nope unexpectedly returned {probe.status}")
    except urllib.error.HTTPError as exc:
        if exc.code != 404:
            failures.append(f"GET /nope returned {exc.code}, expected 404")
    # A rejected POST is not a generation: it must neither raise the peak nor leak active.
    reject = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/nope", data=b"{}",
        headers={"content-type": "application/json"}, method="POST")
    try:
        with urllib.request.urlopen(reject, timeout=5):
            failures.append("POST /v1/nope unexpectedly succeeded")
    except urllib.error.HTTPError as exc:
        if exc.code != 403:
            failures.append(f"POST /v1/nope returned {exc.code}, expected 403")
    if log.peak != 2 or log.active != 0:
        failures.append(f"rejected POST changed counters: peak={log.peak} (want 2) active={log.active} (want 0)")
    httpd.shutdown()
    print("[self-test] logged JSONL:")
    with open(log_path, encoding="utf-8") as fh:
        for line in fh:
            print("            " + line.rstrip())
    if failures:
        print("[self-test] FAIL: " + "; ".join(failures))
        return 1
    responses_requests = sum(1 for line in open(log_path, encoding="utf-8") if '"phase":"request"' in line and "/v1/responses" in line)
    print(f"[self-test] OK: {responses_requests} /v1/responses requests + 1 rejected GET + 1 rejected POST logged, peak concurrency {log.peak}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0], formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--host", default="127.0.0.1", help="bind address; keep it on loopback")
    parser.add_argument("--port", type=int, default=55599)
    parser.add_argument("--log", default="logs/mock.jsonl", help="JSONL request log ('-' = stdout)")
    parser.add_argument("--mode", choices=("auto", "text", "tools", "silent"), default="auto",
                        help="auto = tools on request --tools-on-request, text afterwards")
    parser.add_argument("--tools-on-request", dest="tools_on_request", type=int, default=1)
    parser.add_argument("--tool-calls", dest="tool_calls", type=int, default=3, help="N parallel tool calls to script")
    parser.add_argument("--multi-agent", dest="multi_agent", choices=("v1", "v2"), default="v1",
                        help="v1 -> namespace multi_agent_v1; v2 -> namespace collaboration + task_name")
    parser.add_argument("--namespace", default="", help="override the tool namespace outright")
    parser.add_argument("--tool-name", dest="tool_name", default="spawn_agent")
    parser.add_argument("--tool-args", dest="tool_args", default="", help="JSON object used as the call arguments")
    parser.add_argument("--reply", default="serial-local-dev mock reply")
    parser.add_argument("--worker-prompt", dest="worker_prompt", default="read the marker file and report its contents")
    parser.add_argument("--hold-seconds", dest="hold_seconds", type=float, default=0.75,
                        help="keeps each stream open so overlap (peak concurrency) is measurable")
    parser.add_argument("--self-test", action="store_true", help="start, self-request, print the JSONL, exit")
    args = parser.parse_args()

    if args.self_test:
        return self_test()
    if args.log == "-":
        args.log = ""
    httpd, _thread, log = serve(args)
    host, port = httpd.server_address[0], httpd.server_address[1]
    print(f"mock Responses API on http://{host}:{port}/v1  (log: {args.log or 'stdout'})")
    print(f"scenario: mode={args.mode} tools_on_request={args.tools_on_request} tool_calls={args.tool_calls} multi_agent={args.multi_agent}")
    print(f"stop with: curl.exe -sS http://127.0.0.1:{port}/shutdown")
    try:
        while not httpd.stop_event.wait(3600):
            pass
    except KeyboardInterrupt:
        print("\ninterrupted; shutting down")
    print(f"requests={log.next_id} responses={log.responses_seen} peak={log.peak}")
    httpd.shutdown()
    return 0


if __name__ == "__main__":
    sys.exit(main())
