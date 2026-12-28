# HexDB security policy

**[Report a vulnerability privately](https://github.com/dreaminhex/hexdb/security/advisories/new)** or email [support@hexdb.app](mailto:support@hexdb.app?subject=Security) with "Security" in the subject. Please keep vulnerabilities out of public issues, discussions and pull requests.

## Supported versions

For security updates, install the [latest published patch](https://github.com/dreaminhex/hexdb/releases/latest). For a rolling upgrade, update one hex at a time, replicas first and the Overseer last. Wait for each hex to catch up before moving on. See [Restarts and upgrades](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#restarts-and-upgrades).

| Release line | Security support |
| --- | --- |
| 3.2.x | All security fixes |
| 3.1.x | Critical fixes only until 3.3.0 is released |
| 3.0.x and earlier | No longer supported |

This covers the server, `hexdb` CLI, admin UI, full and slim container images, Helm chart, installers, packages and drivers (JavaScript, Python, .NET, Entity Framework Core, ODBC and JDBC). We support the latest version of HexDB for VS Code.

**3.1.6 security review, December 14, 2026.** The [changes for 3.1.6](https://github.com/dreaminhex/hexdb/pull/102) address all actionable CodeQL alerts and other security findings open at the time of the review. We documented and dismissed false positives separately in GitHub code scanning. See the [security history](#security-history) for the changes and [GitHub Releases](https://github.com/dreaminhex/hexdb/releases) for availability.

## Reporting a vulnerability

Send your report through [GitHub's private reporting form](https://github.com/dreaminhex/hexdb/security/advisories/new) or by email to [support@hexdb.app](mailto:support@hexdb.app?subject=Security). Include what you can from this list.

- HexDB version (`hexdb --version` or an authenticated `GET /health`), platform and affected component. For a container, include the image variant, architecture and digest if available.
- Relevant settings, such as roles, row filters, field masks, file approvals, plugins, replication or partitioning.
- Steps to reproduce with synthetic data, what you expected and what happened.
- The access required and the impact on confidentiality, integrity or availability.

Remove passwords, keys, tokens and personal or customer data from logs, screenshots and examples.

## What happens next

| Step | Time frame |
| --- | --- |
| We acknowledge your report | Within 3 business days |
| We confirm or decline it and assess severity | Within 7 days |
| We send progress updates | At least every 7 days until release |
| We release a fix for a critical or high-severity issue | Within 30 days, sooner where we can |

If we accept a report, we fix it in the supported versions, publish a GitHub security advisory and release notes, and request a CVE where applicable. We'll credit you by name or handle unless you prefer to remain anonymous.

If we decline a report, we'll explain why. You're welcome to send more detail.

**Coordinated disclosure.** Please wait until we release a fix or 90 days have passed since your report, whichever comes first, before publishing details. If we need longer, we'll explain why and agree on a date with you.

HexDB doesn't run a paid bug bounty.

## Scope

We accept reports about this repository, including the server, CLI, admin UI, drivers, plugin SDK, VS Code extension, images, Helm chart and packaging. HexDB Enterprise and [hexdb.app](https://hexdb.app) are also in scope.

Examples include bypassing row filters or field masks, exposing a pending upload to an unauthorized user, bypassing file approvals, crossing a lattice boundary, or accepting a tampered update or backup.

### Out of scope

- **Intended administrator powers.** Administrators can run script functions and process plugins, manage roles, read data and configure their lattice. A report involving an administrator is in scope if it crosses a protected boundary, such as exposing the storage key or another lattice's data.
- **The public playground's demo credentials.** We publish these intentionally. Access beyond the demo roles is in scope.
- Traffic-volume denial of service, social engineering, physical access, and attacks that require a compromised machine or a malicious plugin installed by the administrator.
- The option to use plain HTTP. We recommend TLS for [clients](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#transport) and [between hexes](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#between-hexes).
- Third-party vulnerabilities without a demonstrated impact through HexDB. Please report these upstream and tell us if HexDB is affected.
- Scanner output alone, such as version banners, missing headers or cipher grades. Include the impact on HexDB so we can assess it.

## Testing guidelines

We won't pursue or support legal action against good-faith research that follows these guidelines.

- Test against a HexDB you run yourself. It's free and starts with `hexdb start` or one `docker run`.
- On the public playground, stay within the demo login, don't degrade it for other visitors, and don't try to reach its administrator account or other hexes' infrastructure.
- Never test against HexDB Enterprise lattices or other people's deployments, and don't access, change or keep data that isn't yours. If you reach someone else's data by accident, stop, don't keep it, and tell us.
- Don't run tests that degrade service for others, and don't use social engineering or phishing.

## Verifying a release

The [release workflow](https://github.com/dreaminhex/hexdb/blob/main/.github/workflows/release.yml) requires a successful CI run on the exact tagged commit before publication.

### Downloads

Since 2.7.3, HexDB has signed `SHA256SUMS` and `release.json` with its Ed25519 release key (ID `0B5D1046AF056849`). Download your package, `SHA256SUMS` and `SHA256SUMS.minisig` from the same release into an empty directory. Verify the signature with [minisign](https://jedisct1.github.io/minisign/) before checking the file.

```bash
minisign -Vm SHA256SUMS -P RWRJaAWvRhBdC4KxSmsWuyilQEN/KA0MHYHI502i1Nbozm9uq+wkHbt+ &&
  sha256sum --ignore-missing -c SHA256SUMS
```

Check that the trusted comment names the intended version and file (for example, `HexDB 3.1.4 SHA256SUMS`) and that your exact filename reports `OK`. To verify the release manifest, download `release.json` and `release.json.minisig` and run the same minisign command with `release.json` in place of `SHA256SUMS`.

**Emergency updates.** Only a signed manifest can mark a release as an emergency. By default, the Overseer alerts administrators and starts a rolling update 30 minutes later. Set `updates.emergency_auto = false` on the Overseer to keep alerts and start the update manually. See [Operations](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#23-operations) for deployments that require operator action.

### Container images

The full and slim images include a software bill of materials and build provenance. The release workflow signs both image digests with Sigstore. Set `TAG` to the Git tag (including the leading `v`) and `DIGEST` to the multi-platform image digest (including `sha256:`) for your chosen variant.

```bash
cosign verify "ghcr.io/dreaminhex/hexdb@${DIGEST}" \
  --certificate-identity "https://github.com/dreaminhex/hexdb/.github/workflows/release.yml@refs/tags/${TAG}" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

- **Runtime changes.** For pull requests that change the container build or its checks, the [runtime workflow](https://github.com/dreaminhex/hexdb/blob/main/.github/workflows/runtime-check.yml) tests the full image on native AMD64 and ARM64 runners. It exercises Python, JavaScript and TypeScript through the API. Any High or Critical Trivy finding fails this check, even if no fix is available.
- **Releases.** The release workflow tests and scans the full and slim images on AMD64 and ARM64. **Any High or Critical Trivy finding blocks the entire release, even when no fix is available.** All four scans must succeed, match the requested architecture and include an OS package inventory before the workflow tags images, creates the GitHub release or publishes packages. The [scan reports](https://github.com/dreaminhex/hexdb/blob/main/packaging/trivy-triage.md) used for this decision accompany each successful release.

## Hardening checklist

- Enable [TLS](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#transport) for clients and between hexes. Limit `network.trusted_proxies` to proxies you control.
- Enable [MFA](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#multi-factor-authentication) for administrators. Grant only the access each role needs with [row filters and field masks](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#row-filters-and-field-masks).
- Enable [file approvals](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#file-approvals) where uploads need review. Choose enough reviewers to meet the threshold without counting the uploader.
- Set `plugins.require_full_sandbox = true` to prevent sandboxed plugins from starting without file isolation. Leave `streams.private_networks` and `a2a.push_private_networks` off unless required.
- On replicated lattices, use `replication.min_acks` of at least 1 and a majority `replication.quorum`. Review [durability options](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#durability-options) for the effects on writes.
- Verify the [audit trail](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#the-audit-trail) with `hexdb audit-verify`. Use a separate Object Lock bucket for the audit archive and run regular restore drills with `hexdb verify-backup`.

## Security design

The manual's [Security chapter](https://github.com/dreaminhex/hexdb/blob/main/MANUAL.md#19-security) explains authentication, authorization, encryption, key management and auditing.

## Security history

These are selected security and data integrity changes. See [release notes](https://github.com/dreaminhex/hexdb/releases) for the complete changes and [security advisories](https://github.com/dreaminhex/hexdb/security/advisories) for published vulnerabilities.

| Version | What changed |
| --- | --- |
| 3.2.5 | With `security.demo_mode` on (it's off by default, and meant for public demos), every signed-in user could read the contact details in the lattice configuration and its history: email addresses, alert phone numbers and the alert webhook's URL. Only administrators see them now, and email addresses in the logs. |
| 3.2.4 | Line breaks in a login name typed at sign-in, or in an API key's name, could add lines to the daily digest's plain-text version. The digest and the security review could miss sign-ins and new places on a busy lattice, and the digest left out API keys created and revoked. |
| [3.2.3](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.2.1-3.2.3_release_notes.md) | Creating an index gives null `documents` and `keys` to a caller whose reads are restricted, as listing indexes does since 3.2.2. |
| [3.2.2](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.2.1-3.2.3_release_notes.md) | A role with a row filter could recover indexed values of rows it can't see from `plan.index_entries` in query answers (2.5.6 to 3.2.1). Index statistics also counted hidden rows. Reported by Adam Palmer (CWA Security). |
| [3.2.1](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.2.1-3.2.3_release_notes.md) | wasmtime 48.0.12 for RUSTSEC-2026-0691, RUSTSEC-2026-0692 and RUSTSEC-2026-0693 in the engine YARA-X uses to run malware-scanning rules. The Helm chart schedules ClamAV on amd64 nodes, where its image is published and scanned. |
| [3.2.0](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.2.0_release_notes.md) | Integrations run as a named non-administrator connection user whose current permissions, row filters and field masks are checked before every send. A masked or hidden field is never sent. Credentials are sealed and write-only. Slack webhooks must be on an allowed host, outbound calls use the egress checks without redirects, and restored lattices hold delivery until an administrator reconciles it. |
| 3.1.7 | Extended the release check from fixable Critical findings to all High and Critical findings. All publication channels now wait for the same four image scans. |
| [3.1.6](https://github.com/dreaminhex/hexdb/pull/102) | Limited ODBC parameter reads and partition map inputs, simplified Node.js connection URI parsing, escaped identifiers in VS Code and the Google Drive plugin, and added null checks in the Windows sandbox. |
| [3.1.5](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.1.5_release_notes.md) | All 16 findings in Artifact Hub's 3.1.4 report traced to Node.js 24. The full image moves to Node.js 26 LTS (26.15.0 or later on 26.x). Test custom JavaScript and TypeScript functions and plugins before rollout. |
| [3.1.4](https://github.com/dreaminhex/hexdb/releases/tag/v3.1.4) | On Fly.io, new access log entries and sign-in digests use the visitor address from Fly Proxy. Historical entries retain the original recorded address. |
| [3.1.2](https://github.com/dreaminhex/hexdb/releases/tag/v3.1.2) – [3.1.3](https://github.com/dreaminhex/hexdb/releases/tag/v3.1.3) | Restored signed requests between hexes for replica sign-in logging, self-updates and audit archive configuration. Missing sign-ins cannot be recovered. Fixed a race that could let a canceled slice move finish. |
| [3.1.0](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.1.0_release_notes.md) – [3.1.1](https://github.com/dreaminhex/hexdb/releases/tag/v3.1.1) | Optional file approvals keep submissions private to the uploader, reviewers and administrators. Publication requires enough independent approvals and no unresolved threads. |
| [3.0.0](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_3.0.0_release_notes.md) | Backups and point-in-time restores use a consistent point across all partitions, preserving both sides of a cross-partition write. |
| [2.9.0](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.9.0_release_notes.md) – [2.9.1](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.9.1_release_notes.md) | Added atomic cross-partition writes, updated `serde_json` to 1.0.157 and fixed a race that could send an earlier upload for automatic AI tagging. |
| [2.8.0](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.8.0_release_notes.md) – [2.8.4](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.8.3-2.8.4_release_notes.md) | Added signature checks for rolling updates, restore drills and cloud workload identity. Fixed [S3 backup and audit uploads](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.8.1-2.8.2_release_notes.md), protected cross-partition links and updated the malware scanner's Wasmtime runtime to 48.0.11. |
| [2.7.0](https://github.com/dreaminhex/hexdb/releases/tag/v2.7.0) – [2.7.3](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.7.1-2.8_release_notes.md) | Added customer-managed keys, point-in-time recovery with integrity checks, hash-chained audit events, optional write-once archives and signed release files. |
| [2.5.x – 2.6.0](https://github.com/dreaminhex/hexdb/blob/main/podcast/hexdb_2.5.0-2.7.0_release_notes.md) | Fixed data loss during interrupted replica rebuilds, protected masked fields across roles, restricted stream credentials and network access, prevented MFA code reuse across hexes and required a password change on the first administrator sign-in by default. |
