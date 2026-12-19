# 아키텍처

입력을 한 번 디코딩하고 블러나 해상도 조정 전에 분기한다. 모든 카메라는 중계하고, 선택한 입력만 변화 비교와 VLM 판정을 거친다. 판정이 완료되면 결과와 해당 사진을 장치의 SSD/HDD에 저장한다.

## 프로세스와 데이터 흐름

```mermaid
flowchart TB
    C["카메라 · 비디오 · 사진 스트림"] --> I
    subgraph box["단일 컨테이너"]
        I["gate-ingest<br/>입력 구분 · 디코딩"]
        I -->|"모든 카메라"| S["gate-stream<br/>블러 · 인코딩"]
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

그림의 화살표는 데이터 이동 방향이다. 외부 시청자가 SSH 연결을 시작한다. [자체 Rust 바이너리 8종](../modules/README.md) 중 `gate-supervisor`는 그림에 나온 작업용 바이너리 7종과 [MediaMTX](https://github.com/bluenviron/mediamtx)를 관리한다. 기존 로컬 VLM, SSH 서버, 영구 저장소는 호스트에 둔다.

## 카메라 두 대 중 한 대만 검사하는 예시

[입력 설정 예시](streaming.md)에서 두 카메라의 원본 해상도가 모두 1280×720이라고 가정한다. 아래 크기는 종횡비를 유지해 축소한 값이다.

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
    par 모든 카메라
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
- **송출 장애** — 인코더나 MediaMTX 연결이 복구되면 영향을 받은 채널을 다시 게시한다. 로컬 판정은 계속한다.
- **저장 장애** — 저장 실패를 판정 상태와 분리해 기록한다. 디스크 오류나 보관 기간 정리가 입력과 중계를 막지 않도록 한다.
