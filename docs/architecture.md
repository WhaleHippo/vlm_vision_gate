# 아키텍처

입력을 한 번 디코딩하고 블러나 해상도 조정 전에 분기한다. **외부에서 시작을 요청한 카메라만 송출한다.** 별도로 지정한 검사 대상은 송출 상태와 관계없이 변화 비교와 VLM 판정을 거친다. 판정이 완료되면 결과와 사진을 장치의 SSD/HDD에 저장한다.

## 송출 제어와 재생

외부 프로그램은 [SSH 포워딩 두 개](streaming.md)를 연다. 제어 연결은 송출하는 동안 유지한다. 아래 포트 번호와 명령 형식은 설계 예시다.

```mermaid
sequenceDiagram
    participant C as 외부 제어 프로그램
    participant G as gate-control
    participant P as gate-supervisor
    participant S as gate-stream
    participant M as MediaMTX
    participant R as 시청자
    C->>G: SSH 18555 → 8555 · start
    G->>P: 제어 연결 ID와 채널별 설정
    P->>S: 채널 시작
    S->>M: RTSP 게시
    S-->>P: 게시 준비 완료
    P-->>G: 적용값과 경로
    G-->>C: 시작 성공
    R->>M: SSH 18554 → 8554 · RTSP 재생 요청
    M-->>R: TCP 영상
    opt 설정 변경
        C->>G: 같은 연결에서 update
        G->>P: 변경값 전달
        P->>S: 해당 채널 설정 적용
        S-->>P: 적용 결과
        P-->>G: 적용 결과
        G-->>C: 변경 응답
    end
    alt 명시적 중지
        C->>G: stop
        G->>P: 지정 채널 중지
    else 제어 연결 단절
        G->>P: 해당 연결의 모든 채널 중지
    end
    P->>S: 구독과 인코딩 종료
    S->>M: 게시 종료
```

재생 연결만 종료되면 송출은 계속된다. 제어 연결이 끊기면 해당 연결이 시작한 송출을 모두 중지한다. 제어 프로그램이 다시 접속하면 새 시작 요청이 필요하다.

## 프로세스와 데이터 흐름

```mermaid
flowchart TB
    C["카메라 · 비디오 · 사진 스트림"] --> I
    subgraph box["단일 컨테이너"]
        I["gate-ingest<br/>입력 구분 · 디코딩"]
        I -->|"송출 요청 채널"| S["gate-stream<br/>블러 · 인코딩"]
        S -->|"10~30 FPS"| M["MediaMTX"]
        S <-->|"채널당 10 FPS"| Y["gate-yunet<br/>CPU 얼굴 검출"]
        I -->|"선택한 입력당 초당 0.5~1장"| F["gate-filter<br/>변화 비교 · 960px 축소"]
        F -->|"축소본과 원본"| A["gate-audit<br/>프롬프트 결합 · 응답 검증"]
        A -->|"결과와 원본"| D["gate-storage<br/>사진 블러 · 보관 관리"]
        D <-->|"저장 사진마다 검출"| Y
        A <-->|"축소본과 판정 응답"| V["gate-vlm-client"]
    end
    M -->|"RTSP over TCP"| H["호스트 sshd"]
    H -->|"SSH 터널"| R["외부 시청자"]
    P["audit.yaml"] --> A
    V <-->|"로컬 호출"| L["기존 로컬 VLM"]
    D -->|"마운트"| B["호스트 SSD/HDD"]
```

위 그림은 영상과 판정 데이터의 이동 방향을 보여준다. [자체 Rust 바이너리 9종](../modules/README.md) 중 `gate-supervisor`는 `gate-control`, 그림에 나온 작업용 바이너리 7종과 외부 미디어 서버 [MediaMTX](https://github.com/bluenviron/mediamtx)를 관리한다. 기존 로컬 VLM, SSH 서버, 영구 저장소는 호스트에 둔다.

## 카메라 두 대 중 한 대만 검사하는 예시

[입력 설정 예시](streaming.md)에서 `front`만 검사 대상으로 지정했다. 부팅 직후에는 두 카메라 모두 송출하지 않는다. 아래는 원본 해상도 1280×720인 두 카메라에 각각 30 FPS와 20 FPS로 송출을 요청한 시점이다.

| 단계 | `front` | `side` |
| --- | --- | --- |
| 중계 | `/front`에 640×360, 30 FPS, 1 Mbps | `/side`에 640×360, 20 FPS, 1 Mbps |
| 스트리밍용 CPU YuNet | 초당 10회 검출, 보통 다음 2장에 좌표 재사용 | 초당 10회 검출, 보통 다음 1장에 좌표 재사용 |
| 검사 후보 | 1~2초마다 블러 전 원본 한 장을 직전 표본과 비교 | 후보를 보내지 않음 |
| VLM | 판정이 필요한 표본을 960×540으로 축소해 프롬프트와 함께 전달 | 호출하지 않음 |
| 저장 | 1280×720 원본에 별도 얼굴 검출·블러를 적용하고 판정 결과와 함께 기본 7일 보관 | 판정 사진을 만들지 않음 |

**송출 FPS, 얼굴 검출 FPS, 검사 후보 수, VLM 호출 수는 서로 다르다.** 예를 들어 `front`에서 10초간 1초마다 한 장을 뽑아 그중 3장만 통과했다면 단일 이미지 판정 요청은 3건이다. 세 건이 모두 정상 완료되면 저장용 사진도 3장 각각에 대해 YuNet을 실행한다.

## 처리 순서

```mermaid
sequenceDiagram
    participant I as gate-ingest
    participant S as gate-stream
    participant Y as gate-yunet
    participant F as gate-filter
    participant A as gate-audit
    participant V as gate-vlm-client
    participant D as gate-storage
    par 송출 요청 채널
        I->>S: 송출할 프레임
        opt 100ms 구간의 첫 프레임
            S->>Y: 중계용 검출 요청
            Y-->>S: 얼굴 좌표 또는 상태
        end
        S->>S: 유효한 좌표로 블러 후 MediaMTX에 게시
    and 선택한 입력
        I->>F: 초당 0.5~1장
        F->>F: 직전 표본과 비교
        opt 판정 필요
            F->>A: 긴 변 960px 축소본과 원본
            A->>V: 축소본과 audit 프롬프트
            V-->>A: 기존 로컬 VLM 응답
            opt 유효한 판정
                A->>D: 판정과 같은 요청의 원본
                D->>Y: 저장 사진 개별 검출
                Y-->>D: 해당 사진의 좌표 또는 상태
                D->>D: 사진 처리 및 결과 저장
                D-->>A: 저장 상태
            end
        end
    end
```

## 지연과 장애 범위

- **검출 지연** — 중계는 [송출 예외 정책](streaming.md)을 따른다. 저장 사진에는 [저장 정책](storage.md)을 적용한다. 두 용도의 요청 큐와 응답을 분리한다.
- **판정 지연** — [검사 후보](audit.md)가 밀려도 중계 큐는 계속 비운다. VLM의 대기 시간이나 결과가 게시 여부를 바꾸지 않는다.
- **입력 단절** — 재연결 시 해당 입력의 [세션](ipc.md)을 바꾸고 검출 좌표와 직전 비교 표본을 초기화한다. 유한한 파일의 정상 종료는 재연결 대상에서 제외한다.
- **송출 장애** — 인코더나 MediaMTX 복구 시 제어 연결과 요청이 여전히 유효한 채널만 다시 게시한다. 중지된 채널의 복구 요청은 폐기한다. 로컬 판정은 계속한다.
- **저장 장애** — 저장 실패를 판정 상태와 분리해 기록한다. 디스크 오류나 보관 기간 정리가 입력과 중계를 막지 않도록 한다.
