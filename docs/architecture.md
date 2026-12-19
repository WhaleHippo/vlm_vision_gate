# 아키텍처

한 입력을 한 번 열고 디코딩한 뒤, 블러 처리 전에 스트리밍과 판정 경로를 나눈다. 모든 카메라가 스트리밍 경로에 연결된다. 입력별로 판정 경로에 연결할지 따로 정한다.

## 프로세스와 데이터 흐름

아래는 [확정 요구사항](decisions.md)을 구현하기 위한 구조다. 화살표는 데이터 이동 방향이다. 외부 시청자가 SSH 연결을 시작한다.

```mermaid
flowchart TB
    C["카메라 여러 대"] --> I
    F["비디오 · 사진 스트림"] --> I
    subgraph box["단일 컨테이너"]
        I["gate-ingest<br/>입력 구분 · 디코딩"]
        S["gate-stream<br/>블러 · 인코딩"]
        Y["gate-yunet<br/>얼굴 검출"]
        M["MediaMTX<br/>채널별 중계"]
        A["gate-audit<br/>표본 선택 · 결과 검증"]
        V["gate-vlm-client<br/>요청 형식 변환"]
        I -->|"모든 카메라"| S
        S -->|"검출 요청"| Y
        Y -->|"얼굴 좌표"| S
        S -->|"RTSP over TCP"| M
        I -->|"선택한 입력의 원본"| A
        A -->|"이미지와 프롬프트"| V
        V -->|"모델 응답"| A
    end
    P["audit.yaml"] --> A
    M -->|"루프백"| H["호스트 sshd"]
    H -->|"SSH 터널"| R["외부 시청자"]
    V <-->|"로컬 호출"| L["기존 로컬 VLM"]
    A --> J["판정 결과"]
```

그림에 나온 다섯 종류의 작업 프로세스와 이를 관리하는 `gate-supervisor`는 각각 Rust 바이너리다. `gate-supervisor`는 이미지에 포함한 외부 미디어 서버 [MediaMTX](https://github.com/bluenviron/mediamtx)도 관리한다. 호스트의 SSH 서버와 기존 로컬 VLM은 컨테이너 밖에 둔다. [모듈 구성](../modules/README.md)에서 시작과 복구 순서를 다룬다.

## 카메라 두 대 중 한 대만 검사하는 예시

입구 카메라 `front`와 측면 카메라 `side`를 동시에 중계하고 `front`만 검사한다. 두 카메라의 프레임 번호가 같아도 [입력 ID와 세션 ID](ipc.md)로 구분한다.

| 처리 단계 | `front` | `side` |
| --- | --- | --- |
| 입력 | 원본 프레임을 만들고 두 경로에 전달 | 원본 프레임을 중계 경로에만 전달 |
| 얼굴 처리 | YuNet이 검출한 두 얼굴을 송출용 사본에서 블러 처리 | 정상적으로 검출한 얼굴이 없으면 그대로 송출 |
| MediaMTX | `/front`로 게시 | `/side`로 게시 |
| VLM | 선택한 표본의 원본과 audit 프롬프트로 판정 | 원본과 판정 요청 모두 전달하지 않음 |

## 처리 순서와 장애 범위

```mermaid
sequenceDiagram
    participant I as gate-ingest
    participant S as gate-stream
    participant Y as gate-yunet
    participant M as MediaMTX
    participant A as gate-audit
    participant V as gate-vlm-client
    participant L as 기존 로컬 VLM
    par 카메라 중계
        I->>S: 원본 프레임
        S->>Y: 프레임별 검출 요청
        alt 블러 성공
            Y-->>S: 같은 프레임의 얼굴 좌표
            S->>S: 사본에 블러 적용
        else 미검출·실패
            S->>S: 원본 선택 및 사유 구분
        end
        S->>M: 선택한 영상을 인코딩해 게시
    and 검사 대상으로 선택한 입력
        I->>A: 블러 전 원본
        A->>V: 이미지와 프롬프트
        V->>L: 판정 요청
        L-->>V: 모델 응답
        V-->>A: 응답 또는 오류
        A->>A: 요청과 대조하고 판정 검증
    end
```

- **검출 지연** — 중계 경로는 해당 프레임의 검출 기한까지만 기다린다. 검출 또는 블러 실패 시 원본을 내보내고 뒤늦게 온 좌표는 버린다. [송출 정책](streaming.md)을 따른다.
- **판정 지연** — 입력별로 중계 큐와 검사 큐의 용량을 따로 제한한다. 검사 큐가 차도 중계에 필요한 프레임을 붙잡지 않는다. 판정 처리량이 부족하면 먼저 검사 빈도를 낮춘다.
- **입력 단절** — 해당 채널만 재연결하고 새 세션을 연다. 이전 세션의 결과를 새 영상에 적용하지 않는다. 유한한 파일의 정상 종료는 재연결 대상에서 제외한다.
- **송출 장애** — 인코더나 MediaMTX 연결에 실패하면 해당 게시를 다시 시작한다. 이 경우 블러를 생략해도 전송할 수 없으므로 송출 중단으로 기록한다. 로컬 판정은 계속한다.

두 경로는 장치의 메모리와 연산 자원을 공유한다. [실기기 시험](d315aop.md)에서는 VLM 추론 중에도 카메라별 송출 지연과 블러 실패율을 함께 측정한다.
