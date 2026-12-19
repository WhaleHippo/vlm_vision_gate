export const $ = id => document.getElementById(id);
export const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);

export function message(name, text, error = false) {
  const line = $(name + "-message");
  line.textContent = text;
  line.classList.toggle("error", error);
}

const errors = {
  audit_disabled: "판정이 비활성화되어 있습니다. AUDIT_SOURCE_ID를 확인하세요.",
  audit_unavailable: "판정 모듈이 준비되지 않았습니다.",
  audit_limit: "프롬프트는 최대 32개입니다.",
  audit_exists: "이미 사용 중인 ID입니다.",
  audit_not_found: "프롬프트가 없습니다. 목록을 새로고침하세요.",
  revision_conflict: "다른 연결에서 수정했습니다. 취소 후 목록을 새로고침하세요.",
  list_version_conflict: "목록이 변경되었습니다. 새로고침 후 다시 확인하세요.",
  state_write_failed: "프롬프트 저장 경로의 쓰기 권한과 여유 공간을 확인하세요.",
  audit_timeout: "응답 시간이 초과되었습니다. 재시도 전에 적용 여부를 확인하세요.",
  unknown_source: "등록되지 않은 입력 ID입니다.",
  already_started: "이미 송출 중입니다. 재생을 누르세요.",
  not_streaming: "송출 중인 채널이 아닙니다.",
  input_ended: "입력 영상이 끝났습니다.",
  unavailable: "입력 또는 MediaMTX가 준비되지 않았습니다.",
  busy: "서버가 다른 요청을 처리 중입니다."
};

export function problem(reply) {
  const code = reply.error;
  if (code === "spool_cleanup_failed") return `대기 프레임 ${reply.cleared_frames}건을 제거했지만 임시 파일 정리에 실패했습니다. (${code})`;
  return `${errors[code] || "요청에 실패했습니다."} (${code})`;
}
