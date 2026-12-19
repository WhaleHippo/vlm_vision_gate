"""Exercise the TCP management contract against the host-native Docker image."""
import argparse
import concurrent.futures
import contextlib
import hashlib
import http.server
import json
from pathlib import Path
import re
import secrets
import shutil
import tempfile
import threading

from container import ARCHIVE, SPOOL, docker, instance
from integration import HOST, ROOT, Model, Player, command, connect, port, read_pair, wait

STATE = "/var/lib/vision-gate/config"


def issue(client, op, **fields):
    client.sendall(json.dumps(dict(op=op, **fields), ensure_ascii=False).encode() + b"\n")
    with client.makefile("rb") as reply:
        data = json.loads(reply.readline(65536))
    assert set(data) <= {"ok", "list_version", "audits", "error", "cleared_frames"}
    for item in data.get("audits", []):
        assert set(item) == {"audit_id", "revision"}
    return data


def edit(a, b):
    # Both editors have read revision 1. Exactly one can commit.
    race = threading.Barrier(2)

    def update(client, prompt):
        race.wait(timeout=4)
        return issue(client, "audit_update", audit_id="door_closed", revision=1, prompt=prompt)

    choices = ["first revision " + "검사" * 1000, "alternate revision " + "점검" * 1000]
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(update, (a, b), choices))
    winner, = [i for i, reply in enumerate(results) if reply["ok"]]
    assert results[1 - winner] == {"ok": False, "error": "revision_conflict"}
    assert results[winner]["list_version"] == 2
    added = issue(a, "audit_add", audit_id="path", prompt="check pathway")
    assert added["list_version"] == 3
    order = ["path", "door_closed"]
    for invalid, version, error in [(order, 2, "list_version_conflict"),
                                    (["path", "path"], 3, "invalid_order")]:
        assert issue(b, "audit_reorder", order=invalid, list_version=version)["error"] == error
        assert issue(a, "audit_list") == added

    def reorder(client):
        race.wait(timeout=4)
        return issue(client, "audit_reorder", order=order, list_version=3)

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        changes = list(pool.map(reorder, (a, b)))
    assert sorted(changes, key=lambda r: r["ok"]) == [
        {"ok": False, "error": "list_version_conflict"},
        {"ok": True, "list_version": 4, "audits": [
            {"audit_id": "path", "revision": 1}, {"audit_id": "door_closed", "revision": 2}]},
    ]
    return choices[winner]


def exercise(cid, server, work, ports, observed):
    control, rtsp, result = ports
    docker("start", cid)
    with wait(lambda: connect(control)) as a, connect(control) as b, \
            wait(lambda: connect(result)) as tcp, tcp.makefile("rb") as reader:
        wait(lambda: server.calls == 1)
        assert command(a, "start", long_edge_px=320, fps=10)["ok"]
        assert issue(b, "audit_list") == {"ok": True, "list_version": 1,
                                          "audits": [{"audit_id": "door_closed", "revision": 1}]}
        with contextlib.closing(Player(rtsp)) as player:
            player.play()
            before = player.next_frame()
            winner = edit(a, b)
            # The first HTTP request is stalled and the waiting queue is capped at two.
            wait(lambda: docker("logs", cid).count(" registered") >= 3)
            docker("cp", f"{cid}:{SPOOL}", str(work / "spilled"))
            assert len(list((work / "spilled").glob("*.pending"))) == 2
            assert issue(b, "audit_queue_clear") == {"ok": True, "cleared_frames": 2}
            assert issue(a, "audit_list")["list_version"] == 4
            assert before != player.next_frame()
            assert server.calls == 1
            server.release.set()
            records = [read_pair(reader, work / "records") for _ in range(3)]
        assert [r["reason"] for r in records] == ["sample-1", "sample-2", "sample-3"]
        assert [(r["audit_id"], r["revision"]) for r in records] == [
            ("door_closed", 1), ("path", 1), ("door_closed", 2)]
        assert len({r["request_id"] for r in records}) == 3
        assert records[0]["frame_id"] < records[1]["frame_id"] == records[2]["frame_id"]
        assert observed[1][0] == "check pathway" and observed[2][0] == winner
        assert observed[1][1] == observed[2][1] and not server.overlap
        assert issue(a, "audit_delete", audit_id="door_closed", revision=2)["ok"]
        empty = issue(b, "audit_delete", audit_id="path", revision=1)
        assert empty == {"ok": True, "list_version": 6, "audits": []}
        issue(a, "audit_queue_clear")
        assert issue(b, "audit_queue_clear") == {"ok": True, "cleared_frames": 0}
        assert command(a, "stop")["ok"]
    docker("stop", "-t", "15", cid)
    logs = docker("logs", cid)
    assert "check pathway" not in logs and winner not in logs
    ids = re.findall(r'gate-audit .*?request="([^"]+)" registered', logs)
    assert ids[0] == records[0]["request_id"] and ids[3] == records[1]["request_id"]
    for key in ids[1:3]:
        assert f'request_id="{key}"' not in logs


def check(image, video, model, work, server):
    config, storage, state = (work / name for name in ["config", "records", "state"])
    for folder in (config, storage, state):
        folder.mkdir(mode=0o700)
    for name in ("audit.yaml", "sources.yaml", "mediamtx.yml"):
        shutil.copyfile(ROOT / "deploy" / name, config / name)
    shutil.copyfile(model, config / "yunet.onnx")
    ports = port(), port(), port()
    settings = dict(GATE_CONTROL_ADDR=f"{HOST}:{ports[0]}", GATE_RTSP_ADDR=f"{HOST}:{ports[1]}",
                    GATE_RESULT_ADDR=f"{HOST}:{ports[2]}", GATE_PUBLISH_USER="gate",
                    GATE_PUBLISH_PASSWORD=secrets.token_hex(16), AUDIT_SOURCE_ID="clip",
                    AUDIT_QUEUE_MAX_ITEMS="2", AUDIT_QUEUE_MEMORY_BYTES="1",
                    VLM_MODEL_ID="test", VLM_BASE_URL=f"http://{HOST}:{server.server_port}/v1")
    mounts = {config: "/etc/vision-gate,readonly", storage: ARCHIVE, state: STATE,
              video.resolve(strict=True): "/media/input/clip.mp4,readonly"}
    observed = []
    server.observe = lambda prompt, image: observed.append((prompt, hashlib.sha256(image).digest()))
    with instance(image, settings, mounts) as cid:
        exercise(cid, server, work, ports, observed)
    # Recreate the container. An empty saved list takes precedence over the seed.
    previous = server.calls
    with instance(image, settings, mounts) as cid:
        docker("start", cid)
        with wait(lambda: connect(ports[0])) as client:
            wait(lambda: "state=ready" in docker("logs", cid))
            assert issue(client, "audit_list") == {"ok": True, "list_version": 6, "audits": []}
            assert server.calls == previous
            added = issue(client, "audit_add", audit_id="path", prompt="new pathway")
            assert added["audits"] == [{"audit_id": "path", "revision": 2}]
            assert issue(client, "audit_delete", audit_id="path", revision=1)["error"] == "revision_conflict"
            wait(lambda: server.calls > previous)
            assert observed[previous][0] == "new pathway"
        docker("stop", "-t", "15", cid)
    saved = (state / "audits.yaml").read_bytes()
    with instance(image, settings, {**mounts, state: STATE + ",readonly"}) as cid:
        docker("start", cid)
        with wait(lambda: connect(ports[0])) as client:
            wait(lambda: "state=ready" in docker("logs", cid))
            failed = issue(client, "audit_delete", audit_id="path", revision=2)
            assert failed == {"ok": False, "error": "state_write_failed"}
            assert issue(client, "audit_list") == added
            assert (state / "audits.yaml").read_bytes() == saved
        docker("stop", "-t", "15", cid)
    print("Audit TCP concurrency, clear, sequential calls, delivery, recreation and write failure passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image")
    parser.add_argument("video", type=Path)
    parser.add_argument("yunet", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer((HOST, 0), Model) as fixture:
        fixture.release = threading.Event()
        fixture.idle = threading.Lock()
        fixture.calls = 0
        fixture.overlap = False
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        try:
            check(args.image, args.video, args.yunet, Path(tmp), fixture)
        finally:
            fixture.release.set()
            fixture.shutdown()
