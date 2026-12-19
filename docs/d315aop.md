# D315AOP 배포와 검증

## 기준 장치와 BSP

첫 대상은 [AVerMedia D315AOP](https://professional.avermedia.com/en/product-detail/D315AOP) 중 **NVIDIA Jetson AGX Orin 64GB** 구성이다. 기준 BSP는 `AVERMEDIA_JETPACK-R4.1.7.7.2.1`이다.

| 출처 | 확인한 표기 |
| --- | --- |
| [AVerMedia D315AOP 다운로드](https://professional.avermedia.com/en/support/download?model_number=D315AOP) | 지정한 BSP의 Beta 항목에 JetPack 7.2.1, L4T 39.2가 함께 표기됨 |
| [NVIDIA JetPack Archive](https://developer.nvidia.com/embedded/jetpack-archive) | JetPack 7.2.1에 L4T 39.2.1을 대응시킴 |

두 자료의 L4T 세부 버전 표기가 다르다. AVerMedia 배포본 이름을 유지하고, 실제 설치한 패키지와 [호스트의 릴리스 정보](https://docs.nvidia.com/jetson/agx-orin-devkit/user-guide/setup_jetpack.html)를 확인한 뒤 빌드 환경을 맞춘다. 숫자만 보고 다른 BSP로 교체하지 않는다.

사용자가 실기기 호스트에서 확인할 읽기 전용 명령은 다음과 같다.

```sh
uname -m
cat /etc/nv_tegra_release
dpkg-query -W nvidia-l4t-core
```

설치에 사용한 AVerMedia BSP 파일명과 위 출력을 함께 기록한다. 이 명령만으로 제조사의 세부 배포판까지 식별할 수 있다고 가정하지 않는다.

## 호스트와 컨테이너의 경계

| 위치 | 맡는 일 |
| --- | --- |
| D315AOP 호스트 | 지정 BSP와 장치 드라이버, 컨테이너 실행 환경, SSH 서버, 이미 실행 중인 로컬 VLM 제공 |
| 단일 컨테이너 | 송출 제어용 `gate-control`을 포함한 [Rust 바이너리 9종](../modules/README.md), CPU 전용 YuNet 실행 환경, MediaMTX |
| 실행 시 주입 | 입력 설정, audit YAML, 보관 기간, YuNet 가중치, MediaMTX 설정, VLM 접속 정보와 필요한 인증 정보 |
| 호스트 SSD/HDD | [판정 결과와 입력 해상도 사진](storage.md)을 담을 전용 디렉터리를 컨테이너에 읽기·쓰기 마운트 |
| 외부 클라이언트 | [SSH 세션 하나에서 제어·재생 포트를 각각 포워딩](streaming.md) |

카메라와 가속기 접근은 사용하는 장치에 한정한다. 호스트 네트워크를 공유할 때는 두 수신 포트를 루프백에만 바인딩하고 기존 VLM의 로컬 접속 주소를 확인한다. VLM 서버와 VLM 가중치, SSH 서버와 개인 키는 이미지에 포함하지 않는다.

| 용도 | 클라이언트 → 장치 | 동작 |
| --- | --- | --- |
| 송출 제어 | `127.0.0.1:18555` → `127.0.0.1:8555` | `gate-control`에 같은 TCP 연결을 유지하며 `start`, `update`, `stop`을 UTF-8 JSON 한 줄씩 보낸다. 해상도·비트레이트·FPS도 이 포트에서 지정한다. |
| 영상 재생 | `127.0.0.1:18554` → `127.0.0.1:8554` | MediaMTX가 게시 중인 채널을 RTSP over TCP로 수신한다. 시청자의 접속·종료는 송출 상태를 바꾸지 않는다. |

## 저장소와 연산 자원

- 호스트에서 실제 SSD/HDD가 연결된 경로를 확인한다. 예를 들어 `/mnt/ssd/vision-gate/audit`를 컨테이너의 `/var/lib/vision-gate/audit`에 연결한다. 컨테이너를 교체해도 같은 경로를 사용한다. 마운트 누락과 디스크 쓰기 실패는 따로 확인한다.
- [보관 기간 설정안](storage.md)은 기본 7일이다. 시작 시 환경변수 `AUDIT_RETENTION_DAYS`로 변경하거나 실행 중 호스트에서 설정 디렉터리의 `storage.yaml`을 바꾼다. 설정 디렉터리는 컨테이너에서 읽기 전용으로 마운트한다.
- 저장 용량은 입력별로 **하루 실제 판정 건수 × 사진·결과 한 쌍의 평균 크기 × 보관 일수**를 합산해 추정한다. 입력 해상도 사진의 실제 파일 크기를 측정하고 임시 쓰기에 필요한 여유 공간을 둔다.
- 송출 중인 채널마다 CPU에서 초당 10회의 스트리밍용 YuNet 검출을 수행한다. 송출 중지 시 해당 인코더와 송출용 검출 자원을 해제한다. 검사 대상의 VLM 판정과 저장 사진별 검출은 송출이 없어도 계속한다. 활성 채널 수에 따라 CPU 사용량, 판정 대기 중인 원본 메모리와 디스크 쓰기 지연을 측정한다.

## Dockerfile 한 개로 구성하는 빌드안

1. **빌드 단계**에서 대상 BSP에 맞는 ARM64 헤더·라이브러리 모음(sysroot)과 크로스 링커를 준비한다. Rust 대상 후보는 [`aarch64-unknown-linux-gnu`](https://doc.rust-lang.org/rustc/platform-support/aarch64-unknown-linux-gnu.html)다. 모든 Rust 바이너리를 release로 빌드한다.
2. **실행 단계**에는 호스트와 호환되는 ARM64 기반 이미지에 release 바이너리, 필요한 실행 라이브러리, 버전과 체크섬을 고정한 [MediaMTX Linux ARM64 바이너리](https://mediamtx.org/docs/kickoff/install)를 넣는다. 컴파일러와 빌드용 sysroot는 제외한다.
3. **컨테이너 시작 시** [주 프로세스의 자식 관리 책임](https://docs.docker.com/engine/containers/multi-service_container/)을 `gate-supervisor`가 맡는다. 실행 설정과 가중치는 읽기 전용으로 연결하고 기존 VLM에는 클라이언트로만 접속한다.

아래는 Cargo 워크스페이스와 빌드 환경을 구성한 뒤 사용할 명령 예시다. 첫 줄은 개발 호스트에서 실행 가능한 테스트, 두 번째 줄은 ARM64 대상 빌드다.

```sh
cargo test --workspace --release
cargo build --workspace --bins --release --target aarch64-unknown-linux-gnu
```

## 의존성과 라이선스

[저장소 지침](../AGENTS.md)에 따라 GPL·LGPL 의존성을 피한다. Rust 크레이트와 전이 의존성, 네이티브 라이브러리, 코덱과 활성화한 빌드 옵션, 배포 이미지의 패키지를 확인한다. 하드웨어 가속 라이브러리는 재배포 조건도 확인한다.

[OpenCV Zoo의 YuNet 디렉터리](https://github.com/opencv/opencv_zoo/tree/main/models/face_detection_yunet)와 [MediaMTX 본체](https://github.com/bluenviron/mediamtx/blob/main/LICENSE)는 각각 MIT로 표기된다. 실제 사용할 가중치와 바이너리의 버전, 고지문, 함께 묶인 라이브러리는 별도로 검토한다.

## 검증 계획

개발 호스트에서는 release 테스트와 로그로 YAML 검증, 입력 선택, 표본 비교, 지연·오류 응답 처리와 버퍼 반납을 확인한다. VLM 연동 코드는 요청·응답 예시로 검사하고 별도 VLM 서버를 띄우지 않는다. 보관 기간 시험은 전용 임시 디렉터리와 제어 가능한 시계를 사용한다.

다음은 **사용자가 ARM·Jetson 실기기에서 수행할 시험**이다. 아직 측정한 결과는 없다.

| 시험 | 확인 기준 |
| --- | --- |
| 기동과 대기 | RTSP 접속만으로 게시·인코딩·송출용 검출이 시작되지 않는다. 선택한 입력의 판정과 사진 보관은 동작한다. |
| 채널별 시작·변경 | 요청한 채널에서 기본 긴 변 640px와 목표 1 Mbps를 확인한다. 유효한 변경은 지정 채널에만 적용하고 잘못된 값은 기존 설정을 유지한 채 거부한다. |
| 소유권과 종료 | 한 제어 연결로 여러 채널을 시작한다. 다른 연결의 변경·중지는 거부한다. `stop`은 지정 채널만 중지한다. 연결 종료 시 해당 연결이 소유한 모든 채널을 중지하고 다른 연결의 송출은 유지한다. |
| 재생 종료와 복구 | 시청자가 모두 떠나도 제어 연결이 유효하면 게시가 계속된다. MediaMTX가 복구될 때 이미 중지된 채널은 다시 게시하지 않는다. |
| 송출 10·20·25·30 FPS | CPU YuNet 검출은 카메라당 10 FPS이며 중간 프레임에는 같은 구간의 유효한 좌표만 적용한다. 저장용 검출은 따로 센다. |
| 고정 장면과 변화 장면 | 검사 대상마다 초당 0.5~1장의 후보를 비교한다. 통과한 표본만 종횡비를 유지해 긴 변 960px로 축소한 뒤 블러 없이 VLM에 전달한다. |
| 얼굴 여러 개, 얼굴 없음, 검출 지연·오류, 블러 실패 | 송출과 저장 각각에서 모든 검출 영역을 블러 처리한다. 정상 미검출과 실패 시에는 블러 없이 송출·저장하고 사유를 구분한다. |
| 판정 응답 순서 뒤바뀜 | 결과가 해당 요청의 입력 해상도 사진과 짝을 이룬다. 사진마다 새로 검출하고 컨테이너 재생성 후에도 두 파일이 남는다. |
| 만료 경계와 기간 변경 | 기본 168시간 전에는 보존하고 만료 후 첫 정리에서 사진과 결과를 함께 삭제한다. 환경변수, 실행 중 단축·연장, 잘못된 설정과 재시작 후 정리를 확인한다. |
| 저장소 미연결·용량 부족 | 저장 실패를 기록한다. 컨테이너 안에 대체 파일을 쓰지 않으며 중계는 계속한다. |
| VLM 응답 지연·단절, 잘못된 YAML | 중계와 얼굴 처리가 계속된다. 잘못된 응답이 정상 판정으로 기록되지 않는다. |
| 카메라 재접속, 비디오 종료, 사진 연속 수신 | 재접속 시 과거 좌표와 판정을 재사용하지 않는다. 파일 종료와 이미지 경계를 구분한다. |
| SSH 터널과 MediaMTX | 외부에서 제어·재생 포트로 직접 접속할 수 없다. 터널을 통해 송출을 제어하고 게시된 채널을 재생할 수 있다. 시청자에게 게시 권한은 없다. |
| 동시 부하와 복구 | 채널별 입력·송출 FPS, 지연, 프레임 폐기·원본 대체 건수, VLM 응답 시간, 메모리·온도를 기록한다. 중계 재접속과 종료 후 자원 회수를 확인한다. |

성능 합격 기준은 [실제 입력과 시청 조건](decisions.md)을 정한 후 설정한다. 다른 장치의 드라이버, sysroot, 가속기 처리와 성능 검증은 해당 장치로 이식하는 사용자가 맡는다.
