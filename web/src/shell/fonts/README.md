# Product faces

The interface is set in faces served with the app and declared in
`faces.css` and `languages.css`. Nothing is loaded from a font CDN at runtime.

- Text in both scripts is MiSans (`--font-sans`), in its static cuts so each
  weight token draws the cut it names: 400 Regular for text, data and menus,
  500 Medium for buttons, labels and table heads, 600 to 700 Demibold for
  titles.
- Code and data in the monospace face are Geist Mono (`--font-mono`,
  `--font-code`, the code editors). Chinese inside code falls to MiSans.

A page in Traditional Chinese, Japanese or Korean does not take MiSans's
Chinese, whose forms are Simplified: `languages.css` gives those pages MiSans
Latin (`MiSansLatin`) and the platform's face for the language, chosen by
`<html lang>`.

Long text read as a page (postmortems, knowledge files) is set by
`../polish/article.css`.

## MiSans

`misans/` holds MiSans Regular, Medium and Demibold as packaged by the npm
package `misans` 5.0.0 (`lib/Normal`), unmodified: each cut is split into
woff2 slices by `unicode-range`, so a page fetches only the slices whose
characters it shows. `MiSans-*.css` are the package's `MiSans-*.min.css`; the
Demibold one answers `font-weight: 600 700` instead of `600`. The
`MiSansLatin-*.woff2` files are the package's `lib/Latin` cuts of the same
weights.

Not `MiSans VF`: measured by ink against the static cuts, its axis runs a step
heavy (its 400 draws close to Demibold).

MiSans is Xiaomi's face, free for commercial use under the MiSans font
license (https://hyperos.mi.com/font/). The npm packaging is Apache-2.0:
`misans/LICENSE.txt`.

- https://github.com/dsrkafuu/misans

## Geist Mono

`geist-mono/GeistMono-Variable.woff2` is Geist Mono as packaged by the npm
package `geist` 1.9.2 (`dist/fonts/geist-mono`): one variable file, weights
100–900, upright only, Latin. Other scripts fall through the rest of the
`--font-mono` stack.

Licensed under the SIL Open Font License 1.1: `geist-mono/OFL.txt`.

- https://vercel.com/font
- https://github.com/vercel/geist-font
