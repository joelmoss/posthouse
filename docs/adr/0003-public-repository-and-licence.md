# 0003. A public repository under FSL-1.1-ALv2

Accepted, 2026-12-02.

## Context

The code is public. Posthouse is a paid service, so the licence should let
people read, learn from and self-host the code without letting anyone run a
competing service with it.

## Decision

- The code is licensed under the [Functional Source License, Version 1.1, ALv2
  Future License](../../LICENSE.md) (`FSL-1.1-ALv2`). Each release becomes
  available under Apache 2.0 two years after it is published.
- Outside contributions need a contributor licence agreement, so the apps can
  keep being shipped on any terms, including the App Store.
- No secrets live in the repository, not even encrypted: a leaked key would
  expose every secret in the history. Production secrets are supplied at
  deploy time.
- Spam thresholds, custom Rspamd rules and abuse limits stay out of the
  repository, in a private overlay installed at deploy time, so they can't be
  read by the people they are meant to stop.

## Consequences

- GitHub Actions minutes are free, macOS runners included.
- Where production secrets are kept is decided before the first deploy.
