---
name: Posthouse
description: Email for your own domain, with native apps. The website, posthouse.email, in Moonrise and Poppy.
colors:
  cream-paper: "#fcf4e8"
  letter-white: "#fffcf7"
  sepia-ink: "#2a1714"
  faded-sepia: "#79584c"
  deckle-edge: "#ecdcc6"
  sand: "#f1e4d2"
  ink-red: "#c42a1f"
  blue-black-ink: "#27406e"
  blue-black-ink-deep: "#1c2f54"
  button-cream: "#f8f4ec"
  raspberry: "#a8163f"
  ledger-green: "#1c7040"
  amber-seal: "#8f5300"
  night-page: "#151413"
  night-letter: "#1e1d1b"
  moonlit-text: "#efe9df"
  night-mist: "#a9a297"
  night-edge: "#34322e"
  night-sand: "#2e2d29"
  moonlit-ink: "#9db7e8"
  moonlit-ink-light: "#b8cbf0"
  night-ink: "#0e1a30"
  raspberry-light: "#ff8aa5"
  ledger-green-light: "#6fd39b"
  amber-seal-light: "#f2b45c"
  poppy: "#ff5e40"
typography:
  headline:
    fontFamily: "-apple-system, BlinkMacSystemFont, Segoe UI, system-ui, sans-serif"
    fontSize: "1.6rem"
    fontWeight: 650
    lineHeight: 1.25
    letterSpacing: "-0.02em"
  title:
    fontFamily: "-apple-system, BlinkMacSystemFont, Segoe UI, system-ui, sans-serif"
    fontSize: "1.1rem"
    fontWeight: 700
    lineHeight: 1.55
    letterSpacing: "-0.01em"
  body:
    fontFamily: "-apple-system, BlinkMacSystemFont, Segoe UI, system-ui, sans-serif"
    fontSize: "1rem"
    fontWeight: 400
    lineHeight: 1.55
  label:
    fontFamily: "-apple-system, BlinkMacSystemFont, Segoe UI, system-ui, sans-serif"
    fontSize: "0.95rem"
    fontWeight: 560
    lineHeight: 1.55
  small:
    fontFamily: "-apple-system, BlinkMacSystemFont, Segoe UI, system-ui, sans-serif"
    fontSize: "0.875rem"
    fontWeight: 400
    lineHeight: 1.55
  badge:
    fontFamily: "-apple-system, BlinkMacSystemFont, Segoe UI, system-ui, sans-serif"
    fontSize: "0.8rem"
    fontWeight: 600
    lineHeight: 1.55
  code:
    fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
    fontSize: "0.875em"
    fontWeight: 400
rounded:
  sm: "6px"
  md: "10px"
  lg: "14px"
  pill: "999px"
spacing:
  xs: "4px"
  sm: "8px"
  md: "12px"
  lg: "20px"
  xl: "28px"
  2xl: "32px"
  3xl: "36px"
components:
  button-primary:
    backgroundColor: "{colors.blue-black-ink}"
    textColor: "{colors.button-cream}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "0.6rem 1.15rem"
    height: "2.75rem"
  button-primary-hover:
    backgroundColor: "{colors.blue-black-ink-deep}"
    textColor: "{colors.button-cream}"
  button-secondary:
    backgroundColor: "{colors.sand}"
    textColor: "{colors.blue-black-ink}"
    rounded: "{rounded.md}"
    padding: "0.6rem 1.15rem"
    height: "2.75rem"
  button-secondary-hover:
    backgroundColor: "{colors.deckle-edge}"
    textColor: "{colors.blue-black-ink}"
  input:
    backgroundColor: "{colors.cream-paper}"
    textColor: "{colors.sepia-ink}"
    typography: "{typography.body}"
    rounded: "{rounded.md}"
    padding: "0.7rem 0.8rem"
  panel:
    backgroundColor: "{colors.letter-white}"
    textColor: "{colors.sepia-ink}"
    rounded: "{rounded.lg}"
    padding: "2.25rem 2rem"
    width: "34rem"
  record-card:
    backgroundColor: "{colors.letter-white}"
    textColor: "{colors.sepia-ink}"
    rounded: "{rounded.md}"
    padding: "1.1rem 1.25rem 1.25rem"
  badge:
    textColor: "{colors.faded-sepia}"
    typography: "{typography.badge}"
    rounded: "{rounded.pill}"
    padding: "0.1rem 0.55rem"
  badge-ok:
    textColor: "{colors.ledger-green}"
    typography: "{typography.badge}"
    rounded: "{rounded.pill}"
    padding: "0.1rem 0.55rem"
  notice-error:
    textColor: "{colors.raspberry}"
    rounded: "{rounded.md}"
    padding: "0.75rem 0.9rem"
---

# Design System: Posthouse

## Overview

**Creative North Star: "The Evening Post"**

The end-of-day pause the mark was drawn for. A post house was where riders
rested on a mail route; the website should feel like reading the day's
letters at a table as the sun goes down. Warm paper, a red sky, and nothing
in a hurry. Every page is one letter on one desk: a single calm column,
plain sans text, and one thing to do, written in ink.

It is an Operate surface: people sign up, prove their domain and manage their
Workspace, so clarity and plain controls come first and the brand lives in
precise details rather than decoration. Light mode is cream paper, dark mode
is warm charcoal, a soft near-black with no colour cast; in both, the red
belongs to the logo and what can be clicked is written in ink. The page
always follows the system's light or dark setting.

**Key Characteristics:**
- One calm column on warm paper, light and dark.
- The system sans for everything; the word mark is the only serif.
- Blue-black ink marks the action; red is for the logo, raspberry for errors.
- One soft, warm shadow, under the panel only.
- Gently rounded, quietly bordered controls with small, quick transitions.

## Colors

Warm paper and ink in daylight, night and moonlight after dark, drawn from
the Moonrise icon (`brand/README.md`). The icon's poppy red is the brand's
own colour, so the page keeps it for the logo and writes everything
clickable in ink, the blue of the evening sky above the sunset.

### Primary
- **Blue-Black Ink** (`blue-black-ink`): buttons, links, focus rings, text
  selection, the caret and checkboxes. Fountain-pen ink on cream paper, 10:1
  on the panel. Hover deepens to **Blue-Black Ink Deep**
  (`blue-black-ink-deep`); button text is **Button Cream** (`button-cream`).
- **Moonlit Ink** (`moonlit-ink`): the same roles in dark mode, 9:1 on the
  panel, with **Night Ink** (`night-ink`) text on buttons and **Moonlit Ink
  Light** (`moonlit-ink-light`) on hover.

### Secondary
- **Ink Red** (`ink-red`): the header lockup in light mode, and nothing else
  on the page. It is the brand's Poppy, darkened to sit on cream.
- **Poppy** (`poppy`): the same role in dark mode, the icon's own sky colour
  and the one warm colour on the charcoal.

### Neutral
- **Cream Paper** (`cream-paper`): the page, and the inside of inputs and
  copyable values.
- **Letter White** (`letter-white`): the panel and record cards that sit on
  the page.
- **Sepia Ink** (`sepia-ink`): body text and titles.
- **Faded Sepia** (`faded-sepia`): hints, labels in fact lists, lede text,
  quiet badges.
- **Deckle Edge** (`deckle-edge`): borders and dividers.
- **Sand** (`sand`): the secondary button's fill, three quarters Deckle Edge
  on Letter White.
- **Dark mode, warm charcoal:** **Night Page** (`night-page`), **Night
  Letter** (`night-letter`), **Moonlit Text** (`moonlit-text`), **Night
  Mist** (`night-mist`), **Night Edge** (`night-edge`) and **Night Sand**
  (`night-sand`) take the same six roles. They are a soft, warm near-black
  with no colour cast, close to the Mac's own dark mode, and never tinted
  red.

### Status
- **Raspberry** (`raspberry`, dark `raspberry-light`): errors, a record that
  is missing, the invalid input's border.
- **Ledger Green** (`ledger-green`, dark `ledger-green-light`): a record that
  is right, Verified and later stage badges, a copied value.
- **Amber Seal** (`amber-seal`, dark `amber-seal-light`): a record that is
  wrong, warning notices.

Status colours appear as text, as a dot, or as a 9–15% tint behind text;
never as a solid fill.

### Named Rules
**The Red Is for the Logo Rule.** The brand red appears only in the mark and
word mark. A red button or link would read as a warning, so nothing the
visitor can click is red.

**The Ink Is for Action Rule.** Blue-Black Ink, or Moonlit Ink after dark,
marks the one thing to do: a button, a link, a focus ring. It never
decorates and never signals a state.

**The Raspberry Rule.** Errors use raspberry, a cooler red, so a problem can
never be mistaken for the brand, and the ink keeps it apart from the next
step.

**The Red Logo Rule.** The header lockup, mark and word together, is Ink Red
by day and Poppy at night. It is never any other colour.

## Typography

**Font:** the system sans (-apple-system, Segoe UI, system-ui), for titles
and text alike
**Code Font:** the system monospace, for DNS names and values only

**Character:** The platform's own plain sans, so the website looks native
everywhere. Instrument Serif lives only in the word mark, drawn as outlines;
the page never loads it as a font.

### Hierarchy
- **Headline** (650, 1.6rem, 1.25, -0.02em): the page title, the one `h1` per page.
  Balanced across lines.
- **Title** (700, 1.1rem, 1.55, -0.01em): section headings on long pages, such as the
  record groups.
- **Body** (400, 1rem, 1.55): all running text. The 34rem column keeps lines
  around 65–75 characters.
- **Label** (560, 0.95rem): form labels and button text (buttons at 600).
- **Small** (400, 0.875rem): hints, field errors, statuses, the time of the
  last check.
- **Badge** (600, 0.8rem): stage badges and record flags.
- **Code** (400, 0.875em): record names and values, always copyable.

### Named Rules
**The Plain Sans Rule.** Everything that is read or used (text, labels,
buttons, badges) is the system sans, so it looks native on every platform.

## Layout

One column, centred. The header and panel share a 34rem width (46rem on the
domain records page, for long DNS values, and on the admin pages, for IDs). The page gets 2.5rem above the
header and 4rem below the panel.

The header holds the lockup on the left and, when signed in, Sign out on the
right. Its 2rem side padding lines the lockup up with the text inside the
panel.

Below 36rem the panel gets a 0.75rem margin and 1.25rem padding, which keeps
the same 2rem from the screen edge to the text. Two-column fact rows (a label
beside its value) become one column.

Spacing is tight within a group and generous between groups: 1.25rem between
fields, 1.75rem after a lede, 2.25rem above each record group.

### Named Rules
**The One Calm Column Rule.** The website is a single narrow column: no
sidebars, no dashboards, no multi-column grids. A page that needs more
becomes two pages.

## Elevation & Depth

Paper on a desk. In light mode the panel carries one soft, warm shadow, like
a letter lying on a table; nothing else floats. In dark mode the shadow
disappears and tone alone separates the panel from the page. Record cards sit
flat inside the panel with a border.

### Shadow Vocabulary
- **Letter on a desk** (`box-shadow: 0 1px 2px rgb(74 30 15 / 0.05), 0 10px 28px rgb(74 30 15 / 0.06)`):
  the panel, in light mode only.
- **Focus ring** (`box-shadow: 0 0 0 4px` the accent at 60%, 50% in dark, so it reaches 3:1):
  keyboard focus on buttons, links and inputs. It is a state, not depth.

### Named Rules
**The One Letter Rule.** Only the panel casts a shadow. Cards, badges,
notices and buttons stay flat.

## Shapes

Gently rounded throughout. Controls, inputs, notices and record cards share
one radius (10px). The panel is a step softer (14px). Small inline pieces
(code values, tooltips) use 6px, and badges and flags are full pills. Status
dots are circles. Borders are 1px; the only dashed line separates several
records inside one card.

## Components

### Buttons
Soft and unhurried.
- **Shape:** gently rounded (10px), at least 2.75rem tall.
- **Primary:** Blue-Black Ink with Button Cream text (Moonlit Ink with Night
  Ink text in dark), semibold. A form's submit button spans the column.
- **Hover / Active:** the fill deepens over 120ms; a press drops it 1px.
- **Focus:** a 4px ring of the accent at 60% (50% in dark).
- **Secondary:** a Sand fill with Blue-Black Ink text and no border (Night
  Sand with Moonlit Ink in dark); hover deepens it to Deckle Edge (Night
  Edge in dark). The fill is a step darker than the fields, so it reads as
  a button beside them.
- **Link button:** Sign out in the header is plain Faded Sepia text that
  darkens on hover.

### Inputs / Fields
- **Style:** Cream Paper inside a Deckle Edge border, 10px radius, body
  size text. Placeholders use Faded Sepia at full opacity.
- **Focus:** the border turns the accent and a 4px accent ring appears.
- **Error:** the border turns Raspberry, with the error in small Raspberry
  text under the hint.

### Cards / Containers
- **The panel:** Letter White, 14px radius, Deckle Edge border, the one
  shadow, 2.25rem by 2rem padding.
- **Record card:** Letter White, 10px radius, a border tinted 30% toward its
  state colour, 1.1–1.25rem padding. Waiting and unknown records keep the
  plain Deckle Edge border, and in dark mode every record does: the light
  status colours would tint it pink or brown.

### Badges and flags
- **Stage badge:** a pill of Faded Sepia text on a 15% tint of itself; Ledger
  Green once a Domain is Verified or further.
- **Flag:** a pill of accent text on a 12% accent tint, beside a record's
  title ("Add this first").

### Notices
- **Error:** Raspberry text on an 8% Raspberry tint, with a 35% Raspberry
  border.
- **Warning:** Sepia Ink text on a 9% Amber Seal tint, with a 40% Amber Seal
  border.

### Navigation
- **Header:** the lockup from `brand/wordmark/lockup.svg`, 32px tall, painted
  in Ink Red (Poppy in dark) and linking home, plus Sign out when
  signed in. The website has no other navigation; a breadcrumb in Faded Sepia leads
  back to "Your Workspace".

- **Admin pages** (`web/templates/admin`, `web/assets/admin.css`), which only
  Posthouse's staff see: the header holds a row of links, one per page, in
  Faded Sepia. The current one is Sepia Ink with a 2px underline. The same row
  inside the panel chooses which jobs to list. It wraps below the lockup on a
  phone.

### Lists on the admin pages
- **Item:** an audit entry or a job, laid out as a record card with a plain
  Deckle Edge border: a title, then label and value rows.
- **State badges:** "Dead" in Raspberry and "Failing" or "Overdue" in Amber
  Seal, each on a 12% tint of itself.
- **Changed values:** the old value in Faded Sepia, then an arrow and the new
  one in Sepia Ink.
- **Success notice:** Sepia Ink on an 8% Ledger Green tint, with a 35% Ledger
  Green border.

### Record state (signature)
Each DNS record card shows its state as a small dot and a word: a filled dot
in Ledger Green, Raspberry or Amber Seal, or a hollow ring while waiting. The
card's border takes a hint of the same colour. Values sit in Cream Paper
boxes with a Copy button that briefly says it copied, in Ledger Green.

## Do's and Don'ts

### Do:
- **Do** keep every page to one column, 34rem wide (46rem only for long DNS
  values and the admin pages).
- **Do** use Blue-Black Ink (Moonlit Ink in dark) for the action on the
  page, Raspberry for errors, and Ink Red only for the logo.
- **Do** set everything, titles included, in the system sans.
- **Do** follow the system's light or dark setting, and check both.
- **Do** keep text at WCAG AA contrast in both themes; status colours are
  chosen to pass on their own tints.
- **Do** use the header lockup at 32px tall or more; below that, use the word
  mark alone (`brand/README.md`).

### Don't:
- **Don't** use the brand red for buttons, links, errors, warnings or
  decoration.
- **Don't** set page text in Instrument Serif; it belongs to the word mark.
- **Don't** add shadows to anything but the panel.
- **Don't** add sidebars, dashboards or multi-column layouts to the website.
- **Don't** colour the header lockup anything but Ink Red, or Poppy on dark.
