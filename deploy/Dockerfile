# SPDX-License-Identifier: 0BSD
#
# Distroless/static nonroot image for the native MergeSpan runtime.
#
# The image does NOT compile anything: it copies the prebuilt, statically
# linked musl binary supplied by CI. Build from the repository root after
# `cargo zigbuild --release -p mergespan-runtime-native --target ...` produced
# `target/<target>/release/mergespan`, for example:
#
#   mkdir -p dist && cp target/x86_64-unknown-linux-musl/release/mergespan dist/mergespan-linux-amd64
#   docker build -f deploy/Dockerfile \
#     --build-arg BINARY=mergespan-linux-amd64 \
#     -t mergespan-native:local dist
#
# The container is HTTP-only on 8080. Put it behind a TLS proxy or Tunnel.

FROM gcr.io/distroless/static-debian12:nonroot

ARG BINARY=mergespan-linux-amd64
COPY ${BINARY} /usr/local/bin/mergespan

USER nonroot:nonroot
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/mergespan"]