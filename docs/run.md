# Linux에서 빌드와 실행

이 구성은 CPU에서 실행한다. SSH 서버는 호스트에 준비한다. VLM은 로컬 또는 다른 호스트에서 실행 중인 서버를 사용한다. [장치 BSP](d315aop.md#기준-장치와-bsp)의 드라이버나 Jetson 전용 라이브러리를 이미지에 설치하지 않는다.

## 이미지

개발 PC에서 저장소 루트의 [Dockerfile](../Dockerfile)로 Jetson용 이미지를 만드는 기본 명령이다. Rust 바이너리를 미리 컴파일해 직접 패키징하거나 완성한 이미지를 장치로 옮길 때는 [이미지 빌드와 크로스 컴파일](image-build.md)을 따른다.

```sh
docker buildx build --platform linux/arm64 --load -t vision-gate:arm64 .
```

실행 환경에는 Linux의 /proc, memfd와 Unix SOCK_SEQPACKET이 필요하다. 저장 경로는 openat2와 renameat2를 지원하는 커널과 파일 시스템을 사용한다. 아래 명령은 [호스트 통합 시험](#호스트-통합-시험)에 사용하는 개발 PC용 바이너리를 빌드하고 시험한다.

```sh
cargo build --workspace --bins --release --locked
cargo test --workspace --release --locked
```

## 설정과 마운트

1. 호스트 전용 디렉터리에 [sources.yaml](../deploy/sources.yaml), [audit.yaml](../deploy/audit.yaml), [mediamtx.yml](../deploy/mediamtx.yml)을 복사한다. 문 개폐 프롬프트는 시험 예시다. [운영 기준](decisions.md#보류한-질문)은 운영자가 작성한다. 기록 만료 기준은 [storage.yaml](storage.md#보관-기간-설정)로 바꾼다.
2. [YuNet 모델과 검출 해상도](#yunet-모델과-검출-해상도)를 확인하고 2023mar 또는 2026may 중 하나를 같은 디렉터리에 `yunet.onnx`로 준비한다. 모델과 해당 고지문은 배포 환경에서 관리한다. **얼굴이 없거나 검출·블러에 실패하면 블러 전 영상과 사진을 사용한다.**
3. 입력 ID는 영숫자, 밑줄, 하이픈으로 1~64바이트다. [카메라와 비디오 설정 예시](streaming.md#카메라와-비디오-설정-예시)에 맞춰 sources.yaml을 작성하고 같은 이름을 mediamtx.yml의 paths에 등록한다. 카메라는 V4L2(RGB3, MJPG, YUYV), 파일은 H.264 AVC1 MP4, 네트워크는 H.264 RTSP over TCP를 사용한다. V4L2 장치만 필요한 경우 `--device=/dev/video0`처럼 지정한다. 단일 원본 RGB 버퍼 상한은 64 MiB다. 녹화가 끝나면 자동으로 다시 열지 않는다.
4. `VLM_BASE_URL`에 [로컬 또는 외부 서버의 HTTP 주소](d315aop.md#vlm-접속-주소와-모델-id)를 지정한다. `VLM_MODEL_ID`에는 이미지 입력을 지원하는 모델 ID를, 인증이 필요하면 `VLM_API_KEY`에는 키를 지정한다. [두 API와 이미지 형식](d315aop.md#vlm-호출-방식-선택)을 확인한다. 호스트 내부망 IP와 방화벽에서만 결과 포트를 허용한다. 결과 포트는 인증 없이 사진과 판정을 전송한다. `GATE_RESULT_ADDR`를 생략하면 결과 TCP 수신을 시작하지 않는다.
5. `GATE_PUBLISH_USER`와 `GATE_PUBLISH_PASSWORD`를 기동 시 환경변수로 전달한다. 감독자가 MediaMTX에 게시 전용 사용자를 추가한다. 사용자 이름에 `any`와 콜론을 사용하지 않는다. 인증값을 YAML이나 이미지에 넣지 않는다. 제어와 재생은 루프백만 허용하며 재생에는 인증이 필요 없다.
6. `STATE`는 판정 기록 및 임시 큐와 별도로 관리할 쓰기 가능 디렉터리다. 호스트에서 UID 1000 소유, 권한 0700으로 준비한다. [현재 프롬프트 목록](audit.md#프롬프트-목록과-영구-저장)이 본문과 함께 저장되므로 접근을 제한한다. 원자적 파일 교체를 위해 디렉터리 전체를 마운트한다. 마운트를 생략하면 같은 컨테이너에서 수정할 수 있지만 컨테이너를 삭제할 때 목록도 사라진다.

**다른 호스트로 HTTP 요청을 보내면 블러 전 판정용 이미지와 프롬프트, 설정한 경우 API 키까지 평문으로 전송된다.** 서버와 전송 경로를 신뢰할 수 있을 때만 외부 주소를 사용한다. 시험에는 공개 영상과 모의 인증값을 사용한다.

예를 들어 호스트 네트워크를 공유할 때 로컬 서버는 `http://127.0.0.1:8000/v1`, 다른 호스트는 `http://192.168.10.30:8000` 또는 `http://vlm.example.org:8000/v1`로 지정한다. HTTPS와 `/api/v1` 같은 경로 접두사는 지원하지 않는다. 각 판정은 선택한 서버와 API 경로에 한 번만 요청한다. 리다이렉트를 따르거나 실패한 요청을 재시도하지 않는다.

아래 예시에서 `CONFIG`, `INPUT`, `STATE`, `RECORDS`는 호스트의 절대 경로이고 `INPUT/clip.mp4`는 읽기 전용이다. `RECORDS`는 SSD/HDD 전용 저장 디렉터리다. `/run/vision-tunnel`은 등록 명령이 사용할 호스트 디렉터리다. 기본 실행 계정은 UID와 GID 1000이다. 기동 전에 이 계정에 설정·모델·입력의 읽기 권한과 기록·터널 디렉터리의 쓰기 권한을 부여한다. 장치가 별도 그룹에 속하면 Docker의 `--group-add`로 해당 GID를 추가한다.

```sh
export GATE_PUBLISH_USER=gate
export GATE_PUBLISH_PASSWORD="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
docker run --network host --stop-timeout 15 \
  --mount "type=bind,src=$CONFIG,dst=/etc/vision-gate,readonly" \
  --mount "type=bind,src=$INPUT,dst=/media/input,readonly" \
  --mount "type=bind,src=$STATE,dst=/var/lib/vision-gate/config" \
  --mount "type=bind,src=$RECORDS,dst=/var/lib/vision-gate/audit" \
  --mount type=bind,src=/run/vision-tunnel,dst=/run/vision-tunnel \
  -e AUDIT_SOURCE_ID=clip -e AUDIT_QUEUE_MAX_ITEMS=1024 \
  -e AUDIT_QUEUE_MAX_BYTES=8589934592 -e AUDIT_QUEUE_MEMORY_BYTES=1073741824 \
  -e GATE_PUBLISH_USER -e GATE_PUBLISH_PASSWORD -e GATE_RESULT_ADDR \
  -e AUDIT_RETENTION_DAYS -e VLM_BASE_URL -e VLM_MODEL_ID -e VLM_API_KEY \
  -e VLM_API_MODE -e VLM_IMAGE_FORMAT -e VLM_TIMEOUT_SECONDS vision-gate:arm64
```

큐 상한은 입력 크기와 메모리, 컨테이너의 가용 공간에 맞춘다. [대기 파일](storage.md#판정-대기용-임시-파일)은 마운트하지 않는다. 이미지의 기본 설정 `GATE_CONTAINER=1`을 유지한다. 이 설정에서 대기 파일 경로가 루트와 다른 마운트이면 판정을 시작하지 않는다. `GATE_TEST_STORAGE_DIR`는 호스트 통합 시험 전용이다.

배포 이미지의 `gate-audit`만 실행 파일의 setgid 비트로 전용 GID 60001을 받아 `/var/spool/vision-gate`를 통과할 수 있다. 이 그룹을 `--group-add`로 공유하지 않는다. 일반 실행 계정이 대기 경로에 접근할 수 있으면 감독자가 기동을 거부한다. `nosuid`나 컨테이너 전체의 `no-new-privileges` 등으로 setgid 적용이 막히면 판정 노드가 대기 경로를 열지 못한다. `audit.yaml`과 설정 디렉터리는 UID 1000으로 읽을 수 있게 한다.

## YuNet 모델과 검출 해상도

[OpenCV Zoo](https://github.com/opencv/opencv_zoo/tree/main/models/face_detection_yunet)의 두 모델은 같은 학습 가중치를 사용한다. 2026may는 2023mar의 입력 높이와 너비를 가변으로 내보낸 모델이다. `gate-yunet`은 `/etc/vision-gate/yunet.onnx`의 ONNX 입력 규격을 읽어 송출과 저장에 사용할 처리 방식을 자동으로 선택한다.

| 모델 파일 | 얼굴 검출 입력 | 1920×1080 원본 예시 |
| --- | --- | --- |
| [face_detection_yunet_2023mar.onnx](https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models/face_detection_yunet/face_detection_yunet_2023mar.onnx) | 긴 변을 640px로 맞추고 종횡비를 유지해 640×640 중앙에 배치한다. | 640×360으로 축소하고 위아래에 140px씩 채운다. |
| [face_detection_yunet_2026may.onnx](https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models/face_detection_yunet/face_detection_yunet_2026may.onnx) | 원본 픽셀을 그대로 사용한다. 필요한 경우 오른쪽과 아래에만 여백을 추가해 각 변을 32의 배수로 맞춘다. | 1920×1080을 유지하고 아래에 8줄만 채운다. 검출 좌표는 원본 범위로 제한한다. |

모델을 바꾸려면 호스트의 `$CONFIG/yunet.onnx`를 교체하고 컨테이너를 재시작한다. 이미지 재빌드나 추가 설정은 필요 없다. 두 모델 모두 CPU에서 실행하며 [송출 해상도와 VLM 입력 크기](architecture.md#입력-해상도와-처리-크기)는 별도로 정한다.

**2026may는 CPU 부하가 높아도 해상도를 낮추지 않는다.** 고해상도에서는 메모리와 처리 시간이 늘어날 수 있다. [검출 기한](#구현-기본값과-한도)을 넘기면 해당 영상이나 사진에 블러가 적용되지 않을 수 있으므로 실제 장치와 입력 해상도에서 확인한다.

## 구현 기본값과 한도

아래 값은 이 버전의 구현 선택이다. [확정 요구사항](decisions.md)과 [현장 조정이 필요한 전처리](preprocessing.md)를 구분해 적용한다.

| 단계 | 동작 |
| --- | --- |
| 입력 | 소켓에서 수신 대기 중인 한 장을 포함해 구독 경로별 3장·64 MiB까지 대기한다. 판정 표본 간격은 500ms다. |
| 선별 | 최대 160×90 RGB 축소본에서 노출 변화량을 보정한다. 한 채널 이상이 16 이상 변한 픽셀이 0.15% 미만이면 유사 장면으로 본다. 99.5% 이상이 검거나 하얗게 포화된 장면은 건너뛴다. |
| 판정 | 위 실행 예시의 1,024건·8 GiB, 메모리 1 GiB가 기본 대기 한도다. 총한도를 낮추면 메모리 기본값도 그 안으로 제한된다. |
| VLM 호출 | [전체 기한](d315aop.md#vlm-응답-기한)은 기본 30초다. DNS 조회와 TCP 연결은 각각 최대 1초다. [HTTP 본문과 IPC 응답](audit.md#vlm의-openai-호환-api)의 상한은 각각 1 MiB와 65,536바이트다. |
| 얼굴 처리 | [모델별 입력 크기](#yunet-모델과-검출-해상도)를 사용한다. 점수 기준은 0.8, NMS 기준은 0.3이다. 검출 기한은 송출 85ms, 사진 1초다. |
| 송출 | 원본보다 확대하지 않고 H.264 4:2:0에 맞춰 양 변을 짝수로 조정한다. 실제 출력은 한 변 16,384px 이하, 총 픽셀 수 4096×2160 이하다. |
| 사진 | [무손실 WebP](storage.md#저장-단위)는 원본 가로·세로가 각각 16,384px 이하여야 한다. 초과 시 판정 소스의 첫 프레임에서 `webp_dimension_exceeded`를 기록한다. 해당 해상도의 사진과 JSON은 저장하지 않으며 판정과 송출은 계속한다. |
| 저장과 결과 전송 | 저장 큐는 원본과 판정 목록을 합쳐 8프레임·128 MiB로 제한한다. 프레임 JSON은 최대 3 MiB다. 결과 TCP는 최대 64개 연결, 연결별 4건·256 MiB, 전송 기한 5초다. 보관 설정을 매초 확인하고 시작·변경·복구 시와 5분 간격으로 정리한다. |

배포 이미지의 `/licenses`에 Rust 의존성 목록과 고지문, [MediaMTX 및 런타임 고지문](../deploy/notices/runtime.txt)을 포함한다. MediaMTX가 사용하는 [filepath-securejoin v0.6.1 소스](https://github.com/cyphar/filepath-securejoin/tree/v0.6.1)는 해당 버전의 저장소에서 받을 수 있다.

## SSH와 제어

[등록 명령](../deploy/stream-tunnel)을 호스트에 설치하고 전용 SSH 계정의 ForceCommand로 지정한다. 해당 계정에는 등록 소켓의 그룹 쓰기 권한과 [지정 포트로의 로컬 포워딩](streaming.md#제어-포트와-재생-포트)만 부여한다. 예를 들어 소켓 디렉터리의 그룹을 전용 그룹으로 지정하고 setgid를 설정하면 새 소켓이 그 그룹을 상속한다. 계정별 포워딩 제한은 SSH 서버가 담당한다. 등록 명령은 Python 3 표준 라이브러리를 쓴다. [SSH 무응답 30초](streaming.md#ssh-터널-종료-기준)를 감지하려면 호스트의 SSH 서버에 응답 확인 설정이 필요하다. 다음은 전용 계정이 `operator`이고 등록 명령을 `/usr/local/bin/stream-tunnel`에 설치한 경우의 `sshd_config` 예시다.

```text
Match User operator
    ForceCommand /usr/local/bin/stream-tunnel
    PermitTTY no
    AllowStreamLocalForwarding no
    AllowAgentForwarding no
    X11Forwarding no
    AllowTcpForwarding local
    PermitOpen 127.0.0.1:8555 127.0.0.1:8554
    ClientAliveInterval 1
    ClientAliveCountMax 29
```

[OpenSSH의 응답 확인](https://man.openbsd.org/sshd_config.5#ClientAliveCountMax)을 1초 간격으로 설정한다. 위 값은 [무응답 횟수가 설정값을 넘으면 종료하는 구현](https://github.com/openssh/openssh-portable/blob/master/serverloop.c)에서 30번째 확인 때 세션을 닫는다. 사용 중인 서버 버전과 실제 장치에서 정상 종료와 30초 연속 무응답을 각각 검증한다. [포워딩 예시](streaming.md#제어-포트와-재생-포트)처럼 클라이언트의 표준 입력을 닫아도 SSH가 응답하면 등록이 유지된다. 마지막 등록 소켓이 닫히면 감독자는 추가 대기 없이 전체 송출을 취소한다.

호스트에서 직접 제어할 때는 `127.0.0.1:8555`에 TCP로 연결한다. [명령 예시](streaming.md#제어-메시지-예시)대로 한 줄씩 보내고 응답을 읽는다. 터널이 없으면 제어 연결을 하나 이상 열어 두어야 한다. 시작에 성공하면 `rtsp://127.0.0.1:8554/clip`을 TCP로 재생한다. [결과 수신](storage.md#연결과-전송-형식)은 별도 포트에서 연결 이후 새로 저장된 건만 받는다.

### 프레임별 저장과 수신

클린 설치를 기준으로 한다. `$RECORDS`에는 같은 디렉터리 안에서 하드 링크를 만들 수 있는 파일시스템을 사용한다. 이전 버전의 요청별 폴더는 변환하거나 만료 처리하지 않는다.

- [저장 경로](storage.md#저장-단위)는 프레임을 수신한 한국시간(KST) 기준이다. 예를 들어 `$RECORDS/2026-12-19/09-15-32.123_front_42.json`과 같은 이름의 `.webp`를 함께 확인한다. 판정이 늦어져도 수신 날짜 폴더에서 찾을 수 있다.
- **기존 단일 판정 JSON을 읽는 TCP 수신 프로그램은 변경이 필요하다.** 길이 두 개를 담은 8바이트 헤더는 유지한다. [새 JSON](storage.md#json-결과-예시)의 최상위에서 프레임 정보와 사진 정보를 읽고 `results` 배열에서 개별 판정을 읽는다. 여러 판정이 담긴 JSON도 받을 수 있게 [수신 길이 상한](storage.md#연결과-전송-형식)을 확인한다. 사진은 저장한 프레임당 한 번만 받는다.

### 실행 중 판정 기준 확인과 큐 제어

[판정 관리 명령](streaming.md#판정-관리-명령)은 송출과 같은 제어 연결에서 사용한다. 다음 예시는 호스트에서 목록만 조회한다. SSH 터널 없이 이 연결이 마지막 제어 연결인 상태에서 닫히면 기존 자동 종료 규칙에 따라 송출도 중지된다.

```python
import json
import socket

with socket.create_connection(("127.0.0.1", 8555), timeout=8) as client:
    client.sendall(b'{"op":"audit_list"}\n')
    with client.makefile("rb") as reply:
        print(json.loads(reply.readline(65536)))
```

`audit_disabled`가 나오면 기동 설정의 `AUDIT_SOURCE_ID`를 확인한다. `audits`가 빈 배열이면 `audit_add`로 첫 기준을 추가할 수 있다. 변경 직후에도 이미 등록된 건은 이전 목록으로 처리한다. 이를 폐기하려는 경우에만 `audit_queue_clear`를 보낸다.

같은 포트에 `{"op":"audit_pause"}`를 보내면 새 프레임 등록만 중단한다. 대기 건이 모두 처리되거나 입력이 재연결돼도 일시정지를 유지한다. `{"op":"audit_resume"}`을 보내면 이후 선별된 프레임부터 등록한다. 현재 구현에서는 `gate-audit`나 컨테이너 재기동 시 등록을 허용한다.

## 호스트 통합 시험

Python 3 표준 라이브러리, 위의 host release 빌드, PATH의 MediaMTX v1.22.1을 사용한다. 시험 경로와 포트는 실행마다 분리한다. [Intel 공개 시험 영상](https://github.com/intel-iot-devkit/sample-videos/blob/master/people-detection.mp4)을 사용하는 예시다.

```sh
work=$(mktemp -d)
curl -fsSL https://raw.githubusercontent.com/intel-iot-devkit/sample-videos/master/people-detection.mp4 -o "$work/people.mp4"
curl -fsSL https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models/face_detection_yunet/face_detection_yunet_2023mar.onnx -o "$work/yunet.onnx"
echo "18ffe8672d741e3e29c9d891d22c59d453720b086c25b35c88b393d55f92f693  $work/people.mp4" | sha256sum -c -
echo "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4  $work/yunet.onnx" | sha256sum -c -
python3 tests/integration.py "$work/people.mp4" --yunet "$work/yunet.onnx"
```

[통합 시험](../tests/integration.py)의 기본 모드는 로컬 HTTP 모의 응답으로 시험한다. 판정 응답을 보류해 임시 큐에 쌓이는 동안 RTSP 시청자 두 명에게 프레임이 도착하는지 확인한다. 같은 동영상을 두 입력으로 등록해 두 채널 송출, 개별 중지, 마지막 터널과 마지막 제어 연결 종료 때의 전체 중지도 확인한다. 해당 시험이 시작한 저장 프로세스와 송출 프로세스를 번갈아 일시 중지하고 나머지 경로의 동작, 송출 종료 후 판정 결과 전송과 파일 쌍을 대조한다. `--stage input`과 `--stage audit`는 각 중간 병합 단계의 간이 시험이다.

[컨테이너 시험](../tests/container.py)은 UID 1000으로 실행하는 Linux AMD64 호스트에서 위 시험 자료와 로컬 Docker 엔진을 사용한다. 임시 디렉터리를 결과 경로로 마운트해 재기동 후 기존 기록을 대조한다. 대기 파일 경로에 별도 마운트를 연결한 경우 판정이 시작되지 않고 호스트 파일이 보존되는지도 확인한다.

```sh
docker buildx build --platform linux/amd64 --load -t vision-gate:amd64 .
python3 -B tests/container.py vision-gate:amd64 "$work/people.mp4" "$work/yunet.onnx"
python3 -B tests/audit_management.py vision-gate:amd64 "$work/people.mp4" "$work/yunet.onnx"
python3 -B tests/remote_http.py vision-gate:amd64 "$work/people.mp4" "$work/yunet.onnx"
```

[판정 관리 시험](../tests/audit_management.py)은 모의 HTTP 응답을 지연한 상태에서 두 제어 클라이언트의 동시 수정 및 순서 변경 충돌, 큐 비우기, RTSP 재생, 같은 프레임의 세 프롬프트를 순서대로 호출한 뒤 판정 세 개를 담은 JSON과 WebP 한 장을 받는지 확인한다. 컨테이너를 새로 만들어 빈 목록과 삭제한 ID의 개정 이력을 복원하고 읽기 전용 상태 마운트에서 수정이 거부되는지 확인한다.

일시정지·재개 시험에서는 같은 공개 영상을 RTSP로 다시 받아 입력을 끊었다가 연결한다. 일시정지 중 메모리·파일 대기 건의 처리와 신규 등록 차단, 다른 연결에서의 재개, 프롬프트 변경과 결과 순서를 대조한다.

[외부 HTTP 시험](../tests/remote_http.py)은 Docker 내부 네트워크에서 별도 IP와 DNS 이름으로 두 API를 호출한다. 시험용 HTTP 서버와 RTSP 재생 클라이언트는 빌드 이미지 `rust:1.95.0-bookworm`의 Python 3를 사용한다. DNS 조회 실패, 연결 거부, 리다이렉트, 인증 실패, 시간 초과 후에도 재시도 없이 다음 판정과 송출이 계속되는지 확인한다. 요청 수와 내용, 인증 헤더, 저장된 파일 쌍을 대조한다.

[실제 로컬 VLM 시험](d315aop.md#동영상으로-판정-기능-확인)은 [로컬 서버 환경변수](d315aop.md#vlm-접속-주소와-모델-id)를 설정한 뒤 짧은 영상과 장면에 맞는 YAML을 사용한다. 서버와 모델은 이미지 입력과 [JSON 스키마를 지정한 구조화 출력](audit.md#vlm의-openai-호환-api)을 지원해야 한다. 아래 명령은 송출 없이 판정하며 `--keep`에는 새 경로를 지정한다. 등록과 응답의 순서, 요청별 식별자·판정·근거와 무손실 WebP 해상도를 검사한다. **임시 시험 경로에 원본 사진이 남을 수 있다.** 장면과 저장 결과를 대조한 뒤 시험 자료를 관리한다.

```sh
python3 tests/integration.py "$INPUT/clip.mp4" --stage live \
  --audit "$CONFIG/audit.yaml" --yunet "$CONFIG/yunet.onnx" --keep "$work/live"
```

실제 CPU 검출 시험은 위에서 받은 2023mar와 별도 디렉터리에 준비한 2026may에 같은 [scikit-image의 NASA 사진](https://scikit-image.org/docs/stable/api/skimage.data.html#skimage.data.astronaut)을 사용한다. 두 모델과 사진은 저장소나 배포 이미지에 포함하지 않는다. 가로·세로 방향과 해상도를 바꾸며 송출과 저장에서 검출한 얼굴 좌표를 원본과 대조한다.

```sh
curl -fsSL https://raw.githubusercontent.com/scikit-image/scikit-image/v0.25.2/skimage/data/astronaut.png -o "$work/astronaut.png"
echo "88431cd9653ccd539741b555fb0a46b61558b301d4110412b5bc28b5e3ea6cb5  $work/astronaut.png" | sha256sum -c -
YUNET_TEST_DIR="$work" cargo test -p gate-yunet --release --locked -- --ignored

mkdir -p "$work/2026may"
cp "$work/astronaut.png" "$work/2026may/astronaut.png"
curl -fsSL https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models/face_detection_yunet/face_detection_yunet_2026may.onnx -o "$work/2026may/yunet.onnx"
echo "ebafce4e3c118d6554634be5c27ab333b4c047a9a8c3faf1d7cf93101c22f0f0  $work/2026may/yunet.onnx" | sha256sum -c -
YUNET_TEST_DIR="$work/2026may" cargo test -p gate-yunet --release --locked -- --ignored
```
