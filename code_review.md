# VLM Vision Gate 코드 리뷰

검토 기준은 `main`의 `6b1035bdbbbbe2998b117f4382b92ba4a3278982`다. [확정 사항 D01~D66](docs/decisions.md#확정-사항), [모듈 간 책임과 수명](modules/README.md), 기능별 문서와 각 모듈의 `SPEC.md`를 구현 및 시험과 대조했다. 설계 제안과 [보류 질문 Q03~Q05](docs/decisions.md#보류한-질문)는 결함 판정에서 제외했다.

**배포 전에 마지막 연결 종료 처리와 저장 복구 시 파일 보호를 먼저 수정할 것을 권한다.** 일반적인 송출·판정·저장 흐름은 호스트 통합 시험을 통과했다. 별도 시험에서는 마지막 연결이 끊긴 직후 새 연결이 들어오자 기존 송출이 유지됐다. 저장 복구 과정에서 무관한 파일이 삭제되는 경우와 종료 유예 중 완료된 판정이 저장되지 않는 경우도 재현했다.

총 12건 중 5건은 release 바이너리로 재현했고 7건은 정적 분석으로 확인한 조건부 위험과 문서 보완점이다. P1은 송출 종료와 파일 보존에 직접 영향을 주는 문제, P2는 특정 입력·종료·복구 조건에서 발생할 수 있는 처리 오류, P3는 내부 계약과 운영 문서의 차이다. 우선순위는 검토 의견이다.

## 모듈별 검토 결과

통과 수는 기본 호스트 시험 기준이다. 각 모듈 이름은 해당 명세로 연결된다.

| 모듈 | 통과 | 코드와 시험에서 확인한 동작 | 검토 항목 |
| --- | ---: | --- | --- |
| [gate-supervisor](modules/gate-supervisor/SPEC.md) | 5 | 자식 감시·재기동, 채널별 제어, 터널과 제어 연결별 종료 조건 | 01, 03, 08 |
| [gate-control](modules/gate-control/SPEC.md) | 4 | 줄 단위 JSON 검증, 연결별 응답 전달, 다른 연결에서 변경·중지 | 01 |
| [gate-ingest](modules/gate-ingest/SPEC.md) | 11 | MP4·RTSP 수신, 세션 교체, 구독 경로 분리, V4L2 행 간격 처리 | 04, 05, 07, 10 |
| [gate-stream](modules/gate-stream/SPEC.md) | 13 | H.264 게시, FPS 제한, 얼굴 좌표 재사용·무효화, 실패 시 원본 사용 | 05 |
| [gate-yunet](modules/gate-yunet/SPEC.md) | 12 | 용도별 작업 분리, 모델별 크기 처리, 좌표 환산, 미검출과 오류 구분 | 06 |
| [gate-filter](modules/gate-filter/SPEC.md) | 8 | 세션·해상도별 비교, 등록 성공 후 기준 교체, 지연 응답 처리 | 08, 09 |
| [gate-audit](modules/gate-audit/SPEC.md) | 33 | 등록 시점 목록 보존, 메모리·파일 FIFO, 일시정지·비우기, 응답 검증과 결과 취합 | 03, 07, 08, 09 |
| [gate-vlm-client](modules/gate-vlm-client/SPEC.md) | 13 | 두 HTTP API, 선택적 인증, 이미지 인코딩, 오류 시 재시도·리다이렉트 차단 | 11 |
| [gate-storage](modules/gate-storage/SPEC.md) | 17 | KST 파일명·충돌 처리, 사진별 검출, JSON과 WebP 저장·만료, 새 기록만 TCP 전달 | 02, 07, 09, 12 |
| [gate-ipc](docs/ipc.md) | 15 | 패킷 크기·FD 역할·봉인·메모리 배치 검증, 요청과 응답의 식별자 대조 | 09, 10 |

## P1 우선 수정

### 01. 마지막 연결 종료와 재접속이 겹치면 송출이 유지된다 · 재현

[D16·D41의 자동 종료 조건](docs/streaming.md#송출-자동-종료)에 따르면 마지막 터널이 끊기거나 터널 없이 마지막 제어 연결이 끊기면 전 채널을 중지해야 한다. 그 뒤에는 새 `start`가 필요하다.

- **제어 TCP** — 실제 `gate-control`과 모의 감독자를 연결했다. A가 연결된 상태에서 제어 프로세스를 잠시 멈추고 A를 닫은 뒤 10ms 후 B를 연결해 재개했다. 통지 순서는 `open(1) → open(2) → close(1)`이었다. [제어 루프](modules/gate-control/src/main.rs#L166-L198)가 같은 `poll`에서 새 연결을 먼저 받아 [감독자의 연결 수](modules/gate-supervisor/src/main.rs#L65-L74)가 0이 되지 않는다.
- **터널 등록 소켓** — 실제 감독자와 모의 자식 노드로 송출을 시작하고 제어 연결을 닫았다. 감독자를 잠시 멈춰 마지막 등록 T1을 닫고 10ms 후 T2를 등록했다. 재개 후 300ms 동안 구독 해제와 송출 종료가 없었고 T2까지 닫자 둘 다 발생했다. [터널 집계](modules/gate-supervisor/src/tunnel.rs#L44-L63)가 새 등록을 추가한 뒤 닫힌 소켓을 제거해 마지막 종료를 놓친다.
- **수정과 회귀 시험** — 기존 연결의 종료와 신규 등록의 처리 순서를 명시하고, 마지막 연결이 사라진 사건을 새 등록과 독립적으로 처리한다. [수명 시험](modules/gate-supervisor/tests/lifecycle.rs#L412-L450)에 두 순서를 모두 넣는다. 기존 연결이 실제로 남아 있는 동안 추가 접속하면 유지하고, 공백 뒤 재접속하면 새 `start` 전까지 모든 채널이 중지돼야 한다. 두 경우 모두 판정과 저장은 계속돼야 한다.

### 02. 쓰기 복구가 소유를 확인하지 못한 임시 파일도 지운다 · 재현

[저장 복구 계약](docs/storage.md#두-파일의-저장과-복구)과 [저장 모듈 명세](modules/gate-storage/SPEC.md#L39-L40)는 해당 작업이 만든 파일만 지우도록 한다.

- **재현** — 빈 시험용 저장소의 `2026-12-19/.gate-writing-09-15-32.123_front_42/`에 무관한 일반 파일 `image.webp`와 `result.json`만 두었다. 내용은 임의 바이트와 유효하지 않은 JSON이고 최종 경로는 비어 있었다. `gate-storage` 기동 150ms 뒤 두 파일과 디렉터리가 모두 사라졌다.
- **원인과 범위** — [복구 대상 선정](modules/gate-storage/src/archive.rs#L196-L200)과 [recover_write](modules/gate-storage/src/archive.rs#L415-L430)는 이름 형식과 일반 파일 여부를 확인한다. 최종 WebP를 되돌릴 때는 동일 파일인지 대조하지만 [작업 디렉터리 정리](modules/gate-storage/src/archive.rs#L71-L79)는 내부 두 이름을 그대로 지운다. [기존 시험](modules/gate-storage/src/archive.rs#L564-L589)처럼 다른 이름의 파일이 하나 더 있으면 정리가 중단돼 이 사례를 놓친다.
- **수정과 회귀 시험** — 작업 생성 시 식별 정보와 생성한 파일의 식별자를 남기고 복구 시 대조한다. 소유나 쓰기 종료 여부가 불명확하면 보존하고 사유를 기록한다. 위 사례와 심볼릭 링크, 실제 쓰기가 JSON 공개 전·후에 중단된 경우를 각각 시험해 무관한 파일과 완성 쌍은 남기고 소유가 확인된 미완료 파일만 정리한다.

## P2 처리 오류와 복구 위험

### 03. 정상 종료 유예 중 마지막 판정을 검증하고도 저장을 생략한다 · 재현

[D34·D62의 저장 단위](docs/storage.md#L32-L33)와 [종료 순서](modules/README.md#L37)에 따르면 진행 중인 처리는 기한 내에서 기다리고, 모든 호출이 끝난 프레임의 유효 결과를 한 번 인계한다. [부분 결과 폐기](modules/gate-audit/SPEC.md#L52)는 미완료 프레임에 적용한다.

- **재현** — `gate-audit`에 프롬프트 한 개와 10×10 RGB 프레임 한 장을 등록했다. 모의 VLM이 `infer_started`를 보낸 뒤 감독자가 `shutdown`을 보냈다. 80ms 뒤 유효한 `pass`와 사유를 반환하니 `validated`와 `stopped.ok=true`가 기록됐으나 모의 저장 노드에 `store`가 오지 않았다. 종료 요청을 늦춘 대조군은 정확히 한 번 받았다.
- **원인** — [추론 대기](modules/gate-audit/src/worker.rs#L157-L161)는 종료 후 [500ms](modules/gate-audit/src/worker.rs#L15-L20)까지 허용한다. [호출 반복문 직후](modules/gate-audit/src/worker.rs#L218-L254) 종료 플래그만 보고 `storage.submit` 전에 빠져나간다. 별도로 [감독자의 종료 순서](modules/gate-supervisor/src/process.rs#L322-L342)상 입력·송출 등의 종료를 기다리는 동안에는 audit가 새 추론을 시작할 여지도 있다.
- **수정과 회귀 시험** — 종료 신호와 함께 새 추론 개시를 막고, 남은 호출 유무와 종료로 인한 취소 여부를 구분한다. 기한 내 모든 호출을 마친 프레임은 유효 결과가 있으면 한 번 인계한다. [기존 중도 종료 시험](modules/gate-audit/tests/audit.rs#L640-L651)에 마지막 응답 성공, 기한 초과, 다음 프롬프트 미시작을 추가한다. 취소된 프레임은 저장하지 않는다.

### 04. 다른 송신자의 RTCP BYE도 현재 RTSP 영상의 끝으로 처리한다 · 정적 분석

[입력 계약](docs/streaming.md#L7-L15)은 정상 종료와 단절을 구분한다. [RTP 처리](modules/gate-ingest/src/rtsp.rs#L175-L194)는 송신자 식별자(SSRC)를 보관하지 않고 [BYE 판정](modules/gate-ingest/src/rtsp.rs#L258-L269)은 패킷 종류가 203이면 종료 대상 목록을 확인하지 않는다. 다른 송신자가 빠져도 [녹화 영상은 `ended`](modules/gate-ingest/src/main.rs#L186-L206)가 되고 [감독자가 해당 입력을 중지](modules/gate-supervisor/src/channel.rs#L188-L201)한다. 카메라는 불필요하게 재연결한다.

**수정과 회귀 시험** — 현재 영상의 SSRC를 추적하고 BYE의 길이·개수와 대상 목록을 확인한다. [RTSP 시험 서버](modules/gate-ingest/tests/ingest.rs#L327-L357)에서 `영상 1 → BYE 2 → 영상 1 → BYE 1`을 보낸다. 두 번째 영상까지 처리하고 마지막 BYE에서만 녹화 종료 또는 카메라 재연결이 일어나야 한다.

### 05. 첫 프레임의 PTS 유무가 이후 송출 시계를 고정한다 · 정적 분석

[D11·D21의 송출과 검출 주기](docs/streaming.md#송출-속도와-얼굴-검출)는 PTS가 있으면 이를 우선한다. [Clock::sample](modules/gate-stream/src/main.rs#L238-L267)은 최초 PTS를 계속 기준으로 쓴다. [V4L2의 첫 시각이 0](modules/gate-ingest/src/camera/v4l2.rs#L67-L75)이면 `None`이 되어 이후 유효한 PTS도 무시한다. 반대로 같은 세션에서 10 FPS, PTS가 `0초 → … → 60초 → 0초`로 돌아오면 기존 슬롯 600을 넘을 때까지 [게시를 건너뛴다](modules/gate-stream/src/main.rs#L329-L334).

**수정과 회귀 시험** — 처음 유효한 PTS가 들어오거나 시각이 크게 역행하면 송출 시간이 단조 증가하도록 기준을 다시 잡는다. 불연속 구간에서는 검출 이력과 이전 좌표를 비운다. [시계 시험](modules/gate-stream/src/main.rs#L521-L573)에 첫 시각 누락, 중간 누락 후 복귀, 역행을 넣어 장시간 정지·중복 게시가 없고 10 FPS 이하에서 게시마다 새로 검출하는지 확인한다.

### 06. YuNet 실행 중 취소된 요청이 버퍼 한도에서 먼저 빠진다 · 정적 분석

[용도별 자원 제한](modules/gate-yunet/SPEC.md#L22-L23)을 위해 [구현은 실행 중 작업을 포함해 5건·256 MiB](modules/gate-yunet/src/main.rs#L19-L23)를 정한다. [작업 스레드](modules/gate-yunet/src/main.rs#L35-L48)가 이미 `Arc<Packet>`을 확보하면 [텐서 준비가 끝날 때](modules/gate-yunet/src/detector.rs#L72-L82)까지 원본을 보유할 수 있다. 이때 연결이 끊기거나 기한이 지나면 [flush](modules/gate-yunet/src/main.rs#L153-L170)가 해당 요청을 빼고 [다음 등록](modules/gate-yunet/src/main.rs#L118-L135)은 남은 `pending`만 합산한다. 예를 들어 60 MiB 한 장을 아직 읽는 동안 같은 크기 네 장을 받으면 일시적으로 300 MiB를 보유한다.

**수정과 회귀 시험** — 응답 대기 상태와 실제 자원 보유량을 따로 관리한다. 원본의 마지막 참조가 사라질 때 바이트와 FD를, 작업 종료 시 실행 건수를 반환한다. 작업 스레드가 원본을 잡은 채 연결만 끊는 시험을 만들어 한도 초과 요청이 거절되고 해제 후 다시 수락되는지 확인한다.

### 07. 원본 바이트 한도 안에서도 사진 크기 때문에 저장할 수 없는 입력이 있다 · 재현

[D13·D32·D34](docs/decisions.md#확정-사항)는 원본 해상도의 무손실 WebP와 JSON을 요구한다. [실행 문서](docs/run.md#L24)는 원본 64 MiB를, [한도 표](docs/run.md#L74-L79)는 송출에 한 변 16,384px를 명시한다. [입력 검증](modules/gate-ingest/src/main.rs#L121-L130)과 [판정 큐](modules/gate-audit/src/queue.rs#L127-L140)를 거쳐도 사진을 저장할 수 있는 크기인지는 알 수 없다.

- **재현** — 유효 판정 하나와 RGB8 원본을 `gate-storage`에 직접 전달했다. 16,384×128은 저장됐고 16,386×128은 6,292,224바이트지만 [WebP 인코딩](modules/gate-storage/src/photo.rs#L132-L135)에서 `webp_encode_failed`가 발생해 파일 쌍이 남지 않았다. 실제 카메라의 해상도 협상은 시험 범위에서 제외했다.
- **수정과 회귀 시험** — 사진 보관이 가능한 가로·세로 상한을 문서에 명시하고 처음 크기를 확인할 때 초과 사실을 알린다. 원본 해상도를 임의로 바꾸지 않고 D17에 따라 판정·송출을 계속한다. 두 축 각각 16,384와 16,385 경계에서 파일 쌍과 실패 사유를 확인한다.

### 08. 판정 목록을 이전 버전으로 복구하면 필터가 옛 장면을 계속 기준으로 쓴다 · 정적 분석

[D30의 비교 기준](modules/gate-filter/SPEC.md#L22-L25)은 같은 세션과 목록 버전에서만 유효하다. [감독자](modules/gate-supervisor/src/main.rs#L95-L101)가 필터를 유지한 채 audit만 재기동할 때, 상태 파일을 잃거나 오래된 백업이 복원되면 [목록 버전이 낮아질 수 있다](modules/gate-audit/src/catalog.rs#L53-L68). 정상적으로 같은 상태를 복원하는 경우에는 이 조건이 성립하지 않는다.

예를 들어 버전 5에서 장면 A가 기준이고 `audit.yaml`로 버전 1을 복원하면 [새 버전 통지](modules/gate-supervisor/src/audit.rs#L103-L110)를 받아도 [필터가 무시](modules/gate-filter/src/main.rs#L49-L54)한다. 같은 A는 새 목록으로 검사되지 않고 다른 B는 등록돼도 [성공 응답의 버전이 낮아](modules/gate-filter/src/main.rs#L138-L147) 기준을 바꾸지 못해 반복 등록될 수 있다.

**수정과 회귀 시험** — 새 audit 프로세스의 준비 통지에서 버전 하락을 확인하면 필터를 재기동하거나 대기 응답과 비교 기준을 함께 초기화한다. [일반적인 지연 통지 무시 규칙](docs/preprocessing.md#L18-L22)은 유지한다. 버전 5에서 1로 복구한 뒤 `A, A, B, B`를 보내 A와 B가 한 번씩만 등록되고 이전 프로세스의 늦은 응답이 기준을 되살리지 않는지 확인한다.

## P3 내부 계약과 운영 문서

### 09. IPC와 저장 모듈이 숫자가 아닌 세션 ID를 받아들인다 · 재현

[IPC v1](docs/ipc.md#L179-L191)은 세션 ID를 64바이트 이내의 10진수 문자열로 정한다. [공통 검사](ipc/src/contract.rs#L100-L106)는 비어 있지 않은지만 확인하고 [저장 검사](modules/gate-storage/src/record.rs#L107-L110)는 일반 ID 문법을 쓴다. `session_id="abc"`를 원본·판정 FD와 일치시켜 10×10 프레임을 직접 보내자 `store_result.ok=true`로 저장됐다. [선별](modules/gate-filter/src/main.rs#L62-L64)·[송출](modules/gate-stream/src/main.rs#L210-L212)·[판정](modules/gate-audit/src/queue.rs#L184-L186)은 같은 값을 거부한다. 정상 입력 노드는 숫자를 생성하므로 내부 패킷 검증 시 드러나는 차이다.

**수정과 회귀 시험** — `gate-ipc`에서 세션 ID의 ASCII 숫자 여부, 길이와 `u64` 범위를 함께 검사한다. 정상 숫자, 문자·부호 포함, 빈 문자열, 범위 초과를 각 요청·응답에 적용하고 세션 생성 전의 오류 통지는 허용한다.

### 10. 판정 소스가 송출 구독만 받아도 디코딩을 시작한다 · 정적 분석

[기동 계약](docs/ipc.md#L184)은 `audit:true`일 때 첫 audit 구독 또는 해제 통지를 기다리도록 한다. [입력 노드의 시작 조건](modules/gate-ingest/src/main.rs#L281-L304)은 경로와 관계없이 `subscribe`이면 시작한다. 송출 구독이 먼저 오면 파일 첫 장면을 판정 경로가 놓칠 수 있다. [현재 감독자](modules/gate-supervisor/src/channel.rs#L338-L356)는 보통 [판정 경로를 먼저 결정](modules/gate-supervisor/src/channel.rs#L176-L185)하므로 단독 노드의 순서 의존성이다.

**수정과 회귀 시험** — 판정 소스의 대기 상태는 audit 경로의 첫 통지만 해제하도록 한다. 송출 구독을 먼저 보내고 첫 audit 통지 전에는 디코딩이 시작되지 않는지, 구독과 구독 해제 양쪽에서 한 번만 시작하는지 확인한다.

### 11. VLM 호출의 별도 시간·크기 제한이 운영 문서에서 빠져 있다 · 정적 분석

[전체 호출 기한](docs/d315aop.md#vlm-응답-기한)은 기본 30초이고 [추출한 답변을 담은 IPC 패킷](docs/audit.md#L126-L128)은 최대 65,536바이트다. 이와 별개로 구현에는 [DNS 조회와 연결 시도에 각각 1초](modules/gate-vlm-client/src/main.rs#L34-L39), [답변 추출 전 HTTP 본문 전체에 1 MiB](modules/gate-vlm-client/src/api.rs#L227-L255) 제한이 있다. 전체 기한이 남아 있어도 접속에 실패하거나, 짧은 판정에 큰 부가 정보가 붙으면 `response_too_large`가 발생할 수 있다.

**보완과 회귀 시험** — D58의 전체 기한과 별도로 적용되는 제한 및 오류를 운영 문서에 명시한다. 연결 지연, 짧은 답변을 담은 1 MiB 초과 HTTP 본문, 직렬화한 `infer_result`만 65,536바이트를 넘는 경우를 나눠 확인한다.

### 12. 보관 기간의 시작 시각이 실제 저장 완료보다 이르다 · 정적 분석

[D14·D18의 만료 기준](docs/storage.md#보관-기간과-만료)은 [JSON을 공개해 두 파일이 완성된 시각](docs/storage.md#L138)이다. 구현은 [JSON 직렬화 때 `saved_at`을 기록](modules/gate-storage/src/record.rs#L136-L144)한 후 [JSON 쓰기·동기화, WebP 링크와 디렉터리 동기화, JSON 공개](modules/gate-storage/src/archive.rs#L144-L154)를 진행한다. 이 사이 저장소가 지연되면 [만료 판단](modules/gate-storage/src/archive.rs#L221-L228)도 그만큼 앞당겨져 정리 주기에 따라 보관 기간을 채우기 전에 삭제될 수 있다.

**수정과 회귀 시험** — WebP 확정 등 오래 걸리는 작업을 먼저 마치고 최종 공개에 최대한 가까운 시각에 `saved_at`을 정한다. 공개 전 JSON에 시각을 넣어야 하므로 허용 오차 또는 별도로 확인 가능한 완료 기준을 명시한다. 제어 가능한 시계로 공개 직전 지연을 넣고 공개 후 168시간 직전과 경계에서 두 파일의 보존·삭제를 확인한다.

## 실행 검증과 남은 확인 사항

| 구분 | 결과 |
| --- | --- |
| 호스트 release | `cargo build --workspace --bins --release --locked` 성공. `cargo test --workspace --release --locked`에서 131개 통과, 실패 0개, 기본 제외 1개 |
| YuNet 실제 모델 | [기본 제외 시험](docs/run.md#L168-L177)을 2023mar와 2026may 가중치로 각각 실행해 모두 통과. [시험 요청의 기한은 4초](modules/gate-yunet/tests/node.rs#L87-L91)이므로 운영 기한 충족 여부는 별도 확인 필요 |
| 호스트 통합 | [integration.py](tests/integration.py)에서 공개 동영상·MediaMTX·모의 HTTP VLM으로 요청 6건과 저장 6쌍 확인. 두 채널과 동시 시청, 공유 제어, 정상적인 자동 종료, 판정·저장 지연 중 송출과 송출 정지 중 판정·결과 전달 확인 |
| Docker AMD64 | 현재 소스로 이미지 빌드 후 [container.py](tests/container.py), [audit_management.py](tests/audit_management.py), [remote_http.py](tests/remote_http.py) 통과. 재기동·임시 경로 격리, 목록 충돌·순차 호출, IP와 DNS를 이용한 두 API의 성공·실패 경로 확인 |
| ARM64 크로스 빌드 | `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --workspace --bins --release --locked --target aarch64-unknown-linux-musl` 성공. 바이너리 9개가 정적 링크된 AArch64 ELF임을 확인 |

기본 시험과 별도로 01·02·03·07·09를 임시 환경에서 확인했다. 추가 시험에는 모의 상대 노드와 합성 프레임을 사용했고 저장소의 상시 회귀 시험에는 아직 포함되지 않았다.

- **실제 VLM** — 개발 호스트에 `VLM_BASE_URL`과 `VLM_MODEL_ID`가 설정되어 있지 않았고 예시 포트에서 실행 중인 서버도 확인되지 않았다. [D51의 원본 장면과 실제 판정 대조](docs/d315aop.md#동영상으로-판정-기능-확인)는 미검증이다.
- **배포 환경** — 실제 SSH 연결의 [30초 무응답 종료](docs/run.md#L100), D315AOP·Jetson의 카메라 협상, YuNet의 [송출 85ms·사진 1초 기한](docs/run.md#L77), D48의 촬영부터 시청 화면까지 500ms 목표는 호스트 시험으로 확인하지 않았다.
