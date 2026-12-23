// The docs site on Cloudflare: a Worker that serves only the static build in dist/ (no code of its
// own), at https://docs.cachedaddy.dev. Deployed by release.yml's docs-deploy job from a release tag
// (RELEASING.md, *Documentation site*). dist/ is the argument of the `cf deploy` in mise.toml, not a
// setting here. The account comes from CLOUDFLARE_ACCOUNT_ID and the credentials from
// CLOUDFLARE_API_TOKEN, never from this file.
import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "cachedaddy-docs",
    // No newer than the workerd under the pinned cf (pnpm-lock.yaml); move it when cf moves.
    compatibilityDate: "2026-11-29",
    // The site's own 404 page (dist/404.html) for a path that is not in the build.
    assets: { notFoundHandling: "404-page" },
    // A Workers custom domain: Cloudflare creates the DNS record and the certificate for it, on
    // the cachedaddy.dev zone in the same account.
    domains: ["docs.cachedaddy.dev"],
    // Served at the custom domain alone: no workers.dev address, no preview URLs.
    workersDev: false,
    previewUrls: false,
  },
});
