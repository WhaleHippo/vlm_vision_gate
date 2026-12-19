# 노드 병렬 구현과 통합 순서

현재 9개 Cargo 패키지와 [노드별 명세](README.md#노드별-명세)가 준비돼 있다. 각 실행 파일은 미구현 상태를 표준 오류에 기록하고 실패 코드로 종료한다. 아래는 개발 작업을 나누는 방법이다. 컨테이너 기동 시에는 [시작과 종료](README.md#시작과-종료)를 따른다.

## 브랜치와 작업 폴더 배정

**한 작업에 브랜치 하나, Git worktree 하나, 구현 담당자 한 명을 배정한다.** 경로는 `main`을 체크아웃한 저장소 루트 기준이다. 각 노드 이름은 해당 `SPEC.md`로 연결된다. 브랜치 배정은 이 표에서 관리한다.

| 작업 | 브랜치 | worktree | 담당 노드 | 독립 검증 기준 |
| --- | --- | --- | --- | --- |
| A | `impl/control` | `../vlm-worktrees/control` | [`gate-supervisor`](gate-supervisor/SPEC.md), [`gate-control`](gate-control/SPEC.md) | 모의 자식의 준비·종료·복구, 제어 연결 간 공동 제어, 마지막 터널 또는 제어 연결의 [자동 종료 조건](../docs/streaming.md#송출-자동-종료) |
| B | `impl/ingest` | `../vlm-worktrees/ingest` | [`gate-ingest`](gate-ingest/SPEC.md) | 카메라·파일·네트워크 영상의 공통 프레임 처리, 한 번 디코딩한 원본을 두 수신자에 전달하고 한쪽을 멈춰도 반대쪽 진행 |
| C | `impl/audit` | `../vlm-worktrees/audit` | [`gate-filter`](gate-filter/SPEC.md), [`gate-audit`](gate-audit/SPEC.md) | [반복 장면](../docs/preprocessing.md#vlm-응답이-늦는-예시)에서 1·3·5번 등록, 등록 거부 시 비교 기준 유지, 메모리·파일 FIFO와 포화 처리 |
| D | `impl/vlm-client` | `../vlm-worktrees/vlm-client` | [`gate-vlm-client`](gate-vlm-client/SPEC.md) | 모의 HTTP 서버에서 두 API의 요청별 이미지 한 장, 호출 한 번, 시간 초과와 지연 응답 처리 |
| E | `impl/yunet` | `../vlm-worktrees/yunet` | [`gate-yunet`](gate-yunet/SPEC.md) | CPU 검출, 송출·저장 용도 분리, 원본 좌표 환산, 정상 미검출과 실패 구분 |
| F | `impl/stream` | `../vlm-worktrees/stream` | [`gate-stream`](gate-stream/SPEC.md) | 요청 채널만 H.264 게시, 실제 FPS별 검출 주기, 설정 적용 실패와 복구, 구독 해제·재시작 |
| G | `impl/storage` | `../vlm-worktrees/storage` | [`gate-storage`](gate-storage/SPEC.md) | 원본 해상도 무손실 WebP·JSON 쌍의 저장과 만료, 새 결과만 TCP 전송, 느린 수신자와 저장 장애 격리 |

## 1. 통합 담당자가 공통 기준 준비

1. [통신 계약](../docs/ipc.md#노드-간-메시지-계약)을 기준으로 메시지 직렬화, 응답 식별, FD 전달·해제 방식과 시험용 입출력 예시를 먼저 맞춘다. Unix 소켓에서 FD 0·1·2개, 잘린 패킷, 미지원 버전, 잘못된 행 간격과 단절을 시험한다. 공통 코드를 두면 통신 처리에 한정한다.
2. 통합 담당자가 루트와 노드별 `Cargo.toml`, 루트 `Cargo.lock`, 공통 IPC 코드·문서와 통합 시험을 관리한다. 필요한 의존성의 [라이선스](../docs/d315aop.md#의존성과-라이선스)를 검토하고 **각 패키지의 의존성과 잠금 파일을 함께** 반영한다.
3. 공통 변경을 [워크스페이스 단위로 검증](#개발-호스트에서-확인하는-명령)하고 `main`에 커밋·푸시한다. 원격과 일치하는 커밋 해시를 작업자에게 공유한다. 그 커밋에서 일곱 작업을 동시에 시작할 수 있다.

## 2. 같은 커밋에서 worktree 생성

통합 담당자가 깨끗한 `main`의 루트에서 최초 한 번 실행한다. 일부 작업만 새로 만들 때는 `set --` 뒤에 해당 이름만 남긴다. 이미 배정한 작업은 `git worktree list`와 `git branch -vv`로 경로·브랜치·upstream을 확인하고 기존 위치에서 이어간다. 다른 작업이 있는 경로나 브랜치를 덮어쓰지 않는다.

```sh
(
  set -eu
  git fetch origin
  test "$(git branch --show-current)" = main
  test -z "$(git status --porcelain)"
  base=$(git rev-parse HEAD)
  test "$base" = "$(git rev-parse origin/main)"
  set -- control ingest audit vlm-client yunet stream storage
  for group in "$@"
  do
    branch="impl/$group"
    if test -e "../vlm-worktrees/$group" ||
       git show-ref --verify --quiet "refs/heads/$branch" ||
       git show-ref --verify --quiet "refs/remotes/origin/$branch"
    then
      printf '기존 경로 또는 브랜치 확인 필요 %s\n' "$branch" >&2
      exit 1
    fi
  done
  for group in "$@"
  do
    git worktree add --no-track -b "impl/$group" "../vlm-worktrees/$group" "$base"
  done
  git worktree list
)
```

작업 폴더만 정리하고 브랜치를 유지했다면 기존 브랜치를 다시 연결한다. 예를 들어 B는 `git worktree add ../vlm-worktrees/ingest impl/ingest`로 연다. 이전 작업이 모두 병합된 브랜치를 새 작업에 재사용할 때는 그 폴더에서 `git merge --ff-only origin/main`으로 기준 커밋까지 갱신한다. 이력이 갈라졌다면 남은 커밋을 먼저 확인한다.

## 3. Codex로 작업 분배

메인 에이전트에 다음과 같이 요청할 수 있다.

> `modules/IMPLEMENTATION.md`에 따라 공통 기준과 worktree를 확인하고 A~G 작업을 서브 에이전트에 병렬로 배정해. 각 작업에 worktree 절대 경로, 브랜치, 기준 커밋과 담당 명세를 전달해. 동시 실행 한도를 넘으면 빈자리가 생길 때 다음 작업을 시작해. 작업별 커밋과 시험 결과를 수집하고 통합 담당자로서 검토·병합·검증해.

서브 에이전트가 배정된 worktree에서 읽기·쓰기를 할 수 있는지 먼저 확인한다. 각 명령과 파일 편집의 기준 경로를 그곳으로 지정한다. 작업 공간이 공유되거나 경로를 분리하기 어렵다면 worktree별로 독립적인 [Codex CLI](https://learn.chatgpt.com/docs/developer-commands) 세션을 연다. 같은 작업에 두 방식을 동시에 사용하지 않는다.

기존 worktree를 쓰는 B와 E의 예시다. `main` 루트에서 각 줄을 별도 터미널로 실행한다. `-C`가 작업 루트를 지정하므로 새 worktree를 만드는 `--worktree`는 생략한다.

```sh
codex -C ../vlm-worktrees/ingest "modules/IMPLEMENTATION.md의 B 작업을 배정표와 완료 절차에 따라 구현해."
codex -C ../vlm-worktrees/yunet "modules/IMPLEMENTATION.md의 E 작업을 배정표와 완료 절차에 따라 구현해."
```

- 작업자는 `git rev-parse --show-toplevel`, `git branch --show-current`, `git rev-parse HEAD`로 배정을 확인한다. 신규 작업은 기준 커밋과 일치해야 한다. 잘못 배정됐으면 그 위치에서 편집하지 않는다.
- 담당 노드의 `modules/<노드>/src/`와 해당 패키지의 시험 코드·자료만 변경한다. [블랙박스 원칙](README.md#노드-간-경계)에 따라 상대를 모의 프로세스로 대체한다. 같은 작업자가 맡은 두 노드 사이에도 이 원칙을 적용한다.
- 공통 계약이나 의존성 변경이 필요하면 이유와 영향 범위를 통합 담당자에게 알린다. 통합 담당자가 공통 변경을 검증·푸시하면 영향받는 작업자가 해당 커밋을 자기 브랜치에 병합하고 다시 시험한다. 송수신 명세와 테스트도 함께 맞춘다.
- 시험용 Unix 소켓, 임시 파일, 마운트 대체 디렉터리와 TCP 포트는 작업별로 분리한다. 고정 포트가 필요한 실제 서버 연동 시험은 통합 단계에서 순서대로 실행한다.

## 4. 작업자 검증과 인계

각 패키지의 [release 빌드와 테스트](#개발-호스트에서-확인하는-명령)를 실행하고 명세의 인수 기준을 확인한다. A와 C는 담당 패키지 두 개를 각각 시험한다. `git diff --cached --check`와 `git diff --cached --stat`으로 커밋 범위를 확인한다.

[저장소 지침](../AGENTS.md)에 따라 자기 작업만 커밋하고 **자기 브랜치에만 푸시**한다. 아래는 B가 커밋을 마친 뒤 해당 worktree에서 실행하는 예시다. 다른 작업은 `branch` 값을 배정표의 브랜치로 바꾼다.

```sh
(
  set -eu
  branch=impl/ingest
  test "$(git branch --show-current)" = "$branch"
  git push --set-upstream origin "$branch"
  remote=$(git ls-remote --exit-code origin "refs/heads/$branch")
  test "$(git rev-parse HEAD)" = "$(printf '%s\n' "$remote" | cut -f1)"
)
```

브랜치, 검증한 커밋 해시, 변경 범위, 실행한 시험과 미검증 항목을 통합 담당자에게 전달한다. 충돌이 있으면 강제 푸시하지 않고 원인을 확인한다. 작업자는 다른 작업 브랜치나 `main`에 병합하지 않는다.

## 5. 통합 담당자가 검토와 병합

통합 담당자는 `git fetch origin` 후 각 원격 작업 브랜치가 인계받은 커밋을 가리키는지 확인한다. 기준 커밋 이후의 변경 범위와 명세 준수 여부를 검토한다. 검토한 커밋을 아래 순서로 로컬 `main`에 병합하고 각 묶음마다 워크스페이스 시험을 실행한다. 충돌이나 실패를 해결한 뒤 다음 묶음을 합친다.

| 순서 | 작업 | 실제 노드를 연결해 확인할 내용 |
| --- | --- | --- |
| 1 | A → B | 자식 기동·회수, 판정 소스 하나 배정, 초기 송출 중지, 경로별 구독과 해제 |
| 2 | D → E → C | VLM 응답 대기 중에도 새 후보 등록, 한 번에 한 건씩 판정, 검출 요청의 용도 구분 |
| 3 | G → F | 정상 판정과 원본의 연결, 저장용 개별 검출, 송출 설정 변경·복구와 MediaMTX 게시 |

모든 검증을 마친 뒤 통합 담당자만 `main`을 푸시하고 원격 해시를 확인한다. 병합한 커밋이 `main`에 포함됐고 남은 변경이 없는 worktree만 `git worktree remove <경로>`로 정리한다.

## 통합 확인과 배포

1. **판정과 저장** — [개발 호스트의 동영상 판정 시험](../docs/d315aop.md#동영상으로-판정-기능-확인)에서 기존 로컬 VLM을 호출한다. 송출 없이도 선별한 장면과 저장된 JSON·사진이 일치해야 한다. 실제 운영 프롬프트는 [Q03](../docs/decisions.md#보류한-질문)에 보류했다.
2. **동시 처리** — [같은 영상의 두 경로](../docs/d315aop.md#같은-입력의-송출과-판정-동시-시험)를 연결한다. VLM·저장과 인코더·게시를 번갈아 지연시켜 반대쪽의 다음 프레임과 요청 ID가 진행되는지 확인한다. 송출을 중지해도 판정과 [결과 TCP 전송](../docs/d315aop.md#결과-전송-시험)은 유지돼야 한다.
3. **배포** — [라이선스와 빌드 환경](../docs/d315aop.md#의존성과-라이선스)을 확인한 뒤 단일 Dockerfile로 release 바이너리 9개와 MediaMTX를 묶는다. ARM64 크로스 빌드와 사용자가 수행하는 Jetson 실기기 시험은 분리한다. 현재 검증 범위에서 하드웨어 성능 측정은 제외한다.

## 개발 호스트에서 확인하는 명령

작업자는 배정된 worktree 루트에서 처음 두 명령의 `-p` 뒤에 담당 패키지 이름을 넣는다. 통합 담당자는 통합 중인 저장소 루트에서 마지막 두 명령으로 전체를 확인한다.

```sh
cargo build --release --locked -p gate-ingest
cargo test --release --locked -p gate-ingest
cargo build --workspace --bins --release --locked
cargo test --workspace --release --locked
```

현재 테스트 실행은 패키지 구성과 컴파일까지만 확인한다. 각 기능을 구현할 때 해당 `SPEC.md`의 인수 기준을 독립 시험과 통합 시험으로 검증한다.
