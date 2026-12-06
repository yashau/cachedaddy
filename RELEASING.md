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
   - `docs` builds the documentation site from the tag, with the version in its header, once
     the binaries, the image and the files are built (`docs-deploy.yml`, called), and
     `docs-deploy` deploys that build to <https://docs.cachedaddy.dev>
     ([Documentation site](#documentation-site)). It does not wait for the release to be
     published;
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
files. The files are kept as the run's `release-files` artifact. It also builds the docs site and
checks its deploy with `wrangler deploy --dry-run`. Nothing is pushed, attested, released or
deployed.

The docs site alone, quicker, once `docs-deploy.yml` is on `main` (GitHub dispatches only a
workflow the default branch has):

```sh
gh workflow run docs-deploy.yml --ref <branch> [-f version=2026.12.0]
```

It builds the site and runs `wrangler deploy --dry-run`, with no credentials, and keeps the build
as the run's `docs-site` artifact. `mise run docs:deploy:check` does the same locally.

## Documentation site

The site in `docs/` is served at <https://docs.cachedaddy.dev> by Cloudflare: a Worker with
static assets and no code of its own, serving the build in `docs/dist`, with the site's own 404
page, at the Workers custom domain `docs.cachedaddy.dev` (`docs/wrangler.jsonc`). Cloudflare
creates the hostname's DNS record and certificate. A release tag deploys it: release.yml's
`docs` job builds it (`docs-deploy.yml`, called) and its `docs-deploy` job deploys that build
(`mise run docs:deploy`, by the `wrangler` that `docs/package.json` pins); nothing else does. A failed deploy is re-run from that run's page, or
fixed on `main` and shipped with the next release.

**Once, in the repository's settings:** an environment named `docs`, under *Deployment
branches and tags* limited to *Selected branches and tags* with the one rule: tags matching `v*`.
It holds:

| Name | Kind | Value |
| --- | --- | --- |
| `CLOUDFLARE_API_TOKEN` | environment secret | the API token below |
| `CLOUDFLARE_ACCOUNT_ID` | environment variable | the ID of the Cloudflare account that holds the `cachedaddy.dev` zone |

Nothing else holds them: not the repository's secrets, and no other workflow or environment.
Only release.yml's `docs-deploy` job names the environment, and only its *Deploy* step reads them.
That job is in release.yml itself, not in the reusable `docs-deploy.yml`: a reusable workflow
receives no secret its caller does not pass, even in a job that sets `environment`, and an
environment secret it is not passed resolves to an empty string without an error
([Reuse workflows, *Using inputs and secrets in a reusable
workflow*](https://docs.github.com/en/actions/how-tos/reuse-automations/reuse-workflows#using-inputs-and-secrets-in-a-reusable-workflow)).
A job of the triggered workflow that names the environment reads its secrets directly, so nothing
passes the token anywhere, and the build, which a branch can run, never sees it.
Wrangler reads both from the environment
([Wrangler authorization](https://developers.cloudflare.com/workers/authorization/),
[GitHub Actions](https://developers.cloudflare.com/workers/ci-cd/external-cicd/github-actions/)).

**The API token:** an account-owned token (*Manage Account*, *Account API Tokens*), or a user
token, limited to the one account and the one zone, with only:

| Scope | Permission | Level | Resource |
| --- | --- | --- | --- |
| Account | Workers Scripts | Edit | the account that holds `cachedaddy.dev` |
| Zone | Workers Routes | Edit | the zone `cachedaddy.dev` |

*Workers Scripts Edit* (the API's *Workers Scripts Write*) uploads the Worker, its static assets
([Upload a Worker](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/methods/update/),
[assets upload session](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/assets/subresources/upload/methods/create/))
and attaches its custom domain
([Attach to domain](https://developers.cloudflare.com/api/resources/workers/subresources/domains/methods/update/)).
*Workers Routes Edit* on the zone is what adding or changing a custom domain or route in
`wrangler deploy` needs
([Workers permissions, Routes and Custom Domains](https://developers.cloudflare.com/workers/authorization/workers/#routes-and-custom-domains)).
The names are those of the [API token permissions](https://developers.cloudflare.com/fundamentals/api/reference/permissions/).
Give it no other account, zone or permission, and an expiry date to renew it by.

**On Cloudflare:** `cachedaddy.dev` is an active zone in that account (its DNS on Cloudflare), and
`docs.cachedaddy.dev` has no DNS record of its own: a custom domain cannot be made over an
existing CNAME ([Custom Domains](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/)).
The first deploy creates the Worker `cachedaddy-docs`, its DNS record and its certificate.

## Verifying a release

```sh
sha256sum -c --ignore-missing SHA256SUMS
gh attestation verify cachedaddy-2026.12.0-x86_64-unknown-linux-gnu.tar.gz --repo yashau/cachedaddy
gh attestation verify oci://ghcr.io/yashau/cachedaddy:2026.12.0 --repo yashau/cachedaddy
```
