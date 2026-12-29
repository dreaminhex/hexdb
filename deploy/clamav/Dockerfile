# ClamAV for scanning HexDB uploads (files.scan): the official image with Alpine's
# current packages. The official Alpine image can go weeks without a rebuild, so it can
# carry flaws Alpine has already fixed. ClamAV itself, its configuration and its start
# script are the official image's, unchanged.
#
# .github/workflows/clamav-image.yml builds, scans and tests it each week and publishes
# it as ghcr.io/dreaminhex/hexdb-clamav. To build it yourself:
#
#   docker build --pull --no-cache -t hexdb-clamav:local deploy/clamav
#
# linux/amd64 only, as the official Alpine image is.
ARG CLAMAV_VERSION=1.5
FROM clamav/clamav:${CLAMAV_VERSION}
RUN apk upgrade --no-cache
