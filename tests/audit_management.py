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
import select
import shutil
import tempfile
import threading

from container import ARCHIVE, SPOOL, docker, instance
from integration import HOST, ROOT, Model, Player, command, connect, port, read_pair, saved_frames, wait

STATE = "/var/lib/vision-gate/config"


def issue(client, op, **fields):
    client.sendall(json.dumps(dict(op=op, **fields), ensure_ascii=False).encode() + b"\n")
    with client.makefile("rb") as reply:
        data = json.loads(reply.readline(65536))
    assert set(data) <= {"ok", "list_version", "audits", "error", "cleared_frames", "paused"}
    for item in data.get("audits", []):
        assert set(item) == {"audit_id", "revision"}
    return data


def admission(client, paused):
    op = "audit_pause" if paused else "audit_resume"
    assert issue(client, op) == {"ok": True, "paused": paused}


def wait_skipped(cid):
    count = docker("logs", cid).count(" audit_paused")
    wait(lambda: docker("logs", cid).count(" audit_paused") > count)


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
            admission(a, True)
            assert issue(b, "audit_queue_clear") == {"ok": True, "cleared_frames": 2}
            assert issue(a, "audit_list")["list_version"] == 4
            wait_skipped(cid)
            assert issue(b, "audit_queue_clear") == {"ok": True, "cleared_frames": 0}
            assert before != player.next_frame()
            assert server.calls == 1
            server.release.set()
            first = read_pair(reader, work / "records")
            assert issue(a, "audit_add", audit_id="light", prompt="check light")["ok"]
            admission(b, False)
            second = read_pair(reader, work / "records")
        assert first["frame_id"] < second["frame_id"]
        assert len(first["results"]) == 1 and len(second["results"]) == 3
        decisions = first["results"] + second["results"]
        assert [r["reason"] for r in decisions] == ["sample-1", "sample-2", "sample-3", "sample-4"]
        assert [(r["audit_id"], r["revision"]) for r in decisions] == [
            ("door_closed", 1), ("path", 1), ("door_closed", 2), ("light", 1)]
        assert len({r["request_id"] for r in decisions}) == 4
        assert observed[1][0] == "check pathway" and observed[2][0] == winner
        assert observed[3][0] == "check light"
        assert observed[1][1] == observed[2][1] == observed[3][1] and not server.overlap
        assert issue(a, "audit_delete", audit_id="light", revision=1)["ok"]
        assert issue(a, "audit_delete", audit_id="door_closed", revision=2)["ok"]
        empty = issue(b, "audit_delete", audit_id="path", revision=1)
        assert empty == {"ok": True, "list_version": 8, "audits": []}
        issue(a, "audit_queue_clear")
        assert issue(b, "audit_queue_clear") == {"ok": True, "cleared_frames": 0}
        assert command(a, "stop")["ok"]
    docker("stop", "-t", "15", cid)
    logs = docker("logs", cid)
    assert "check pathway" not in logs and winner not in logs
    ids = re.findall(r'gate-audit .*?request="([^"]+)" registered', logs)
    assert ids[0] == decisions[0]["request_id"] and ids[3] == decisions[1]["request_id"]
    for key in ids[1:3]:
        assert f'request_id="{key}"' not in logs


def exercise_pause(cid, server, work, ports):
    control, rtsp, result = ports
    observed = []
    allow_frame = threading.Semaphore(0)

    def observe(prompt, image):
        observed.append((prompt, hashlib.sha256(image).digest()))
        # Hold the first frame at prompt B, then two resumed frames at A.
        if len(observed) in (2, 7, 9):
            assert allow_frame.acquire(timeout=15)

    def registrations():
        return re.findall(r'gate-audit source="clip" session="(\d+)" frame=(\d+) '
                          r'request="([^"]+)" registered', docker("logs", cid))

    def start_feed(client):
        assert command(client, "start", "feed", long_edge_px=320, fps=10)["ok"]

    server.observe = observe
    server.calls = 0
    server.release.clear()
    docker("start", cid)
    with wait(lambda: connect(control)) as a, connect(control) as b, \
            wait(lambda: connect(result)) as tcp, tcp.makefile("rb") as reader:
        # The RTSP input has no publisher until both prompts are installed.
        wait(lambda: "gate-ingest source=clip " in docker("logs", cid))
        for key in ("A", "B"):
            assert issue(a, "audit_add", audit_id=key, prompt="check " + key)["ok"]
        for paused in (True, False):
            admission(a, paused)
            admission(b, paused)
        assert issue(a, "audit_list")["list_version"] == 2
        start_feed(a)
        wait(lambda: server.calls == 1)
        assert command(a, "start", long_edge_px=320, fps=10)["ok"]
        wait(lambda: len(registrations()) == 3)
        admission(a, True)
        wait_skipped(cid)
        first = registrations()
        assert len(first) == 3
        docker("cp", f"{cid}:{SPOOL}", str(work / "waiting"))
        assert [f.name for f in (work / "waiting").iterdir()] == [
            f"gate-audit-{first[2][2]}.pending"]
        assert command(b, "update", fps=12)["ok"]
        with contextlib.closing(Player(rtsp)) as player:
            player.play()
            assert player.next_frame() != player.next_frame()
        assert server.calls == 1 and not any((work / "records").rglob("*.json"))
        server.release.set()
        wait(lambda: server.calls == 2)
        # No partial frame may be stored or delivered while B is pending.
        assert not select.select([tcp], [], [], 0.1)[0]
        assert not any((work / "records").glob("*/*"))
        allow_frame.release()
        records = [read_pair(reader, work / "records") for _ in range(3)]
        wait_skipped(cid)
        assert registrations() == first and server.calls == 6
        docker("cp", f"{cid}:{SPOOL}", str(work / "drained"))
        assert not any((work / "drained").iterdir())

        # Fill both waiting slots before pausing, then drain exactly one
        # frame while paused to leave one waiting job and one free slot.
        admission(b, False)
        wait(lambda: len(registrations()) == 6)
        admission(a, True)
        change = issue(b, "audit_update", audit_id="A", revision=1, prompt="updated A")
        assert change["list_version"] == 3
        wait_skipped(cid)
        assert len(registrations()) == 6 and server.calls == 7
        allow_frame.release()
        wait(lambda: server.calls == 9)
        # Only the new job admitted after resume should use the updated prompt.
        admission(b, False)
        wait(lambda: len(registrations()) == 7)
        admission(a, True)
        assert server.calls == 9
        allow_frame.release()
        records.extend(read_pair(reader, work / "records") for _ in range(4))
        assert command(a, "stop")["ok"]

        # Restart the upstream publisher without restarting gate-audit.
        assert command(b, "stop", "feed")["ok"]
        wait(lambda: "state=disconnected" in docker("logs", cid))
        start_feed(a)
        wait(lambda: "frame=1 request=null audit_paused" in docker("logs", cid))
        assert issue(a, "audit_list") == change
        assert command(b, "stop", "feed")["ok"]
        # No duplicate delivery in either the buffered reader or the socket.
        tcp.settimeout(0.2)
        with contextlib.suppress(TimeoutError):
            assert not reader.peek(1)
    docker("stop", "-t", "15", cid)
    accepted = registrations()
    assert len(accepted) == 7 and server.calls == 14 and not server.overlap
    logs = docker("logs", cid)
    skipped = re.findall(r'gate-audit source="clip" session="(\d+)" frame=(\d+) '
                         r'request=null audit_paused', logs)
    assert len({session for session, _, _ in accepted}) == 1
    assert len({session for session, _ in skipped}) == 2
    assert set(skipped).isdisjoint((session, frame) for session, frame, _ in accepted)
    frames = [int(frame) for _, frame, _ in accepted]
    assert frames == sorted(set(frames))
    assert len({digest for _, digest in observed}) == 7
    assert [prompt for prompt, _ in observed] == ["check A", "check B"] * 6 + ["updated A", "check B"]
    assert all(prompt not in logs for prompt, _ in observed)
    saved = saved_frames(work / "records")
    assert len(saved) == len(records) == 7
    for i, (session, frame, request) in enumerate(accepted):
        assert observed[2 * i][1] == observed[2 * i + 1][1]
        assert records[i] == saved[session, int(frame)]
        assert len(records[i]["results"]) == 2
        for j, key in enumerate(("A", "B")):
            record = records[i]["results"][j]
            assert record["reason"] == f"sample-{2 * i + j + 1}"
            assert record["audit_id"] == key
            assert record["revision"] == (2 if i == 6 and j == 0 else 1)
            assert record["request_id"] == (request if j == 0 else request + "-2")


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
            assert issue(client, "audit_list") == {"ok": True, "list_version": 8, "audits": []}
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

    # Re-ingest the public video via RTSP so we can disconnect and reconnect it.
    work = work / "pause"
    work.mkdir()
    (work / "records").mkdir()
    (work / "state").mkdir(mode=0o700)
    (config / "audit.yaml").unlink()
    (config / "sources.yaml").write_text(json.dumps({"version": 1, "sources": [
        dict(source_id="feed", kind="video", adapter="file", endpoint="/media/input/clip.mp4"),
        dict(source_id="clip", kind="camera", adapter="rtsp", endpoint=f"rtsp://{HOST}:{ports[1]}/feed")
    ]}))
    with (config / "mediamtx.yml").open("a") as media:
        media.write("  feed: {}\n")
    # One 320x180 RGB frame plus its inference copy fits in RAM, two do not.
    settings["AUDIT_QUEUE_MEMORY_BYTES"] = "524288"
    mounts = {config: "/etc/vision-gate,readonly", work / "records": ARCHIVE, work / "state": STATE,
              video.resolve(strict=True): "/media/input/clip.mp4,readonly"}
    with instance(image, settings, mounts) as cid:
        exercise_pause(cid, server, work, ports)
    print("Audit pause, memory/disk drain, resume order, prompt snapshots and reconnect passed")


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
