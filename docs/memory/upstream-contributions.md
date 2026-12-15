# Upstream contributions

- Upstream (`pop-os/cosmic-files`, System76) does not accept LLM-authored changes, so this fork
  no longer submits anything upstream: no pull requests, and no issues or comments on its
  behalf. Every fix lands only on this fork's `master`. Decided by the user on 2026-11-03; the
  README's "Why this fork exists" gives the background.
- Code still flows the other way: `/sync-upstream` rebases the fork's `master` onto upstream's
  `master`, so `master` stays upstream plus the fork's commits with no merge commit from upstream.
  This replaces the merge-on-sync rule (decision D9(a) of the history rebuild), by the user's
  answer of 2026-11-19; `CLAUDE.md` holds the sync rules.
- Each fork change is tracked as an issue in `minyek/cosmic-files`, and README.md lists every
  fix or feature with a link to its issue. A fix found while working on another issue goes, with
  its cause, fix and tests, to an open issue of its feature or code area that no branch works yet,
  as a checklist item, or else to a new issue that groups the cases of its area (as #57 groups five
  pause and resume fixes), landed by that issue's own branch and commit on `master`, and its README
  lines link to that issue; a fix the other issue's branch needs, or a security defect, gets an
  issue of its own (`CLAUDE.md`, One issue per branch and Follow-up issues). Defects found but not
  fixed go to an open issue too (as #58).
- History shape (since 2026-11, the history rebuild): `master` is upstream, then one
  self-contained commit per issue, then the fork's records commits (tooling, packaging, evidence,
  docs). 44 of the 50 code commits hold one issue; six hold two to four issues that could not
  be separated without inventing code, and name each of them in a `Fork-issue` trailer. One
  further commit, `test(dialog): build the test dialogs under block_in_place`, adapts the dialog
  tests of six issue commits to upstream's `App::init` after the 2026-11-19 sync; it is its own
  commit on top because folding it into six commits conflicted, and `CLAUDE.md` names the six.
  The pre-rebuild history is kept on the tag `backup/master-pre-history-2026-11`. `CLAUDE.md` holds
  the rule that keeps this shape and the landing script.
- Cherry-pick recipe, should a pull request ever be possible: read the issue's commit's
  `Depends on:` line, cherry-pick those commits (and theirs, recursively) in `master` order onto
  the upstream of the day, then the issue's own commit, then, for one of the six issues `CLAUDE.md`
  names, the dialog test adaptation, keeping only its hunks for the picked commits' tests (it
  conflicts on the others). Before the 2026-11-19 sync every commit was checked to apply this way
  onto `e03001c` and to build (`docs/archive/history-rebuild/`); the sync rebased them, and its gate
  ran on the tip of `master` only.
- Older notes that plan upstream pull requests (the untracked `BRANCH-LAYOUT.md` and the PR
  descriptions under `docs/reports/`) are historical.
