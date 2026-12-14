# HexDB 3.1.7 | How a green build got a D

Source notes for the HexDB Podcast

## Cold open

"Every test passed. We shipped the image. Then I opened Artifact Hub and saw a big, fat D. So I did what any reasonable person would do. I read all sixteen rows."

Four High. Eleven Medium. One Low. The same package appeared sixteen times.

## The clue was in the Wolfi section

Open the [3.1.4 security report](https://artifacthub.io/packages/helm/hexdb/hexdb/3.1.4?modal=security-report). The Node.js target got an A. The Wolfi target got a D. How can both be true?

Wolfi is the Linux distribution inside the container. It supplied the Node.js runtime as an operating system package, `nodejs-24` version `24.22.3-r2`. That's where the scanner listed all sixteen findings. HexDB's database engine is written in Rust, but the full image also ships Node.js so customers can run JavaScript and TypeScript functions and plugins.

The old release check asked one very specific question. Did the scanner find a Critical vulnerability with a fix available? There were zero Critical findings. The check passed exactly as written. Artifact Hub gave the image a D because the highest severity it found was High. One High would have been enough.

## What changed in the image

The full image now uses Node.js 26 LTS, starting at 26.15.0. The slim image still leaves out the script runtimes. The Helm chart continues to point Artifact Hub at the full image, the same one customers get by default.

How do you know the new runtime works? Start HexDB on an AMD64 runner and again on an ARM64 runner. On each machine, send a function through the API in Python, JavaScript and TypeScript. Give each function 21 and ask it to double it. All six answers have to be 42. That tests the handoff from the database to the interpreter.

## The 3.1.7 change that matters most

Imagine the full image passes on both machines. The slim image passes on AMD64. Then the ARM64 slim image turns up a single High finding, and the upstream maintainer hasn't released a patch.

In 3.1.7, that one finding holds the whole release.

- Trivy scans the full and slim images on AMD64 and ARM64. Each scan follows the digest for that particular build, like a fingerprint for the exact image.
- All four reports must identify the right architecture and contain an operating system package inventory. A failed scan stops publication too.
- Any High or Critical finding blocks the release, even if no patch is available. The team can update, replace or remove the component and rebuild.
- The GitHub release, image tags, Helm chart and package registries all wait for the image checks. A customer installing from one channel shouldn't get a release another channel rejected.

The four reports that decide whether to ship are the same JSON files attached to a successful release. Customers can read the evidence for the image they use.

## For listeners upgrading from 3.1.4

The intervening work also tightened input handling in the drivers, partition maps, Windows plugin sandbox, Google Drive plugin and VS Code extension. File quota checks resume counting where the previous page ended. Upload errors explain why trash and previous versions still use space. Plugins waiting to restart can respond promptly to shutdown.

No data migration is required from 3.1.x. Test custom JavaScript and TypeScript functions and plugins on Node.js 26 before rolling through the lattice.

## Closing question

"If a dependency has a High finding and there's no patch, does that make you more comfortable shipping it, or less?"

## Producer's fact check

Before recording a grade, open the [3.1.7 report](https://artifacthub.io/packages/helm/hexdb/hexdb/3.1.7?modal=security-report). Check that the image is `ghcr.io/dreaminhex/hexdb:3.1.7`. Quote the scan date and the counts shown there. Artifact Hub scans independently and can pick up advisories published after the build. A passing release check alone doesn't establish an A.

- [3.1.7 release and scan reports](https://github.com/dreaminhex/hexdb/releases/tag/v3.1.7)
- [Runtime upgrade and native tests](https://github.com/dreaminhex/hexdb/pull/100)
- [Security hardening](https://github.com/dreaminhex/hexdb/pull/102)
- [3.1.7 release workflow](https://github.com/dreaminhex/hexdb/pull/103)
- [Artifact Hub's severity ratings](https://github.com/artifacthub/hub/blob/master/web/src/utils/data.tsx#L524)
