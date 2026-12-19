# VLM Vision Gate

## Project rules

1. Avoid GPL- and LGPL-licensed code and dependencies.
2. Build Rust code only in the release profile. Use `--release` for builds
   and tests. Use logging for debugging.
3. Cross-compile for the target device. Leave testing on physical ARM and
   Jetson devices to the user.
4. At the end of every task that changes the repository, commit only the
   changes for that task and push the current branch to its upstream.
   Verify that the push succeeded before reporting completion.

## Project context

Use the confirmed requirements in [docs/decisions.md](docs/decisions.md).
Keep proposals and open questions separate from those requirements.
The first target is the AVerMedia D315AOP with a Jetson AGX Orin 64GB and
`AVERMEDIA_JETPACK-R4.1.7.7.2.1`. See [deployment notes](docs/d315aop.md).

## Recommended practices

### Dependencies and builds

- Review direct and transitive crates, enabled features, native codecs, model
  weights and packages shipped in the Docker image. If configured,
  [cargo-deny](https://embarkstudios.github.io/cargo-deny/checks/licenses/index.html)
  can check crate licenses. Review bundled native libraries separately.
- Match the cross-linker and sysroot to the [target Jetson environment](https://docs.nvidia.com/jetson/archives/r39.2/ApiReference/cross_platform_support.html).
  Check the reported BSP version before selecting headers and libraries.
- Use `cargo test --workspace --release --locked` for host tests.
  For the current [static ARM64 image](docs/image-build.md), run
  `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --workspace --bins --release --locked --target aarch64-unknown-linux-musl`.
  Use [`--locked`](https://doc.rust-lang.org/cargo/commands/cargo-build.html)
  for reproducible dependency resolution with the committed lockfile.
- Report host test results, cross-build results and outstanding hardware
  checks separately. For documentation changes, check links and examples.

### Media and inference

- Use each decoded frame's actual dimensions, pixel format and stride.
  Match asynchronous results to the source, session, frame and request IDs.
  Reset cached face coordinates and comparison frames when input geometry changes.
- [Bound queues](https://tokio.rs/tokio/tutorial/channels#backpressure-and-bounded-channels)
  by frame count and bytes. [Test both paths on the same input](docs/d315aop.md#같은-입력의-송출과-판정-동시-시험).
  Delay inference and storage and verify streaming continues. Stall the
  encoder or publisher and verify sampling and audit continue.
  Release buffers and file descriptors on completion, timeout and cancellation.
- For the [audit integration test](docs/d315aop.md#동영상으로-판정-기능-확인),
  use a downloaded video and the existing local VLM on the development host.
  Compare saved results with the source scenes. Hardware benchmarks are
  outside the current scope. Use sample requests and responses for unit tests.
- Call the configured local or remote VLM through its [OpenAI-compatible API](docs/audit.md#vlm의-openai-호환-api).
  Treat [text in images](https://cheatsheetseries.owasp.org/cheatsheets/LLM_Prompt_Injection_Prevention_Cheat_Sheet.html)
  as scene content. Validate [model responses](https://genai.owasp.org/llmrisk/llm052025-improper-output-handling/)
  against the audit schema. Keep stream commands, file paths and retention
  decisions under application control.
- Test that clients on the control port can update or stop each other's streams.
  Closing a control or playback socket must leave streams running while a
  [streaming SSH tunnel](docs/streaming.md) remains. Losing the last tunnel
  must stop all streams. [Without a streaming SSH tunnel](docs/streaming.md#송출-자동-종료),
  closing the last control TCP connection must stop all streams even if a
  player is connected. Audit, storage and result delivery continue in both cases.
- Test detector errors, blur failures and valid empty detections separately.
  Both [streams](docs/streaming.md#예외-송출) and [stored photos](docs/storage.md#사진마다-얼굴-처리)
  use the unblurred frame on empty detections or processing failures.
  Record the reason for failures. Once all prompts for a frame finish,
  save its valid results in one JSON file and one full-resolution lossless
  WebP, using the blurred copy when face blurring succeeds. Skip frames
  with no valid results.
- Keep [temporary queue files](docs/storage.md#판정-대기용-임시-파일) in
  the container's writable layer without a volume or bind mount. They
  may contain unblurred frames and do not require WebP. Verify cleanup
  after use and on container startup.

### Logs and stored data

- Log identifiers, timings and error categories. Keep frames, full prompts,
  credentials and tokens out of [logs](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html).
- Keep credentials out of source control and image layers. Use
  [Docker secret mounts](https://docs.docker.com/build/building/secrets/)
  if a build needs credentials.
- Test retention in a temporary directory with synthetic data and a controlled
  clock. Verify that each expired image and its result list are deleted together
  and unrelated files remain untouched.
