// Vite+ (`vp`): the formatter (Oxfmt) and linter (Oxlint) for the site's own code, run by
// `mise run docs:lint` through `vp check`. Astro builds the site with its own Vite (Astro does not
// read this file). The pages under src/content are prose, checked by `nimbus-docs lint`, and kept
// as written: the formatter leaves them alone.
import { defineConfig } from "vite-plus";

const ignorePatterns = [
  "dist/**",
  ".astro/**",
  ".nimbus/**",
  "src/content/**",
  "pnpm-lock.yaml",
  // The example configurations and images, which other tasks check.
  "examples/**",
  "assets/**",
];

// Files taken from Nimbus, its component registry (recorded in nimbus.json) and its starter, which
// the formatter leaves as Nimbus ships them (Oxfmt, which formats .astro files since 0.83, in
// vite-plus 1.11, would rewrite them). `nimbus-docs outdated`, `diff` and `add --overwrite` compare
// their text with upstream's: reformatted, each would count as edited here, `diff` would bury our
// own edits, and an upgrade would skip the file. The linter still reads them. A file of our own,
// Logo.astro among them, stays off this list.
const vendored = [
  "src/components/ui/**/*.astro",
  "src/components/ui/version-switcher/README.md", // it has an Astro example
  "src/components/AgentDirective.astro",
  "src/components/ConnectMcp.astro",
  "src/components/Header.astro",
  "src/components/WebMCP.astro",
  "src/layouts/BaseLayout.astro",
  "src/layouts/DocsLayout.astro",
  "src/pages/404.astro",
  "src/pages/\\[...slug\\].astro", // the brackets are the file's name, not a character class
];

export default defineConfig({
  fmt: {
    ignorePatterns: [...ignorePatterns, ...vendored],
  },
  lint: {
    ignorePatterns,
  },
});
