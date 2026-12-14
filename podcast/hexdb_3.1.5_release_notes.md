# What's New in HexDB 3.1.5

Source notes for the HexDB Podcast

## How does a release pass CI and get a D on Artifact Hub?

HexDB 3.1.4 passed its release checks. The Helm chart passed lint, the registry accepted it, and Artifact Hub indexed it. Then the public security report gave the image a D.

The report listed 16 findings. Four were High, eleven Medium and one Low. Expand the Wolfi section and the same package appears on all sixteen rows, `nodejs-24` at version `24.22.3-r2`. The full HexDB image includes Node.js so people can run JavaScript and TypeScript functions and plugins.

Two details explain how that happened. The release workflow blocked fixable Critical findings, and this report had zero Critical findings. And the newest Node.js 24 package the public Wolfi repository offered was behind the security release from Node.js.

## The build that failed twice

The first fix seemed straightforward. Require Node.js 24.24.0, the version with the December security fixes. Both the AMD64 and ARM64 builds stopped at package installation. Neither package index had a version that met the requirement.

On November 24, Wolfi moved its Node.js 24 package definition to Chainguard's enterprise packages. The public repository still offered the last build. Asking for the latest package on that line could keep returning the same old version.

HexDB 3.1.5 moves the full image to Node.js 26 LTS, starting at 26.15.0. Later updates on the 26.x line remain eligible. The slim image still leaves out script runtimes.

## How we checked the change

The new pull request check runs on two native Linux machines, one AMD64 and one ARM64. It takes the server, CLI, ffmpeg and admin UI from the same pinned 3.1.4 image, holds those inputs constant and rebuilds the runtime around them.

It's one thing to print a version number. Can a user actually run a script? The test starts HexDB and asks Python, JavaScript and TypeScript to double 21 through the API. Each must return 42. That catches a runtime that starts on its own but fails when HexDB launches it.

Trivy scans each new image. The check verifies that the report names the expected architecture and that the installed Node.js package matches the version the executable reports. A High or Critical finding fails the check. Both test images ran Node.js 26.15.0 and returned zero findings in those scans. Each published image gets a fresh scan during release.

## Two smaller changes worth hearing about

**Counting files.** Imagine counting a user's files a thousand at a time. On page two you could start at the beginning and skip a thousand matches. On page three you'd skip two thousand. HexDB now resumes after the last matching file ID. A regression test puts 1,002 records across two owners, includes an earlier version for each file, and checks the totals on both sides of the page boundary.

**Reviewing files.** The review bell and the sidebar both need the number of pending uploads. They now share one request and one listener, so opening the admin UI no longer starts two independent polls for the same information.

## Upgrading

Upgrade in place from 3.1.x. No data migration is required. If your full container runs custom JavaScript or TypeScript functions or plugins, test them against Node.js 26 before rolling out the update.

## Sources

- [HexDB 3.1.4 on Artifact Hub](https://artifacthub.io/packages/helm/hexdb/hexdb/3.1.4?modal=security-report)
- [Wolfi's Node.js 24 package change](https://github.com/wolfi-dev/os/commit/fa49e7ddaaf20f132342b11e58ddbfc3987216d3)
- [Node.js 26.15.0 security release](https://nodejs.org/en/blog/release/v26.15.0)
- [HexDB pull request #100 and test results](https://github.com/dreaminhex/hexdb/pull/100)
