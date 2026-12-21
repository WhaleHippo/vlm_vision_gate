# Vision Gate 디버깅 클라이언트

Rust와 Tauri 2로 만든 데스크톱 앱이다. 같은 PC에서 실행하는 Gate에 직접 연결하거나 Jetson의 SSH 서버를 통해 제어하고 영상을 재생한다. 서버 이미지에 앱을 설치할 필요가 없다.

## 실행

클라이언트는 별도 Cargo 워크스페이스이며 [gate-ingest의 RTSP 수신 코드](../modules/gate-ingest/src/rtsp.rs)를 함께 컴파일한다. HTML·CSS·JavaScript가 실행 파일에 들어가므로 Node.js와 별도 웹 서버는 필요 없다.

**Ubuntu 24.04(WSL 2 포함)**에서는 처음 빌드하기 전에 아래 패키지를 설치한다. WSL에서는 클라이언트를 빌드할 배포판의 터미널을 사용한다.

```sh
sudo apt update
sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev
pkg-config --modversion glib-2.0 gtk+-3.0 webkit2gtk-4.1
```

`pkg-config`는 설치된 라이브러리의 빌드 정보를 찾는 도구다. `libwebkit2gtk-4.1-dev`를 설치하면 `libglib2.0-dev`와 `libgtk-3-dev`도 함께 설치된다. 마지막 명령에서 세 라이브러리의 버전이 한 줄씩 출력되는지 확인한다.

저장소 전체를 받은 뒤 저장소 루트에서 실행한다.

```sh
cd client
cargo run --release --locked
```

- Rust 1.95로 빌드를 확인했다. Windows는 MSVC 빌드 도구와 Windows SDK, 실행 시 WebView2가 필요하다. Linux에서는 시스템 GTK 3와 WebKitGTK 4.1을 사용한다.
- SSH 모드에서는 PATH에 OpenSSH 클라이언트(`ssh`)가 있어야 한다. RTSP over TCP와 H.264 재생은 앱에서 처리한다.
- `cargo build --release --locked`로 빌드한 실행 파일은 `client/target/release/vision-gate-client`다. Windows에서는 파일명 뒤에 `.exe`가 붙는다.

### WSL 2에서 실행할 때

**WSL에 GUI 패키지를 설치하기 어려우면** Gate는 WSL에서 그대로 실행하고 Windows에서 `vision-gate-client.exe`를 실행한다. [Windows에서 WSL의 localhost에 접근할 수 있는 환경](https://learn.microsoft.com/ko-kr/windows/wsl/networking)에서는 **호스트 직접 연결**을 선택하고 `127.0.0.1`과 Gate의 포트를 사용한다. Windows x64 MSVC 대상으로 교차 빌드한 경우 실행 파일은 `client/target/x86_64-pc-windows-msvc/release/vision-gate-client.exe`에 있다. 실행 파일은 저장소에 포함되지 않는다.

WSL 안에서 Linux용 클라이언트를 실행하려면 [WSLg](https://learn.microsoft.com/ko-kr/windows/wsl/tutorials/gui-apps)와 배포판에 설치된 [Tauri의 Linux 의존성](https://v2.tauri.app/start/prerequisites/#linux)이 필요하다. Ubuntu 24.04에서 다음 문제를 확인했다.

| 증상 | 확인할 항목 |
| --- | --- |
| 빌드 중 `Could not run … pkg-config` | WSL 배포판에 `pkg-config`가 설치돼 있는지 확인한다. |
| `pkg-config` 설치 후에도 `glib-2.0`, `gobject-2.0` 또는 `gdk-3.0`을 찾지 못함 | GLib·GTK 개발 패키지가 빠졌을 수 있다. [실행](#실행)의 Ubuntu 명령으로 `libwebkit2gtk-4.1-dev`와 의존성을 설치하고 버전을 확인한 뒤 `client/`에서 `cargo run --release --locked`를 다시 실행한다. |
| 실행 시 `libwebkit2gtk-4.1.so.0`, `libjavascriptcoregtk-4.1.so.0`, `libsoup-3.0.so.0`을 찾지 못함 | Linux 실행 파일만 복사하면 런타임 라이브러리가 빠질 수 있다. `client/`에서 `ldd target/release/vision-gate-client`로 누락 여부를 확인한다. |
| `Failed to initialize gtk backend!` | WSLg 디스플레이에 접근할 수 있는 터미널에서 실행한다. Wayland 연결에 문제가 있고 X11을 사용할 수 있으면 `GDK_BACKEND=x11 cargo run --release --locked`로 실행한다. |

GUI 없이 통신과 재생 코드만 확인하려면 [테스트](#테스트)의 `--no-default-features` 명령을 사용한다.

## 연결

### 호스트에서 바로 확인하기

1. [서버 실행 안내](../docs/run.md#설정과-마운트)에 따라 호스트 네트워크로 이미지를 실행한다. 판정 소스는 등록한 입력 ID로 지정한다. 예를 들어 샘플 동영상은 `AUDIT_SOURCE_ID=clip`을 사용한다. 사진과 판정 결과도 받으려면 컨테이너에 `GATE_RESULT_ADDR=127.0.0.1:8556`을 전달한다.
2. **호스트 직접 연결**을 선택한다. 기본 주소는 제어 `127.0.0.1:8555`, RTSP `127.0.0.1:8554`다. 호스트에서 다른 포트를 사용하면 해당 값으로 바꾼다.
3. **판정 결과 수신**을 선택하고 서버의 결과 주소와 포트를 맞춘 뒤 **연결**을 누른다. 결과 포트를 사용하지 않으면 체크를 해제한다. 수신에 실패해도 판정 관리와 스트리밍은 사용할 수 있다.

### Jetson에 SSH로 연결하기

1. Jetson 호스트의 전용 계정에 [터널 등록 명령과 포워딩 권한](../docs/run.md#ssh와-제어)을 설정한다. 앱은 SSH 세션 하나에서 `stream-tunnel`을 실행하며 장치의 루프백 제어·RTSP 포트를 PC의 서로 다른 임시 루프백 포트로 전달한다.
2. 앱을 실행할 PC에서 장치 호스트 키의 지문을 확인하고 해당 호스트와 포트를 OpenSSH의 `known_hosts`에 등록한다. 두 인증 방식 모두 등록된 호스트 키를 확인한다.
3. **SSH 터널**을 선택하고 호스트 이름 또는 IP, 사용자, SSH 포트를 입력한 뒤 **인증 방식**을 선택한다. SSH 설정 파일의 별칭은 읽지 않는다.
   - **SSH 키**(기본값)는 SSH 에이전트 또는 기본 키를 사용한다. 특정 키를 쓰려면 개인 키 파일의 절대 경로를 입력한다. 암호로 보호된 키는 미리 SSH 에이전트에서 잠금을 해제한다.
   - **비밀번호**는 SSH 서버에서 해당 계정의 비밀번호 인증을 허용할 때 사용한다. 클라이언트 PC에 [`SSH_ASKPASS_REQUIRE`를 지원하는 OpenSSH 8.4 이상](https://www.openssh.org/txt/release-8.4)이 필요하다. **SSH 비밀번호**에 계정 비밀번호를 입력한다. 앱은 연결을 시도할 때 입력란을 비우고 비밀번호를 저장하지 않는다. 재연결하려면 다시 입력한다.
4. **판정 결과 수신**은 [프로젝트의 결과 전송 방식](../docs/storage.md#tcp-판정-결과-수신)에 따라 SSH 터널과 별개로 내부망에 직접 연결한다. 장치의 `GATE_RESULT_ADDR`가 내부망 주소에서 수신하도록 설정한다. 결과 서버 주소를 비우면 SSH 호스트를 사용한다. **결과 포트에는 인증이 없고 얼굴이 노출된 사진이 전달될 수 있으므로 신뢰하는 내부망에서만 사용한다.**

## 탭별 동작

| 탭 | 사용 방법 |
| --- | --- |
| 연결 | 연결을 해제하면 앱의 제어·재생·결과 소켓과 SSH 세션을 닫는다. 탭 전환은 연결을 유지한다. |
| 판정 관리 | 프롬프트 ID·개정 번호와 실행 순서를 조회하고 추가·수정·삭제하거나 화살표로 순서를 바꾼다. 서버가 기존 본문을 반환하지 않으므로 수정할 때 새 본문 전체를 입력한다. 다른 클라이언트가 먼저 변경하면 새로고침 후 현재 개정과 순서를 확인한다. |
| 판정 결과 | 연결 후 새로 저장된 프레임의 WebP와 프롬프트별 판정·근거, 얼굴 처리 상태, JSON을 확인한다. 목록에서 한 건을 선택하면 해당 프레임을 유지한다. **최신 자동 선택**을 켜면 새 결과를 따라간다. |
| 스트리밍 | [sources.yaml](../deploy/sources.yaml)의 입력 ID와 긴 변·비트레이트·FPS 상한을 입력한다. **송출 시작**과 **설정 변경** 후 해당 채널을 자동 재생한다. 이미 송출 중이면 **재생**만 누른다. **재생 닫기**는 앱의 시청만 종료하고 **송출 중지**는 해당 채널의 모든 시청자에게 적용된다. |

**일시정지**는 새 프레임 등록만 막는다. 기존 대기 건과 진행 중인 판정은 계속 처리한다. **재개**하면 이후 선별된 프레임부터 등록한다. **큐 비우기**는 대기 건만 삭제하고 진행 중인 판정, 저장 기록과 일시정지 상태를 유지한다. 서버는 목록 조회 시 현재 일시정지 여부와 대기 건수를 제공하지 않는다. 앱은 [각 명령의 응답](../docs/streaming.md#판정-관리-명령)을 표시하며 변경 명령을 자동으로 재전송하지 않는다.

서버는 과거 기록을 재전송하지 않는다. 클라이언트는 수신한 JSON과 WebP를 최근 100프레임 또는 합계 128 MiB까지 메모리에 보관한다. 연결 해제나 결과 수신 재연결 시 목록이 초기화된다. 이전 기록은 [서버 저장 디렉터리](../docs/storage.md#저장-단위)에서 확인한다.

[마지막 SSH 터널이 종료되거나 터널 없이 마지막 제어 연결이 닫히면](../docs/streaming.md#송출-자동-종료) 서버가 전체 송출을 중지한다. 판정과 저장은 계속된다.

## 테스트

`client/`에서 `cargo test --release --locked`를 실행한다. GUI 개발 패키지가 없는 호스트에서는 `cargo test --release --locked --no-default-features`로 제어, 결과 수신, RTSP 재생 테스트를 실행할 수 있다.
