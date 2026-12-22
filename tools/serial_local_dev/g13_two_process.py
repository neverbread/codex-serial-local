"""G13 harness: N app-server processes against ONE local endpoint.

Answers one question with a number: does the one-generation gate in
`codex-rs/core/src/serial_generation.rs` hold ACROSS processes?

It runs N separate `codex-app-server` OS processes, all pointed at the same mock
Responses endpoint (one host, one port), drives a turn in each, and reports the
peak number of generations that endpoint had open at once. Each process tags its
requests with a distinct header, so the peak is also split per process.

    python -I g13_two_process.py --procs 2 --mode text --hold 8
    python -I g13_two_process.py --procs 2 --mode auto --tool-calls 3 --hold 5
    python -I g13_two_process.py --procs 2 --mode auto --tool-calls 3 --hold 5 \
        --home <scratch>/codex-home-native          # native control

The mock counts concurrency itself; this script re-derives it independently by an
interval sweep over the JSONL, so the number does not depend on the mock's own
counter. At the first instant the mock reports two generations open, the script
records for every process: its PID, `tasklist` proof the PID is alive, and its
ESTABLISHED TCP peers, which is the process topology the gate demands.

Exit status: 0 if the measured peak is 1 (cross-process gate holds), 1 if it is
greater than 1, 2 on a harness/setup failure or a vacuous measurement (no traffic,
too few generations for the process count, or a stream that never ended).

    python -I g13_two_process.py --self-test    # asserts the analyzer + verdict on synthetic JSONL
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import subprocess
import sys
import threading
import time
import urllib.request
from datetime import datetime

TOOL_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(TOOL_DIR))
DEFAULT_BIN = os.path.join(REPO_ROOT, "codex-rs", "target", "debug", "codex-app-server.exe")
MOCK = os.path.join(TOOL_DIR, "mock_responses_server.py")

CONFIG_TEMPLATE = """\
# Disposable CODEX_HOME written by g13_two_process.py. Never the real ~/.codex.
# {home_note}
approval_policy = "never"
sandbox_mode = "danger-full-access"
model = "gpt-5.6-luna"
model_provider = "g13"

[model_providers.g13]
name = "g13 mock (loopback only)"
base_url = "http://127.0.0.1:{port}/v1"
wire_api = "responses"
requires_openai_auth = false
request_max_retries = 0
stream_max_retries = 0
stream_idle_timeout_ms = 180000
# Overridden per process on the command line with
# -c model_providers.g13.http_headers.x-g13-proc=<tag>, so every request in the
# mock JSONL names the app-server process that dialled it.
[model_providers.g13.http_headers]
x-g13-proc = "unset"

{agents_table}
[features]
multi_agent = true

[analytics]
enabled = false
"""

SERIAL_AGENTS = """\
[agents]
subagent_execution_mode = "serial_local"
max_concurrent_threads_per_session = 1

"""
NATIVE_AGENTS = ""  # no [agents] table at all: the default path, gate inert


def log(msg: str) -> None:
    print(f"[{datetime.now().strftime('%H:%M:%S.%f')[:-3]}] {msg}", flush=True)


class AppServerProcess:
    """One app-server OS process driven over newline-delimited JSON-RPC on stdio."""

    def __init__(self, tag: str, home: str, binary: str, tmp_dir: str, log_dir: str):
        self.tag = tag
        self.id_seq = 0
        self.rx: queue.Queue = queue.Queue()
        self.thread_id = None
        self.turn_started_at = None
        self.turn_completed_at = None
        self.server_requests: list[dict] = []
        env = dict(os.environ)
        env["CODEX_HOME"] = home
        env["TEMP"] = tmp_dir
        env["TMP"] = tmp_dir
        os.makedirs(tmp_dir, exist_ok=True)
        self.stderr_path = os.path.join(log_dir, f"app-server-{tag}.stderr.log")
        self.stderr_fh = open(self.stderr_path, "ab")
        argv = [
            binary,
            "--listen", "stdio://",
            "--strict-config",
            "-c", f"model_providers.g13.http_headers.x-g13-proc={tag}",
        ]
        self.p = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr_fh,
            env=env,
            cwd=tmp_dir,
        )
        self.pid = self.p.pid
        threading.Thread(target=self._read_stdout, daemon=True).start()
        log(f"launched app-server tag={tag} pid={self.pid} home={home}")

    def _read_stdout(self) -> None:
        for line in self.p.stdout:
            line = line.strip()
            if line:
                self.rx.put(line)

    def request(self, method: str, params=None) -> int:
        self.id_seq += 1
        msg = {"id": self.id_seq, "method": method}
        if params is not None:
            msg["params"] = params
        self._write(msg)
        return self.id_seq

    def notify(self, method: str, params=None) -> None:
        msg = {"method": method}
        if params is not None:
            msg["params"] = params
        self._write(msg)

    def _write(self, msg: dict) -> None:
        self.p.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
        self.p.stdin.flush()

    def wait_for(self, predicate, timeout: float, what: str):
        deadline = time.time() + timeout
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                return None
            try:
                line = self.rx.get(timeout=remaining)
            except queue.Empty:
                return None
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if "method" in msg and "id" in msg and "result" not in msg:
                # Server-initiated request (approval, elicitation). Record it and
                # answer empty so a pending server request cannot wedge the turn.
                self.server_requests.append(msg)
                self._write({"id": msg["id"], "result": {}})
                continue
            hit = predicate(msg)
            if hit is not None:
                return hit

    def alive(self) -> bool:
        return self.p.poll() is None

    def shutdown(self) -> None:
        try:
            self.p.stdin.close()
        except Exception:
            pass
        try:
            self.p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            log(f"  [{self.tag}] alive after stdin close -> terminate pid={self.pid}")
            self.p.terminate()
            try:
                self.p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.p.kill()
        self.stderr_fh.close()


def find_key(obj, key: str):
    if isinstance(obj, dict):
        if key in obj:
            return obj[key]
        for value in obj.values():
            hit = find_key(value, key)
            if hit is not None:
                return hit
    elif isinstance(obj, list):
        for value in obj:
            hit = find_key(value, key)
            if hit is not None:
                return hit
    return None


def pid_is_alive(pid: int) -> bool:
    """OS-level liveness, independent of our own child handle."""
    out = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"],
                         capture_output=True, text=True)
    return str(pid) in out.stdout


def mock_health(port: int) -> dict:
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=5) as resp:
            return json.loads(resp.read().decode())
    except Exception as exc:  # noqa: BLE001 - evidence, not control flow
        return {"error": str(exc)}


def tcp_peers(pid: int) -> list:
    """Every ESTABLISHED TCP peer of `pid`: proves the process dials the one endpoint."""
    ps = ("Get-NetTCPConnection -State Established -OwningProcess {pid} | "
          "Select-Object -Property LocalPort,RemoteAddress,RemotePort | "
          "ConvertTo-Json -Compress").format(pid=pid)
    out = subprocess.run(["powershell", "-NoProfile", "-NonInteractive", "-Command", ps],
                         capture_output=True, text=True)
    text = out.stdout.strip()
    if not text:
        return []
    try:
        data = json.loads(text)
    except json.JSONDecodeError:
        return [{"raw": text}]
    return data if isinstance(data, list) else [data]


def analyze_jsonl(path: str) -> dict:
    """Independent interval sweep over the mock's request/stream_end rows.

    Only POST .../responses rows count as generations (a GET /health or a POST
    /shutdown is not an inference stream). A span whose stream_end never landed
    is kept open-ended and counted to the last observed timestamp, so an overlap
    whose end row is missing cannot be silently undercounted.
    """
    spans: list[dict] = []
    by_id: dict[int, dict] = {}
    last_ts = None
    for line in open(path, "r", encoding="utf-8", errors="replace"):
        line = line.strip()
        if not line:
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        ts = rec.get("ts")
        if isinstance(ts, (int, float)):
            last_ts = ts if last_ts is None else max(last_ts, ts)
        rid, phase = rec.get("id"), rec.get("phase")
        path_text = str(rec.get("path", "")).rstrip("/")
        if (phase == "request" and rec.get("method") == "POST"
                and path_text.endswith("/responses") and isinstance(ts, (int, float))
                and rid is not None):
            headers = rec.get("headers") or {}
            marker = None
            for key, value in headers.items():
                if str(key).lower() == "x-g13-proc":
                    marker = value
                    break
            span = {"id": rid, "seq": rec.get("response_seq"), "marker": marker,
                    "start": ts, "end": None}
            spans.append(span)
            by_id[rid] = span
        elif phase == "stream_end" and rid in by_id:
            span = by_id[rid]
            span["end"] = ts
            span["scenario"] = rec.get("scenario")
            span["duration_ms"] = rec.get("duration_ms")

    cutoff = last_ts
    if cutoff is None and spans:
        cutoff = max(s["start"] for s in spans)
    for span in spans:
        span["ended"] = span["end"] is not None
        # An open-ended stream stays active until the last timestamp observed in the log.
        span["effective_end"] = span["end"] if span["end"] is not None else cutoff

    def sweep(items):
        events = []
        for span in items:
            events.append((span["start"], 1))
            events.append((span["effective_end"], -1))
        events.sort(key=lambda e: (e[0], e[1]))
        active = peak = 0
        for _, delta in events:
            active += delta
            peak = max(peak, active)
        return peak

    closed = [s for s in spans if s["ended"]]
    per_marker: dict = {}
    for marker in sorted({s["marker"] for s in spans}, key=str):
        per_marker[marker] = sweep([s for s in spans if s["marker"] == marker])
    cross_pairs = sum(
        1
        for i, left in enumerate(spans)
        for right in spans[i + 1:]
        if left["marker"] != right["marker"]
        and left["start"] < right["effective_end"] and right["start"] < left["effective_end"]
    )
    return {
        "generations": len(spans),
        "streams": len(closed),
        "unclosed_streams": len(spans) - len(closed),
        "markers_observed": sorted({s["marker"] for s in spans}, key=str),
        "peak_all_processes": sweep(spans),
        "peak_per_process": per_marker,
        "cross_process_overlapping_pairs": cross_pairs,
        "spans": spans,
    }


def decide(res: dict, procs: int) -> tuple[int, str]:
    """Exit code + RESULT line for an analyze_jsonl() result, refusing vacuous PASSes."""
    if "missing" in res:
        return 2, (f"FAIL: no mock JSONL ({res['missing']}) - zero traffic observed; "
                   "refusing a vacuous PASS")
    generations = int(res.get("generations") or 0)
    if generations <= 0:
        return 2, ("FAIL: zero /responses generations observed - nothing was measured; "
                   "refusing a vacuous PASS")
    markers = res.get("markers_observed") or []
    needed = max(1, procs)
    if procs >= 2 and (generations < needed or len(markers) < procs):
        return 2, (f"FAIL: not enough observed traffic for a cross-process claim: {generations} "
                   f"generation(s) from {len(markers)} process marker(s) ({markers}); need at least "
                   f"{needed} generations from {procs} distinct live processes")
    peak = int(res.get("peak_all_processes") or 0)
    unclosed = int(res.get("unclosed_streams") or 0)
    extra = (f" (includes {unclosed} open-ended stream(s) counted to the last observed ts)"
             if unclosed else "")
    if peak > 1:
        if procs < 2:
            return 1, f"RESULT: one process only -> in-process gate DID NOT HOLD (peak {peak}{extra})"
        per = res.get("peak_per_process") or {}
        per_max = max(per.values() or [0])
        return 1, (f"RESULT: peak {peak} across {procs} processes -> cross-process exclusion "
                   f"DOES NOT HOLD (each process was itself capped at {per_max}){extra}")
    if unclosed > 0:
        return 2, (f"FAIL: stream never ended - {unclosed} of {generations} /responses streams have "
                   f"no stream_end row (peak counted them to the last observed ts = {peak}); "
                   "measurement incomplete, refusing a PASS")
    if procs < 2:
        return 0, f"RESULT: one process only -> in-process gate held (peak 1, {generations} generation(s))"
    return 0, (f"RESULT: peak 1 across {procs} processes ({generations} generations from "
               f"{len(markers)} markers) -> cross-process exclusion HOLDS")


def selftest() -> int:
    """Assert analyze_jsonl() and decide() on synthetic JSONL; starts no processes."""
    import shutil
    import tempfile

    tmp = tempfile.mkdtemp(prefix="g13-selftest-")
    failures: list[str] = []
    count = 0

    def request(rid: int, ts: float, marker: str) -> dict:
        return {"id": rid, "ts": ts, "phase": "request", "method": "POST",
                "path": "/v1/responses", "headers": {"x-g13-proc": marker}, "response_seq": rid}

    def ended(rid: int, ts: float) -> dict:
        return {"id": rid, "ts": ts, "phase": "stream_end", "response_seq": rid}

    def observe(ts: float) -> dict:
        return {"id": 900, "ts": ts, "phase": "request", "method": "GET", "path": "/health"}

    def expect(name: str, procs: int, rows, want_code: int, want_text: str = "") -> None:
        nonlocal count
        count += 1
        if rows is None:
            res = {"missing": os.path.join(tmp, "absent.jsonl")}
        else:
            path = os.path.join(tmp, f"case-{count}.jsonl")
            with open(path, "w", encoding="utf-8") as fh:
                for row in rows:
                    fh.write(json.dumps(row) + "\n")
            res = analyze_jsonl(path)
        code, msg = decide(res, procs)
        ok = code == want_code and (not want_text or want_text.lower() in msg.lower())
        print(f"[g13 self-test] {'PASS' if ok else 'FAIL'} {name}")
        print(f"            exit={code} (want {want_code})  {msg}")
        if not ok:
            failures.append(name)

    two_serial = [request(1, 1.0, "A"), ended(1, 2.0), request(2, 3.0, "B"), ended(2, 4.0)]
    two_overlap = [request(1, 1.0, "A"), request(2, 2.0, "B"), ended(1, 3.0), ended(2, 4.0)]
    non_responses = [
        {"id": 1, "ts": 1.0, "phase": "request", "method": "GET", "path": "/health"},
        {"id": 2, "ts": 2.0, "phase": "request", "method": "POST", "path": "/shutdown"},
        {"id": 3, "ts": 2.5, "phase": "request", "method": "POST", "path": "/v1/nope"},
    ]
    try:
        expect("zero traffic: empty log is FAIL, not PASS", 2, [], 2, "zero /responses")
        expect("zero traffic: missing log is FAIL", 2, None, 2, "no mock jsonl")
        expect("zero generations: /health + /shutdown + rejected POST only", 2, non_responses, 2, "zero /responses")
        expect("procs=2 with 1 generation / 1 marker: insufficient traffic", 2,
               [request(1, 1.0, "A"), ended(1, 2.0)], 2, "not enough")
        expect("procs=2 with 2 generations but 1 marker (one process)", 2,
               [request(1, 1.0, "A"), ended(1, 2.0), request(2, 3.0, "A"), ended(2, 4.0)], 2, "not enough")
        expect("procs=2 serial, peak 1: exclusion HOLDS", 2, two_serial, 0, "holds")
        expect("procs=2 overlapping, peak 2: DOES NOT HOLD", 2, two_overlap, 1, "does not hold")
        expect("open-ended overlap (B never ended) is counted, peak 2: DOES NOT HOLD", 2,
               [request(1, 1.0, "A"), request(2, 2.0, "B"), ended(1, 3.0), observe(4.0)], 1, "open-ended")
        expect("open-ended stream without overlap: FAIL 'stream never ended'", 2,
               [request(1, 1.0, "A"), ended(1, 2.0), request(2, 3.0, "B"), observe(5.0)], 2,
               "stream never ended")
        expect("procs=1, one closed generation peak 1: held", 1, [request(1, 1.0, "A"), ended(1, 2.0)], 0, "held")
        expect("procs=1, two overlapping generations peak 2: DID NOT HOLD", 1,
               [request(1, 1.0, "A"), request(2, 2.0, "B"), ended(1, 3.0), ended(2, 4.0)], 1, "did not hold")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    if failures:
        print(f"[g13 self-test] {len(failures)} of {count} FAILED: {', '.join(failures)}")
        return 1
    print(f"[g13 self-test] OK: {count}/{count} synthetic cases passed (no live process used)")
    return 0


def write_home(path: str, port: int, serial: bool) -> str:
    os.makedirs(path, exist_ok=True)
    text = CONFIG_TEMPLATE.format(
        home_note=("serial_local: the generation gate is ON in this home."
                   if serial else
                   "CONTROL: no [agents] table at all, so the default native mode, "
                   "where the gate is never consulted."),
        port=port,
        agents_table=SERIAL_AGENTS if serial else NATIVE_AGENTS,
    )
    with open(os.path.join(path, "config.toml"), "w", encoding="utf-8") as fh:
        fh.write(text)
    return path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--procs", type=int, default=2, help="app-server processes to run")
    ap.add_argument("--binary", default=DEFAULT_BIN)
    ap.add_argument("--port", type=int, default=55777)
    ap.add_argument("--mode", default="auto", choices=("auto", "text", "tools"))
    ap.add_argument("--hold", type=float, default=8.0,
                    help="mock --hold-seconds: keeps each stream open so overlap is measurable")
    ap.add_argument("--stagger", type=float, default=1.0,
                    help="delay between starting each process's turn")
    ap.add_argument("--tool-calls", type=int, default=3)
    ap.add_argument("--tools-on-request", type=int, default=1,
                    help="which /v1/responses call gets the spawn batch (mock counter is global)")
    ap.add_argument("--timeout", type=float, default=200.0)
    ap.add_argument("--sample", type=float, default=0.25)
    ap.add_argument("--scratch", default=os.path.join(TOOL_DIR, "g13-run"))
    ap.add_argument("--home", default=None,
                    help="existing CODEX_HOME to use instead of one this script writes")
    ap.add_argument("--native-control", action="store_true",
                    help="use the generated no-[agents]-table home (gate inert)")
    ap.add_argument("--self-test", action="store_true",
                    help="assert the JSONL analyzer + verdict on synthetic logs (starts nothing)")
    args = ap.parse_args()
    if args.self_test:
        return selftest()

    if not os.path.exists(args.binary):
        log(f"MISSING app-server binary: {args.binary}\n"
            f"      build it narrowly: cargo build -p codex-app-server")
        return 2
    os.makedirs(args.scratch, exist_ok=True)
    # Keep the harness's own output out of git.
    with open(os.path.join(args.scratch, ".gitignore"), "w", encoding="utf-8") as fh:
        fh.write("*\n")
    run_dir = os.path.join(args.scratch, "latest")
    os.makedirs(run_dir, exist_ok=True)
    jsonl = os.path.join(run_dir, "mock.jsonl")
    if os.path.exists(jsonl):
        os.remove(jsonl)

    serial_home = write_home(os.path.join(args.scratch, "codex-home"), args.port, True)
    native_home = write_home(os.path.join(args.scratch, "codex-home-native"), args.port, False)
    if args.home:
        home = args.home
    else:
        home = native_home if args.native_control else serial_home
    workspace = os.path.join(args.scratch, "workspace")
    tmp_dir = os.path.join(args.scratch, "tmp")
    os.makedirs(workspace, exist_ok=True)
    os.makedirs(tmp_dir, exist_ok=True)

    mock = subprocess.Popen(
        [sys.executable, "-I", MOCK, "--port", str(args.port), "--log", jsonl,
         "--mode", args.mode, "--hold-seconds", str(args.hold),
         "--tool-calls", str(args.tool_calls),
         "--tools-on-request", str(args.tools_on_request),
         "--multi-agent", "v1"],
        stdout=open(os.path.join(run_dir, "mock.stdout.log"), "ab"),
        stderr=subprocess.STDOUT,
    )
    time.sleep(1.5)
    if mock.poll() is not None:
        log("mock failed to start; see mock.stdout.log")
        return 2
    log(f"mock pid={mock.pid} listening 127.0.0.1:{args.port} "
        f"mode={args.mode} hold={args.hold}s home={home}")

    procs = [AppServerProcess(chr(ord("A") + i), home, args.binary, tmp_dir, run_dir)
             for i in range(args.procs)]
    samples: list[dict] = []
    overlap_evidence: list[dict] = []
    setup_failed = False
    try:
        for proc in procs:
            rid = proc.request("initialize", {
                "clientInfo": {"name": f"g13-{proc.tag}", "title": f"g13-{proc.tag}",
                               "version": "0.0.0"},
                "capabilities": {},
            })
            resp = proc.wait_for(
                lambda m, rid=rid: m if ("result" in m and m.get("id") == rid) else None,
                90, "initialize")
            if resp is None:
                log(f"  [{proc.tag}] initialize FAILED; stderr tail:")
                print(open(proc.stderr_path, "r", errors="replace").read()[-4000:])
                setup_failed = True
                break
            log(f"  [{proc.tag}] initialize ok")
            proc.notify("initialized")

        if not setup_failed:
            for proc in procs:
                rid = proc.request("thread/start", {"cwd": workspace})
                resp = proc.wait_for(
                    lambda m, rid=rid: m if ("result" in m and m.get("id") == rid) else None,
                    120, "thread/start")
                if resp is None:
                    log(f"  [{proc.tag}] thread/start FAILED; stderr tail:")
                    print(open(proc.stderr_path, "r", errors="replace").read()[-4000:])
                    setup_failed = True
                    break
                proc.thread_id = find_key(resp.get("result"), "id")
                log(f"  [{proc.tag}] thread id={proc.thread_id}")

        if not setup_failed:
            for index, proc in enumerate(procs):
                if index:
                    time.sleep(args.stagger)
                proc.request("turn/start", {
                    "threadId": proc.thread_id,
                    "input": [{
                        "type": "text",
                        "text": (f"g13 probe from process {proc.tag}: use the multi-agent "
                                 "tool to spawn three subagents, then report"),
                        "textElements": [],
                    }],
                })
                proc.turn_started_at = time.time()
                log(f"  [{proc.tag}] turn/start sent pid={proc.pid}")

            pending = list(procs)
            deadline = time.time() + args.timeout
            while pending and time.time() < deadline:
                for proc in list(pending):
                    hit = proc.wait_for(
                        lambda m, proc=proc: m if (
                            str(m.get("method", "")).endswith("turn/completed")
                            and (m.get("params") or {}).get("threadId") == proc.thread_id
                        ) else None,
                        args.sample, "turn/completed")
                    if hit is not None:
                        proc.turn_completed_at = time.time()
                        log(f"  [{proc.tag}] turn/completed")
                        pending.remove(proc)
                    elif not proc.alive():
                        log(f"  [{proc.tag}] process exited rc={proc.p.returncode}")
                        pending.remove(proc)
                if pending:
                    health = mock_health(args.port)
                    samples.append({"t": round(time.time(), 3),
                                    "alive": {p.tag: pid_is_alive(p.pid) for p in pending},
                                    "health": health})
                    # Process topology at the instant two generations are open at once.
                    if (health.get("active") or 0) >= 2 and not overlap_evidence:
                        overlap_evidence.append({
                            "t": samples[-1]["t"],
                            "active": health.get("active"),
                            "peak": health.get("peak"),
                            "processes": [
                                {"tag": p.tag, "pid": p.pid,
                                 "os_pid_alive": pid_is_alive(p.pid),
                                 "established_peers": tcp_peers(p.pid)}
                                for p in procs
                            ],
                        })
                        log(f"  OVERLAP: mock active={health.get('active')} "
                            "-> recorded PID + socket evidence for every process")
            for proc in pending:
                log(f"  [{proc.tag}] still running at --timeout (pid={proc.pid})")
    finally:
        for proc in procs:
            proc.shutdown()
            log(f"  [{proc.tag}] stopped pid={proc.pid}")
        mock.terminate()
        try:
            mock.wait(timeout=10)
        except subprocess.TimeoutExpired:
            mock.kill()
        log(f"mock pid={mock.pid} stopped")

    if setup_failed:
        return 2

    report = {
        "args": vars(args),
        "home": home,
        "mock": {"pid": mock.pid, "port": args.port},
        "processes": [
            {"tag": p.tag, "pid": p.pid, "thread_id": p.thread_id,
             "turn_started_at": p.turn_started_at, "turn_completed_at": p.turn_completed_at,
             "server_requests": p.server_requests}
            for p in procs
        ],
        "overlap_evidence": overlap_evidence,
        "samples": samples,
        "jsonl": analyze_jsonl(jsonl) if os.path.exists(jsonl) else {"missing": jsonl},
    }
    out_path = os.path.join(run_dir, "report.json")
    with open(out_path, "w", encoding="utf-8") as fh:
        json.dump(report, fh, indent=2, default=str)

    j = report["jsonl"]
    log(f"report -> {out_path}")
    log(f"processes={args.procs} generations={j.get('generations', 0)} "
        f"closed={j.get('streams', 0)} unclosed={j.get('unclosed_streams', 0)} "
        f"PEAK_CONCURRENT_GENERATIONS={j.get('peak_all_processes', 0)} "
        f"per_process_peak={j.get('peak_per_process')} "
        f"markers={j.get('markers_observed')} "
        f"cross_process_overlap_pairs={j.get('cross_process_overlapping_pairs')}")
    code, message = decide(j, args.procs)
    log(message)
    return code


if __name__ == "__main__":
    sys.exit(main())
