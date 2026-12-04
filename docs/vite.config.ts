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

export default defineConfig({
  fmt: {
    ignorePatterns,
  },
  lint: {
    ignorePatterns,
  },
});
