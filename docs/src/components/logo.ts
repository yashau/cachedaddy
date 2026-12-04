/**
 * The site's logo, drawn once for every place it appears: the header and the
 * docs layout (Logo.astro) and the social cards (src/pages/og/_card.ts).
 * Replace the drawing here to rebrand them all. Keep it a single-colour
 * mark; each place fills it with its own text colour.
 */
export const logo = {
  /** The drawing's box; callers size it by height and keep the ratio. */
  width: 64,
  height: 52,
  // cachedaddy's mark: the three stacked layers on the box in docs/assets/logo.png.
  paths: [
    "M32 0L62 13L32 26L2 13Z",
    "M2 21L32 34L62 21V27L32 40L2 27Z",
    "M2 33L32 46L62 33V39L32 52L2 39Z",
  ],
};
