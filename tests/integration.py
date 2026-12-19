"""Linux process-level checks. Use the sample media and commands in docs/run.md."""
import argparse
import base64
import contextlib
from datetime import datetime, timedelta
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
MAX_RECORD_BYTES = 3 * 1024 * 1024


def wait(condition, seconds=8):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            result = condition()
            if result:
                return result
        except (ConnectionRefusedError, FileNotFoundError):
            pass
        time.sleep(0.03)
    raise TimeoutError(f"condition not met within {seconds}s")


def port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


def connect(number):
    return socket.create_connection((HOST, number), timeout=8)


def command(client, op, source_id="clip", **settings):
    cmd = dict(op=op, source_id=source_id, **settings)
    client.sendall(json.dumps(cmd).encode() + b"\n")
    with client.makefile("rb") as stream:
        result = json.loads(stream.readline(4096))
    assert "connection_id" not in result and "command_id" not in result
    return result


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["stream"] is False and body["model"] == "test"
        parts = body["messages"][0]["content"]
        images = [p["image_url"]["url"] for p in parts if p["type"] == "image_url"]
        assert len(images) == 1
        data = base64.b64decode(images[0].split(",")[1], validate=True)
        assert data.startswith(b"\xff\xd8")
        if not self.server.idle.acquire(False):
            self.server.overlap = True
            return
        try:
            self.server.calls += 1
            index = self.server.calls
            if hasattr(self.server, "observe"):
                self.server.observe(parts[0]["text"], data)
            if index == 1:
                assert self.server.release.wait(15)
            answer = json.dumps({"verdict": "unknown", "reason": f"sample-{index}"})
            response = {"choices": [{"finish_reason": "stop", "message":
                        {"role": "assistant", "content": answer}}]}
            encoded = json.dumps(response).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)
        finally:
            self.server.idle.release()


def children(process, name):
    pids = set()
    for task in Path(f"/proc/{process.pid}/task").glob("*/children"):
        try:
            for pid in task.read_text().split():
                exe = Path(f"/proc/{pid}/exe")
                if exe.exists() and exe.readlink().name == name:
                    pids.add(int(pid))
        except FileNotFoundError:
            continue
    return pids


@contextlib.contextmanager
def stalled(process, name):
    pid, = children(process, name)
    os.kill(pid, signal.SIGSTOP)
    try:
        yield
    finally:
        if pid in children(process, name):
            os.kill(pid, signal.SIGCONT)


def frame_record(storage, raw):
    """Validate the shared metadata and locate the matching dated JSON, including collisions."""
    assert 0 < len(raw) <= MAX_RECORD_BYTES
    frame = json.loads(raw)
    assert frame["source_id"] == "clip" and frame["session_id"]
    received = datetime.fromisoformat(frame["received_at"])
    assert received.utcoffset() == timedelta(hours=9)
    assert received.isoformat(timespec="milliseconds") == frame["received_at"]
    # Older Python versions require an exact fraction length. Only the UTC offset matters here.
    saved = datetime.fromisoformat(re.sub(r"\.\d+", "", frame["saved_at"]).replace("Z", "+00:00"))
    assert saved.utcoffset() == timedelta(0)
    results = frame["results"]
    assert 1 <= len(results) <= 32
    assert len({r["request_id"] for r in results}) == len(results)
    for entry in results:
        assert entry["request_id"] and entry["audit_id"] and entry["revision"] >= 0
        assert entry["status"] == "ok" and entry["verdict"] in ("pass", "fail", "unknown")
        assert entry["reason"].strip()

    day = storage / received.strftime("%Y-%m-%d")
    stamp = received.strftime("%H-%M-%S.%f")[:-3]
    stem = f'{stamp}_{frame["source_id"]}_{frame["frame_id"]}'
    path = day / (stem + ".json")
    if not path.is_file() or path.read_bytes() != raw:
        path, = (p for p in day.glob(stem + "~*.json")
                 if re.fullmatch(r"[1-9][0-9]*", p.stem[len(stem) + 1:]) and p.read_bytes() == raw)
    return path, frame


def saved_frames(storage):
    """Check the completed archive after shutdown, including orphan and duplicate files."""
    paths = list(storage.rglob("*.json"))
    assert {p.with_suffix(".webp") for p in paths} == set(storage.rglob("*.webp"))
    frames = {}
    for path in paths:
        expected, frame = frame_record(storage, path.read_bytes())
        assert expected == path
        check_webp(frame, path.with_suffix(".webp").read_bytes())
        key = frame["session_id"], frame["frame_id"]
        assert key not in frames
        frames[key] = frame
    return frames


def read_pair(stream, storage):
    lengths = stream.read(8)
    assert len(lengths) == 8
    j, w = struct.unpack(">II", lengths)
    assert 0 < j <= MAX_RECORD_BYTES and 0 < w < 32 * 1024 * 1024
    record = stream.read(j)
    photo = stream.read(w)
    assert len(record) == j and len(photo) == w
    path, result = frame_record(storage, record)
    assert path.with_suffix(".webp").read_bytes() == photo
    check_webp(result, photo)
    assert result["image"]["face_status"] in ("no_face", "blurred")
    return result


def check_webp(result, photo):
    assert photo[:4] == b"RIFF" and photo[8:16] == b"WEBPVP8L"
    assert int.from_bytes(photo[4:8], "little") + 8 == len(photo)
    bits = int.from_bytes(photo[21:25], "little")
    size = ((bits & 16383) + 1, ((bits >> 14) & 16383) + 1)
    assert size == (result["image"]["width"], result["image"]["height"])


def verify_live(work):
    log = (work / "log").read_text()
    assert "request=null" not in log, "audit registration rejected"
    registered = re.findall(
        r'^gate-audit source="clip" session="([^"]+)" frame=(\d+) request="([^"]+)" registered$',
        log, re.MULTILINE)
    calls = re.findall(
        r'^gate-vlm-client .* request_id="([^"]+)" elapsed_ms=\d+ result=ok$', log, re.MULTILINE)
    assert calls and calls == [key for _, _, key in registered]
    assert len(set(calls)) == len(calls)
    frames = saved_frames(work / "storage")
    assert len(frames) == len(calls)
    for session, frame, key in registered:
        result, = frames[session, int(frame)]["results"]
        assert result["request_id"] == key
    return len(calls)


class Player:
    def __init__(self, number):
        self.sock = connect(number)
        self.stream = self.sock.makefile("rb")
        self.url = f"rtsp://{HOST}:{number}/clip"
        self.seq = 0

    def close(self):
        self.stream.close()
        self.sock.close()

    def request(self, method, suffix="", headers=""):
        self.seq += 1
        msg = (f"{method} {self.url}{suffix} RTSP/1.0\r\n"
               f"CSeq: {self.seq}\r\n{headers}\r\n")
        self.sock.sendall(msg.encode())
        status = self.stream.readline(1024)
        fields = {}
        while line := self.stream.readline(4096).strip():
            key, val = line.decode().split(":", 1)
            fields[key.lower()] = val.strip()
        return status, fields, self.stream.read(int(fields.get("content-length", 0)))

    def play(self):
        status, _, sdp = self.request("DESCRIBE", headers="Accept: application/sdp\r\n")
        assert b"200 OK" in status and b"H264/90000" in sdp
        track = next(line[10:] for line in sdp.decode().splitlines()
                     if line.startswith("a=control:") and line != "a=control:*")
        status, fields, _ = self.request("SETUP", "/" + track,
            "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n")
        assert b"200 OK" in status
        session = fields["session"].split(";")[0]
        status, _, _ = self.request("PLAY", "/", f"Session: {session}\r\n")
        assert b"200 OK" in status

    def next_frame(self):
        while True:
            assert self.stream.read(1) == b"$"
            channel, length = struct.unpack(">BH", self.stream.read(3))
            packet = self.stream.read(length)
            if channel == 0 and packet[1] & 128:
                return struct.unpack_from(">I", packet, 4)[0]


def decode_publication(executable, rtsp):
    """Use a second, independent reader to verify a decodable H.264 keyframe."""
    parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    parent.settimeout(6)
    with child:
        reader = subprocess.Popen([executable], stdin=child)
    with parent:
        try:
            config = dict(version=1, type="configure", source_id="viewer", kind="video",
                          adapter="rtsp", endpoint=f"rtsp://{HOST}:{rtsp}/clip", audit=False)
            parent.sendall(json.dumps(config).encode())
            assert json.loads(parent.recv(65536))["ok"]
            state = json.loads(parent.recv(65536))
            assert state["type"] == "input_state" and state["state"] == "ready", state
        finally:
            parent.sendall(b'{"type":"shutdown","version":1}')
            try:
                reader.wait(timeout=3)
            except subprocess.TimeoutExpired:
                reader.kill()
                reader.wait()
                raise
        assert reader.returncode == 0


def exercise(process, work, ports, server, stage):
    control, rtsp, results = ports
    with contextlib.ExitStack() as stack:
        a = stack.enter_context(wait(lambda: connect(control)))
        b = stack.enter_context(connect(control))
        assert not command(a, "start", fps=31)["ok"]
        wait(lambda: children(process, "gate-ingest"))
        wait(lambda: children(process, "mediamtx"))
        assert not children(process, "gate-stream")
        if stage == "input":
            wait(lambda: "state=ready" in (work / "log").read_text())
            wait(lambda: not (work / "spool/gate-audit-req-111-222.pending").exists())
            assert (work / "spool/keep").read_bytes() == b"keep"
            assert not children(process, "gate-filter")
            assert not children(process, "gate-vlm-client")
            return
        wait(lambda: server.calls == 1)
        if stage == "audit":
            wait(lambda: any((work / "spool").iterdir()))
            assert server.calls == 1
            server.release.set()
            wait(lambda: server.calls >= 2)
            return
        tcp = stack.enter_context(wait(lambda: connect(results)))
        reader = stack.enter_context(tcp.makefile("rb"))
        start = command(a, "start", fps=15, long_edge_px=320)
        assert start["ok"] and start["path"] == "/clip", start
        assert not command(b, "start")["ok"]
        a.close()
        player = stack.enter_context(contextlib.closing(Player(rtsp)))
        player.play()
        assert player.next_frame() != player.next_frame()
        decode_publication(Path(process.args[0]).with_name("gate-ingest"), rtsp)
        assert len(children(process, "gate-stream")) == 1
        assert server.calls == 1
        wait(lambda: any((work / "spool").iterdir()))
        with stalled(process, "gate-storage"):
            server.release.set()
            wait(lambda: server.calls >= 2)
            # A new viewer cannot see buffered data from before the stall.
            with contextlib.closing(Player(rtsp)) as fresh:
                fresh.play()
                assert fresh.next_frame() != fresh.next_frame()
        first = read_pair(reader, work / "storage")
        decision, = first["results"]
        assert decision["reason"] == "sample-1" and first["frame_id"] == 1
        player.close()
        assert not command(b, "update", long_edge_px=1)["ok"]
        changed = command(b, "update", fps=10)
        assert changed["ok"] and changed["fps"] == 10 and changed["long_edge_px"] == 320, changed
        with stalled(process, "gate-stream"):
            before = server.calls
            wait(lambda: server.calls > before)
        assert command(b, "stop")["ok"]
        wait(lambda: not children(process, "gate-stream"))
        stopped = server.calls
        wait(lambda: server.calls > stopped)
        while True:
            later = read_pair(reader, work / "storage")
            decision, = later["results"]
            if int(decision["reason"].split("-")[1]) > stopped:
                break
        assert later["frame_id"] > first["frame_id"]
        assert later["session_id"] == first["session_id"]
        assert command(b, "start", long_edge_px=320)["ok"]
        other = command(b, "start", "second", long_edge_px=320)
        assert other["ok"] and other["path"] == "/second", other
        assert len(children(process, "gate-stream")) == 2
        assert command(b, "stop", "second")["ok"]
        wait(lambda: len(children(process, "gate-stream")) == 1)
        assert command(b, "update", fps=12)["ok"]
        assert command(b, "start", "second", long_edge_px=320)["ok"]
        # Emulate sshd with closed stdin (-n) and a live session output pipe.
        tunnel = stack.enter_context(subprocess.Popen(
            [sys.executable, "-B", "-c",
             "import runpy, sys; runpy.run_path(sys.argv[1])['main'](sys.argv[2])",
             ROOT / "deploy/stream-tunnel", work / "tunnel"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE))
        time.sleep(0.15)
        assert tunnel.poll() is None
        b.close()
        time.sleep(0.25)
        assert len(children(process, "gate-stream")) == 2
        c = stack.enter_context(connect(control))
        tunnel.stdout.close()
        assert tunnel.wait(timeout=2) == 0
        wait(lambda: not children(process, "gate-stream"))
        assert command(c, "start", long_edge_px=320)["ok"]
        remaining = stack.enter_context(contextlib.closing(Player(rtsp)))
        remaining.play()
        remaining.next_frame()
        c.close()
        wait(lambda: not children(process, "gate-stream"))
        assert not server.overlap
        print("Verified two channels, two viewers, shared controls, both stalls, result TCP and automatic stops")


def run(args, work):
    ports = port(), port(), port()
    storage = work / "storage"
    storage.mkdir()
    shutil.copyfile(ROOT / "deploy/mediamtx.yml", work / "mediamtx.yml")
    if args.yunet:
        (work / "yunet.onnx").symlink_to(args.yunet.resolve(strict=True))
    source = dict(source_id="clip", kind="video", adapter="file",
                  endpoint=str(args.video.resolve(strict=True)))
    sources = [source]
    if args.stage == "full":
        sources.append(dict(source, source_id="second"))
        with (work / "mediamtx.yml").open("a") as config:
            config.write("  second: {}\n")
    (work / "sources.yaml").write_text(json.dumps({"version": 1, "sources": sources}))
    shutil.copyfile(args.audit, work / "audit.yaml")
    with http.server.ThreadingHTTPServer((HOST, 0), Model) as server:
        server.release = threading.Event()
        server.idle = threading.Lock()
        server.calls = 0
        server.overlap = False
        environment = dict(
            PATH=os.environ["PATH"], GATE_CONFIG_DIR=str(work),
            GATE_RUN_DIR=str(work / "ipc"), GATE_TUNNEL_SOCKET=str(work / "tunnel"),
            GATE_CONTROL_ADDR=f"{HOST}:{ports[0]}", GATE_RTSP_ADDR=f"{HOST}:{ports[1]}",
            GATE_RESULT_ADDR=f"{HOST}:{ports[2]}", GATE_TEST_STORAGE_DIR=str(storage),
            GATE_PUBLISH_USER="publisher", GATE_PUBLISH_PASSWORD=secrets.token_hex(16),
            AUDIT_SPOOL_DIR=str(work / "spool"), AUDIT_STATE_DIR=str(work / "state"),
            AUDIT_SOURCE_ID="clip",
            AUDIT_QUEUE_MAX_ITEMS="16", AUDIT_QUEUE_MAX_BYTES="134217728",
            AUDIT_QUEUE_MEMORY_BYTES="1", VLM_TIMEOUT_SECONDS="30",
            VLM_MODEL_ID="test", VLM_BASE_URL=f"http://{HOST}:{server.server_port}/v1",
        )
        if args.stage == "input":
            environment.pop("AUDIT_SOURCE_ID")
            (work / "spool").mkdir(mode=0o700)
            (work / "spool/gate-audit-req-111-222.pending").write_bytes(b"stale")
            (work / "spool/keep").write_bytes(b"keep")
        if args.stage == "live":
            for key in ("VLM_BASE_URL", "VLM_MODEL_ID"):
                environment[key] = os.environ[key]
            for key in ("VLM_API_KEY", "VLM_API_MODE", "VLM_IMAGE_FORMAT", "VLM_TIMEOUT_SECONDS"):
                if key in os.environ:
                    environment[key] = os.environ[key]
        else:
            threading.Thread(target=server.serve_forever, daemon=True).start()
        with (work / "log").open("w") as log:
            proc = subprocess.Popen([args.bin / "gate-supervisor"], env=environment,
                                    stdout=log, stderr=subprocess.STDOUT)
            try:
                if args.stage == "live":
                    wait(lambda: "state=ended" in (work / "log").read_text(), 120)
                    # Dequeuing the last spool file does not complete its HTTP
                    # call or its asynchronous write. Wait for terminal states.
                    def complete():
                        lines = (work / "log").read_text().splitlines()
                        pending = set()
                        saved = set()
                        for line in lines:
                            if not line.startswith("gate-audit "):
                                continue
                            match = re.search(r'request="([^"]+)"', line)
                            if not match:
                                continue
                            key = match[1]
                            if line.endswith(" registered"):
                                pending.add(key)
                            elif line.endswith(" stored"):
                                saved.add(key)
                            elif "infer_" in line or "store_" in line or "invalid_answer" in line:
                                raise RuntimeError(f"request {key} failed, inspect the gate log")
                        return saved and saved == pending and not any((work / "spool").iterdir())
                    wait(complete, 180)
                else:
                    exercise(proc, work, ports, server, args.stage)
            finally:
                server.release.set()
                proc.terminate()
                try:
                    proc.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
                if args.stage != "live":
                    server.shutdown()
        assert proc.returncode == 0
        assert not (work / "tunnel").exists()
        assert environment["GATE_PUBLISH_PASSWORD"] not in (work / "log").read_text()
        assert not list((work / "spool").glob("*.pending"))
        if args.stage == "live":
            print(f"live passed, verified VLM responses and saved pairs={verify_live(work)}")
        else:
            print(f"{args.stage} passed, HTTP fixture requests={server.calls}, "
                  f"saved pairs={len(saved_frames(storage))}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("video", type=Path)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/release")
    parser.add_argument("--yunet", type=Path)
    parser.add_argument("--audit", type=Path, default=ROOT / "deploy/audit.yaml")
    parser.add_argument("--stage", choices=["input", "audit", "full", "live"], default="full")
    parser.add_argument("--keep", type=Path, help="new directory for logs and results")
    args = parser.parse_args()
    if args.stage == "full" and not args.yunet:
        parser.error("full requires --yunet")
    if args.keep:
        args.keep.mkdir(mode=0o700)
        run(args, args.keep.resolve())
    else:
        with tempfile.TemporaryDirectory() as temp:
            run(args, Path(temp))
