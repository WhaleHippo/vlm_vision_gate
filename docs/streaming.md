# 입력과 스트리밍

## 서로 다른 입력을 받는 방법

`gate-ingest`는 입력마다 어댑터를 선택한다. 카메라·비디오·사진이라는 **입력 종류**와 장치·파일·네트워크라는 **접속 방식**을 따로 다룬다. 같은 RTSP 주소 형식이라도 실시간 카메라와 녹화 영상의 종료 처리가 다를 수 있다.

| 종류 | 어댑터 후보 | 확인할 내용 |
| --- | --- | --- |
| 카메라 | USB/V4L2, IP 카메라의 RTSP, 보드별 카메라 드라이버 | 장치 식별, 실제 협상된 픽셀 형식·해상도·FPS, 단절 후 재연결 |
| 비디오 | 동영상 파일, 네트워크 비디오 | 컨테이너와 코덱, 영상 트랙, 재생 시각, 정상 종료와 단절 구분 |
| 사진 스트림 | 순차로 들어오는 독립 이미지, 연속 이미지 전송 | 이미지 경계, 형식과 크기, 수신 순서, 손상된 이미지 구분 |

어댑터 후보는 지원 계획을 세우기 위한 예시다. 입력을 열 때 장치 응답, 미디어 헤더, 디코딩 결과를 설정과 대조한다. 확장자만으로 형식을 확정하지 않는다. 형식이 맞지 않으면 해당 입력의 오류를 남기고 다른 입력을 계속 처리한다.

### 카메라 두 대의 설정 예시

아래 `sources.yaml`은 장치와 네트워크 카메라를 함께 쓰는 설계 예시다. 주소와 경로는 설명용이다.

```yaml
version: 1
sources:
  - source_id: front
    kind: camera
    adapter: v4l2
    endpoint: /dev/video0
  - source_id: side
    kind: camera
    adapter: rtsp
    endpoint: rtsp://camera.example/stream
audit_sources: [front]
```

- 모든 카메라를 `/<source_id>`에 게시한다. `front`와 `side` 모두 YuNet을 거치며 `front`만 [판정 경로](audit.md)로도 보낸다.
- `source_id`는 재연결 후에도 유지한다. 같은 ID가 두 장치에 대응하면 구성을 거부한다. 물리 장치가 여러 대라면 장치 번호가 바뀌어도 식별할 수 있도록 고정 경로나 일련번호를 사용한다.
- `audit_sources`는 검사할 ID 목록이다. 빈 목록은 검사 대상이 없다는 뜻이다. 존재하지 않는 ID를 대체하기 위해 다른 카메라를 사용하지 않는다.
- 비디오와 사진도 같은 ID로 판정 대상을 지정할 수 있다. 이 입력의 외부 송출 범위는 [Q02](decisions.md)에 남겼다.

## 얼굴 처리와 예외 송출

카메라별 `gate-stream`이 송출할 프레임마다 `gate-yunet`에 검출을 요청한다. `gate-yunet`은 [YuNet](https://github.com/opencv/opencv_zoo/tree/main/models/face_detection_yunet)으로 얼굴을 찾고 좌표를 원본 해상도로 환산해 돌려준다. `gate-stream`은 같은 [프레임 식별자](ipc.md)의 응답만 받아 좌표를 검증하고 블러 영역을 화면 안으로 제한한다.

| 상황 | 송출할 프레임 | 기록할 상태 예시 |
| --- | --- | --- |
| 얼굴 한 개 이상 검출, 모든 영역 처리 성공 | 송출용 사본에서 검출된 모든 얼굴을 블러 처리 | `blurred` |
| 정상 응답, 얼굴 0개 | 원본 그대로 | `no_face` |
| 검출기 미준비·오류·기한 초과, 잘못된 좌표, 블러 실패 | 작업 중인 사본을 버리고 보존한 원본 그대로 | `fallback`과 실패 사유 |

**얼굴 블러는 완전한 익명화를 보장하지 않는다.** 얼굴을 놓치거나 처리가 실패하면 원본 얼굴이 보일 수 있다. 이때도 같은 채널을 사용한다. 정상 미검출이 많은 환경에서 장애를 구분할 수 있도록 채널별 정상 미검출 건수와 실패 건수를 별도로 센다.

이 문서에서 원본 송출은 블러를 생략하고 해당 프레임을 인코더로 보내는 동작이다. 압축 영상은 디코딩과 재인코딩을 거치므로 입력과 출력의 비트열은 달라질 수 있다. VLM은 언제나 블러 전 프레임을 사용한다.

## MediaMTX와 SSH 터널

외부 수신에는 MediaMTX와 SSH를 통한 TCP 연결을 사용한다. 아래는 이를 **RTSP over TCP**로 구성하는 제안이다. [MediaMTX의 RTSP 전송 방식](https://mediamtx.org/docs/features/rtsp-specific-features)에 따라 제어와 미디어를 같은 TCP 연결로 보내도록 게시자와 시청자 모두 TCP를 지정한다. 별도 UDP 포워딩은 사용하지 않는다.

| 구간 | `front` 기준 예시 |
| --- | --- |
| `gate-stream` → MediaMTX | `rtsp://127.0.0.1:8554/front`로 게시 |
| 외부 시청자 → D315AOP의 SSH 서버 | 시청자 측 `127.0.0.1:18554`를 장치 측 `127.0.0.1:8554`로 포워딩 |
| 시청 프로그램 → 터널 입구 | `rtsp://127.0.0.1:18554/front`를 TCP로 열기. 다른 채널은 끝 경로를 `/side`로 변경 |

### 장치 측 설정안

Linux에서 컨테이너가 [호스트 네트워크](https://docs.docker.com/engine/network/drivers/host/)를 공유하는 구성을 전제로 한다. MediaMTX는 호스트 루프백에만 바인딩한다. Docker 포트 공개 옵션은 사용하지 않는다. 이때 컨테이너의 다른 수신 소켓도 호스트 네트워크에 열리므로 자체 모듈 사이에는 [Unix 도메인 소켓](ipc.md)을 사용한다.

아래는 [MediaMTX v1.22.1 설정 참조](https://mediamtx.org/docs/references/configuration-file)를 기준으로 한 네트워크·경로 항목 발췌다. 실제 배포 버전과 인증 정보는 별도로 결정한다.

```yaml
rtsp: true
rtspAddress: "127.0.0.1:8554"
rtspTransports: [tcp]
rtmp: false
hls: false
webrtc: false
srt: false
moq: false
api: false
metrics: false
pprof: false
playback: false
pathDefaults:
  source: publisher
  overridePublisher: false
paths:
  front: {}
  side: {}
```

MediaMTX가 카메라 주소를 직접 가져오면 블러 경로를 우회한다. 지정된 경로에는 `gate-stream`만 게시하도록 게시 권한과 시청 권한을 분리한다. SSH 터널을 거친 연결도 서버에서는 로컬 연결로 보일 수 있어 IP만으로 두 권한을 구분하지 않는다. 배포 시 익명 게시 권한을 제거하고 접근 자격은 이미지 밖에서 주입한다.

### 외부 시청자 측 접속 예시

장치에 접속할 수 있는 계정과 호스트명으로 `viewer@d315aop`를 대체한다. 다음 명령은 시청자 컴퓨터에서 실행하며, 터널을 열어 둔 동안 위의 재생 주소를 사용한다.

```sh
ssh -N -T -o ExitOnForwardFailure=yes \
  -L 127.0.0.1:18554:127.0.0.1:8554 viewer@d315aop
```

호스트 SSH 서버가 [로컬 포트 포워딩](https://man.openbsd.org/ssh.1#L)을 허용해야 한다. 시청 전용 계정에는 [PermitOpen](https://man.openbsd.org/sshd_config.5#PermitOpen)으로 목적지를 `127.0.0.1:8554`로 제한하는 방안을 권장한다. 터널 종료는 해당 시청자의 수신에만 영향을 준다.
