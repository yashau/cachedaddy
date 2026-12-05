# Releasing cachedaddy

Releases are tagged by the owner alone and built by `.github/workflows/release.yml`. The workflow
only drafts the GitHub Release; a person reads the draft and publishes it.

## Versions: CalVer

A release is `vYYYY.M.N`: the year, the month without a leading zero, and N counting that month's
releases from 0, all in UTC. For example `v2026.12.0`, then `v2026.12.1`, then `v2027.1.0`. The
version without the `v` (`2026.12.0`) is valid semver, so Cargo accepts it.

The tag is the only source of the version. The release build stamps it into its own checkout's
`Cargo.toml` (`[workspace.package] version`) and `Cargo.lock` (`scripts/release-version.sh stamp`)
and never commits it. `cachedaddy --version`, the binary's metadata, the image's labels and tags
and the release's title all carry it. Any other build says `cachedaddy 0.0.0-dev`.

The workflow refuses a tag before building anything unless all of these hold:

- it matches `^v[0-9]{4}\.([1-9]|1[0-2])\.[0-9]+$`, with no leading zeros;
- its year and month are the current UTC year and month;
- N is exactly one more than the highest tag of that month, or 0 if there is none;
- its commit is on `main`.

## Steps

1. Check that `main` is where you want to release from and that its `ci` passed.
2. `mise run release:next` prints the next tag for this month and the two commands that create
   and push it. It pushes nothing itself:

   ```sh
   git tag -s v2026.12.0 -m 'cachedaddy 2026.12.0' origin/main
   git push origin v2026.12.0
   ```

3. Pushing the tag starts **Release** (`release.yml`):
   - `version` checks the tag;
   - `gate` runs the whole gate (ci.yml) on the tagged commit;
   - `build` builds the binaries for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`
     with `cargo auditable` on Ubuntu 22.04 (so glibc 2.35 or newer), on each architecture's own
     runner, and checks each binary's version and its embedded dependency list
     (`scripts/verify-auditable.sh`, `cargo audit bin`);
   - `image` builds the container image for both platforms (image.yml), checks each platform's
     binary inside the image (its embedded dependency list, and that `cachedaddy --version`
     says `cachedaddy <version>`; arm64 under QEMU), then pushes it, tagged `2026.12.0`,
     `2026.12`, `latest` and `sha-<commit>`, with its attestations;
   - `package` writes `SHA256SUMS` and an SPDX SBOM (`cachedaddy-<version>.spdx.json`);
   - `publish` attests the archives (SLSA build provenance and the SBOM) and creates a **draft**
     release `cachedaddy <version>` holding the archives, `SHA256SUMS` and the SBOM. Its notes
     start with install and verify instructions, followed by GitHub's list of the pull requests
     merged since the previous release.
4. Read the draft on GitHub's Releases page and edit the notes if needed, then publish it.

If a release run fails, fix the cause on `main` and release the next number. Never move a tag
that has been pushed: the image and attestations may already name it. A run must finish within
the month of its tag, because the month check runs again on a re-run.

## Dry run

To try the pipeline without a tag, from any branch:

```sh
gh workflow run release.yml --ref <branch> -f dry_run=true [-f version=2026.12.0]
```

A dispatch is always a dry run. It checks the version as a new tag (the next one if you give
none), runs the gate, builds and checks the binaries and both platforms' images, and packages the
files. The files are kept as the run's `release-files` artifact. Nothing is pushed, attested or
released.

## Verifying a release

```sh
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify cachedaddy-2026.12.0-x86_64-unknown-linux-gnu.tar.gz --repo yashau/cachedaddy
gh attestation verify oci://ghcr.io/yashau/cachedaddy:2026.12.0 --repo yashau/cachedaddy
```
