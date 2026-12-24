# OpenShield brand: Neon

The source of truth for the OpenShield mark, wordmark and logo colors, shared
by `openshield`, `openshield-desktop`, `openshield-extension` and
`openshield-mobile`. The logo follows the neon splash screen: a pixel shield
with a cyan-to-violet-to-pink rim, a dark purple field and a terminal prompt
(`>` and `_`), next to a pixel OPENSHIELD wordmark in the same gradient.

![OpenShield lockup](lockup.svg)

## Files

| File | Use |
|---|---|
| `shield.svg` | Master mark. The neon pixel shield with the prompt. Transparent background. |
| `shield-mono.svg` | One-color mark (`currentColor`): shield outline and prompt, inside left open. For monochrome icons, favicons in tinted UIs, print. |
| `shield-tile.svg` | App-icon tile (rounded deep-purple square + mark). Source for desktop, mobile and extension icons. |
| `wordmark.svg` | "OPENSHIELD" in pixel letters, drawn as rectangles. Transparent background. |
| `lockup.svg` | Mark + wordmark, horizontal. Transparent background. |
| `icons/` | Prebuilt PNGs: `tile-{16,32,48,128,512}.png`, `shield-{16,512}.png`. |
| `tokens.css` / `tokens.json` | Color, type and radius tokens for the UI. |
| `hero/` | HTML source of the 1280×640 README / social preview image (`.github/preview.png`): mark, wordmark and tagline on the deep purple background. Render with a headless browser at 1280×640. |

## Mark rules

- Keep the pixel grid. Scale by whole numbers where you can, and use nearest-neighbor scaling so the pixels stay sharp.
- Keep the prompt on the shield. Do not replace it with another symbol.
- `shield.svg`, `wordmark.svg` and `lockup.svg` have transparent backgrounds and work on light and dark pages.
- Minimum size 16 px. At 16, 32 and 48 px use the prebuilt icons: they use simplified shields so the prompt still reads.
- Clear space around the mark: at least the width of the shield rim.

## Logo colors

| Name | Hex | Role |
|---|---|---|
| `cyan` | `#00F0FF` | Gradient start: rim top left, left side of the wordmark |
| `violet` | `#A855F7` | Gradient middle |
| `pink` | `#FF2BD6` | Gradient end: rim bottom right, right side of the wordmark |
| `ice` | `#BEFAFF` | Top of the `>` prompt |
| `rose` | `#FF7EDB` | The `_` cursor |
| `lavender` | `#E9DDFF` | Lightens the top of the wordmark |
| `dusk` | `#967AC8` | Tagline on the preview image |
| `night` | `#1A0B2E` | Deep purple background of the tile and the preview image |
| `field` | `#260E46` to `#14062A` | Inside of the shield, lighter at the top |

The rim and the wordmark run from cyan through violet to pink. The shield rim
follows the diagonal, from top left to bottom right. The wordmark runs left to
right.

## UI palette

The UI tokens are unchanged.

| Token | Hex | Role |
|---|---|---|
| `void` | `#0E0E12` | Page / app background |
| `iron` | `#17171D` | Panels, rails |
| `plate` | `#22222A` | Raised surfaces, hover |
| `edge` | `#34343F` | Borders, dividers |
| `steel` | `#9AA0A8` | Secondary text, icons |
| `text-muted` | `#C3C7CC` | Body text on dark |
| `bone` | `#E4DED2` | Primary text |
| `blood` | `#C1121F` | Accent: primary action, focus |
| `blood-hi` | `#E0303C` | Accent hover / on very dark |
| `ember` | `#D4A72C` | Warning |
| `moss` | `#5E9E5A` | Success |

Red is an accent, not a fill: primary buttons, focus rings and active states.
Body text is `text-muted` or `bone`, never `steel` on `void` for long copy.

## Type

| Role | Family | Notes |
|---|---|---|
| Display | Cinzel SemiBold | Headings. The logo wordmark does not use a font. |
| UI | Inter | App chrome, docs, READMEs. |
| Mono | JetBrains Mono | Code, terminals, paths, tokens. Tagline on the preview image. |

Fallback stacks are in `tokens.css`. See [FONTS.md](FONTS.md) for licensing.
