# Docker 이미지 빌드와 ARM64 크로스 컴파일

**Linux x86_64 개발 PC에서 Jetson용 이미지를 완성할 수 있다.** 현재 CPU 구현은 ARM64 프로그램을 빌드 중에 실행하지 않으므로 Jetson, QEMU, JetPack SDK가 필요 없다. 장치에서는 완성된 이미지를 불러오고 [실행 설정과 마운트](run.md#설정과-마운트)를 준비한다.

| 원하는 작업 | 선택할 방법 | 개발 PC에 필요한 도구 |
| --- | --- | --- |
| 저장소의 빌드 환경과 의존성 버전을 그대로 사용 | [기본 Dockerfile로 빌드](#기본-dockerfile로-빌드) | Docker Engine과 Buildx |
| 직접 만든 바이너리를 검증하거나 다른 환경에서 이미지로 묶기 | [사전 컴파일한 바이너리로 빌드](#사전-컴파일한-바이너리로-빌드) | 컴파일할 때 Rust와 호스트용 빌드 도구, 패키징할 때 Docker Engine과 Buildx |

두 방법 중 하나를 선택한다. 저장소 루트에서 선택한 방법의 명령을 같은 Bash 셸로 순서대로 실행하고, [이미지 확인과 전달](#이미지-확인과-전달)로 이어간다. 처음 빌드할 때는 의존성과 MediaMTX를 내려받을 수 있어야 한다. 입력 영상, YuNet 모델, VLM 서버와 API 키는 빌드에 필요 없다.

## 기본 Dockerfile로 빌드

```bash
image=vision-gate:arm64
docker buildx build --platform linux/arm64 --load -t "$image" .
```

[저장소의 Dockerfile](../Dockerfile)은 [Buildx의 크로스 컴파일 방식](https://docs.docker.com/build/building/multi-platform/#cross-compilation)을 사용한다. `BUILDPLATFORM`에서 Rust 1.95.0을 실행하고 `TARGETARCH`로 Rust 타깃과 MediaMTX 배포 파일을 선택한다. 최종 `scratch` 단계는 실행 파일, 고지문과 필요한 디렉터리만 복사한다. `--load`는 완성한 이미지를 개발 PC의 Docker에 등록한다.

| 용도 | Docker 플랫폼 | Rust 타깃 | MediaMTX 배포판 |
| --- | --- | --- | --- |
| Jetson 배포 | `linux/arm64` | `aarch64-unknown-linux-musl` | `linux_arm64` |
| [개발 PC 컨테이너 시험](run.md#호스트-통합-시험) | `linux/amd64` | `x86_64-unknown-linux-musl` | `linux_amd64` |

## 사전 컴파일한 바이너리로 빌드

아래는 사용자가 빌드 환경과 패키징을 직접 관리할 때의 ARM64 예시다. 저장소의 Dockerfile과 [.dockerignore](../.dockerignore)는 그대로 둔다.

### Rust 바이너리 준비

Linux 개발 PC에서 rustup과 호스트용 C 링커를 준비한다. `rustc --version`으로 기본 이미지와 같은 Rust 1.95.0을 사용 중인지 확인한다. [Cargo의 대상 지정](https://doc.rust-lang.org/cargo/commands/cargo-build.html#compilation-options)과 `rust-lld`로 9개 노드를 정적 링크한다. 이어지는 패키징 예시에는 `curl`, `tar`, `sha256sum`, `file`이 필요하다.

```bash
set -euo pipefail
rustc --version
target=aarch64-unknown-linux-musl
rustup target add "$target"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
cargo build --workspace --bins --release --locked --target "$target"

work=$(mktemp -d)
ctx="$work/context"
install -d "$ctx/bin" "$ctx/licenses/mediamtx"
for dir in modules/gate-*; do
  name=${dir##*/}
  install -m 0755 "${CARGO_TARGET_DIR:-target}/$target/release/$name" "$ctx/bin/$name"
done
printf '패키징 디렉터리 %s\n' "$ctx"
```

기본 산출물 경로는 `target/aarch64-unknown-linux-musl/release/`다. `gate-*` 전체를 복사하면 `.d` 파일까지 섞이므로 [노드 이름](../modules/README.md#노드별-명세)에 해당하는 실행 파일만 고른다. 호스트 단위 시험은 개발 PC에서 `cargo test --workspace --release --locked`로 실행한다.

### MediaMTX와 고지문 준비

[MediaMTX v1.22.1](https://github.com/bluenviron/mediamtx/releases/tag/v1.22.1)의 ARM64 파일을 받아 저장소의 Dockerfile과 같은 SHA-256으로 검증한다. 버전이나 아키텍처를 바꿀 때는 파일명, 체크섬과 [의존성 고지](d315aop.md#의존성과-라이선스)도 함께 확인한다.

```bash
archive="$work/mediamtx.tar.gz"
curl -fsSL --retry 3 -o "$archive" \
  https://github.com/bluenviron/mediamtx/releases/download/v1.22.1/mediamtx_v1.22.1_linux_arm64.tar.gz
echo "8e87db9faa4f875a1edbae708cfc817ded30ea24a0a249a7f30ae46015d53bf7  $archive" | sha256sum -c -
tar -xzf "$archive" -C "$work" mediamtx LICENSE
install -m 0755 "$work/mediamtx" "$ctx/bin/mediamtx"
cp "$work/LICENSE" "$ctx/licenses/mediamtx/"
file "$ctx"/bin/*
```

`file` 출력에서 Rust 9개와 MediaMTX 모두 `ARM aarch64`, `statically linked`인지 확인한다. `--platform linux/arm64`는 이미 컴파일한 실행 파일의 아키텍처를 변환하지 않는다.

다음 예시는 기본 Cargo 레지스트리 경로를 사용한다. 사내 미러나 별도 소스 디렉터리를 쓰면 고지문을 찾는 경로도 맞춘다. 라이선스 문자열 검색은 1차 확인용이다. GPL·LGPL 의존성을 피하고 배포하는 코드와 네이티브 라이브러리의 조건을 별도로 검토한다.

```bash
cp LICENSE deploy/notices/runtime.txt "$ctx/licenses/"
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$ctx/licenses/"
list="$ctx/licenses/crates.txt"
cargo tree --locked --target "$target" --prefix none --format '{p} {l}' | sort -u > "$list"
if grep -i GPL "$list"; then exit 1; fi
registry="${CARGO_HOME:-$HOME/.cargo}/registry/src"
awk '$2 ~ /^v/ {print $1 "-" substr($2,2)}' "$list" | while read -r pkg; do
  for src in "$registry"/*/"$pkg"; do
    [ -d "$src" ] || continue
    mkdir -p "$ctx/licenses/$pkg"
    find "$src" -maxdepth 1 -type f \
      \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' \) \
      -exec cp {} "$ctx/licenses/$pkg/" \;
  done
done
```

### 컴파일 없이 이미지 만들기

`gate-supervisor`는 자신과 같은 디렉터리에서 다른 노드를 찾고 `PATH`에서 `mediamtx`를 찾는다. 실행 계정이 소켓과 임시 파일을 쓸 수 있도록 빈 디렉터리도 준비한다. 다른 PC에서 패키징한다면 `$ctx`에 있는 `bin/`과 `licenses/`를 새 전용 디렉터리에 복사하고 그 경로를 `ctx`로 지정한다.

```bash
install -d -m 0700 "$ctx/run/vision-gate" "$ctx/queue/audit" "$ctx/state/config"
install -d -m 0710 "$ctx/spool/vision-gate"
install -d -m 0755 "$ctx/run/vision-tunnel"
image=vision-gate:arm64-local
docker buildx build --platform linux/arm64 --load -t "$image" -f - "$ctx" <<'DOCKERFILE'
FROM scratch
COPY bin/ /bin/
COPY --chown=0:60001 --chmod=2755 bin/gate-audit /bin/gate-audit
COPY licenses/ /licenses/
COPY --chown=1000:1000 run/ /run/
COPY --chown=0:60001 spool/ /var/spool/
COPY --chown=1000:60001 queue/ /var/spool/vision-gate/
COPY --chown=1000:1000 state/ /var/lib/vision-gate/
USER 1000:1000
ENV PATH=/bin GATE_CONTAINER=1
ENTRYPOINT ["/bin/gate-supervisor"]
DOCKERFILE
```

`-f -`로 빌드 명령을 표준 입력에서 읽으므로 저장소에 Dockerfile을 추가할 필요가 없다. `$ctx`만 Docker에 전달한다. 소스, 키 파일, 설정 YAML과 모델은 이 디렉터리에 넣지 않는다.

임시 큐의 상위 디렉터리는 `0:60001`과 0710을 유지한다. `gate-audit`의 setgid 비트와 [전용 그룹 설정](run.md#설정과-마운트)을 보존한다. 기본 실행 계정을 변경하려면 `USER`와 `COPY --chown`의 1000에 해당하는 UID·GID를 함께 바꾼다. 호스트의 결과 저장·프롬프트 목록·터널 소켓 디렉터리에도 해당 계정의 쓰기 권한이 필요하다. `GATE_CONTAINER=1`은 마운트 검사를 위해 유지한다.

## 이미지 확인과 전달

개발 PC에서 선택한 이미지의 플랫폼이 `linux/arm64`이고 시작 명령이 `/bin/gate-supervisor`인지 확인한다. [이미지 저장](https://docs.docker.com/reference/cli/docker/image/save/)과 전송에는 새 디렉터리를 사용한다.

```bash
docker image inspect "$image" --format '{{.Os}}/{{.Architecture}} {{.Config.Entrypoint}}'
out=$(mktemp -d)
docker image save --output "$out/vision-gate.tar" "$image"
(cd "$out" && sha256sum vision-gate.tar > vision-gate.tar.sha256)
printf '전송할 파일 위치 %s\n' "$out"
```

두 파일을 장치의 같은 디렉터리로 옮긴다. 장치 사용자는 그 디렉터리에서 체크섬을 검증한 뒤 [이미지를 불러온다](https://docs.docker.com/reference/cli/docker/image/load/).

```bash
sha256sum -c vision-gate.tar.sha256 && docker image load --input vision-gate.tar
```

[실행 예시](run.md#설정과-마운트)의 마지막 이미지 이름을 불러온 태그에 맞춘다. 수동 패키징 예시의 태그는 `vision-gate:arm64-local`이다. 프롬프트 목록은 `/var/lib/vision-gate/config`에, 결과 저장소는 `/var/lib/vision-gate/audit`에 마운트하고 [판정 대기 파일](storage.md#판정-대기용-임시-파일)이 있는 `/var/spool/vision-gate/audit`에는 볼륨이나 호스트 경로를 연결하지 않는다.

장치 사용자는 [BSP와 카메라 권한](d315aop.md#기준-장치와-bsp)을 확인하고 실제 입력과 송출을 검증한다. CUDA, TensorRT 또는 전용 코덱을 추가하면 대상 BSP의 헤더, 링커, sysroot와 실행 라이브러리를 다시 검토한다. 동적 링크가 필요하면 `scratch` 이미지에 필요한 로더와 라이브러리를 포함하거나 호환되는 실행 이미지를 선택한다.
