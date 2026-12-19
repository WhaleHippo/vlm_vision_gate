FROM --platform=$BUILDPLATFORM rust:1.95.0-bookworm@sha256:6258907abe69656e41cd992e0b705cdcfabcbbe3db374f92ed2d47121282d4a1 AS build
ARG TARGETARCH
WORKDIR /src
RUN set -eu; \
    case "$TARGETARCH" in \
      arm64) target=aarch64-unknown-linux-musl; sha=8e87db9faa4f875a1edbae708cfc817ded30ea24a0a249a7f30ae46015d53bf7 ;; \
      amd64) target=x86_64-unknown-linux-musl; sha=654fefeaefacec7af6b439ab918cddef24189111a50a6df23ee29aa0c0c31d13 ;; \
      *) exit 1 ;; \
    esac; \
    rustup target add "$target"; echo "$target" > /target-triple; \
    mkdir -p /out/bin /out/licenses/mediamtx; \
    curl -fsSL --retry 3 "https://github.com/bluenviron/mediamtx/releases/download/v1.22.1/mediamtx_v1.22.1_linux_${TARGETARCH}.tar.gz" -o mtx.tar.gz; \
    echo "$sha  mtx.tar.gz" | sha256sum -c -; \
    tar xzf mtx.tar.gz mediamtx LICENSE; \
    install -m 755 mediamtx /out/bin/; cp LICENSE /out/licenses/mediamtx/
COPY Cargo.toml Cargo.lock LICENSE ./
COPY ipc ipc
COPY modules modules
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    set -eu; target=$(cat /target-triple); \
    cargo build --workspace --bins --locked --release --target "$target"; \
    for dir in modules/gate-*; do \
      install -m 755 "target/$target/release/${dir##*/}" /out/bin/; \
    done; \
    cp LICENSE /out/licenses/; \
    cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" /out/licenses/; \
    cargo tree --locked --target "$target" --prefix none --format '{p} {l}' | sort -u > /out/licenses/crates.txt; \
    if grep GPL /out/licenses/crates.txt; then exit 1; fi; \
    awk '$2 ~ /^v/ {print $1 "-" substr($2,2)}' /out/licenses/crates.txt | while read -r pkg; do \
      for src in "$CARGO_HOME"/registry/src/*/"$pkg"; do \
        [ -d "$src" ] || continue; mkdir -p "/out/licenses/$pkg"; \
        find "$src" -maxdepth 1 -type f \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' \) -exec cp {} "/out/licenses/$pkg/" \;; \
      done; \
    done; \
    chgrp 60001 /out/bin/gate-audit; chmod 2755 /out/bin/gate-audit; \
    install -d -o 0 -g 60001 -m 710 /out/var/spool/vision-gate; \
    install -d -o 1000 -g 60001 -m 700 /out/var/spool/vision-gate/audit; \
    install -d -o 1000 -g 1000 -m 700 /out/run/vision-gate /out/var/lib/vision-gate/config; \
    install -d -o 1000 -g 1000 -m 755 /out/run/vision-tunnel
COPY deploy/notices/runtime.txt /out/licenses/

FROM scratch
COPY --from=build /out/ /
USER 1000:1000
ENV PATH=/bin GATE_CONTAINER=1
ENTRYPOINT ["/bin/gate-supervisor"]
