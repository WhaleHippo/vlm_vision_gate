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
| 단일 컨테이너 | [Rust 바이너리](../modules/README.md), 얼굴 검출용 YuNet 실행 환경, 인코딩과 MediaMTX 게시·중계 |
| 실행 시 주입 | 입력 설정, audit YAML, YuNet 가중치, MediaMTX 설정, VLM 접속 정보와 필요한 인증 정보 |
| 외부 시청자 | [SSH 터널을 열고 TCP로 채널 수신](streaming.md) |

카메라와 가속기 접근은 사용하는 장치에 한정한다. 호스트 네트워크를 공유하는 설계에서는 MediaMTX의 루프백 바인딩과 기존 VLM의 로컬 접속 주소를 확인한다. VLM 서버와 VLM 가중치, SSH 서버와 개인 키는 이미지에 포함하지 않는다.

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

개발 호스트에서는 release 테스트와 로그로 YAML 검증, 입력 선택, 식별자 일치, 지연·오류 응답 처리, 버퍼 반납을 확인한다. VLM 연동 코드는 요청·응답 예시를 이용해 검사한다. 개발용 VLM 서버를 별도로 띄우지 않는다.

다음은 **사용자가 ARM·Jetson 실기기에서 수행할 시험**이다. 아직 측정한 결과는 없다.

| 시험 | 확인 기준 |
| --- | --- |
| 이종 카메라 동시 연결 | 모든 채널에서 영상이 나오고 검사 대상으로 지정한 카메라의 원본만 기존 VLM 요청에 포함된다. |
| 얼굴 여러 개, 얼굴 없음, 검출 지연·오류, 블러 실패 | 성공 시 검출한 모든 영역에 블러가 적용된다. 정상 미검출과 실패는 각각 원본으로 송출되고 로그에서 구별된다. |
| VLM 응답 지연·단절, 잘못된 YAML | 중계와 얼굴 처리가 계속된다. 잘못된 응답이 정상 판정으로 기록되지 않는다. |
| 카메라 재접속, 비디오 종료, 사진 연속 수신 | 재접속 시 과거 좌표와 판정을 재사용하지 않는다. 파일 종료와 이미지 경계를 구분한다. |
| SSH 터널과 MediaMTX | 외부에서 미디어 포트로 직접 접속할 수 없다. 터널로 두 채널이 TCP 재생되고 시청자에게 게시 권한이 없다. |
| 동시 부하와 복구 | 채널별 입력·송출 FPS, 지연, 프레임 폐기·원본 대체 건수, VLM 응답 시간, 메모리·온도를 기록한다. 중계 재접속과 종료 후 자원 회수를 확인한다. |

성능 합격 기준은 [실제 입력과 시청 조건](decisions.md)을 정한 후 설정한다. 다른 장치의 드라이버, sysroot, 가속기 처리와 성능 검증은 해당 장치로 이식하는 사용자가 맡는다.
