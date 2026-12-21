import { startResults, resetResults, updateResults } from "./results.js";
import { setPort, stopViewer, toggleViewer, stream } from "./stream.js";
import { $, invoke, message, problem } from "./common.js";

let connected = false;
let busy = false;
let active = "connection";
let generation = 0;
let snapshot = null;
let editing = null;

function render() {
  $("offline").hidden = connected || active === "connection";
  $("settings").disabled = connected || busy;
  $("connect-button").disabled = busy;
  $("connect-button").className = connected ? "danger" : "primary";
  $("connect-button").querySelector("span").textContent =
    connected ? "연결 해제" : busy ? "연결 중…" : "연결";
  $("audit-controls").disabled = $("stream-controls").disabled = $("watch").disabled = !connected || busy;
  $("save").disabled = busy;
  $("add").disabled = !snapshot || snapshot.audits.length >= 32;
  $("editor").querySelector("[data-cancel]").disabled = busy;
  document.querySelectorAll("nav button").forEach(button => {
    if (button.dataset.page === active) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
    $(button.dataset.page).hidden = button.dataset.page !== active;
  });
}

function navigate(page) {
  active = page;
  render();
  window.scrollTo(0, 0);
  if (page === "results") updateResults();
}
document.querySelectorAll("nav button").forEach(button => {
  button.onclick = () => navigate(button.dataset.page);
});
$("to-connect").onclick = () => navigate("connection");

const sshMode = () => $("connect-form").elements.mode.value === "ssh";
function resultHost() {
  return sshMode() ? $("ssh-host").value.trim() : "127.0.0.1";
}
function inputs() {
  const ssh = sshMode();
  const password = $("ssh-password");
  const usePassword = ssh && $("ssh-auth").value === "password";
  $("ssh-fields").hidden = $("ssh-fields").disabled = !ssh;
  $("identity").parentElement.hidden = $("identity").disabled = usePassword;
  password.parentElement.hidden = password.disabled = !usePassword;
  password.required = usePassword;
  if (!usePassword) password.value = "";
  $("direct-host").hidden = ssh;
  $("result-fields").hidden = $("result-fields").disabled = !$("with-results").checked;
  $("result-host").placeholder = resultHost() || "SSH 호스트 주소";
  $("result-hint").textContent = ssh
    ? "결과는 SSH 터널을 거치지 않고 내부망에서 직접 받습니다. 비워 두면 SSH 호스트 주소를 사용합니다."
    : "GATE_RESULT_ADDR에 지정한 주소로 연결합니다.";
}
$("connect-form").oninput = inputs;
$("connect-form").onchange = inputs;

function status(text, state = "") {
  $("status").textContent = text;
  $("status").className = "status " + state;
}

async function disconnect(error) {
  ++generation;
  connected = false;
  busy = true;
  $("editor").close();
  $("confirmation").close("cancel");
  stopViewer();
  setPort(null);
  resetResults();
  setList(null);
  $("prompt").value = "";
  for (const name of ["queue", "audit", "stream", "viewer"]) message(name, "");
  status("연결 안 됨");
  navigate("connection");
  await invoke("disconnect").catch(() => {});
  busy = false;
  message("connect", error || "연결을 해제했습니다.", !!error);
  render();
}

function connectionConfig() {
  const config = {
    control_port: $("control-port").valueAsNumber,
    rtsp_port: $("rtsp-port").valueAsNumber,
    ssh: null
  };
  if (sshMode()) {
    config.ssh = {
      host: $("ssh-host").value.trim(), user: $("ssh-user").value.trim(),
      port: $("ssh-port").valueAsNumber
    };
    if ($("ssh-auth").value === "password") {
      config.ssh.password = $("ssh-password").value;
      $("ssh-password").value = "";
    } else {
      config.ssh.identity = $("identity").value.trim();
    }
  }
  return config;
}

async function receive() {
  await startResults($("result-host").value.trim() || resultHost(), $("result-port").valueAsNumber);
}
$("retry").onclick = receive;
$("connect-form").onsubmit = async event => {
  event.preventDefault();
  if (busy) return;
  if (connected) return disconnect();
  busy = true;
  status("연결 중…", "pending");
  message("connect", "");
  render();
  try {
    const info = await invoke("connect", { config: connectionConfig() });
    connected = true;
    ++generation;
    setPort(info.rtsp_port);
    status(sshMode() ? "SSH 연결됨" : "호스트 연결됨", "online");
    setList(info.audit);
    if (!info.audit.ok) message("audit", problem(info.audit), true);
    if ($("with-results").checked) await receive();
    busy = false;
    navigate("audit");
  } catch (error) {
    await disconnect(String(error));
  }
};

async function poll() {
  if (connected) {
    const current = generation;
    if (!busy) {
      try {
        await invoke("check");
      } catch (error) {
        if (current === generation) await disconnect(String(error));
      }
    }
    if (connected && current === generation) await updateResults();
  }
  setTimeout(poll, 1000);
}

// An operation is never retried. A transport error invalidates the link,
// while a negative server reply leaves it available for the next command.
async function send(request, target, success) {
  if (busy || !connected) return;
  busy = true;
  render();
  message(target, "요청 중…");
  let reply;
  try {
    reply = await invoke("control", { request });
  } catch (error) {
    await disconnect(String(error));
    return;
  }
  try {
    message(target, "");
    if (!reply.ok) message(target, problem(reply), true);
    else await success(reply);
  } catch (error) {
    message(target, String(error), true);
  } finally {
    busy = false;
    render();
  }
}

function confirmAction(action, text, handler) {
  const dialog = $("confirmation");
  $("confirm-title").textContent = action;
  $("confirm-text").textContent = text;
  $("confirm").textContent = action;
  dialog.returnValue = "";
  dialog.onclose = () => {
    if (dialog.returnValue === "ok") handler();
  };
  dialog.showModal();
}

function button(label, handler, icon) {
  const node = document.createElement("button");
  node.onclick = handler;
  if (icon) {
    node.className = "icon";
    node.title = label;
    node.setAttribute("aria-label", label);
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    const use = document.createElementNS(svg.namespaceURI, "use");
    use.setAttribute("href", "#" + icon);
    svg.append(use);
    node.append(svg);
  } else node.textContent = label;
  return node;
}

function setList(list) {
  snapshot = list?.ok && Array.isArray(list.audits) ? list : null;
  $("prompts").replaceChildren();
  $("version").textContent = snapshot ? `목록 버전 ${list.list_version}` : "";
  $("empty-audit").hidden = !!snapshot?.audits.length;
  $("empty-audit").textContent = !connected ? "연결 후 프롬프트 목록을 조회할 수 있습니다."
    : snapshot ? "등록된 프롬프트가 없습니다." : "프롬프트 목록을 불러오지 못했습니다.";
  if (!snapshot) return;
  list.audits.forEach(({ audit_id, revision }, index) => {
    const row = $("prompts").insertRow();
    const order = document.createElement("div");
    order.className = "buttons";
    const number = document.createElement("span");
    number.className = "order";
    number.textContent = index + 1;
    order.append(number);
    for (const offset of [-1, 1]) {
      const other = index + offset;
      const move = button(offset < 0 ? "위로 이동" : "아래로 이동", () => {
        const ids = list.audits.map(item => item.audit_id);
        [ids[other], ids[index]] = [ids[index], ids[other]];
        send({ op: "audit_reorder", list_version: list.list_version, order: ids }, "audit", setList);
      }, offset < 0 ? "up" : "down");
      move.disabled = other < 0 || other >= list.audits.length;
      order.append(move);
    }
    row.insertCell().append(order);
    row.insertCell().textContent = audit_id;
    row.insertCell().textContent = revision;
    const actions = document.createElement("div");
    actions.className = "buttons";
    const remove = button("삭제", () =>
      confirmAction("프롬프트 삭제", `‘${audit_id}’ (개정 ${revision})을 삭제할까요? 이미 등록된 프레임은 기존 기준으로 처리됩니다.`,
        () => send({ op: "audit_delete", audit_id, revision }, "audit", setList)));
    remove.className = "danger";
    actions.append(button("수정", () => edit({ audit_id, revision })), remove);
    row.insertCell().append(actions);
  });
}

function edit(item) {
  editing = item;
  $("editor-title").textContent = item ? "프롬프트 수정" : "프롬프트 추가";
  $("audit-id").value = item?.audit_id ?? "";
  $("audit-id").readOnly = !!item;
  $("prompt").value = "";
  $("edit-hint").textContent = item
    ? `서버에서 기존 본문을 제공하지 않습니다. 개정 ${item.revision}을 대체할 전체 본문을 입력하세요.`
    : "ID는 최대 64바이트, 본문은 JSON 문자열 기준 최대 16 KiB입니다.";
  message("edit", "");
  $("editor").showModal();
  $(item ? "prompt" : "audit-id").focus();
}

$("refresh").onclick = () => send({ op: "audit_list" }, "audit", setList);
$("add").onclick = () => edit(null);
$("editor").querySelector("[data-cancel]").onclick = () => $("editor").close();
$("editor").oncancel = event => { if (busy) event.preventDefault(); };
$("editor").onclose = () => { $("prompt").value = ""; };
$("edit-form").onsubmit = event => {
  event.preventDefault();
  const audit_id = $("audit-id").value;
  const prompt = $("prompt").value;
  const size = text => new TextEncoder().encode(text).length;
  if (!audit_id.trim() || size(audit_id) > 64) return message("edit", "ID는 공백이 아닌 64바이트 이내의 값이어야 합니다.", true);
  if (!prompt.trim() || size(JSON.stringify(prompt)) > 16384) return message("edit", "본문을 입력하고 JSON 문자열 크기를 16 KiB 이내로 맞추세요.", true);
  const command = editing ? {op: "audit_update", ...editing, prompt} : {op: "audit_add", audit_id, prompt};
  send(command, "edit", reply => {
    $("editor").close();
    setList(reply);
    message("audit", editing ? "프롬프트를 수정했습니다." : "프롬프트를 추가했습니다.");
  });
};
for (const op of ["pause", "resume"]) {
  $(op).onclick = () => send({ op: "audit_" + op }, "queue", reply =>
    message("queue", reply.paused ? "새 프레임 등록을 일시정지했습니다." : "새 프레임 등록을 재개했습니다."));
}
$("clear").onclick = () => confirmAction("큐 비우기",
  "대기 중인 프레임을 모두 삭제할까요? 진행 중인 판정, 저장 기록과 일시정지 상태는 유지됩니다.",
  () => send({ op: "audit_queue_clear" }, "queue", reply =>
    message("queue", `대기 프레임 ${reply.cleared_frames}건을 삭제했습니다.`)));

$("watch").onclick = toggleViewer;
$("stream-form").onsubmit = event => {
  event.preventDefault();
  stream(event.submitter?.value || "start", send);
};
inputs();
render();
poll();
