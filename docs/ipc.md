# 프로세스 간 통신

이 문서는 한 Linux 컨테이너 안의 **자체 Rust 바이너리 사이**에서 쓰는 통신 규격을 설명한다. 외부 연결은 [송출 제어·MediaMTX 재생](streaming.md)과 [판정 결과·사진 TCP 수신](storage.md#tcp-판정-결과-수신)에서 각각 설명한다. `gate-vlm-client`는 설정한 로컬 또는 외부 HTTP 서버 한 곳의 [OpenAI 호환 API](audit.md#vlm의-openai-호환-api)를 호출한다.

## 통신 방식

- 제어 메시지와 프레임 메타데이터는 [Unix 도메인 소켓](https://man7.org/linux/man-pages/man7/unix.7.html)의 `SOCK_SEQPACKET`으로 보낸다. 패킷 하나에 버전과 종류가 있는 UTF-8 JSON 객체 한 개를 담는다.
- 이미지 바이트와 프레임별 판정 목록은 각각 [memfd](https://manpages.ubuntu.com/manpages/noble/man2/memfd_create.2.html)에 보관한다. 같은 패킷의 `SCM_RIGHTS`로 파일 디스크립터(FD)를 전달한다. 프로세스마다 FD 번호가 다를 수 있으므로 숫자만 JSON에 넣어 공유하지 않는다.
- 중계용 연결은 요청받은 채널마다 만들고, 검사용 연결은 [기동 시 지정한 한 소스](d315aop.md#판정-소스-지정)에만 만든다. 소켓은 컨테이너 내부 전용 디렉터리에서 관리한다. `gate-supervisor`는 프로세스 상태를 관리하며 프레임 전달은 송수신자가 직접 맡는다.

## 노드 간 메시지 계약

[각 노드의 SPEC.md](../modules/README.md)는 이 표의 송수신 방향과 결과를 따른다. 모든 노드는 [버전 1 패킷 규격](#구현된-v1-연결과-필드)을 사용한다. 노드는 상대의 내부 자료형, 큐, 캐시, 파일 경로에 의존하지 않는다. 관리 연결과 프레임 전송 연결을 분리한다.

- `gate-supervisor`는 자식을 실행할 때 노드별 관리 소켓을 연결해 준다. 이 연결로 `configure`와 상태 통지를 주고받는다. 데이터 수신자는 배정받은 내부 소켓 주소에서 요청을 받고 송신자가 직접 연결한다. 결과는 같은 연결로 돌려준다. SSH 터널 등록은 [별도 호스트 연결](streaming.md#ssh-터널-종료-감지안)이다.
- 모든 패킷에 값이 1인 정수 `version`과 문자열 `type`을 넣는다. 표의 FD 수는 요청 기준이다. 응답과 관리 메시지에는 FD가 없다. 소켓에 쓰기 성공한 시점과 상대가 처리에 성공한 시점을 구분한다.
- 응답이 있는 요청의 결과에는 아래 대응 키와 불리언 `ok`를 넣는다. 실패 시 `ok: false`와 사유 코드 `error`를 반환한다. 버전·유형 불일치, 패킷 잘림 등으로 요청을 식별할 수 없으면 FD를 닫고 해당 연결만 종료한다. 단절 시 인계가 끝나지 않은 요청만 정리한다. 등록이 완료된 판정은 유지하며, 이전 연결에서 늦게 온 응답과 중복 응답은 버린다.
- `source_id`, `session_id`, `connection_id`, `command_id`, `management_id`, `request_id`, `detection_id`는 비어 있지 않은 문자열이다. `frame_id`와 `generation`은 0 이상의 정수다. 검출 기한과 선별·재개 시각은 같은 호스트의 `CLOCK_MONOTONIC`을 기준으로 나노초로 표시한다.

### 관리와 송출 제어

| 메시지 | 송신 → 수신 | 필드와 처리 시점 |
| --- | --- | --- |
| `configure` → `ready` | `gate-supervisor` → 자체 Rust 자식 노드 | 기동 시 필요한 입력 배정과 내부 소켓 주소를 전달한다. `gate-stream`에는 아래 설정도 함께 보낸다. 수신 준비가 끝나면 같은 관리 연결에서 알린다. `ready`만으로 게시 성공을 알리지 않는다. |
| `shutdown` → `stopped` | `gate-supervisor` → 자체 Rust 자식 노드 | 새 작업을 중지하고 해당 인스턴스의 자원을 정리한 뒤 종료를 알린다. 비정상 종료는 [재시작 규칙](../modules/README.md#재시작과-로그)을 따른다. |
| `control_open`, `control_close` | `gate-control` → `gate-supervisor` | 제어 TCP 연결의 개설·종료 통지. 프로세스 안에서 재사용하지 않는 `connection_id`로 집계한다. 응답은 없다. |
| `command` → `command_result` | `gate-control` → `gate-supervisor` | `connection_id`, `command_id`, [송출 요청 필드](streaming.md#제어-메시지-예시) 또는 [판정 관리](#판정-관리-순서)용 `audit` 객체를 보낸다. 같은 두 ID로 적용 결과를 돌려준다. 외부 TCP 응답에서는 내부 ID를 뺀다. |
| `audit_command` → `audit_command_result` | `gate-supervisor` → `gate-audit` | `management_id`로 관리 요청과 결과를 대조한다. |
| `audit_changed` | `gate-supervisor` → `gate-filter` | 목록 변경 시 `list_version`을 보내 비교 기준을 무효화한다. 응답은 없다. |
| `detector_reset` | `gate-supervisor` → `gate-stream` | YuNet 종료 시 모든 송출 노드에 통지한다. 대기 중인 검출을 취소하고 캐시한 좌표와 늦은 응답을 버린다. 응답은 없다. |
| `subscribe`, `unsubscribe` | `gate-supervisor` → `gate-ingest` | `source_id`와 `route`(`stream` 또는 `audit`)로 프레임 전달 경로를 연결·해제한다. 새 구독은 별도 데이터 연결을 사용한다. 한 경로를 닫아도 다른 경로와 입력 세션을 유지한다. |
| `input_state` | `gate-ingest` → `gate-supervisor` | `source_id`, 현재 세션이 있으면 `session_id`, 입력 상태 `state`를 알린다. 입력 준비, 단절, 정상 종료를 구별하고 오류에는 사유를 넣는다. |
| `configure` → `stream_state` | `gate-supervisor` → `gate-stream` | 시작·변경할 때 `source_id`, 설정 번호 `generation`과 병합된 전체 송출 설정을 보낸다. 같은 소스와 번호로 게시 성공·적용값 또는 실패를 알린다. 변경 실패 시 직전 적용값의 복구 여부를 불리언 `restored`로 알린다. |

### 프레임과 작업 결과

**프레임 키**는 `source_id`, `session_id`, `frame_id`다. 이미지가 있는 요청에는 키와 [프레임 예시](#프레임-한-장의-예시)의 `pts_ns`를 한 번 넣는다. `frame`, `enqueue`, `store`에는 수신 시각 `received_at_unix_ms`도 필수다. 이미지 한 장의 픽셀 형식·너비·높이·행 간격·바이트 수는 예시처럼 최상위에 둔다. 이미지 두 장을 보내는 `enqueue`만 `original`, `inference` 객체에 이 다섯 필드를 각각 넣는다. [프레임별 저장 요청](#프레임-단위-저장을-위한-ipc)의 둘째 FD는 판정 목록을 담는다.

| 요청 → 결과 | 송신 → 수신 | FD와 필수 정보 | 결과 대응과 의미 |
| --- | --- | --- | --- |
| `frame` | `gate-ingest` → `gate-stream` | 원본 1개. 구독 이후 활성 채널의 프레임만 전송 | 응답 없음. [독립된 송출 큐](#입력-분기와-큐-포화) 사용 |
| `frame` | `gate-ingest` → `gate-filter` | 원본 1개. 지정한 한 소스에서 0.5~1.0초마다 후보 한 장 전송 | 응답 없음. [선별 전 후보 큐](#입력-분기와-큐-포화) 사용 |
| `detect` → `detect_result` | `gate-stream` 또는 `gate-storage` → `gate-yunet` | 요청 이미지 1개, `purpose`(`stream` 또는 `storage`), `detection_id`, 단조 시계 기준 만료 시각 `deadline_ns` | 프레임 키·용도·검출 ID를 돌려준다. 성공 시 `faces`에 [좌표 목록](#프레임-한-장의-예시)을 담는다. 빈 배열도 성공이다. |
| `enqueue` → `enqueue_result` | `gate-filter` → `gate-audit` | [선별](preprocessing.md) 시각 `selected_ns`(부호 없는 64비트 정수)를 넣고 [원본과 판정용 이미지](#같은-프레임의-용도-구분) 순서로 FD 2개를 전달한다. 판정용 긴 변은 최대 960px | 프레임 키로 [등록 성공 또는 거부](#판정-큐-등록-확인)를 알린다. 성공 시 `gate-audit`가 부여한 `request_id`와 실제 등록에 사용한 `list_version`을 포함한다. |
| `infer` → `infer_result` | `gate-audit` → `gate-vlm-client` | 판정용 이미지 1개, `request_id`, `prompt`, [호출 제한 시간](d315aop.md#vlm-응답-기한) `timeout_seconds` | `request_id`와 추출한 답변 문자열 `text` 또는 오류를 돌려준다. [두 필드 검증](audit.md#판정-응답-규격)은 `gate-audit`가 맡는다. |
| `infer_started` | `gate-vlm-client` → `gate-audit` | FD 없음. `infer`의 `notify_start`가 `true`이면 HTTP 호출 직전에 같은 `request_id`를 한 번 보낸다. | 호출 전 준비 오류는 시작 통지 없이 `infer_result`로 보낸다. |
| `store` → `store_result` | `gate-audit` → `gate-storage` | 원본과 [판정 목록](storage.md#json-결과-예시) 순으로 FD 2개, 등록 시 `request_id`, 목록 길이 `results_bytes`. 모든 호출이 끝나면 프레임당 최대 한 번 전달한다. | `request_id`와 프레임 키로 [파일 쌍 저장](storage.md#저장-단위) 성공 또는 실패를 비동기 통지한다. TCP 수신 완료를 기다리지 않는다. |

예를 들어 `front/7350123456789/42`를 `req-17`로 등록하면 각 VLM 호출에는 `req-17`, `req-17-2` 등 고유 ID를 부여한다. 첫 호출이 실패해도 `store`와 `store_result`의 최상위 `request_id`는 등록 시 ID인 `req-17`이다. 목록의 각 항목에는 실제로 유효한 응답을 받은 호출의 ID를 쓴다. 같은 프레임을 송출과 저장에서 각각 검출해도 두 `detection_id`와 용도는 구분한다. 판정 호출 실패, 사진 검출 실패, 파일 쓰기 실패에는 각각 [판정 오류](audit.md#판정-큐와-순차-처리), [블러 예외](storage.md#사진마다-얼굴-처리), [저장 오류](storage.md#저장-실패와-복구) 정책을 적용한다.

## 입력 분기와 큐 포화

[송출과 판정의 동시 처리](architecture.md#송출과-판정의-동시-처리)를 위해 `gate-ingest`의 디코딩 작업과 소켓 전송 작업을 분리한다. 송출 채널별 큐와 판정 후보 큐에 각각 대기 없이 등록을 시도한다. 수신자가 느리거나 소켓이 쓰기 불가 상태가 되더라도 해당 전송 작업만 기다린다. 다른 경로의 등록·전송과 다음 프레임 디코딩을 계속한다.

| 대기 위치 | 한도에 도달했을 때 | 유지할 상태 |
| --- | --- | --- |
| `gate-stream`으로 보낼 송출 프레임 | 그 채널에서 아직 보내지 않은 오래된 프레임부터 버린다. | 다른 송출 채널과 판정 후보 |
| `gate-filter`로 보낼 선별 전 후보 | 해당 큐의 오래된 대기 후보부터 버린다. | 등록 확인 중인 후보와 마지막 등록본 |
| `gate-audit`에 선별 후 등록할 판정 | [기존 FIFO](audit.md#판정-큐와-순차-처리)를 보존하고 새 건만 거절한다. | 진행 중인 판정, 대기 순서와 비교 기준 |

`gate-ingest`는 구독 경로마다 [3장·64 MiB](run.md#구현-기본값과-한도)까지 허용한다. Linux 소켓에서 수신 대기 중인 한 장은 `TIOCOUTQ`가 0이 될 때까지 원본 FD의 전체 크기와 함께 이 한도에 포함한다. 수신자가 디코더의 출력 버퍼를 오래 점유할 수 있으면 프레임을 해당 경로의 전용 메모리에 복사해 전달한다. 디코더는 수신자의 버퍼 반납을 기다리지 않고 다음 프레임을 읽는다. 오래된 대기 항목을 비워도 여유가 없으면 해당 경로의 새 프레임만 건너뛴다.

## 판정 관리 순서

[공통 명령 타입](../ipc/src/audit.rs)은 [TCP 관리 요청](streaming.md#판정-관리-명령)의 필드와 응답을 검증한다. 아래 관리 메시지에는 FD가 없다.

1. `gate-control`은 `command`에 `connection_id`, `command_id`와 요청 전체를 담은 `audit` 객체를 넣는다. 송출 명령은 기존처럼 최상위 `op`, `source_id`를 사용한다.
2. `gate-supervisor`는 송출과 분리된 큐에서 한 번에 한 건씩 `audit_command`를 전달한다. 필드는 감독자가 발급한 문자열 `management_id`와 `audit`이다. 전송한 건을 포함해 최대 128건, 직렬화한 명령 합계 1 MiB까지만 수용한다. 감독자 접수 후 5초가 지나면 요청자에게 시간 초과를 알린다. 이미 보낸 명령은 취소하거나 다시 보내지 않는다.
3. `gate-audit`는 프레임 등록과 관리 명령을 같은 스레드에서 순서대로 처리한다. `audit_command_result`에 같은 `management_id`와 `ok`를 넣는다. 목록 조회·변경 성공 시 `list_version`과 `audits`, 등록 일시정지·재개 성공 시 불리언 `paused`, 큐 비우기 시 `cleared_frames`, 실패 시 `error`를 덧붙인다. 큐 비우기와 작업 인출은 한쪽만 같은 프레임을 가져갈 수 있다. 대기 버퍼, 예약량과 해당 파일을 정리한 뒤 결과를 알린다.
4. 감독자는 원래 연결·명령 ID로 `command_result`를 회신한다. 연결이 끊겼거나 제어 노드가 재기동됐으면 이전 요청의 응답을 새 연결로 전달하지 않는다. 유효한 목록 변경은 요청자의 연결이 끊겨도 필터에 통지한다.
5. 감독자는 판정 노드의 `ready.list_version`과 변경 결과를 추적한다. 목록 버전이 바뀌면 `gate-filter`에 `audit_changed`와 정수 `list_version`을 보낸다. 필터는 등록 성공 응답과 변경 통지 중 더 큰 목록 버전을 기준으로 사용한다. 이전 버전으로 등록된 프레임의 지연 응답으로 기준을 되살리거나 같은 버전의 통지로 이미 갱신한 기준을 지우지 않는다.
6. 재기동한 판정 노드의 `ready.list_version`이 직전 버전보다 낮으면 감독자는 판정 구독을 다시 연결하기 전에 필터를 재기동한다. 이전 목록에서 쓰던 비교 기준과 대기 중인 등록 응답은 함께 폐기한다.

`audit_pause`는 새 등록을 차단하면 `paused: true`, `audit_resume`은 새 등록을 허용하면 `paused: false`로 즉시 응답한다. 두 명령 모두 VLM 응답이나 큐가 비기를 기다리지 않는다. 판정 구독과 목록 버전을 유지하며 `audit_changed`를 보내지 않는다.

## 송출 제어 순서

1. `gate-control`은 별도 인증 없이 명령 형식, 등록된 입력 ID와 설정 범위를 확인한 뒤 제어 연결 ID와 함께 전달한다. 첫 명령 전에 연결 개설을 알리고, 명령을 보내지 않은 연결도 종료 시 통지한다. 연결 ID와 명령 ID로 응답을 돌려주고 중복 종료 통지를 걸러낸다. 영상이나 FD는 제어 포트로 보내지 않는다.
2. `gate-supervisor`는 여러 연결에서 받은 명령을 채널별로 순서대로 처리한다. 제어 연결 ID와 SSH 세션 ID를 대조하지 않는다. 스트리밍용 터널이 없어도 유효한 시작 명령을 처리한다. `gate-stream`에 `configure`를 보내고 `ready`를 받으면 `gate-ingest`에 `subscribe`를 보낸다. 첫 프레임으로 게시를 준비하고 같은 설정 번호의 `stream_state`가 성공을 알린 뒤에만 `command_result`로 성공을 반환한다. 시작에 실패하면 구독과 게시를 정리한다.
3. 송출을 시작한 연결과 다른 연결에서도 설정 변경과 중지를 허용한다. 설정 변경 시 기존 구독은 유지한다. 직전 적용값에 변경분을 합쳐 검증하고 `configure`로 전달해 적용 완료 후 확정한다. 변경에 실패하면 `gate-stream`은 이전 설정으로 복구를 시도한다. `gate-supervisor`는 변경 오류를 반환하며 복구도 실패했으면 해당 채널을 중지한다.
4. 제어 TCP 연결이 끊기면 해당 ID와 응답 대기를 정리한다. `gate-control`이 종료되면 해당 프로세스의 연결 ID를 모두 제거한다. 호스트의 터널 등록용 Unix 소켓은 별도로 두고 터널 수와 제어 연결 수를 독립적으로 관리한다.
5. 명시적 중지는 지정한 채널의 요청만 무효화한다. [마지막 스트리밍용 터널이 끊기거나 터널 없이 마지막 제어 연결이 끊기면](streaming.md#송출-자동-종료) 모든 채널의 요청을 무효화한다. 대상마다 `gate-ingest`에 송출 경로의 `unsubscribe`를, `gate-stream`에 `shutdown`을 보낸다. 진행 중인 시작·복구와 송출용 검출을 취소하고 프레임 큐·좌표·인코더를 정리한다. 이전 요청의 늦은 응답이나 중복 종료 통지가 새 송출에 영향을 주지 않도록 요청과 연결의 ID를 확인한다.

송출 시작과 설정 변경마다 새 번호를 부여해 이전 작업의 지연 응답이나 재게시가 새 설정을 덮어쓰지 않도록 한다. **송출 상태 변경만으로 입력의 `session_id`를 바꾸지 않는다.** 같은 입력의 비교 기준과 진행 중인 판정·저장 요청을 유지한다. 새 구독에는 구독 이후 들어온 프레임만 전달한다. 이전 구독의 송출 큐나 판정 FIFO에서 프레임을 가져오지 않는다.

## 프레임 한 장의 예시

`width`와 `height`는 디코딩한 해당 프레임의 실제 크기다. 아래 수치는 [가로형 카메라 예시](architecture.md#입력-해상도와-처리-크기)의 한 프레임에만 해당한다. 버퍼 검증에는 각 메시지에 실린 크기·픽셀 형식·행 간격을 사용한다.

```json
{
  "version": 1,
  "type": "frame",
  "source_id": "front",
  "session_id": "7350123456789",
  "frame_id": 42,
  "received_at_unix_ms": 1797639332123,
  "pts_ns": 1400000000,
  "pixel_format": "RGB8",
  "width": 1600,
  "height": 1200,
  "stride_bytes": 4800,
  "size_bytes": 5760000
}
```

- `(source_id, session_id, frame_id)`가 한 프레임을 식별한다. 입력을 다시 열거나 해상도·형식이 바뀌면 새 세션을 만든다. `frame_id`는 세션 안에서 증가한다.
- `gate-filter`와 `gate-audit`는 배정된 `source_id`와 다른 입력을 거부한다. `gate-filter`는 입력 종류와 관계없이 `(source_id, session_id)` 단위로 [비교 기준](preprocessing.md#판정-큐-등록-전-선별)을 관리한다.
- 이전 세션에서 늦게 도착한 후보는 폐기한다. 재연결 전에 [판정 큐](audit.md#판정-큐와-순차-처리)에 등록한 건은 원래 세션 ID로 처리한다. 등록이 허용되고 프롬프트가 있으면 새 세션의 첫 정상 이미지를 기존 대기 건 뒤에 넣는다. 입력 재연결은 일시정지를 해제하지 않는다.
- `received_at_unix_ms`는 `gate-ingest`가 디코딩한 프레임을 수신한 시각을 Unix 밀리초로 나타낸 부호 없는 64비트 정수다. 위 값은 한국시간 2026-12-19 09:15:32.123이다. `frame` → `enqueue` → 메모리 또는 임시 파일 → `store`를 거쳐도 바꾸지 않는다.
- `pts_ns`는 미디어 재생 시각을 나노초로 환산한 값이다. 제공되지 않으면 `null`로 둔다. 처리 기한은 별도의 단조 시계로 계산한다. `pts_ns`와 장치 내부 처리 시간만으로는 [촬영부터 외부 화면 표시까지의 지연](streaming.md#영상-지연-목표)을 확인할 수 없다.
- 이 예시는 패딩이 없는 RGB8 이미지다. 한 행은 1,600 × 3 = 4,800바이트이고 전체는 4,800 × 1,200 = 5,760,000바이트다. 여러 평면을 쓰는 형식을 채택할 때는 평면별 오프셋과 행 간격을 명시한다.
- 검출 좌표는 `[x, y, width, height]` 형식의 요청 이미지 픽셀 단위다. 축소·패딩을 적용한 검출기는 역변환해서 보낸다. 정상 응답의 빈 배열은 얼굴 미검출이다. 시간 초과나 손상된 응답은 검출 실패로 구분한다.
- 판정에는 별도의 `request_id`를 부여한다. [판정 결과 예시](audit.md)의 `req-17`은 위 프레임과 검사 기준의 개정 번호에 연결된다.

## 같은 프레임의 용도 구분

`gate-filter`는 [전처리](preprocessing.md)를 통과한 프레임마다 두 버퍼를 한 메시지로 묶어 `gate-audit`에 보낸다. 첫 번째 FD는 저장용 원본, 두 번째 FD는 판정용 이미지다. 메시지에 두 버퍼의 크기·행 간격·바이트 수를 각각 명시한다. 두 버퍼의 역할과 순서를 검증하고 누락되거나 다른 프레임이 섞인 메시지는 거부한다.

`gate-audit`는 [VLM 요청 한 건](audit.md#검사-후보와-vlm-요청)에 판정용 이미지 FD 한 개만 `gate-vlm-client`로 전달한다. 원본의 긴 변이 960px 이하라서 두 이미지의 해상도가 같아도 한 장만 보낸다. 전송용 이미지 인코딩과 Base64 변환은 `gate-vlm-client`가 [API 호출 직전](audit.md#vlm의-openai-호환-api)에 처리한다. 모든 호출이 끝나면 유효한 결과가 있는 프레임만 원본과 함께 `gate-storage`로 넘긴다.

CPU에서 동작하는 `gate-yunet`은 송출과 저장에 별도 요청 큐와 작업 스레드를 배정한다. 처리 기한을 초과하면 해당 요청에만 실패 정책을 적용한다. 같은 프레임을 두 번 검사할 수 있으므로 요청에 용도(`stream`, `storage`)와 검출 요청 ID를 넣고 응답에서 대조한다.

- [송출 속도](streaming.md#송출-속도와-얼굴-검출)가 10 FPS 이하이면 각 프레임에 해당하는 응답만 사용한다. 10 FPS를 넘을 때만 같은 입력·세션의 같은 100ms 구간에서 유효한 검출 좌표를 재사용한다.
- [저장](storage.md#사진마다-얼굴-처리)에서는 해당 사진에 대해 별도로 요청한 응답만 사용한다. 두 경로 모두 정상 미검출과 처리 실패 시 블러 없는 원본을 사용한다. 두 상태를 구분하고 실패 사유를 기록한다.

## 판정 큐 등록 확인

[D30](decisions.md#확정-사항)에 따라 `gate-filter`는 판정 큐 등록에 성공한 프레임만 다음 후보의 비교 기준으로 사용한다.

1. `gate-filter`가 선별한 프레임을 보내고, `gate-audit`가 이미지와 프롬프트를 메모리 또는 임시 파일에 등록한 뒤 해당 프레임의 등록 결과를 돌려준다. 성공 응답의 `request_id`는 첫 호출 ID이고 같은 프레임의 후속 호출은 서로 다른 ID를 쓴다. 프레임 키는 유지한다. VLM 호출과 응답 대기는 별도로 진행한다.
2. `gate-filter`는 응답의 입력·세션·프레임 ID가 등록 요청과 일치하는지 확인한다. 등록에 성공한 경우에만 해당 프레임의 축소 사본을 비교 기준으로 확정한다. 일시정지, 큐 포화 또는 임시 파일 쓰기 실패로 거부된 건과 이전 세션의 지연 응답은 기준을 바꾸지 않는다.
3. 등록 결과가 확정되기 전에 도착한 후보는 [선별 전 후보 큐](#입력-분기와-큐-포화)에서 순서를 기다린다. 등록 확인이나 임시 파일 쓰기가 지연돼도 `gate-ingest`의 송출 경로는 계속 동작한다. 등록이 끝나면 다음 후보를 비교한다. 앞선 VLM 호출의 완료나 저장 결과는 기다리지 않는다.

`gate-filter`는 품질과 유사도 검사를 통과한 직후, 판정용 이미지를 만들기 전에 `selected_ns`를 기록한다. `gate-audit`는 일시정지에서 등록 허용으로 전환할 때만 재개 시각을 갱신한다. 이미 등록을 허용한 상태에서 `audit_resume`을 반복해도 이 시각은 유지한다.

일시정지 중이거나 `selected_ns`가 마지막 재개 시각보다 이르거나 같으면 `gate-audit`는 프레임 키와 `ok: false`, `error: "audit_paused"`를 담은 `enqueue_result`를 반환한다. 순번 부여·용량 예약·임시 파일 작성 전에 두 FD와 매핑을 해제한다. `gate-filter`는 해당 후보를 다시 보내지 않는다.

## 판정 큐의 메모리와 임시 파일

`gate-audit`는 [기동 시 설정한 한도](d315aop.md#판정-큐-환경변수-제안) 안에서 대기 건마다 순번을 부여한다. 메모리와 파일에 나뉜 항목도 같은 순번 목록에서 관리한다.

1. 새 건을 받을 때 원본과 판정용 이미지, 검사 기준과 식별 정보를 합산한다. 쓰기 중인 항목까지 포함해 대기 건수와 총 바이트를 먼저 예약한다. 전체 한도를 넘으면 새 건의 FD만 닫고 사유를 기록한다.
2. 메모리에 여유가 있으면 읽기 전용 FD를 유지한다. 부족하면 [컨테이너 내부](storage.md#판정-대기용-임시-파일)에 블러 전 원본과 판정용 이미지의 실제 바이트, 크기·형식·행 간격, 수신 시각, 순번, 요청·프레임 식별자와 등록 당시의 프롬프트 목록과 개정 번호를 기록한다. 이 임시 파일에는 WebP 인코딩이 필요하지 않다. 쓰기를 마치면 FD와 매핑을 해제한다. 쓰기 실패 시 새 건의 예약과 미완성 파일을 정리한다.
3. 큐의 맨 앞 항목이 파일이면 해당 파일을 먼저 읽어 크기와 식별자를 검증하고 같은 프레임의 읽기 전용 버퍼를 복원한다. 기록이나 복원이 늦어도 뒷순번을 먼저 호출하지 않는다. 복원할 수 없는 건은 오류를 기록하고 정리한 뒤 다음 건을 처리한다.

## 버퍼 수명과 지연 처리

1. 송신자는 이미지와 판정 목록의 각 버퍼를 완성한 뒤 변경·크기 조정을 막는 seal을 설정한다. 수신자는 봉인과 크기를 확인하고 읽기 전용으로 매핑한다. `gate-stream`과 `gate-storage`는 각각 별도 출력 버퍼에서 블러를 처리한다.
2. 수신자는 메시지 버전, 잘림 여부, FD 수, 프레임 크기와 실제 버퍼 범위를 확인한다. 잘못된 메시지를 거부할 때도 받은 FD를 닫는다.
3. `gate-filter`는 최근 등록한 프레임의 작은 비교용 사본을 유지한다. 품질 미달이나 유사도 때문에 제외한 원본은 즉시 해제한다. 통과한 원본은 중계나 디코더 버퍼를 붙잡지 않도록 필요시 별도 메모리에 복사한다.
4. `gate-audit`는 [판정 큐](audit.md#판정-큐와-순차-처리)의 첫 요청만 VLM에 보내고 응답은 현재 처리 중인 요청 ID와 대조한다. `gate-audit`는 `notify_start: true`를 지정하고 준비 단계에서 최대 10초간 시작 통지나 오류를 기다린다. `gate-vlm-client`는 이미지 인코딩 후 HTTP 호출을 시작할 때 단조 시계로 응답 기한을 계산한다. `gate-audit`는 시작 통지를 받은 뒤부터 해당 기한에 IPC 전달 여유 500ms를 더해 장애를 감시한다. HTTP 응답 기한 자체는 연장하지 않는다. 오류·시간 초과 시 해당 호출만 로그에 남기고 다음 프롬프트로 진행한다. 늦은 응답은 폐기한다.
5. 송출 큐, 선별 전 후보 큐, 선별 후 판정 큐에는 [각 큐의 포화 정책](#입력-분기와-큐-포화)을 적용한다. 항목을 취소하거나 버릴 때는 해당 경로가 가진 FD와 매핑만 해제한다.
6. `gate-audit`의 저장 응답 대기와 `gate-storage`의 처리 대기·진행 작업은 각각 최대 8프레임·128 MiB다. 원본 크기와 직렬화한 판정 목록 크기를 합산한다. `gate-audit`는 저장 요청을 보낸 뒤 이미지와 판정 목록의 FD·매핑을 해제하고 다음 프레임을 처리한다. 저장 응답은 비동기로 확인하며 기한은 30초다. `gate-storage`는 처리가 끝나면 두 FD와 매핑을 해제한다. 저장 큐 포화나 연결 오류는 [저장 실패](storage.md#저장-실패와-복구)로 기록한다.
7. [결과 전송 작업](storage.md#저장과-전송-분리)은 저장한 JSON과 WebP 바이트만 참조한다. TCP 수신이 늦어져도 원본 FD와 매핑의 수명을 연장하지 않는다.
8. 어느 입력에서든 한쪽 큐가 찼다는 이유로 입력 읽기를 늦추지 않는다. 입력이 정상 종료되거나 끊겨도 이미 판정 큐에 등록한 건은 처리한다. 내부 IPC 연결이 끊기면 해당 연결에서 인계가 끝나지 않은 요청과 잔여 FD를 정리한다.

이 방식에도 디코더 출력 복사와 GPU 전송 비용이 남을 수 있다. Jetson 전용 버퍼 공유는 장치 이식 시 검토할 항목이다.

## 프레임 단위 저장을 위한 IPC

프롬프트가 최대 32개라서 [개별 응답](audit.md#vlm의-openai-호환-api)이 각각 패킷 상한 이내여도 전체 판정 목록은 한 패킷을 넘을 수 있다. [`gate-audit`](../modules/gate-audit/src/worker.rs)는 모든 호출이 끝난 뒤 유효한 판정이 있는 프레임만 `store` 한 건으로 전달한다.

| 전달 항목 | 내용 |
| --- | --- |
| JSON 헤더 | `version`, `type`, 프레임 키, 등록 시 `request_id`, `pts_ns`, `received_at_unix_ms`, 원본의 RGB8 레이아웃 다섯 필드, `results_bytes` |
| 첫 FD (`Role::Original`) | 행 패딩을 포함한 입력 해상도 원본. 실제 크기는 헤더의 `size_bytes`와 일치해야 한다. |
| 둘째 FD (`Role::Results`) | [`results` 배열](storage.md#json-결과-예시) 자체를 UTF-8 JSON으로 직렬화한 바이트. 길이는 `results_bytes`와 일치해야 하며 1~3,145,728바이트다. |

[`gate-ipc`](../ipc/src/buffer.rs)는 두 FD의 봉인, 역할, 프레임 키와 실제 길이를 확인한다. 원본은 너비·높이·행 간격, 판정 목록은 등록 시 요청 ID와 목록 길이까지 memfd 이름으로 대조한다. 수신 헤더가 유효해도 FD 수·순서·식별자·길이가 맞지 않으면 `invalid_buffer`로 거부한다.

[`gate-storage`](../modules/gate-storage/src/record.rs)는 1~32개의 판정을 검사한다. 각 `request_id`는 등록 시 ID 또는 여기에 `-2`부터 `-32`까지의 호출 순번을 붙인 값이다. 순번은 증가해야 하며 실패한 호출의 자리는 건너뛴다. 빈 배열, 잘못된 필드, 요청 ID나 프롬프트 ID 중복은 `invalid_result`로 거부한다. 둘째 FD와 사진 정보까지 더한 [저장·전송용 JSON](storage.md#연결과-전송-형식)에 각각 3 MiB 한도를 적용한다. 최종 JSON이 한도를 넘으면 판정 근거를 자르지 않고 `result_too_large`로 저장에 실패한다.

## 구현된 v1 연결과 필드

[gate-ipc](../ipc/src/socket.rs)는 `store`를 포함해 모든 JSON 패킷을 최대 **65,536바이트**로 제한한다. FD로 전달하는 이미지와 판정 목록에는 별도의 크기 제한을 적용한다.

관리 연결은 `Socket::pair()`로 만들고 자식 측을 `Command::stdin(child.into_stdio())`로 넘긴다. 자식은 `Socket::management()?`로 열고 첫 `configure`를 읽는다. 관리 연결 단절은 종료로 처리한다. 데이터 수신자는 전용 경로에 `Listener::bind`한 뒤 준비를 알린다. 송신자는 `Socket::connect`를 사용한다. 프레임 경로는 구독마다 지속 연결, 나머지 작업은 요청별 새 연결도 허용한다. 수신자는 EOF 후 다음 연결도 수락한다. I/O 대기에는 시간 제한 또는 종료 시 `shutdown()`을 사용한다.

관리 패킷의 추가 필드는 모두 최상위에 있다. 소켓 경로는 감독자가 전용 디렉터리 아래에 배정한다. 경로에 쓰는 소스·요청 ID에는 ASCII 영숫자와 `_-`를 사용한다. 세션 ID는 ASCII 숫자로만 쓴 `u64` 범위의 10진수 문자열이다. 각 ID는 64바이트 이내다.

| 대상 | configure 필드 |
| --- | --- |
| control | `sources`는 등록된 ID 문자열 배열 |
| ingest | `source_id`, `kind`, `adapter`, `endpoint`, `audit`(불리언). 판정 소스에만 `audit:true`를 지정한다. 이 입력은 ready 후 첫 audit 구독 또는 구독 해제 통지를 받고 디코딩을 시작한다. 판정 준비에 실패하면 일단 구독 해제를 알리고, 복구 시 입력을 다시 열지 않고 구독한다. |
| filter | `source_id`, `listen`, `audit_socket` |
| audit | `source_id`, `listen`, `vlm_socket`, `storage_socket`. 판정 소스를 지정하지 못했으면 `cleanup_only:true`만 보낸다. 이 경우 이전 임시 파일만 정리하고 `ready`를 알린 뒤 `shutdown`을 받는다. |
| vlm-client, yunet | `listen` |
| storage | `listen`, `yunet_socket` |
| stream | 시작과 변경 모두 `source_id`, `listen`, `yunet_socket`, `generation`, `long_edge_px`, `bitrate_bps`, `fps`. 게시 경로는 /와 소스 ID를 연결한다. |

- `subscribe`에는 `source_id`, `route`, `socket`(해당 수신자의 listen)을 넣는다. `unsubscribe`에는 앞 두 필드만 넣는다. `input_state.state`는 `ready`, `disconnected`, `error`, `ended` 중 하나다. 세션 ID는 새 세션마다 단조 증가하는 CLOCK_MONOTONIC 나노초의 10진수 문자열로 보낸다.
- 송출용 `command`, `command_result`는 외부 요청과 응답 필드에 공통 헤더와 두 ID를 붙인다. `stream_state`는 소스와 설정 번호, 성공 시 경로와 전체 설정 3개, 실패 시 error와 restored를 포함한다. 초기 준비에서만 `ready`를 보낸다. 게시 중 장애로 재시작이 필요하면 stream 프로세스가 실패 종료한다.
- `Socket::send_msg(&msg)`와 `send(&msg, &[&buffer])`는 version 생략 시 1을 넣는다. 수신한 `Packet`에는 `msg`와 순서대로 매핑한 `buffers`가 있다. `response(&request, None)`은 성공 응답의 헤더와 식별자를 만든다. 반환값에 필수 결과를 추가한다. 오류 시 두 번째 인수로 `Some("사유 코드")`를 사용한다. 응답은 `matches_response`와 현재 요청 상태를 함께 검사한다. faces는 음이 아닌 정수 좌표 배열이다.
- `image(width,height,stride)`는 RGB8의 다섯 필드를 만든다. `Buffer::new(&msg, role, &pixels)`에 완성한 요청 JSON과 행 패딩 포함 바이트를 넣는다. `Role::Original`은 `frame`과 `detect`의 유일한 FD이자 `enqueue`와 `store`의 첫 FD다. `Role::Inference`는 `infer`의 유일한 FD와 `enqueue`의 둘째 FD에 쓴다. 크기가 같아도 두 이미지의 버퍼를 따로 만든다. `store`의 둘째 FD에는 `Role::Results`를 쓴다. memfd 이름을 대조하므로 `/proc`이 필요하다. `bytes()`는 읽기 전용이다.
- `infer_result.text`는 추출한 원문 그대로의 문자열이다. 작업별 예시는 [패킷 시험](../ipc/src/socket.rs)을 참조한다.

기동 환경의 기본 경로는 `GATE_CONFIG_DIR=/etc/vision-gate`(sources.yaml, audit.yaml, storage.yaml, mediamtx.yml, yunet.onnx), `GATE_RUN_DIR=/run/vision-gate`, `GATE_TUNNEL_SOCKET=/run/vision-tunnel/register.sock`, `AUDIT_SPOOL_DIR=/var/spool/vision-gate/audit`(배포 이미지에서 고정), `AUDIT_STORAGE_DIR=/var/lib/vision-gate/audit`, `AUDIT_STATE_DIR=/var/lib/vision-gate/config`(audits.yaml)이다. `GATE_CONTROL_ADDR=127.0.0.1:8555`, `GATE_RTSP_ADDR=127.0.0.1:8554`는 루프백만 사용한다. `GATE_PUBLISH_USER`와 `GATE_PUBLISH_PASSWORD`는 게시용 Basic 인증에 사용한다. `GATE_RESULT_ADDR`는 내부망 주소와 포트로 명시하고 미지정 시 수신 포트를 닫는다. 호스트 시험에서만 마운트를 대신할 전용 디렉터리를 `GATE_TEST_STORAGE_DIR`로 지정할 수 있다.
