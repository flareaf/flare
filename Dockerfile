# The Flare Mirror image (docs/guidelines/mirror.md M1; docs/mirror/): the
# flare CLI running `mirror run` against a private volume, as uid 10001.
# Build from the repo root: `docker buildx build -t flare-mirror .`. The
# release workflow publishes ghcr.io/flareaf/flare-mirror for linux/amd64
# and linux/arm64, each built natively. Every base is pinned by tag and
# digest; the Rust tag equals the channel cli/rust-toolchain.toml pins.

FROM rust:1.91.1@sha256:867f1d1162913c401378a8504fb17fe2032c760dc316448766f150a130204aad AS builder
# The image carries OpenSSL's headers, which SQLCipher links on Linux.
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
WORKDIR /src
COPY . .
RUN cd cli && cargo build --release --locked --bin flare \
 && cp target/release/flare /flare
RUN mkdir /notices && cp LICENSE NOTICE /notices/ \
 && python3 scripts/notices.py "$(rustc -vV | sed -n 's/^host: //p')" /notices/THIRD-PARTY-NOTICES

# runtime: Debian slim for glibc, CA roots and OpenSSL's libcrypto.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS runtime
ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates libssl3t64 \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 flare \
 && useradd --system --uid 10001 --gid flare --home-dir /var/lib/flare-mirror --no-create-home --shell /usr/sbin/nologin flare \
 && install -d -o flare -g flare -m 0700 /var/lib/flare-mirror
COPY --from=builder /flare /usr/local/bin/flare
COPY --from=builder /notices/ /usr/share/doc/flare/
# A fresh named volume mounted here inherits the owner and mode 0700.
VOLUME /var/lib/flare-mirror
WORKDIR /var/lib/flare-mirror
USER flare:flare
# No argument runs the mirror; any argument replaces the command, so
# `docker run -it -v flare-mirror:/var/lib/flare-mirror <image> --dir
# /var/lib/flare-mirror link --mirror <name>` links it first.
ENTRYPOINT ["/usr/local/bin/flare"]
CMD ["--dir", "/var/lib/flare-mirror", "mirror", "run"]
