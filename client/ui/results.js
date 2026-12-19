import { $, invoke, message } from "./common.js";

let receiver = 0;
let selection = 0;
let enabled = false;
let items = [];
let current = null;
let photoUrl = null;

function feedStatus(state, text, error) {
  $("feed-status").textContent = text;
  $("feed-status").className = "status " + state;
  $("retry").hidden = !error;
  message("feed", error || "", !!error);
  const failed = state === "error";
  document.querySelector('[data-page="results"]').classList.toggle("warning", failed);
  message("connect", failed ? "결과 수신 실패 · 판정 결과 탭에서 다시 연결하세요." : text, failed);
}

function clearDetail(text) {
  ++selection;
  current = null;
  $("record").hidden = true;
  $("empty-results").hidden = false;
  $("empty-results").querySelector("span").textContent = text;
  $("photo-view").removeAttribute("src");
  $("frame-title").textContent = "";
  $("received").textContent = "";
  $("image-info").textContent = "";
  $("json").textContent = "";
  $("decisions").replaceChildren();
  if (photoUrl) URL.revokeObjectURL(photoUrl);
  photoUrl = null;
}

export function resetResults() {
  ++receiver;
  enabled = false;
  items = [];
  $("records").replaceChildren();
  $("count").textContent = "";
  $("follow").checked = true;
  $("follow").disabled = true;
  clearDetail("연결 설정에서 판정 결과 수신을 선택하세요.");
  feedStatus("", "수신 안 함");
}

export async function startResults(host, port) {
  resetResults();
  const token = receiver;
  clearDetail("연결 후 새로 저장된 사진과 판정 결과가 표시됩니다.");
  feedStatus("pending", "수신 연결 중…");
  try {
    await invoke("receive", { host, port });
    if (token !== receiver) return;
    enabled = true;
    await updateResults();
  } catch (error) {
    if (token === receiver) feedStatus("error", "수신 실패", String(error));
  }
}

function node(tag, text, style) {
  const element = document.createElement(tag);
  element.textContent = text;
  if (style) element.className = style;
  return element;
}

function highlight() {
  for (const row of $("records").children) {
    if (Number(row.dataset.id) === current) row.setAttribute("aria-current", "true");
    else row.removeAttribute("aria-current");
  }
}

async function select(id) {
  if (current === id) return;
  const token = ++selection;
  current = id;
  highlight();
  try {
    const [frame, bytes] = await Promise.all([invoke("detail", {id}), invoke("photo", {id})]);
    if (token !== selection) return;
    $("frame-title").textContent = `${frame.source_id} · #${frame.frame_id}`;
    $("received").textContent = frame.received_at.replace("T", " ").replace("+09:00", " KST");
    const {width, height, face_status, face_error} = frame.image;
    const faces = {blurred: "얼굴 블러 적용", no_face: "얼굴 미검출 · 원본", fallback: "얼굴 처리 실패 · 원본"};
    $("image-info").textContent = `${width} × ${height} · ${faces[face_status]}` + (face_error ? ` (${face_error})` : "");
    $("photo-view").onerror = () => {
      if (token === selection) $("image-info").textContent = "WebP 사진을 표시할 수 없습니다.";
    };
    if (photoUrl) URL.revokeObjectURL(photoUrl);
    photoUrl = URL.createObjectURL(new Blob([bytes], {type: "image/webp"}));
    $("photo-view").src = photoUrl;
    $("decisions").replaceChildren();
    for (const decision of frame.results) {
      const item = node("div", "", "decision");
      const title = node("div", "", "row");
      const name = node("strong", decision.audit_id);
      name.append(node("small", "개정 " + decision.revision));
      title.append(name, node("strong", decision.verdict, decision.verdict));
      item.append(title, node("p", decision.reason));
      $("decisions").append(item);
    }
    $("json").textContent = JSON.stringify(frame, null, 2);
    $("empty-results").hidden = true;
    $("record").hidden = false;
  } catch (error) {
    if (token === selection) clearDetail(String(error));
  }
}

function populate() {
  $("count").textContent = items.length;
  $("follow").disabled = !items.length;
  const rows = items.map(item => {
    const row = node("button", "");
    row.dataset.id = item.id;
    row.append(node("span", `${item.source_id} · #${item.frame_id}`, "source"),
      node("time", item.received_at.slice(11, 23)));
    const counts = node("span", "", "counts");
    for (const verdict of ["pass", "fail", "unknown"]) {
      if (item[verdict]) counts.append(node("span", `${verdict} ${item[verdict]}`, verdict));
    }
    row.append(counts);
    row.onclick = () => {
      $("follow").checked = false;
      select(item.id);
    };
    return row;
  });
  $("records").replaceChildren(...rows);
  if ($("follow").checked) $("records").parentElement.scrollTop = 0;
  else if (!items.some(row => row.id === current)) clearDetail("선택한 프레임이 수신 목록에서 만료되었습니다.");
  highlight();
}

$("follow").onchange = () => {
  if ($("follow").checked && items.length) {
    $("records").parentElement.scrollTop = 0;
    select(items[0].id);
  }
};

export async function updateResults() {
  if (!enabled) return;
  const token = receiver;
  try {
    const data = await invoke("history");
    if (token !== receiver || !data) return;
    if (data.error && $("retry").hidden) feedStatus("error", "수신 중단", data.error);
    else if (data.state === "connected" && !$("feed-status").classList.contains("online")) {
      feedStatus("online", "수신 연결됨");
    }
    if (data.items[0]?.id !== items[0]?.id) {
      items = data.items;
      populate();
    }
    if (!$("results").hidden && $("follow").checked && items.length) await select(items[0].id);
  } catch (error) {
    if (token === receiver) feedStatus("error", "수신 실패", String(error));
  }
}
