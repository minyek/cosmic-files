# Project memory

- [Background work and acceptance](docs/memory/background-work-and-acceptance.md): request ownership, persistence ordering, metadata provenance and isolated validation.
- [Upstream contributions](docs/memory/upstream-contributions.md): no PRs or issues upstream; fixes stay in the fork, each with a README line linked to its issue.

# History shape: upstream plus one commit per issue

`master` is upstream plus one self-contained commit per fork issue, then the fork's own records. One
commit, `test(dialog): build the test dialogs under block_in_place`, carries no issue's fix: it adapts
to upstream's `App::init` the dialog tests of six issue commits ("Run at most one rescan per folder,
with one queued follow-up", "Resolve navigation and typed locations off the UI thread", "Record recents,
defaults and picker results off the UI thread, in order", "Update the file watcher off the UI thread",
"Watch a folder again after its watch failed" and "Show an error when New folder fails in the file
picker"), so a cherry-pick of any of them takes it too, keeping only its hunks for the picked commits'
tests: applied whole, it conflicts where another of the six owns the test.
Keep it that way, so any fix can be cherry-picked onto upstream with only the commits it depends on.

- **One issue per branch.** A fix found along the way is never folded into this issue: it goes to an
  issue by Follow-up issues below and lands on that issue's own branch, and one that this branch
  needs gets an issue of its own (related fixes may share one), landed before this branch. In this
  project this replaces the global rule that folds a gate-blocking or related clean-up fix into the
  current ticket. A boy-scout clean-up stays in the issue's commit only when it is inside the code
  the issue touches and changes no behaviour; any other clean-up is its own issue. Work in progress
  never reaches `master`: no change is added and then changed or removed by a later commit of the
  same branch.
- **Landing replaces `/sqmerge` steps 2, 6 and 7.** Run step 1; in place of steps 2 and 6 restack the
  worktree branch onto `master` by the skill's Landing on fork `main`, never merging `master` into it;
  run steps 3–5; land with
  `bash scripts/land.sh <main-checkout> <worktree> <code-message-file> <records-message-file> --push`
  in place of step 7, then run steps 8–11. It makes a code commit with only the branch's
  upstream-shaped paths (`src/`, `tests/`, `i18n/`, `res/`, `Cargo.toml`, `Cargo.lock`, `TESTING.md`)
  and then a records commit with the fork-only paths (`docs/`, `packaging/`, `README.md`,
  `CLAUDE.md`, and the fork's acceptance scripts and examples); a branch with only one kind lands as
  one commit. A path on neither list (upstream's `build.rs`, applet, `debian/`, `.github/` and so
  on) stops the landing until it is added to one. It
  keeps step 7's guards: `master` must be an ancestor of the branch and the branch must hold no
  merge commit, the landed changes must equal the branch's, the main checkout must be on `master`,
  which moves only by `merge --ff-only`, and `--push` pushes plainly to `origin`, only where an
  `upstream` remote exists and `origin` is not it.
- **Code commit messages.** Subject: an imperative summary with no `(#N)`, since upstream uses that
  for its own pull requests. Body: the issue's problem, cause and fix, the tests that pin it, and
  `Depends on:` the issues of the commits it needs. Write fork issues as `minyek/cosmic-files#N`,
  never a bare `#N`. Trailers: one `Fork-issue: minyek/cosmic-files#N` per issue, then
  `Assisted-by: Claude`. No session URL and no `Signed-off-by`: that is the user's own sign-off,
  added only if they ever submit. Code and comments carry nothing fork-specific (no issue numbers,
  no `minyek` URL, no `docs/` path).
- **Fork tooling is exempt.** Packaging, acceptance scripts and their examples, and docs have no
  issue; they land as records commits.
- **To prepare a pull request** for an issue: cherry-pick the commits named by its `Depends on:`
  line (recursively) and then its own commit onto the upstream of the day; for one of the six
  issues named under History shape, the dialog test adaptation too, keeping only its hunks for the
  picked commits' tests.

# Fork workflow

This fork follows the `fork-upstream-pr-workflow` skill, with the three differences named below.

- **Pull requests.** Upstream (`pop-os/cosmic-files`) does not accept this fork's changes: no pull
  requests, issues or comments on its behalf (decided 2026-11-03). Fixes land only on `master`.
  There is no stack index and no PR drafts to keep; `docs/reports/` holds the historical PR
  descriptions. The branch-per-issue rule above is the skill's one-commit-per-issue shape.
- **Remotes.** `upstream` is `pop-os/cosmic-files`, `origin` is the fork.
- **Fork-only paths** are the `FORK_ONLY` list in `scripts/land.sh`: `docs/`, `packaging/`,
  `README.md`, `CLAUDE.md`, the acceptance scripts and examples, `scripts/land.sh` and
  `scripts/tests/land_test.sh`. They land as records commits, never in an issue's code commit. One
  exception stands in the history: the commit "Add the fork's acceptance tooling" is fork-only yet also
  changes `src/lib.rs`, an upstream-shaped path.
- **Gate.** The test matrix in [local build and install](docs/guides/local-build-and-install.md)
  (`cargo test --locked --offline --verbose` with `--no-default-features`, the default features and
  `--all-features`), run detached through `arm-run`; and `bash scripts/tests/land_test.sh` (also through
  `arm-run`) when `scripts/land.sh` changes.
- **Differences from the skill.** (1) A code commit keeps its `Fork-issue: minyek/cosmic-files#N`
  trailer and the `minyek/cosmic-files#N` form in its body: upstream takes no pull request from this
  fork, so the skill's no-fork-reference rule has no reader, and the trailer is the link from a
  commit to its issue (decision D11 of the history rebuild). (2) `Cargo.lock` is an upstream-shaped
  path: a fix that adds or changes a dependency carries its lock change so that its commit builds
  when cherry-picked. (3) An issue's code commit subject is the plain imperative summary that Code
  commit messages gives, without the skill's `type(scope):` prefix, as decision D11 of the history
  rebuild set it for every issue commit. Everything else in the skill applies.

## Per-issue defaults

For every fix or feature except fork tooling (Fork tooling is exempt, above), do these without being
asked (user's answer of 2026-12-11; the "Upstream contributions" note under Project memory holds the
rule they serve):

- **Worth fixing, before an issue is opened.** This check comes before "Open the issue first" and
  "Follow-up issues": a case that fails it gets no issue, except a security defect, which always gets one.
  A case passes when an ordinary user reaches it (no root, hand-built mount, or deliberate race) or when it
  loses or exposes data in a normal setup. A case that fails goes to the README's known limits, written in
  the branch that found it. A finding from the review of an earlier fix is checked the same way. When
  three fixes in a row land in one area of the code (a mount, a link, one dialog), ask the user before
  opening a fourth issue there.
- **Open the issue first.** Before the work starts, open the fork issue on `minyek/cosmic-files`,
  labelled `bug` or `enhancement`, with the sections Problem, Cause, Fix (proposed), Acceptance
  criteria and Tests. Leave out a section that you cannot fill yet.
- **README lines on the issue's branch.** On the issue's own branch, add the issue's README lines
  under `### Bug fixes` or `### New features and improvements`, each linked
  `([#N](https://github.com/minyek/cosmic-files/issues/N))`. They land with the fix in the records
  commit. Never add them to `master` before the fix.
- **Follow-up issues.** For each defect or sibling case that you find, that this issue does not fix
  and that this branch does not need (One issue per branch, above), first look at the other open
  fork issues that no branch works yet (no worktree or branch exists for it): when one covers the
  same feature or code area (its fix changes the same files or module, so one change fixes both),
  add the case to it as a checklist item with its acceptance criteria and tests. Otherwise open a
  new issue, holding the other cases of its area that you found; a security defect (one that could
  expose a secret or user data, or let through an action a check should refuse) always gets a new
  issue. One issue lands as one code commit, so an issue is the unit of a pull request. For a case
  that the design finds, open or extend the issue before the implementation starts. In each issue
  that needs this issue's work, write `Builds on minyek/cosmic-files#N`.
- **Close after landing.** When the issue's commits are on `origin`'s `master`, move each checklist
  item that they do not fix to an issue by Follow-up issues, comment on the issue with the code and
  records commits and the issues its follow-up cases went to, then close the issue. The commits are
  there when `scripts/land.sh --push` pushed them, or, after it reported a rejected push, when they
  are landed again (the skill's Landing on fork `main`, step 7).

## Syncing from upstream

`/sync-upstream` rebases `master` onto `upstream/master`, which keeps it upstream plus one commit per
issue, then the fork's records commits. There is no merge commit from upstream.
Sync only with `/sync-upstream`: GitHub's "Sync fork" button merges upstream into `master` or
discards the fork's commits, and `gh repo sync --force` resets `master` to upstream.

- A conflict is resolved in the issue's own commit during the rebase, so each issue's commit still
  applies to upstream on its own.
- An adaptation the gate needs that belongs to one issue's commit is committed as
  `fixup! <subject of that commit>` and folded in the sync worktree before the push by
  `git rebase --autosquash upstream/master`; `git diff <tip before the fold> HEAD` must print nothing,
  so the gated tree is the one pushed. One that spans several issues' commits goes on top as its own
  commit, as `/sync-upstream` step 5 says.
- A sync can need `cargo fetch --locked` first: upstream moves dependency revisions, and the gate runs
  `--offline`.
- A landing restacks its worktree branch onto `master` whenever `master` moved, after a sync too
  (the skill's Landing on fork `main`); `scripts/land.sh` refuses a branch that holds a merge commit or
  does not descend from `master`, and prints the restack command.

# Install after merge

After every change lands on `master` (`scripts/land.sh`, `/sync-upstream`), build the RPM from the main
checkout without waiting to be asked. The build takes several minutes, so launch it detached and
wait with the watcher `arm-run` prints:

```sh
git -C /mnt/work/projects/cosmic-de/cosmic-files fetch upstream 'refs/tags/epoch-*:refs/tags/epoch-*'
arm-run -m 20G -l cosmic-files-rpm -C /mnt/work/projects/cosmic-de/cosmic-files -- /mnt/work/projects/cosmic-de/cosmic-files/packaging/build-rpm.sh
```

Installing needs root, so it is the user's step: report it as not live until they run
`sudo dnf5 install /mnt/work/projects/cosmic-de/cosmic-files/target/rpm/cosmic-files-local.rpm`,
then close and reopen Files. Details: [local build and install](docs/guides/local-build-and-install.md).
