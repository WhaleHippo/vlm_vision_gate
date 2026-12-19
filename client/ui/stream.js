import { $, invoke, message } from "./common.js";

let port = null;
let playing = "";
let generation = 0;

function url() {
  const source = playing || $("source").value;
  $("rtsp-url").textContent = port && /^[A-Za-z0-9_-]{1,64}$/.test(source)
    ? `rtsp://127.0.0.1:${port}/${source}` : "";
}

$("source").oninput = url;
export function setPort(value) {
  port = value;
  url();
}

export function stopViewer() {
  ++generation;
  playing = "";
  $("video-view").hidden = true;
  $("video-view").width = 0;
  $("empty-video").hidden = false;
  $("empty-video").querySelector("span").textContent = "송출을 시작하거나 송출 중인 채널을 재생하세요.";
  $("watch").textContent = "재생";
  message("viewer", "");
  url();
}

async function draw(bytes, token) {
  const blob = new Blob([bytes], {type: "image/jpeg"});
  const src = URL.createObjectURL(blob);
  try {
    const image = new Image();
    image.src = src;
    await image.decode();
    if (token !== generation) return;
    const canvas = $("video-view");
    if (canvas.width !== image.width || canvas.height !== image.height) {
      canvas.width = image.width;
      canvas.height = image.height;
    }
    canvas.getContext("2d").drawImage(image, 0, 0);
    $("empty-video").hidden = true;
    canvas.hidden = false;
  } finally {
    URL.revokeObjectURL(src);
  }
}

async function watch(source) {
  stopViewer();
  const token = generation;
  playing = source;
  $("watch").textContent = "재생 닫기";
  $("empty-video").querySelector("span").textContent = "영상 수신 중…";
  url();
  try {
    await invoke("preview", {source});
    while (token === generation) {
      const bytes = await invoke("frame");
      if (token !== generation) return;
      if (bytes.byteLength && !$("stream").hidden) await draw(bytes, token);
      await new Promise(resolve => setTimeout(resolve, $("stream").hidden ? 700 : 24));
    }
  } catch (error) {
    if (token !== generation) return;
    stopViewer();
    message("viewer", `재생이 중단되었습니다. 채널 송출과 RTSP 포트를 확인하세요. (${error})`, true);
    await invoke("preview", {source: null});
  }
}

export function toggleViewer() {
  if (playing) {
    stopViewer();
    return invoke("preview", {source: null});
  }
  if ($("source").reportValidity()) watch($("source").value);
}

export function stream(op, send) {
  if (!$("source").reportValidity()) return;
  const source_id = $("source").value;
  const request = {op, source_id};
  if (op !== "stop") {
    request.long_edge_px = $("edge").valueAsNumber;
    request.bitrate_bps = $("bitrate").valueAsNumber;
    request.fps = $("fps").valueAsNumber;
  }
  send(request, "stream", async reply => {
    if (op === "stop") {
      if (playing === source_id) await toggleViewer();
      message("stream", `${source_id} 송출을 중지했습니다.`);
    } else {
      message("stream", `${source_id} · 긴 변 ${reply.long_edge_px}px · ${reply.bitrate_bps} bit/s · 최대 ${reply.fps} FPS 적용`);
      watch(source_id);
    }
  });
}
