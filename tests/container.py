"""Exercise the host-native Docker image and its restart and mount boundaries."""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile
import threading

from integration import HOST, ROOT, Model, Player, command, connect, port, read_pair, saved_frames, wait

SPOOL = "/var/spool/vision-gate/audit"
ARCHIVE = "/var/lib/vision-gate/audit"


def docker(*args, env=None):
    return subprocess.check_output(["docker", *args], env=env, text=True,
                                   stderr=subprocess.STDOUT).strip()


@contextlib.contextmanager
def instance(image, settings, mounts, *, network="host"):
    options = ["--network", network]
    for key in settings:
        options.extend(["--env", key])
    for source, destination in mounts.items():
        options.extend(["--mount", f"type=bind,src={source},dst={destination}"])
    cid = docker("create", *options, image, env={**os.environ, **settings})
    try:
        yield cid
    finally:
        docker("rm", "-f", cid)


def check(image, video, model, work, server):
    config = work / "config"
    storage = work / "storage"
    config.mkdir()
    storage.mkdir()
    for name in ["audit.yaml", "mediamtx.yml", "sources.yaml"]:
        shutil.copyfile(ROOT / "deploy" / name, config / name)
    shutil.copyfile(model, config / "yunet.onnx")
    control, rtsp, result = port(), port(), port()
    settings = dict(GATE_CONTROL_ADDR=f"{HOST}:{control}", GATE_RTSP_ADDR=f"{HOST}:{rtsp}",
                    GATE_RESULT_ADDR=f"{HOST}:{result}", GATE_PUBLISH_USER="gate",
                    GATE_PUBLISH_PASSWORD=secrets.token_hex(16), AUDIT_SOURCE_ID="clip",
                    AUDIT_QUEUE_MEMORY_BYTES="1", VLM_MODEL_ID="test",
                    VLM_BASE_URL=f"http://{HOST}:{server.server_port}/v1",
                    GATE_TEST_STORAGE_DIR="/must-be-ignored")
    mounts = {config: "/etc/vision-gate,readonly", storage: ARCHIVE,
              video.resolve(strict=True): "/media/input/clip.mp4,readonly"}
    stale = work / "gate-audit-req-111-222.pending"
    stale.write_bytes(b"preceding run")
    with instance(image, settings, mounts) as cid:
        actual = json.loads(docker("inspect", cid, "--format", "{{json .Mounts}}"))
        assert all(not Path(SPOOL).is_relative_to(m["Destination"]) for m in actual)
        docker("start", cid)
        with wait(lambda: connect(control)) as ctl, wait(lambda: connect(result)) as tcp:
            wait(lambda: server.calls == 1)
            assert command(ctl, "start", long_edge_px=320)["ok"]
            with contextlib.closing(Player(rtsp)) as player:
                player.play()
                assert player.next_frame() != player.next_frame()
            wait(lambda: docker("logs", cid).count(" registered") >= 2)
            # A regular process with the image's default UID and GID must
            # fail while traversing the spool, before looking up sources.yaml.
            try:
                docker("exec", "--env", f"GATE_CONFIG_DIR={SPOOL}", cid, "/bin/gate-supervisor")
            except subprocess.CalledProcessError as exc:
                assert "PermissionDenied" in exc.output, exc.output
            else:
                raise AssertionError("non-audit user could traverse the private spool")
            docker("cp", f"{cid}:{SPOOL}", str(work / "before"))
            assert any((work / "before").glob("*.pending"))
            server.release.set()
            with tcp.makefile("rb") as stream:
                first = read_pair(stream, storage)
            assert command(ctl, "stop")["ok"]
        docker("stop", "-t", "15", cid)
        assert docker("inspect", cid, "--format", "{{.State.ExitCode}}") == "0"
        old = saved_frames(storage)
        assert old[first["session_id"], first["frame_id"]] == first
        files = {p: p.read_bytes() for p in storage.glob("*/*") if p.is_file()}
        previous = server.calls
        docker("cp", str(stale), f"{cid}:{SPOOL}/")
        docker("start", cid)
        wait(lambda: server.calls > previous)
        docker("cp", f"{cid}:{SPOOL}", str(work / "after"))
        assert not (work / "after" / stale.name).exists()
        wait(lambda: any(p not in files for p in storage.glob("????-??-??/[0-9]*.json")))
        docker("stop", "-t", "15", cid)
        assert all(p.read_bytes() == raw for p, raw in files.items())
        assert any(session != first["session_id"] for session, _ in saved_frames(storage))
    # A mistaken bind over the spool must not expose or delete host files.
    mounted = work / "mounted"
    mounted.mkdir(mode=0o700)
    shutil.copyfile(stale, mounted / stale.name)
    previous = server.calls
    with instance(image, settings, {**mounts, mounted: SPOOL}) as cid:
        docker("start", cid)
        wait(lambda: "AUDIT_SPOOL_DIR preparation failed" in docker("logs", cid))
        wait(lambda: "state=ready" in docker("logs", cid))
        assert server.calls == previous
        assert (mounted / stale.name).read_bytes() == stale.read_bytes()
        docker("stop", "-t", "15", cid)
    print("Container playback, result delivery, restart and mount isolation passed")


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
