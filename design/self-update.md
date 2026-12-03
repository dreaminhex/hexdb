# Updates from the admin UI, for every lattice (2.8)

Status: design, 2026-12-03. The user's request: rather than someone rolling every hex out by hand after each release, administrators get an email that an update is available and run it from the admin UI.

## What exists

- Each hex checks for a new release a minute after start and daily (`crate::updates`), shows it on the dashboard and audits `update.available` once per version.
- HexDB Enterprise lattices update from the admin UI: the Overseer runs a rolling update, one hex at a time (replicas first, Replicants before Harvesters), each waited on until it's back on the new version and caught up, then hands its own role over and is updated last. The hosting service moves each machine to the new image (`updates.control_url`).
- Stopping an Overseer hands its role over first (`hand_over_before_stopping`).

## What's missing

1. No one is emailed when a release comes out.
2. Only hosted lattices can update themselves. Everyone else (binaries under systemd or the Windows service, Docker, Kubernetes, Fly apps of their own, like the playground and Atmosfall) replaces binaries or images by hand, hex by hex.

## 1. The email

On the first check that finds a newer release, the Overseer emails administrators (the security review's recipients) once per version, in the branded layout: the version, its release notes (from the release's body, which `updates.url` already returns), whether it's a security release, and a button to the admin UI's Updates page. `updates.notify = true` by default; audited as `update.notified`.

## 2. One rollout, several ways to move a hex

The rolling update stays as it is: the Overseer decides the order, waits for each hex, and hands over last. What changes is how one hex is moved to the new release, a `Mover` chosen per hex from how it runs (each hex reports its own in `/lattice/control/hexes`-style status):

| How the hex runs | How it's moved | Notes |
| --- | --- | --- |
| HexDB Enterprise | The hosting service (exists) | Unchanged. |
| A binary under a supervisor: systemd (`Restart=`), the Windows service, `hexdb start -s` | The hex downloads the release archive for its own platform, verifies it, replaces its binaries and the UI next to the running ones, and exits; the supervisor starts the new version. | The previous binaries are kept (`*.previous`). Built in 2.8: a hex that doesn't come back on the new release stops the rollout (the rest stay on their version) and an administrator renames `*.previous` back; an automatic rollback by `hexdb supervise` is left for later. |
| A Fly.io app of the operator's own (the playground, Atmosfall) | The Fly Machines API, with a token the operator gives (`updates.fly_token`, write-only, a `fly tokens create deploy` token limited to the app): the Overseer updates each machine's image. | Images built on top of HexDB's (the playground adds an entrypoint) set `updates.image` to their own repository; HexDB then needs that image built for the release first (out of scope: the playground would move to the plain image with its settings in the environment). |
| Docker, Docker Compose, Kubernetes (Helm) | Can't be moved from inside: the Updates page shows the exact command for each (`docker compose pull && up -d`, `helm upgrade --set image.tag=`), per hex. | A Kubernetes operator could come later. |

Every hex of a lattice must be movable for the button to run the whole rollout; otherwise the page lists which hexes need a manual step, and the rollout pauses at them.

### Verifying what's downloaded

Binaries are verified before they replace anything:
- the release's `SHA256SUMS` file, and
- its signature, with a release signing key whose public half is built into HexDB (Ed25519, minisign format). The release workflow signs `SHA256SUMS` with the private half (a GitHub Actions secret). A download that doesn't match is refused and audited (`update.rejected`).

Without the signature, anyone who can change what `updates.url` answers could push code onto every hex, so self-update stays off for a lattice whose release source isn't verified.

### Who can do it

Administrators, with the password again (as for other dangerous actions), audited (`update.started`, `update.hex`, `update.done`, `update.failed`, `update.rolled_back`). `updates.self_update` (default true for binaries and Fly with a token) turns it off for operators who deploy through their own pipelines.

## Decided (the user, 2026-12-03)

- **No automatic updates, except emergency fixes.** Administrators are emailed and press Update for ordinary releases. A release marked as an emergency (a critical vulnerability being exploited, or data at risk) rolls out on its own (the user, 2026-12-03: "If there's an emergency fix, like a critical vulnerability we find out about, we need to automatically patch").

## Emergency releases

- **Marking one.** Each release has a signed manifest, `release.json` (version, `emergency: true|false`, a one-line reason, the oldest version it can update from), signed with the release key along with `SHA256SUMS`. Only a signed manifest can mark a release as an emergency, so whoever controls a download mirror or `updates.url` can't trigger a rollout.
- **What a lattice does.** The Overseer emails administrators at once ("an emergency update starts in 30 minutes"), waits 30 minutes (`updates.emergency_delay_minutes`), then runs the same rolling update an administrator would start: one hex at a time, each waited on until it's healthy and caught up, the Overseer last, a failing hex rolled back and the rollout stopped. When it's done (or stopped), another email. Every step is audited (`update.emergency`).
- **Where it can't.** A hex that can't move itself (Docker, Kubernetes) can't be patched automatically: the email says so, names those hexes, and gives each its command, and the dashboard shows a red banner until they're updated.
- **Opting out.** `updates.emergency_auto = true` by default; an operator whose own pipeline deploys can turn it off and still gets the emails.
- **Releasing one.** The release workflow marks a release an emergency when its tag's release notes start with `EMERGENCY:` and the person tagging confirms it in the workflow's inputs; patches go out as x.y.Z from the release's previous tag, as 2.4.6 and 2.4.7 were.
- **A release signing key.** An Ed25519 (minisign) key: the private half as a GitHub Actions secret, plus an offline copy the user keeps; the public half built into HexDB.
- **The playground and Atmosfall move to the plain image**, their per-region settings in each machine's environment, so both update from their admin UI like any lattice.

## Order of work

1. The release-available email.
2. The release signing key: sign `SHA256SUMS` in the release workflow; verify in HexDB.
3. The mover abstraction, with the hosted mover moved into it unchanged.
4. Binary self-update under systemd, the Windows service and `hexdb supervise`, with rollback.
5. The Fly mover (`updates.fly_token`).
6. Manual steps for Docker and Kubernetes on the Updates page; the rollout pausing at them.
7. The Updates page for every lattice (it's hosted-only now).
