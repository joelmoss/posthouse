# Brand

Posthouse's mark is **Moonrise**: a moon resting on the horizon, with three
ripples of its reflection below. A post house was the stop on a mail route
where riders rested; the mark is meant to feel like that pause at the end of
the day. The colours are **Poppy**: a warm red sky and a cream moon. The
word mark is "posthouse" in lower case, in Instrument Serif, spaced a little
wider than the font's own spacing and turned into outlines.

Everything here is drawn by [`build.py`](build.py). Change the drawing or the
colours there, never in the generated files, then rebuild:

```sh
python3 brand/build.py
python3 brand/build.py --renders /tmp/posthouse-icons   # also export every app icon look with Icon Composer
```

It needs `rsvg-convert`, ImageMagick and HarfBuzz's `hb-view`
(`brew install librsvg imagemagick harfbuzz`), and Xcode's Icon Composer for
`--renders`.

## Colours

| Name | Hex | Use |
| --- | --- | --- |
| Poppy top | `#ff5e40` | The icon's sky, top |
| Poppy bottom | `#e8392a` | The icon's sky, bottom; red on cream |
| Cream | `#fff1da` | The moon and ripples; a light ground |
| Ink | `#c42a1f` | Poppy dark enough for text on cream (5.1:1) |
| Night top | `#22110f` | The dark icon's ground, top |
| Night bottom | `#140908` | The dark icon's ground, bottom |

## Files

| Path | What it is |
| --- | --- |
| `AppIcon.icon/` | The app icon for iOS and macOS, as an Icon Composer document. Two layers (moon, ripples) over a gradient, with a dark variant. iOS and macOS make the tinted and clear looks from it. |
| `mark/moonrise.svg` | The mark alone, in `currentColor` |
| `mark/moonrise-poppy.svg`, `mark/moonrise-cream.svg` | The mark in Ink, and in Cream |
| `mark/icon-square.svg`, `mark/icon-dark-square.svg` | The whole icon as a flat square, light and dark |
| `web/favicon.svg` | The browser tab icon. Simplified for the 16 and 32px tabs draw it at: two solid ripples, as three fading ones blur together |
| `web/favicon.ico` | 16, 32 and 48px. The 16px frame is the simplified drawing; 32 and 48px keep all three ripples |
| `web/apple-touch-icon.png`, `web/icon-192.png`, `web/icon-512.png` | Home Screen icons for the website |
| `wordmark/posthouse.svg` | The word mark alone, in `currentColor`; `-ink` and `-cream` versions beside it |
| `wordmark/lockup.svg` | The mark, then the word. The mark is as tall as the word from the top of the h to the bottom of the p |
| `wordmark/lockup-stacked.svg` | The mark above the word, for square spaces |
| `fonts/InstrumentSerif-Regular.ttf` | The font the word mark is drawn from, under the SIL Open Font License (`fonts/OFL.txt`). The outlined files don't need it; only a rebuild does |
| `menubar/MenuBarIcon.svg`, `.png`, `@2x.png` | The Mac menu bar template image: black and transparent only, two ripples. Ready for when the app has a menu bar item |

The Mac app takes `AppIcon.icon` straight from here (`apple/project.yml`),
and the server builds the favicons, the touch icon and `wordmark/lockup.svg`
into itself (`crates/server/src/web/mod.rs`), so a
rebuild here reaches both.

## Rules

- In the icon, keep the moon cream, whatever the ground. A one-colour mark
  is Ink on light grounds and Poppy or Cream on dark ones.
- The ripples always get shorter and fainter going down, in every colour of
  the mark. Only the menu bar's template image keeps them solid.
- Below 32px, use two ripples, not three.
- Below 32px tall, use the word mark alone, not a lockup: the mark's ripples
  merge at that size.
- Use the outlined word mark files; don't retype "posthouse" in the font.
- Don't put the mark on a busy photo, outline it, or add a shadow.

## Not done yet

- The website has no web app manifest yet, so `icon-192.png` and
  `icon-512.png` aren't served.
