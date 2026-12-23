import { defineConfig } from "astro/config";
import tailwindcss from "@tailwindcss/vite";
import nimbus, { defineConfig as defineNimbusConfig } from "@cloudflare/nimbus-docs";
import { tableScroll } from "@cloudflare/nimbus-docs/markdown";

// The site's canonical origin (no trailing slash): canonical URLs, share cards, robots.txt, the
// sitemap and the links in /llms.txt. Where release.yml deploys it (cloudflare.config.ts's
// custom domain; RELEASING.md, *Documentation site*).
const SITE = "https://docs.cachedaddy.dev";

const REPOSITORY = "https://github.com/yashau/cachedaddy";

/** A sidebar group generated from one directory of src/content/docs. */
const group = (label: string, directory: string, collapsed = true) => ({
  label,
  autogenerate: { directory },
  collapsed,
});

const nimbusConfig = defineNimbusConfig({
  site: SITE,
  title: "cachedaddy",
  description:
    "An open-source caching proxy for package managers, registries and CI: one binary, every ecosystem.",
  locale: "en",
  github: REPOSITORY,
  editPattern: `${REPOSITORY}/edit/main/docs/{path}`,
  socialImageAlt: "cachedaddy documentation",
  // The admin API's reference, from the OpenAPI document the binary generates, as its golden
  // file has it (crates/cachedaddy/tests/golden, rewritten by CACHEDADDY_BLESS=1 cargo test -p
  // cachedaddy --test it docs::): served at /reference/admin-api by src/pages/reference/admin-api.
  api: [
    {
      collection: "admin-api",
      label: "Admin API",
      spec: "../crates/cachedaddy/tests/golden/admin-openapi.json",
      routes: { convention: "resource-action-v2", operations: { "stats-top": "stats/top" } },
    },
  ],
  sidebar: {
    items: [
      "index",
      group("Getting started", "getting-started", false),
      group("How-to guides", "guides", false),
      group("Ecosystems", "ecosystems"),
      group("GitHub Actions cache", "actions-cache"),
      group("Deployment", "deployment"),
      group("Configuration", "configuration"),
      group("Operations", "operations"),
      group("Networking and TLS", "network"),
      group("Access control", "security"),
      {
        label: "Concepts and design",
        collapsed: true,
        items: [
          "concepts/overview",
          "concepts/request-path",
          "concepts/plugins",
          group("The fetcher", "concepts/fetcher"),
          "concepts/performance",
          group("Storage", "concepts/storage"),
          "concepts/replicas",
          group("Eviction", "concepts/eviction"),
          "concepts/min-age",
          "concepts/denylist",
          "concepts/requirements",
          "concepts/decisions",
          "concepts/open-questions",
          "concepts/crates-considered",
        ],
      },
      {
        label: "Reference",
        collapsed: true,
        items: [
          "reference/overview",
          group("Configuration", "reference/configuration"),
          "reference/cli",
          "reference/metrics",
          "reference/response-headers",
        ],
      },
      group("Development", "development"),
    ],
  },
});

export default defineConfig({
  // nimbus:adapter
  output: "static",
  // Tailwind v4 via its Vite plugin.
  vite: {
    plugins: [tailwindcss()],
  },
  // Hover-prefetch link targets so full-page navigations feel instant without a client-side
  // router.
  prefetch: {
    prefetchAll: true,
    defaultStrategy: "hover",
  },
  integrations: [
    nimbus(nimbusConfig, {
      // Authoring rules are opt-in; `nimbus-docs lint` (mise run docs:lint) runs these after a
      // build, which writes the route list the link check reads.
      rules: {
        "nimbus/frontmatter-shape": "error",
        "nimbus/description-required": "error",
        "nimbus/internal-link": "error",
        "nimbus/image-ref": "error",
        "nimbus/single-h1": "error",
        "nimbus/heading-hierarchy": "error",
        "nimbus/duplicate-heading-text": "error",
        "nimbus/code-block-lang": "error",
      },
      markdown: {
        // Wrap wide tables so they scroll instead of overflowing the page (styled by
        // `.nb-table-scroll` in src/styles/prose.css).
        hastPlugins: [tableScroll()],
      },
    }),
  ],
});
