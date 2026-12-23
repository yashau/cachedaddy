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
   - `version` checks the tag against the remote's tags (`git ls-remote`, three tries). If the
     runner cannot reach GitHub, it fails with no verdict on the tag: re-run the job;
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

To try the pipeline without a tag, from any pushed branch:

```sh
mise run release:dry-run [--version 2026.12.0] [<branch>]   # default: the current branch
```

It starts `release.yml` on the branch with `dry_run=true` and prints the run's URL. A dispatch is
always a dry run. It checks the version as a new tag (the next one if you give none), runs the
gate, builds and checks the binaries and both platforms' images, and packages the files. The
files are kept as the run's `release-files` artifact. It also builds the docs site and checks its
deploy with `cf deploy --dry-run`. Nothing is pushed, attested, released or deployed.

The docs site alone, quicker:

```sh
mise run docs:publish:check [<branch>] [<tag>]   # default: the current branch's own site
```

It starts `docs-deploy.yml` on the branch, which builds the branch's site, or the tag's, runs
`cf deploy --dry-run` with no credentials, and keeps the build as the run's `docs-site`
artifact. It deploys nothing and reads no secret. `mise run docs:deploy:check` does the same
locally.

The tasks run `gh` (pinned in `mise.toml`), which authenticates with `GH_TOKEN` or
`GITHUB_TOKEN`, or with its own login. GitHub dispatches a workflow only once the default branch
has it.

## Documentation site

The site in `docs/` is served at <https://docs.cachedaddy.dev> by Cloudflare: a Worker with
static assets and no code of its own, serving the build in `docs/dist`, with the site's own 404
page, at the Workers custom domain `docs.cachedaddy.dev` (`docs/cloudflare.config.ts`). Cloudflare
creates the hostname's DNS record and certificate. It is deployed in two ways, and only these:

- **A release tag**, automatically: release.yml's `docs` job builds the tag's site
  (`docs-deploy.yml`, called) and its `docs-deploy` job deploys that build.
- **By hand, with no new release**: a released tag's site deployed again, after a failed deploy,
  a change on Cloudflare or a fix to the workflow:

  ```sh
  mise run docs:publish [--watch] [<tag>]   # default: the latest published release
  ```

  It starts `docs-deploy.yml` on `main` with `tag=<tag>` and prints the run's URL (`--watch`
  follows it). The run checks the tag (the CalVer form, and that it exists), takes that tag's
  `docs/` (and the admin API's OpenAPI golden file, which the site reads) over `main`'s checkout,
  builds the site with the tag's version in its header, and deploys it. The workflow, its
  actions, the mise tasks, the deploy's configuration (`docs/cloudflare.config.ts`) and `cf` are
  `main`'s; only the site's sources are the tag's, so any released tag can be deployed, whatever
  its own `docs/` used to deploy with. The site always describes a release, so a change to the
  pages themselves reaches it with the next tag.

Both run `mise run docs:deploy` in the same steps, `.github/actions/docs-setup` and
`.github/actions/docs-deploy`. It is `cf deploy ./dist`, with the `cf`
([Cloudflare's CLI](https://developers.cloudflare.com/cf/)) that `docs/package.json` pins: it
uploads the run's `docs-site` artifact as built, with the settings of `docs/cloudflare.config.ts`,
and builds nothing. The task fails when that file, the token or the account is missing. `cf` also
stops, rather than overwrite them, when the Worker was last changed through the API, or in the
dashboard to settings that differ: undo the change, or put it in `docs/cloudflare.config.ts`.

`docs-deploy.yml` deploys only when it is dispatched on `main` with a tag; on any other branch, or
with no tag, it is the dry run above. A failed deploy is re-run from that run's page.

**Once, in the repository's settings:** an environment named `docs`, under *Deployment
branches and tags* limited to *Selected branches and tags* with two rules: tags matching `v*`
(a release tag's run) and the branch `main` (`docs:publish`). It holds:

| Name | Kind | Value |
| --- | --- | --- |
| `CLOUDFLARE_API_TOKEN` | environment secret | the API token below |
| `CLOUDFLARE_ACCOUNT_ID` | environment variable | the ID of the Cloudflare account that holds the `cachedaddy.dev` zone |

Nothing else holds them: not the repository's secrets, and no other workflow or environment.
Two jobs name the environment, release.yml's `docs-deploy` and docs-deploy.yml's `deploy`, and
each runs only in the workflow the event started (a tag's release run, or a dispatch of
docs-deploy.yml on `main` with a tag). A reusable workflow receives no secret its caller does not
pass, even in a job that sets `environment`, and an environment secret it is not passed resolves
to an empty string without an error
([Reuse workflows, *Using inputs and secrets in a reusable
workflow*](https://docs.github.com/en/actions/how-tos/reuse-automations/reuse-workflows#using-inputs-and-secrets-in-a-reusable-workflow)),
so when release.yml calls docs-deploy.yml, that workflow only builds. A job of the triggered
workflow that names the environment reads its secrets directly, so nothing passes the token from
one workflow to another. Each job hands it to `.github/actions/docs-deploy`, where only the
*Deploy* step's environment holds it; the build, which any branch can run, never sees it.
`cf` reads both from the environment
([Use cf in CI](https://developers.cloudflare.com/cf/ci/#provide-credentials)).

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
*Workers Routes Edit* on the zone is what adding or changing a custom domain or route needs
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
