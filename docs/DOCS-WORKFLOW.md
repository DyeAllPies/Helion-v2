# Docs Workflow — the Helion project board

Feature specs, the deferred-enhancements backlog, and security/QA
audits used to live as numbered or dated markdown files under
`docs/planned-features/` and `docs/audits/`. Both folders are gone.
Their content now lives on the
[Helion project board](https://github.com/users/DyeAllPies/projects/4):

- **Deferred backlog items** → real GitHub issues, labeled `deferred`
  + `P1`/`P2`/`P3`, added to the board.
- **Implemented feature specs** → draft items on the board
  (`Type: Feature spec`, `Doc Status: Implemented`), carrying the
  full original spec + "what shipped" reconciliation text in the
  item body.
- **Audits** → draft items on the board (`Type: Audit`,
  `Doc Status: Open findings` or `Closed (fixed/deferred)`), carrying
  the full audit report in the item body.

## Why the move

The folder-based workflow (`planned-features/` → `implemented/`,
audits `open` → `done`) was a hand-rolled kanban done in markdown.
GitHub Issues + Projects do the same job with search, filtering,
assignment, and a real board view, without the repo accumulating an
ever-growing archive of dated files.

## How to work with it now

**File a deferred item:** open a GitHub issue with the `deferred`
label and a priority label (`P1`/`P2`/`P3`). State why it's deferred
and the revisit trigger in the body — that's the part future readers
will actually care about. Add it to the
[Helion project](https://github.com/users/DyeAllPies/projects/4).

**Ship a feature:** no spec file to create first. Write the design
rationale into the PR description, and into the relevant
`docs/security/*.md` section if it has security-relevant surface
area. If you want a permanent record of the spec + what shipped, add
a draft item to the project board.

**Run an audit:** work findings directly as GitHub issues (one per
finding, or grouped) rather than a dated markdown report. Findings
that get fixed in the same pass just get fixed — no audit file
needed. Findings that get deferred follow the same path as any other
deferred item.

**Code comment → historical audit.** Existing code comments that cite
an old audit ID (`AUDIT 2026-04-14-01/M1`) remain valid as bare
citations — the audit's full text lives in its corresponding draft
item on the project board (search the board by date to find it).
There's no file path to update.

## Cross-repo note

The [`devops-capstone-project`](https://github.com/users/DyeAllPies/projects/2)
board is a separate, unrelated project (a different repo, different
domain) and is not part of the Helion board.
