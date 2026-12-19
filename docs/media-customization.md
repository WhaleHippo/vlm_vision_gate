# 영상 처리 설정과 하드웨어 가속 선택

기본 이미지는 호스트와 Jetson에서 같은 Rust 코드로 H.264를 처리한다. **송출 화질과 속도는 실행 중에 바꿀 수 있다.** GStreamer나 Jetson 전용 가속기를 사용하려면 포크에서 코드를 수정하고 이미지를 다시 빌드해야 한다. 현재 `sources.yaml`과 제어 명령에는 가속기를 선택하는 옵션이 없다.

## 먼저 송출 설정으로 부하 확인하기

[입력 예시](streaming.md#카메라와-비디오-설정-예시)의 `clip`이 재생 중이고 송출은 꺼져 있다고 가정한다. [제어 연결](streaming.md#제어-메시지-예시)을 유지하면서 아래 요청을 한 줄씩 보낸다. 첫 요청의 성공 응답을 받고 기본 설정에서의 부하를 확인한 다음 두 번째 요청을 보낸다.

```jsonl
{"op":"start","source_id":"clip"}
{"op":"update","source_id":"clip","long_edge_px":480,"fps":15}
```

1920×1080, 30 FPS 입력이라면 송출 크기는 640×360에서 480×270으로, FPS 상한은 30에서 15로 바뀐다. 생략한 `bitrate_bps`는 채널당 1 Mbps로 유지된다. 네트워크 사용량을 낮추려면 이 값도 조정한다. 변경은 해당 채널의 모든 시청자에게 적용되며 재접속이 필요할 수 있다. 각 설정의 영향을 구분하려면 [`update`](streaming.md#설정-변경)로 한 번에 한 필드만 바꿔 본다.

- **송출 중에만 부하가 크면** 축소, 얼굴 처리, 인코딩 시간을 나눠 확인한다. 송출 크기를 줄여도 [YuNet 2026may](run.md#yunet-모델과-검출-해상도)는 입력 해상도로 얼굴을 검출한다.
- **송출을 꺼도 부하가 크면** 입력 디코딩과 색상 변환, 판정과 저장을 따로 확인한다. 송출 설정은 입력 해상도와 디코딩 속도, VLM에 보낼 이미지 크기, 저장 사진 해상도를 바꾸지 않는다.

## 포크에서 구현 방식 고르기

GStreamer는 여러 플러그인을 연결하는 프레임워크다. **특정 하드웨어에 얼마나 의존하는지는 선택한 플러그인과 노드 사이에 주고받는 버퍼 형식에 달려 있다.** 예를 들어 Jetson 전용 플러그인을 지정한 경로를 일반 PC나 WSL에서 쓰려면 해당 환경에서 동작하는 구현을 따로 준비해야 한다.

| 방식 | 장점 | 비용과 제약 |
| --- | --- | --- |
| 현재 Rust CPU 처리 | 호스트와 보드에서 같은 경로를 시험할 수 있고 정적 바이너리와 MediaMTX로 [이미지를 구성](image-build.md)할 수 있다. | 입력 해상도가 높거나 동시 채널이 많으면 CPU 연산과 메모리 복사가 병목이 될 수 있다. |
| GStreamer와 소프트웨어 코덱 | 플러그인을 조합해 새 입력 형식과 코덱을 지원하기 쉽다. 특정 보드의 영상 가속기가 필요 없다. | 런타임과 플러그인을 배포해야 한다. 처리 속도는 코덱 구현과 설정에 따라 달라진다. |
| [GStreamer와 Jetson 플러그인](https://docs.nvidia.com/jetson/archives/r39.2/DeveloperGuide/SD/Multimedia/AcceleratedGstreamer.html) | 디코딩(`nvv4l2decoder`), 변환·축소(`nvvidconv`), 인코딩(`nvv4l2h264enc`)을 전용 하드웨어에 맡겨 CPU 부하를 줄일 수 있다. | JetPack, 드라이버와 컨테이너의 플러그인 구성이 맞아야 한다. NVIDIA 버퍼(NVMM)와 CPU 메모리 사이의 복사 비용이 남을 수 있다. |
| [Jetson Multimedia API](https://docs.nvidia.com/jetson/archives/r39.2/DeveloperGuide/SD/Multimedia/MultimediaApis.html) 직접 연동 | 기존 Rust 노드에서 병목이 확인된 단계만 교체하고 나머지 경로를 유지할 수 있다. | 장치 의존성은 남는다. 버퍼 수명, 동기화, 오류 복구와 Rust에서 호출할 네이티브 라이브러리를 직접 관리한다. |

[확정 사항 D09](decisions.md#확정-사항)는 GPL·LGPL 의존성을 피하도록 정한다. [GStreamer 코어는 LGPL](https://gstreamer.freedesktop.org/documentation/frequently-asked-questions/licensing.html)이므로 위 두 GStreamer 구성은 이 정책을 유지하는 배포에 맞지 않는다. 직접 연동할 때도 [네이티브 라이브러리와 전이 의존성, 재배포 조건](d315aop.md#의존성과-라이선스)을 확인한다.

## 코드에서 바꿀 지점

예를 들어 여러 H.264 카메라의 디코딩이 병목이라면 `gate-ingest`에만 Jetson용 디코더를 추가하고 송출과 판정 코드는 유지할 수 있다. 호스트 빌드에서는 기존 CPU 디코더를 선택하고 Jetson 빌드에만 장치 라이브러리를 연결하면 WSL에서도 같은 입력으로 공통 기능을 시험할 수 있다.

| 단계 | 현재 경계와 교체 시 확인할 사항 |
| --- | --- |
| 입력 디코딩 | MP4와 RTSP는 [`gate-ingest`의 H.264 처리](../modules/gate-ingest/src/h264.rs)를 공유한다. `rust_h264`를 NVDEC로 교체할 때 [`Input::deliver`](../modules/gate-ingest/src/main.rs)에 원본 크기의 RGB8, 실제 행 간격과 표시 시각을 넘긴다. [V4L2의 RGB3·YUYV·MJPG](../modules/gate-ingest/src/camera.rs)는 별도 경로다. |
| 변환과 축소 | [`gate-stream`의 `resize`](../modules/gate-stream/src/video.rs)를 VIC로 대체한다면 송출용 사본만 축소한다. 판정과 저장에 필요한 원본은 유지한다. RGB8과 가속기가 지원하는 형식 사이의 변환 비용도 측정한다. |
| 송출 인코딩 | [`Live::publish`](../modules/gate-stream/src/main.rs)에서 FPS 제한, 축소, 얼굴 처리를 거친 영상을 `h264r` 대신 NVENC에 넘길 수 있다. [RTSP 게시 코드](../modules/gate-stream/src/rtsp.rs)는 4바이트 길이 접두사가 있는 AVCC, SPS/PPS와 90 kHz 기준 타임스탬프를 사용한다. 인코더가 Annex B를 출력하면 게시 전에 형식을 맞춘다. |

현재 [프로세스 간 통신](ipc.md#구현된-v1-연결과-필드)은 읽기 전용 RGB8 공유 메모리를 사용한다. 이 경계를 유지하면 다른 노드의 변경을 줄일 수 있지만, 매 프레임을 RGB8로 변환하는 비용이 남는다. NVMM 버퍼를 노드 간에 직접 공유하려면 송수신 양쪽의 형식 검증, 동기화와 [버퍼 회수](ipc.md#버퍼-수명과-지연-처리)도 함께 설계해야 한다.

## 변경 전후 비교하기

1. **호스트에서 기능을 확인한다.** [같은 입력으로 송출과 판정을 실행](d315aop.md#같은-입력의-송출과-판정-동시-시험)해 한쪽이 느려져도 다른 쪽이 진행되는지 본다. 송출 영상의 블러, 블러 전 원본에서 만든 판정용 이미지, 입력 해상도에서 [별도로 얼굴을 처리한 저장 사진](storage.md#사진마다-얼굴-처리)을 대조한다.
2. **인코더를 바꿨다면 재생을 확인한다.** 시청자가 늘어도 채널마다 H.264를 한 번만 인코딩해 MediaMTX에 게시한다. RTSP over TCP로 송출 도중 접속하거나 해상도 변경 후 재접속해도 영상이 보이는지 확인한다. 기존 플레이어와의 호환성 비교에는 [현재 인코더 설정](../modules/gate-stream/src/video.rs)인 Constrained Baseline, B 프레임 0개, 참조 프레임 1개를 기준으로 삼는다.
3. **장치 성능은 같은 조건에서 비교한다.** [실제 BSP](d315aop.md#기준-장치와-bsp)와 전력 모드를 기록하고 입력 영상, 채널 수, 송출 설정, YuNet 모델과 판정 부하를 맞춘다. CPU 사용률, 실제 송출 FPS, 프레임 누락과 [촬영부터 화면 표시까지의 지연](streaming.md#영상-지연-목표)을 비교한다. 500ms 목표에는 SSH 전송과 재생 버퍼도 포함된다.

[NVIDIA 공개 측정 표 3](https://developer.nvidia.com/blog/?p=55019)에서 AGX Orin 64GB 설정의 개발 키트는 1080p H.264를 초당 400프레임 디코딩하고 178프레임 인코딩했다. 최대 성능 모드에서 두 작업을 따로 실행한 Multimedia API 예제의 수치다. 이 결과로 얼굴 처리와 판정을 포함한 동시 채널 수나 현재 구현 대비 향상 배수를 계산할 수는 없다.
