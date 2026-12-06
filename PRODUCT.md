# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

## Users

People with their own domain, served equally whether they are a household
or a business: an individual or family who wants their mail somewhere calm
and private, or a freelancer or small team whose domain's mail must simply
work. Each brings their domains to a Workspace, which owns the domains and
mailboxes and pays; Users join Workspaces and are given access to mailboxes
(`GLOSSARY.md`).

## Product Purpose

Posthouse is email for your own domain, with native apps. It receives,
stores and sends the mail itself, and people use it only through its Mac and
iPhone apps; the website, posthouse.email, is where they sign up and manage
their Workspace. Success is mail that arrives, syncs instantly and works
offline, in apps that feel quiet and unhurried.

## Positioning

What Gmail, Fastmail or Hey can't honestly claim, all at once:

- **Fast native apps.** Real Mac and iPhone apps, offline-first, on one Rust
  engine shared with the server. No web mail and no IMAP.
- **Runs end to end.** Posthouse runs its own mail servers, storage and
  sending, with no relay, so one company answers for all of it.
- **Calm by design.** Email that feels quiet and unhurried.
- **Privacy.** Stored mail is encrypted per Workspace (ADR 0018), remote
  content is blocked by default, and there are no ads or tracking.

## Operating Context

- Sign-up happens only on posthouse.email; the apps only sign in.
- A Domain moves through stages: Unverified, Verified, Sending-ready,
  Receiving. The website shows the DNS records each stage needs and checks
  them. People add those records at their own DNS provider.
- The trial is receive-only; sending unlocks on payment.
- Sign-in is by passkey or password. Devices and website sessions can be
  signed out from the website.
- Every Workspace brings its own domains: there are no addresses at a
  Posthouse domain and no free tier.

## Capabilities and Constraints

- Mac app (AppKit) now; iPhone app next. Windows, Linux, Android and a web
  mail app are deferred, not ruled out.
- Mail is read in the system web view with scripts off and written in the
  system text view (`docs/architecture.md`).
- Use the words in `GLOSSARY.md` and avoid the ones it lists: a Workspace is
  never an "account".
- Pre-launch: built solo and part-time, in milestones (`docs/build-plan.md`).
  Nothing is usable by customers yet.
- Undecided: pricing, terms, privacy policy and the company are planned
  separately.

## Brand Commitments

- The name is Posthouse, written as one word; the word mark is lower case,
  "posthouse".
- The brand must give a feeling of calm and serenity.
- The mark is **Moonrise** in **Poppy**: a cream moon on the horizon with
  three ripples, on a poppy red sky. Colours, files and rules live in
  `brand/README.md`, and every asset is built by `brand/build.py`.
- The word mark is drawn from Instrument Serif (`brand/fonts/`), outlined.

## Evidence on Hand

None yet. There are no customers, testimonials, reviews, case studies,
benchmarks, press or pricing. Future work must not invent any of them.

## Product Principles

1. **Calm over urgency.** Nothing shouts: no badges for their own sake, no
   pressure, no dark patterns.
2. **One company answers for it.** Posthouse runs the whole path, so it says
   plainly what it does and never blames a third party.
3. **Native first.** Each app follows its platform's own conventions and
   controls; the website follows the web's.
4. **Plain and honest.** Plain words from the glossary, and an honest account
   of what works yet and what doesn't, such as a Domain's stage.

## Accessibility & Inclusion

- The apps get accessibility from native controls; VoiceOver and other-
  language input (such as Japanese) are checked by hand.
- The website meets WCAG AA contrast in light and dark.
