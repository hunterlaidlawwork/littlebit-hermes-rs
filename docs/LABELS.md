# Labels and how work is picked

| Label | Meaning | Who uses it |
|---|---|---|
| `bug` | Something is broken or behaves wrong | reporters, maintainers |
| `enhancement` | A feature request | reporters, maintainers |
| `build-request` | A request for the community loop to build a specific version, target or fix | community, updater |
| `good first issue` | Scoped, with a file pointer and an expected test; safe for a first PR | new contributors |
| `help wanted` | Maintainers want a hand; no fixed design yet | contributors |
| `documentation` | Docs, README, templates, diagrams | contributors |
| `question` | Needs an answer, not code | anyone |
| `duplicate` / `invalid` / `wontfix` | Closed without code | maintainers |

## Good first issues

A `good first issue` should:

- name the file(s) to touch and the test that proves the change;
- be doable in one small PR (< ~150 lines) with no design debate;
- have the acceptance check written in the issue body.

Maintainers keep a handful open per repo. Contributors: comment on the issue to claim it, then
follow [CONTRIBUTING.md](../CONTRIBUTING.md).

## Build requests

A **build request** is the community loop's input: ask for a fix, a feature or a new version to
be built from the current `main`. The issue form asks for the target, the commit or version, and
the acceptance check. `community-build scan` picks it up, the master brain plans it, and the
result arrives as a PR (and, when merged, the next tagged release).

## Triage

Maintainers add `bug`/`enhancement` on first read, ask for the missing version/logs when needed,
and label `good first issue` or `help wanted` once the scope is clear. Issues are never closed for
being old alone; stale ones get a nudge comment.
