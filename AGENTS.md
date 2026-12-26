# Agents

## Landing work

No pull requests. Work on a branch where that helps, rebase it onto `main`, and land it on local
`main` with `git merge --ff-only`. Push `main` only when the user says so: that yes covers that push
only. CI runs only on pushes to `main`, so run its checks locally before landing
(`.github/workflows/`), and watch the run after a push.

## Agent skills

### Issue tracker

Codaset is the only tracker: cards such as `POST-12`, through the `codaset` CLI. Before you read, create,
claim or close one, or name one in a commit, read `docs/agents/issue-tracker.md`.
Pushing to `main` doesn't close a card: close each one the commits name, as that file describes.

### Triage labels

Statuses and types stand in for labels. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
