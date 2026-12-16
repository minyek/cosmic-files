# Archive extract and compress edge cases (spec)

Fork issue minyek/cosmic-files#111 (replaces #106, #107, #108). Full path: it changes four source files
(`src/archive.rs`, `src/app.rs`, `src/operation/mod.rs`, `src/operation/controller.rs`) and the
`OperationErrorType::PasswordRequired` variant.

## Goal

Three defects left by the per-item archive errors of #69:

1. After a password-protected archive ends an extract, the password dialog retries the whole operation, so
   archives already extracted are extracted again as copies.
2. An archive whose file name is not valid UTF-8 is neither extracted nor reported.
3. A step failure overwrites a pause, and the reset of a failure checks and sets in two steps, so a pause or
   cancel that lands between them is lost.

## Decisions

- **D1 Password retry.** The extract runs its archives one at a time, each to its end before the next
  (`run_items_with`, `src/operation/mod.rs`), and a password stop ends it at the first archive that needs one
  (it returns before the skip list is taken), so no archive after it was touched and each one before it was
  extracted or skipped. `PasswordRequired { archive: PathBuf, skipped: Vec<ItemFailure> }` carries that archive and
  the items skipped before the stop (filled by the Extract arm from its shared policy). The password dialog retries
  `archive` and the archives after it in the original order; if `archive` is not among the operation's paths (a
  guard, not expected) it retries all of them. The failed-operations dialog lists the skipped items and its Retry
  extracts exactly them (`retry_operations`). The two retries never cover the same archive. Options: (a) carry
  the archive and the skips in the error (chosen: no hidden state; the history already holds the error); (b) record
  done archives in the operation (shared mutable state across operations); (c) leave as is.
- **D2 Non-UTF-8 name.** The archive's folder is named from `to_string_lossy` of its file name, so the archive is
  extracted (a folder name with replacement characters). Options: (a) lossy name (chosen: the archive's content is
  never lost; the name is only a label; `reserve_folder` claims the folder with `create_dir` and takes a numbered
  copy when taken, so two archives with equal lossy names, or an existing folder, never collide); (b) report as
  skipped (the user cannot extract it without renaming); (c) leave; (d) keep the original bytes by stripping the
  ASCII extension from the `OsStr` (unix only; more code for a label). That a non-UTF-8-named archive's type is
  recognised (by content or the extension fallback) is inferred, and the test checks it for zip and tar.gz.
- **D3 State.** A failed archive step never changes the controller's state: `archive::extract` builds the errors of
  a step with `OperationError::from_msg`, and `item_failure` no longer resets Failed to Running. So a pause or
  cancel pressed at any time during the step is kept, with no window, and the step's question waits at `run_item`'s
  check as before. An error that ends the operation fails the controller by `Controller::fail_unless_cancelled`,
  a compare-and-set loop from any state but Cancelled to Failed, used by `from_err`, `from_kind` and
  `from_state(Failed)` in place of their check-then-set or overwrite, so a cancel is never overwritten (an ended
  extract no longer shows the password dialog for a cancelled run) and an ended operation shows Failed. Options:
  (a) chosen; (b) `fail()` plus a `resume_after_failure`: a pause between them is ignored (a pause in Failed
  is ignored by design), and every other caller that ends the operation would leave a pause in place; (c) leave.
## Acceptance criteria

1. Retrying with a password extracts the archive that needed it and those after it, and does not extract an
   archive before it again; the archives and entries skipped before the stop are listed, and that list's Retry
   extracts exactly them (tests: `retry_extract_with_password`, `retry_failed` of a password error,
   `a_password_stop_carries_its_archive_and_the_earlier_skips`, `a_password_stop_lists_the_archives_skipped_before_it`).
2. An archive whose name is not valid UTF-8 is extracted into a new folder, with its content (zip and tar.gz;
   test `an_archive_with_a_non_utf8_name_is_extracted`).
3. A pause pressed while an archive step fails is kept, however late; a cancel is never turned into another state
   (tests: `a_failing_archive_step_keeps_a_pause`, `fail_unless_cancelled` tests, `from_err` tests).
4. The standing safety invariant holds: nothing is deleted or overwritten that the operation did not create (the
   extract tests' no-leftover-folder checks and the final review).

## Invariants

I1. A step of one archive that fails as an item (the user is asked about it) never changes the controller's state;
    only a stop (a cancel, or a missing or wrong password) changes it, as an error that ends the operation.
I2. A Cancelled state is never replaced by Failed or Running.
I3. A retry's archive list is a suffix of the failed operation's list, or all of it.
I4. An operation that ended with an error built by `from_err`, `from_kind`, `from_state(Failed)` or `end_with_skips` is
    Failed unless it was cancelled. An attempt that panics (`operation_error_from_join`) leaves the state as it was;
    nothing reads it once the operation has ended.

## Writers (controller state)

| Writer | Reads | Writes | Rule | Gap |
|---|---|---|---|---|
| UI pause | state | Running to Paused | compare and set | none |
| UI resume | state | Paused to Running | compare and set | none |
| UI cancel | none | Cancelled | overwrite | none |
| `from_err`, `from_kind`, `from_state(Failed)` | state | any but Cancelled to Failed | compare-and-set loop (new) | none |
| `end_with_skips` | state | Running to Failed | compare and set (`fail`) | none |
| Drop of the primary controller | state | not Failed to Cancelled | overwrite | none: the operation has ended |
| archive step failure | none | none | none | none |

## Transitions

| State | Event | Next |
|---|---|---|
| Running | an archive step fails | Running |
| Paused | an archive step fails | Paused |
| Cancelled | an archive step fails | Cancelled |
| Running or Paused | an error ends the operation | Failed |
| Cancelled | an error ends the operation | Cancelled |

## Tests

- `controller.rs`: `fail_unless_cancelled` moves Running and Paused to Failed and keeps Cancelled, and wakes a paused
  check (`failing_a_paused_operation_ends_a_wait_for_resume`).
- `operation/mod.rs`: `a_failing_archive_step_keeps_a_pause` (a paused controller stays Paused after
  `extract_archive` of a corrupt zip returns `StepError::Failed`); `from_err` and `from_kind` on a Cancelled
  controller keep it Cancelled; `a_password_stop_carries_its_archive_and_the_earlier_skips`;
  `an_archive_with_a_non_utf8_name_is_extracted` (unix, zip and tar.gz, content checked).
- `app.rs`: `retry_extract_with_password` retries the failing archive and those after it, all of them when the
  archive is not found; `retry_failed` of a password error retries exactly its skipped items; `skipped_items`
  and the dialog title for a password error with skips; `a_password_stop_lists_the_archives_skipped_before_it` (the
  password dialog, then the failed-operations dialog listing the skips).

## Follow-up (not this issue)

A compress whose source name is not valid UTF-8 fails the whole operation when it writes the zip instead of asking
about that source in its readable check: noted on the grouped archive issue.

## Docs impact

README line under Bug fixes. The #69 spec's follow-ups name these three; no other living doc describes them.
