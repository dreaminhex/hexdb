# Image findings: triage

The [release workflow](../.github/workflows/release.yml) scans the full and slim images for AMD64 and ARM64. Any High or Critical finding blocks the release across all channels, even when no fix is available. A failed scan, a mismatched architecture or a missing OS package inventory also blocks publication.

The same four reports drive this decision and accompany a successful release (`trivy-full-amd64.json`, `trivy-full-arm64.json`, `trivy-slim-amd64.json`, `trivy-slim-arm64.json`). If a scan fails, check the run's `trivy-image` artifact for available reports.

Owner of every entry: the HexDB maintainers. Review by the date given, or at the next release whose report changes the picture, whichever is first. An entry whose packages get a fix is dropped: the release picks up fixed Debian packages itself (`apt-get upgrade` in the image).

Since 2.7.2 the images are built on Wolfi instead of Debian (the user's decision after Artifact Hub rated the 2.7.1 chart F for the full image's 577 Debian findings). Built locally from the 2.7.1 binaries on 2026-12-02, both images scanned with Trivy 0.76.2 showed no findings at all (full: 577 before, slim: 224). The table below is the triage of the Debian-based images up to 2.7.1, kept for those releases; a new finding in a Wolfi-based image gets a row (or a fix) as before.

Last triaged (Debian base): the 2.7.0 reports, 2026-12-01.

## Where a server-only deployment doesn't need the package

Since 2.5.9 there is a slim image (`hexdb:<version>-slim`): the server, the CLI and the admin UI on a minimal Debian, without Python, Node.js, Tesseract, ffmpeg or curl. Script functions are off in it, and OCR and the thumbnails only ffmpeg makes aren't available. It drops most of the findings below. Use it unless you need those features.

## Accepted risks (full image)

| Packages | Findings | Why accepted | Review by |
| --- | --- | --- | --- |
| tesseract-ocr, libtesseract5, libtiff6 | high: memory corruption from crafted images | Reached only through OCR of uploaded files, which runs in the process sandbox: no network, no writable folder, HexDB's data, configuration and keys out of reach, memory and CPU limits, one process, a deadline (see MANUAL, "OCR"). OCR is off unless Tesseract is found; the slim image doesn't have it. | 2027-01-31 |
| libxml2 (critical CVE-2026-6653, high) | crafted XML | Not used by HexDB. Pulled in by Tesseract's and Python's dependencies; reachable only from OCR (sandboxed, above) or administrators' own scripts. | 2027-01-31 |
| python3.13, libpython3.13, libexpat1 | high: parsers (HTML, XML, tarfile), TLS | Python runs only script functions and plugins, which administrators write and register; it doesn't parse anything for HexDB. | 2027-01-31 |
| curl, libcurl4t64 | high: SSH host verification, connection reuse | Used by the image's health check against 127.0.0.1 over HTTP, and available to administrators' scripts. | 2027-01-31 |
| krb5 libraries (libkrb5-3, libgssapi-krb5-2, libk5crypto3, libkrb5support0) | high: KDC and kadmind | The image runs no KDC or kadmind; the libraries are dependencies of curl and Python. | 2027-03-31 |
| util-linux and its libraries (bsdutils, libblkid1, libmount1, libsmartcols1, libuuid1, liblastlog2-2), login, mount, libsystemd0, libudev1, libacl1 (both images) | high: mount helpers, nsenter, systemd-homed, ACL symlink traversal | Base system tools. The container runs no mounts, no systemd and no logins; HexDB runs as an unprivileged user. | 2027-03-31 |
| libx11, libxrender1, ncurses, perl-base, sqlite (libsqlite3-0, also in the slim image) | high: X servers, terminals, Archive::Tar, SQLite FTS5 and session changesets | Libraries pulled in as dependencies; HexDB uses none of them (its storage is its own, not SQLite) and they process no input from it. | 2027-03-31 |
| libssl3t64, openssl, openssl-provider-legacy (both images), libgnutls30t64 | high: denial of service in QUIC frame and stream handling (CVE-2026-107494, CVE-2026-124709); unknown: DANE and DTLS client crashes | HexDB uses rustls for TLS, not OpenSSL or GnuTLS, and nothing in either image speaks QUIC. In the full image the libraries are dependencies of curl and Python; in the slim one, of the base system. | 2027-01-31 |
| libc6, libc-bin (iconv) | unknown: crafted input to a few legacy character-set conversions | HexDB doesn't call iconv; its text handling is Rust's UTF-8. | 2027-03-31 |
| libopenjp2-7 | unknown: heap overflow decoding JPEG 2000 | Pulled in by Tesseract's image library and reached only from OCR (sandboxed, above). HexDB's own image previews are decoded in Rust. | 2027-01-31 |
| libseccomp2 (both images) | unknown: filter generation bugs that can weaken or crash a seccomp filter | HexDB's sandboxes build their seccomp filters with the `seccompiler` crate (pure Rust), not libseccomp; the library is a dependency of the base system. | 2027-03-31 |
| libzstd1, dpkg, passwd, login.defs (both images) | unknown: Zstandard information disclosure, dpkg source unpacking, newgidmap | HexDB's own compression is the `zstd` crate's statically built copy (covered by `cargo audit`), not the system library. The container doesn't unpack source packages or map user namespaces; HexDB runs as an unprivileged user. | 2027-03-31 |
| Everything medium, low and unknown | | Same components as above; reviewed together with them. | 2027-03-31 |

## Process

1. After a release, download its `trivy-*.json` assets (or the `trivy-image` artifact of its run) and compare them with the table above.
2. A new finding in a component not listed, or a listed one now reachable from requests, gets a row (or a fix) before the next release.
3. For a blocked release, use the report to identify the affected variant, architecture and component. Update, remove or replace the component and rebuild. All four scans must pass before publication. The historical entries above do not grant exceptions.
