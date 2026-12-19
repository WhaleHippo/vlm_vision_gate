"""Check VLM requests, failures and recovery on an isolated Docker network."""
import argparse
import base64
import contextlib
import hashlib
import http.server
import json
from pathlib import Path
import re
import secrets
import shutil
import sys
import tempfile
import threading
import time

from audit_management import admission
from container import ARCHIVE, docker, instance
from integration import ROOT, Player, check_webp, command, connect, wait

PROMPT = "Describe this public test scene."
TOKEN = "mock-authorization-value"
DNS_NAME = "model.test"


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.server.server_port == 8080, "unexpected redirect"
        chat = self.server.mode == "chat_completions"
        assert self.path == ("/v1/chat/completions" if chat else "/v1/responses")
        auth = [f"Bearer {TOKEN}"] if self.server.auth else []
        assert self.headers.get_all("Authorization", []) == auth
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == "test-model" and body["stream"] is False
        message, = body["messages" if chat else "input"]
        prompt, image = message["content"]
        assert prompt["text"] == PROMPT
        url = image["image_url"]["url"] if chat else image["image_url"]
        prefix, data = url.split(",")
        assert prefix == "data:image/jpeg;base64"
        photo = base64.b64decode(data, validate=True)
        assert photo.startswith(b"\xff\xd8") and photo.endswith(b"\xff\xd9")
        digest = hashlib.sha256(photo).digest()
        assert digest not in self.server.images, "repeated frame"
        self.server.images.add(digest)
        index = len(self.server.images)
        print(f"request {index}", flush=True)
        if index <= 2:
            self.send_response(307 if index == 1 else 401)
            if index == 1:
                self.send_header("Location", f"http://{DNS_NAME}:8081/other")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if index == 3:
            time.sleep(1.5)  # A late success must not be stored.
        answer = json.dumps({"verdict": "unknown", "reason": f"sample-{index}"})
        if chat:
            payload = {"choices": [{"finish_reason": "stop", "message": {"content": answer}}]}
        else:
            payload = {"output": [{"type": "message", "role": "assistant", "status": "completed",
                                   "content": [{"type": "output_text", "text": answer}]}]}
        encoded = json.dumps(payload).encode()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.send_response(200)
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)


def serve(mode, auth):
    # For the IP case this container exists before its port accepts connections.
    wait(Path("/case/playing").exists, 20)
    with http.server.ThreadingHTTPServer(("", 8080), Model) as server, \
            http.server.ThreadingHTTPServer(("", 8081), Model) as trap:
        threading.Thread(target=trap.serve_forever, daemon=True).start()
        server.mode, server.auth, server.images = mode, auth == "yes", set()
        server.serve_forever()


def play():
    # Join the gate network namespace to reach its loopback-only control and RTSP ports.
    with connect(8555) as ctl:
        assert command(ctl, "start", long_edge_px=320, fps=10)["ok"]
        with contextlib.closing(Player(8554)) as player:
            player.play()
            player.next_frame()
            Path("/case/playing").touch()

            def recovered():
                player.next_frame()
                return any(Path("/case/records").rglob("result.json"))

            wait(recovered, 15)
            admission(ctl, True)
            assert player.next_frame() != player.next_frame()
        assert command(ctl, "stop")["ok"]


def verify(log, received, records):
    assert all(secret not in log for secret in [TOKEN, PROMPT, "data:image/"])
    registered = re.findall(r'gate-audit .*?frame=(\d+) request="([^"]+)" registered', log)
    calls = re.findall(r'gate-vlm-client .*?request_id="([^"]+)" elapsed_ms=\d+ result=(\w+)', log)
    assert [key for key, _ in calls] == [key for _, key in registered]
    # Resolution or connection failed before the first request reached the server.
    failures = len(calls) - len(received.splitlines())
    assert failures > 0 and all(s in ("http_error", "timeout") for _, s in calls[:failures])
    results = [status for _, status in calls[failures:]]
    assert received.splitlines() == [f"request {i+1}" for i in range(len(results))]
    assert results[:3] == ["http_status", "authentication", "timeout"]
    assert len(results) >= 4 and set(results[3:]) == {"ok"}
    saved = {p.parent.name: p for p in records.rglob("result.json")}
    assert len(saved) == len(list(records.rglob("image.webp"))) == len(results) - 3
    for index, (frame, key) in enumerate(registered[failures + 3:], 4):
        record = json.loads(saved[key].read_bytes())
        assert record["frame_id"] == int(frame) and record["request_id"] == key
        assert record["reason"] == f"sample-{index}"
        check_webp(record, saved[key].with_name("image.webp").read_bytes())


def exercise(args, network, work, dns, mode):
    config, records = work / "config", work / "records"
    config.mkdir()
    records.mkdir()
    for name in ("mediamtx.yml", "sources.yaml"):
        shutil.copyfile(ROOT / "deploy" / name, config / name)
    shutil.copyfile(args.yunet, config / "yunet.onnx")
    (config / "audit.yaml").write_text(json.dumps(dict(version=1, audit=dict(
        id="scene", revision=1, prompt=PROMPT))))
    auth = dns == (mode == "chat_completions")
    # The test-only helpers use Python from the Dockerfile's build image.
    helper = ["--user", "1000:1000", "-v", f"{ROOT}/tests:/tests:ro", "-w", "/tests",
              "--entrypoint", "python3", args.helper, "-Bu", "remote_http.py"]
    server = docker("create", "--network", network, "--network-alias", DNS_NAME,
                    "-v", f"{work}:/case:ro", *helper, "--serve", mode, "yes" if auth else "no")
    try:
        host = DNS_NAME
        if not dns:
            docker("start", server)
            host = docker("inspect", "--format",
                          "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", server)
        url = f"http://{host}:8080" + ("/v1/" if dns else "")
        settings = dict(GATE_PUBLISH_USER="gate", GATE_PUBLISH_PASSWORD=secrets.token_hex(16),
                        AUDIT_SOURCE_ID="clip", VLM_MODEL_ID="test-model", VLM_API_MODE=mode,
                        VLM_TIMEOUT_SECONDS="1", VLM_BASE_URL=url)
        if auth:
            settings["VLM_API_KEY"] = TOKEN
        mounts = {config: "/etc/vision-gate,readonly", records: ARCHIVE,
                  args.video.resolve(strict=True): "/media/input/clip.mp4,readonly"}
        with instance(args.image, settings, mounts, network=network) as cid:
            docker("start", cid)
            wait(lambda: re.search(r"gate-vlm-client .* result=", docker("logs", cid)))
            if dns:
                # The name did not exist in Docker DNS during the first lookup.
                docker("start", server)
            docker("run", "--rm", "--network", f"container:{cid}", "-v", f"{work}:/case",
                   *helper, "--play")

            def drained():
                log = docker("logs", cid)
                return log.count(" registered") == log.count(" stored") + log.count(" infer_failed")

            wait(drained)
            docker("stop", "-t", "15", cid)
            verify(docker("logs", cid), docker("logs", server), records)
    finally:
        docker("rm", "-f", server)
    print(f"{'DNS' if dns else 'IP'} {mode}, auth={auth}, failures, recovery, playback and pairs passed")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--serve"]:
        serve(*sys.argv[2:])
    elif sys.argv[1:] == ["--play"]:
        play()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("image")
        parser.add_argument("video", type=Path)
        parser.add_argument("yunet", type=Path)
        parser.add_argument("--helper", default="rust:1.95.0-bookworm")
        args = parser.parse_args()
        network = "gate-test-" + secrets.token_hex(6)
        docker("network", "create", "--internal", network)
        try:
            for dns in (False, True):
                for mode in ("chat_completions", "responses"):
                    with tempfile.TemporaryDirectory() as tmp:
                        exercise(args, network, Path(tmp), dns, mode)
        finally:
            docker("network", "rm", network)
