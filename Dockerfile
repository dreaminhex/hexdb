# syntax=docker/dockerfile:1
#
# HexDB server image: the API server, the CLI and the admin UI.
#
#   docker build -t hexdb .
#   docker run -p 7700:7700 -v hexdb-data:/var/lib/hexdb \
#     -e HEXDB_STORAGE__ENCRYPTION_KEY="base64:$(openssl rand -base64 32)" hexdb
#
# Configuration: /etc/hexdb/hexdb.toml (docker/hexdb.toml), overridable with
# HEXDB_<SECTION>__<FIELD> variables. See docker-compose.yml for a lattice.
#
# By default everything is built from source. A release builds the binaries
# natively for each architecture first and passes them in instead, so nothing
# compiles under emulation (see .github/workflows/release.yml):
#
#   prebuilt/amd64/{hexdb_api,hexdb,ffmpeg}  prebuilt/arm64/{hexdb_api,hexdb,ffmpeg}  prebuilt/ui/
#   docker buildx build --build-arg BINARIES=prebuilt --platform linux/amd64,linux/arm64 .

ARG BINARIES=source

FROM node:22-bookworm-slim AS ui
WORKDIR /src/hexdb_admin
COPY hexdb_admin/package.json hexdb_admin/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY hexdb_admin/ ./
RUN npm run build

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY hexdb_core hexdb_core
COPY hexdb_api hexdb_api
COPY hexdb_cli hexdb_cli
COPY hexdb_query hexdb_query
COPY hexdb_tests hexdb_tests
# Workspace members that are not built here but must be present for Cargo to
# load the workspace manifest.
COPY drivers/odbc drivers/odbc
COPY bench bench
# Patched third-party crates (see vendor/VENDORED.md).
COPY vendor vendor
# The amd64 and arm64 images build in parallel: they take turns with the
# shared download cache, and each keeps its own build directory.
ARG TARGETPLATFORM
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,id=hexdb-target-$TARGETPLATFORM \
    cargo build --locked --release -p hexdb_api -p hexdb_cli \
 && cp target/release/hexdb_api target/release/hexdb /usr/local/bin/

# A small ffmpeg for thumbnails HexDB can't make itself (HEIC, AVIF, HEVC, VP9, AV1): only the
# decoders it uses, from Debian trixie's own source (docker/build-ffmpeg.sh).
FROM debian:trixie AS ffmpeg
COPY docker/build-ffmpeg.sh /tmp/build-ffmpeg.sh
RUN bash /tmp/build-ffmpeg.sh /opt/ffmpeg

# The binaries and the admin UI, from one of these two (BINARIES): the other isn't built.
FROM scratch AS source-binaries
COPY --from=build /usr/local/bin/hexdb_api /usr/local/bin/hexdb /usr/local/bin/
COPY --from=ffmpeg /opt/ffmpeg/ffmpeg /usr/local/bin/
COPY --from=ffmpeg /opt/ffmpeg/COPYING.LGPLv2.1 /usr/share/doc/ffmpeg/
COPY --from=ui /src/hexdb_admin/dist /usr/share/hexdb/ui

FROM scratch AS prebuilt-binaries
ARG TARGETARCH
COPY --chmod=0755 prebuilt/${TARGETARCH}/hexdb_api prebuilt/${TARGETARCH}/hexdb prebuilt/${TARGETARCH}/ffmpeg /usr/local/bin/
COPY prebuilt/${TARGETARCH}/COPYING.LGPLv2.1 /usr/share/doc/ffmpeg/
COPY prebuilt/ui /usr/share/hexdb/ui

FROM ${BINARIES}-binaries AS binaries

# The runtime images are on Wolfi (Chainguard's open-source distribution for containers):
# glibc, like Debian, so the same binaries run, but its packages are rebuilt as soon as
# upstream fixes land, so the images carry far fewer known vulnerabilities than a Debian base.

# The slim image (docker build --target slim): the server, the CLI and the admin UI only. No
# script runtimes (script functions are refused), no OCR and no ffmpeg (thumbnails HexDB makes
# itself still work), so far fewer packages.
FROM cgr.dev/chainguard/wolfi-base AS slim
RUN apk upgrade --no-cache \
 && apk add --no-cache ca-certificates-bundle setpriv \
 && addgroup -S -g 10001 hexdb \
 && adduser -S -D -H -u 10001 -G hexdb -h /var/lib/hexdb -s /sbin/nologin hexdb \
 && mkdir -p /var/lib/hexdb /var/lib/backups /etc/hexdb \
 && chown hexdb:hexdb /var/lib/hexdb /var/lib/backups
COPY --from=binaries /usr/local/bin/hexdb_api /usr/local/bin/hexdb /usr/local/bin/
COPY --from=binaries /usr/share/hexdb/ui /usr/share/hexdb/ui
COPY docker/hexdb.toml /etc/hexdb/hexdb.toml
RUN printf '\n[functions]\nscripts = false   # this image has no script runtimes\n' >> /etc/hexdb/hexdb.toml
COPY LICENSE THIRD-PARTY-NOTICES.md /usr/share/doc/hexdb/
COPY plugins /usr/share/hexdb/plugins
COPY --chmod=0755 docker/entrypoint.sh /usr/local/bin/hexdb-entrypoint
# Starts as root only to give the data volume to the hexdb user, then runs HexDB
# as hexdb (see docker/entrypoint.sh).
WORKDIR /var/lib/hexdb
VOLUME /var/lib/hexdb
EXPOSE 7700 7702
ENV HEXDB_CONFIG=/etc/hexdb/hexdb.toml
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s CMD hexdb health --url 127.0.0.1:7700 > /dev/null || exit 1
ENTRYPOINT ["hexdb-entrypoint"]

# The full image (the default): the slim one plus Python and Node.js 26 LTS (type stripping for
# TypeScript) for script functions and plugins, Tesseract 5.5 with English for OCR, and the
# small ffmpeg with dav1d for AV1. HexDB finds the programs on its own (files.tesseract,
# files.ffmpeg). No curl: the health check is HexDB's own.
FROM slim
RUN apk add --no-cache python-3.13 'nodejs-26>=26.15.0-r0' tesseract tesseract-eng dav1d zlib
COPY --from=binaries /usr/local/bin/ffmpeg /usr/local/bin/
COPY --from=binaries /usr/share/doc/ffmpeg /usr/share/doc/ffmpeg
COPY docker/hexdb.toml /etc/hexdb/hexdb.toml
