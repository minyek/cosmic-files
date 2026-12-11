# copy-move-item-errors: Retry, Skip and Apply to all for items a copy or move cannot process

Issue: minyek/cosmic-files#63. Slug: copy-move-item-errors (ticketless; no Jira). Path: full (contract change: a new
`OperationErrorType` variant, a new `Context` callback, a new dialog page; more than 3 source files).

## Goal

A copy or move that meets an item it cannot process asks what to do (Retry, Skip, Cancel, with "Apply to all" for Skip)
and carries on with the remaining items. An operation that skipped items ends by listing them, and can copy just those
again. Replace conflicts already behave this way (`ReplaceResult`); this extends it to errors.

## Findings that shape the design (read in the code, not assumed)

- `recursive_copy_or_move` (`src/operation/recursive.rs`) ends the operation on any `op.run` error through
  `map_err(OperationError::from_err)?`. `Op::run` returns `Box<dyn Error>`; a cancel inside a copy
  (`OperationError::from_state(..).into()`) is wrapped again by `from_err`, so a cancel mid-file is reported as failed
  (the first point of issue #58). Telling a cancel from a failure is a precondition of any retry or skip.
- `Op::run` sets the item's shared cleanup cell (`skipped.cleanup`) on any error (`recursive.rs:429-432`). Today an
  error ends the operation, so this has no effect. A cross-device drag-and-drop move sets the same cell on purpose before
  its copy (`:465-468`).
- The source tree is walked completely before the first op runs. A `WalkDir` error, a failing `read_link` and an unknown
  file type (`//TODO: present dialog and allow continue`) each abort before anything is copied.
- `run_inner_copy` removes `to` after a failed copy (`:521-523`), so a failed or skipped copy leaves no partial file. It also
  removes a `to` the copy did not create: `create_new` fails with EEXIST on a dangling symlink or a symlink to a folder,
  which `is_file()` misses (probe: EEXIST, `isfile` False). With `gvfs`, the fallback removes `to` before its gio copy
  (`:721`). That defect exists today and is its own issue (see Not in this issue).
- Move cleanup ops (`Remove`, `Rmdir`) share the `Skip` cell of their own item only. A skipped file therefore leaves its
  parent directory's `Rmdir` to run and fail on a non-empty directory (probe: rmdir on a non-empty folder gives ENOTEMPTY).
  *Inferred* for the Replace-skip path until task 1 proves it.
- `copy_or_move` drops the `OpFlow::Cancelled` that `recursive_copy_or_move` returns (`mod.rs:277-281`), so Replace's
  Cancel ends as a success; the test at `mod.rs:2063-2069` expects `Ok`.
- Failed sync (`SyncError`) already lists the affected paths in its message, so it needs no change.
- `failed_operations` keeps `(Operation, Controller, String)` (`app.rs:958`, `:1774-1775`) and `failed_operation_text` has a
  `//TODO: nice description of error`; `retry_extract_with_password` is the one existing retry. An error result skips
  `rescan_operation_selection` (`app.rs:1749`).
- WalkDir lists a directory before the error from reading it (*inferred*; task 4's test pins it).

## Decisions

1. **Where errors are caught: per op inside the loop, via a new `Context::on_error` callback beside `on_replace`.**
   Options: (a) callback mirroring `on_replace` (chosen: same shape, same test technique, the loop owns the state);
   (b) return a stream of failures and decide afterwards (cannot retry in place; rejected). After `on_error` returns,
   the loop runs `self.controller.check()` before acting on the answer: a cancel made while the dialog was open wins over
   its Retry or Skip, and a pause holds them.
2. **Resolution type `ErrorResolution { Retry, Skip(bool), Cancel }`**, `Skip(true)` meaning every later failure of
   this operation is skipped without asking again. "Apply to all" never applies to Retry (it would loop). Scope is the
   operation, as `replace_result_opt` is for Replace. A setting that persists across operations is rejected: it would
   hide data loss by default; it can be added later. An item's cleanup is skipped only once the item is finally skipped:
   the `skipped.cleanup.set(true)` that `Op::run` does on any error moves into the error loop's Skip branch. A retried
   item that succeeds is then cleaned up like any other, and the cross-device copy, which sets the cell itself, is untouched.
3. **A failure is an `ItemFailure { path, to, message, removal }`.** `message` is the error chain's text. `removal`
   says the item reached its destination and only removing its source failed (a move's cleanup). Only the dialog's own
   text is localized.
4. **Cancel is told from failure by downcasting** the `Box<dyn Error>` to `OperationError` (and
   `GioCopyError::Controller`) and passing it through unchanged. Cancel from the item-error dialog, or closing the dialog,
   calls `self.controller.cancel()` and returns `Err(OperationError::from_state(ControllerState::Cancelled, &self.controller))`.
   Replace's Cancel returns `Ok(OpFlow::Cancelled)`. With no error skips `copy_or_move` ends it as completed, which Replace
   keeps under decision 9 (minyek/cosmic-files#65); once an item was skipped after an error it ends cancelled, since a list
   of the skipped items alone would hide the items the cancel left unrun. Point 1 of minyek/cosmic-files#58, with its first AC (both the compio
   and gio paths), moves into this issue as a related fix. #58 is edited to drop it and say so. The code commit carries only
   `Fork-issue: minyek/cosmic-files#63`.
5. **Walk phase becomes a work list of roots.** A walk error, a failing `read_link` and an unknown file type each offer
   Retry, Skip and Cancel. Retry walks that path again and yields only the entries the walk has not yielded yet. A walk
   error that names no path (reading a folder's entries failed part-way) is the folder being read. For an unknown type it reads the entry's type again: an entry the
   user has replaced by a file, folder or symlink is copied, and one still unsupported asks again.
6. **A skipped source keeps its folders in a move.** The walk and the loop record the `from` path of each skipped item (an
   error skip, a skipped unknown-type entry, or a Replace skip). A cleanup `Rmdir` whose `from` is a recorded path, or an
   ancestor of one, is skipped. So a skipped unreadable directory also drops its own `Mkdir` and `Rmdir` ops.
   6a. **Skipping a folder skips what is under it.** When a folder's `Mkdir` or walk entry is skipped, every later op whose
   `from` lies under it is skipped without asking and is not listed. The folder alone is listed, and Retry skipped copies
   it whole.
7. **Ending with skips.** The operation returns the new `OperationErrorType::Skipped` (the failures and the
   `OperationSelection` of what did copy), with the controller state Failed: the existing failed-operations dialog then
   shows it. The skipped ending runs `self.controller.check()` first: a cancelled operation ends cancelled, and Failed is
   never stored over Cancelled. Options: (a) that (chosen: no new controller state; the success path changes only in which favorites follow, decision 11);
   (b) a new "completed with errors" state and result type (touches the controller, progress text and every consumer;
   larger than the issue needs). `App::failed_operations` keeps the `OperationError` itself, not its text.
   `handle_operation_errors` runs for `Skipped` what a success runs: `rescan_operation_selection`, and for a move the
   favorites update of decision 11. A top-level item skipped by an error adds nothing to the
   selection. In a `FailedOperations` dialog listing several operations, Retry skipped shows when it has an operation to
   queue for any of them, as it has for each `Skipped` copy or move except a drag-and-drop move whose only skips are
   failed source removals (decision 8), and retries each one's list. The title, and the history entry, say items were skipped only for `Skipped` operations.
   Only error skips are listed: an operation whose only skips are Replace skips ends as today (decision 9).
8. **Retry skipped** in that dialog queues, for a copy, one `Copy` per destination folder of the skipped items. For a move
   without `cross_device_copy` it queues one `Move` of each top-level source path that holds a skipped item, onto the
   original destination: everything else already left the source, so this moves just the skipped items, asks again for any
   Replace-skipped item, and removes the kept folders. A drag-and-drop move (`cross_device_copy`) may have copied onto
   another device and kept every source, so it queues, as a copy does, one such `Move` per destination folder of the
   skipped items, leaving out failed source removals (`removal`): such an item already reached its destination, and onto
   another device it is a source folder the drag kept, which moving again would only copy again, asking to replace every
   file. On one device that leaves the source folders kept for the retried items in place, empty. A whole-operation retry of a
   copy is not offered: it would repeat every Replace prompt.
9. **Sync failures and Replace keep their behaviour.**
10. **The copy's progress interval stays in code** (`PROGRESS_INTERVAL`, 50 ms, upstream's literal made one constant): no
   user or operator tunes how often a copy reports progress and checks its controller, and a config key would be a
   contract change in an upstream-shaped file. Tests set it through the test-only `Context::progress_interval`.
11. **Favorites follow only the sources a move removed.** `OperationSelection::moved` holds each source the move was
   given that it renamed whole, or moved item by item and then removed (its cleanup op ran). A move's success and its
   `Skipped` ending both point the favorites under each at its destination, and leave every other favorite in place.
   Options: (a) that (chosen: one rule for every move, read from what happened); (b) the given paths minus those holding
   a skipped item, and none for a drag (round 3): a drag on one drive left a stale favorite for a source moved item by
   item, and a drag onto another drive that ended as a success after a Replace Skip moved the favorites of what it kept
   (round 4, F-a, F-b); (c) (b) plus a field of the sources the policy kept: two rules, and it keeps master's favorite
   move after a drag onto another drive that skips nothing. With (a) a success no longer re-points the favorite of a
   source it kept: a file the user chose not to replace, a folder kept for one, a source a drag copied onto another
   drive, or one a Replace Cancel left unrun. The favorites half of minyek/cosmic-files#66 lands here as a related fix,
   as point 1 of #58 did (decision 4); #66 is edited to say so. The code commit carries only
   `Fork-issue: minyek/cosmic-files#63`.

## Acceptance criteria

1. A copy or move over several files with one failing item copies every other item and offers Retry, Skip, Cancel.
2. Skip with Apply to all skips every later failure of that operation without asking again.
3. Retry runs the item again and succeeds once the cause is gone; in a move, the retried item's source is then removed.
4. A failing directory read, a failing symlink read and an unknown file type (socket, FIFO, device) in the source offer
   Retry, Skip and Cancel, and do not stop the operation before it starts.
5. A skipped file in a move, and the Replace dialog's Skip too, stays in its source, with every folder holding it.
6. A failed or skipped item leaves no partial destination file.
7. An operation that skipped items ends listing the skipped paths with their errors, offers Retry skipped, and
   is not reported as plain success. A drag-and-drop move's failed source removals are listed but not retried, so a drag
   that skipped nothing else offers no Retry skipped (minyek/cosmic-files#66 stops listing them).
8. Cancel, from the dialog or mid-file, ends the operation as cancelled, not failed.
9. A file copied onto an existing directory, and a directory onto an existing file, offer the choice.
10. The README describes the behaviour (no living doc covers file operations).

## Not in this issue

The user asked whether other operations need the same handling (they do: delete, permanently delete, delete from trash,
restore, extract and compress stop at the first failure; empty trash continues but names no item). Each becomes its own
issue that depends on this one and reuses `ErrorResolution`, the dialog and the skipped-list dialog: a shared helper
for them is extracted when the second user appears, not now. The failed-operation dialog's missing retry and its
untranslated titles for single-operation failures are a third issue. A copy onto an existing symlink at the destination removes it without asking: its own issue, minyek/cosmic-files#64. Replace's Cancel ending as a success is minyek/cosmic-files#65.

A drag-and-drop move onto another drive keeps every file it copies (`cross_device_copy`), so removing a source folder
that still holds one fails and asks, except a folder above one already skipped, which stays without asking; the user can
Skip all, and the operation ends listing the folders it asked about. The drag's symbolic links, and the folders they or
nothing else filled, are still removed once copied (minyek/cosmic-files#66). The folders it lists are failed source
removals, marked `removal`, and Retry skipped leaves them out (decision 8). Favorites follow only the sources the
drag removed (decision 11), so what it keeps keeps its favorites whether it ends as a success or listing skips. Keeping
the source folders without asking is minyek/cosmic-files#66.

## Invariants, Transitions, Writers

Invariant: a move removes a source only after its item reached the destination. A failed or skipped item's source stays,
and so does every folder holding it.

Transitions (controller state): Running to Cancelled, by the dialog's Cancel (task) or the progress panel (UI).
Running to Failed, by the skipped ending (task), only while still Running. Running to Paused and back, by the UI.

| State | Writer (thread) | When | Readers |
|---|---|---|---|
| `Context::policy` (`ErrorPolicy`: the skip-all choice, the skipped list with each item's `removal` mark, the skipped folders, the kept-sources set) | the operation task only | during the walk and the loop: an error Skip and a Replace Skip | the operation task: the walk, the loop's skipped-folder check and each cleanup op's kept check; once the operation ends, the UI reads the skipped list from `OperationErrorType::Skipped`: `retry_skipped` (Retry skipped, which leaves a drag's `removal` items out and hides its button when nothing is left) and the failed-operations dialog's list, title and history text |
| `OperationSelection::moved` (the sources a move was given that it removed) | the operation task only: `copy_or_move` (each source its quick rename moved whole) and `recursive_copy_or_move`'s loop (each top-level source whose cleanup op ran to its end) | while the move runs; returned once, in its `Ok` or in `OperationErrorType::Skipped` | the UI once the move ends: `handle_completed_operations` and `handle_operation_errors`, which point the favorites under each at its destination, for every move |
| Controller state | UI: `PendingCancel`, `PendingCancelAll` (`cancel()`), `PendingPause*` (`pause`/`unpause`, transitions only) | any time, including while an item-error dialog waits | task: `check()` at each walk entry and op, after each `on_error` answer, and at the ending |
| Controller state | task: `from_state` (mid-file cancel, passed through), the dialog's Cancel (`cancel()`), the skipped ending (Failed) | at the operation's end | UI: `handle_operation_errors` (`is_cancelled()`) |
| An item-error dialog's answer | UI: `ItemErrorResult`, or `DialogCancel` dropping the sender (= Cancel) | once per dialog | the task awaiting `rx.recv()` |

Interleaving test: `cancel_while_the_last_item_error_dialog_is_open_ends_cancelled`.

## Live-only items

How the dialog looks and focuses in the real window (button order, focus on Retry, long paths wrapping).

## Verification list

Tests drive `Context` directly with a fake `on_error` (a closure that records each question and answers it, as `answering` does), and use failures that
are deterministic as any user: a source removed by the `on_progress` hook after the walk (open fails), a file onto a
directory, a FIFO (unknown type). The unreadable-directory case needs `chmod 000`, which root bypasses, so that test
asserts its precondition (the open fails) and fails loudly otherwise. The symlink case puts the link in a folder with
mode 0o444: the walk lists it and `read_link` fails with EACCES (probe as uid 1001); Retry succeeds after the test
restores 0o755. The gate runs as a normal user.

| AC | Test |
|---|---|
| 1, 6 | `copy_continues_after_a_failed_item_and_leaves_no_partial_file` |
| 2 | `skip_all_asks_once_for_several_failures` |
| 3 | `retry_runs_the_failed_item_again`, `move_retry_removes_the_source` (red while `Op::run` sets the cell) |
| 4 | `unreadable_directory_offers_the_choice_before_any_copy`, `fifo_in_the_source_offers_the_choice_and_retry_reads_its_type_again`, `unreadable_symlink_retry_copies_it_once_readable`, `unreadable_symlink_skip_leaves_it_out`, `move_retry_of_an_unreadable_directory_moves_it`, `a_retry_yields_only_what_was_not_listed`, `a_pathless_error_names_the_folder_being_read` |
| 5 | `move_with_a_skipped_item_keeps_its_source_and_folder`, `move_with_a_replace_skip_keeps_its_source_and_folder` (red on master first), `move_with_a_fifo_keeps_its_folder`, `move_with_an_unreadable_directory_keeps_it` |
| 7 | `skipped_items_end_the_operation_with_their_list`; app: `retry_skipped_requeues_one_operation_per_destination`, `retry_skipped_of_a_cross_device_move_moves_only_the_skipped_items`, `retry_skipped_of_a_drag_leaves_out_the_sources_it_failed_to_remove`; `retry_skipped_of_a_move_leaves_no_source_folder` |
| 8 | `cancel_from_the_dialog_ends_cancelled` (runs `Operation::Copy::perform`, asserts `Err` and `controller.is_cancelled()`), `cancelled_errors_pass_through_on_both_copy_paths` (unit: a `Box<dyn Error>` holding `OperationError` or `GioCopyError::Controller` passes through as a cancel; any other error becomes an `ItemFailure`), `cancel_inside_a_file_copy_ends_cancelled_without_asking` (progress interval zero; cancels from the copy's own progress report; asserts no question, a cancelled ending, no copy of the cancelled file kept and the next item not copied), `replace_cancel_after_a_skipped_item_ends_cancelled`, `cancel_during_the_last_item_after_a_skip_ends_cancelled` |
| 8 (interleaving) | `cancel_while_the_last_item_error_dialog_is_open_ends_cancelled`: the fake `on_error` cancels the controller, then answers Skip (and in a second case Retry) for the last op. Expects `Err`, `controller.is_cancelled()`, no `Skipped`, and for Retry the op not run |
| 9 | `file_onto_directory_offers_the_choice`, `directory_onto_file_offers_the_choice`, `directory_onto_file_asks_once_for_its_subtree` |
| dialog | app: `item_error_dialog_routes_its_result_to_the_operation`, `closing_the_item_error_dialog_cancels` |
| 10 | review of the README lines |
| Invariant (drag onto another drive) | `cross_device_copy_keeps_its_source_files_and_lists_their_folders` |
| Favorites (decision 11) | `a_move_reports_as_moved_only_the_sources_it_removed`, `a_drag_that_skipped_an_item_reports_the_sources_it_removed`, `cross_device_copy_with_a_replace_skip_reports_no_source_as_moved`; app: `a_move_that_skipped_items_follows_only_the_favorites_that_left`, `a_drag_that_skipped_items_follows_only_the_favorites_it_removed`, `a_move_follows_only_the_favorites_of_the_sources_it_removed` |

Acceptance case run first, end to end: `Operation::Copy::perform` over a tree with one FIFO and one good file, a
message loop answering `ItemError` with `Skip(false)`, expecting the good file copied and `Skipped` listing the FIFO.

## Tasks

1. Test that a move with a Replace skip leaves its parent's `Rmdir` failing (red); then the kept-sources fix (decision 6).
2. `ErrorResolution`, `ItemFailure`, `OperationErrorType::Skipped`, `Context::on_error`, `OnError`.
3. The error loop around `op.run` with Retry, Skip, Skip-all, Cancel and the downcast (decisions 1, 2, 4); move the cleanup
   cell's `set(true)` from `Op::run` to the Skip branch.
4. The walk phase as a work list (decision 5). A walk retry walks the path again and yields only entries not yielded yet,
   because each of those is already an op; it maps `to` against the original root's `from_parent`/`to_parent` and adds nothing to `op_sel.ignored`.
5. `copy_or_move` wiring: `handle_item_error` sends `DialogPush(DialogPage::ItemError)`.
6. `DialogPage::ItemError`, its view, `Message::ItemErrorResult`, close-means-cancel, i18n strings.
7. The `Skipped` result in the failed-operations dialog and Retry skipped (decisions 7, 8), with the history type change.
8. README lines: under "New features and improvements, Usability" the new behaviour, and under "Bug fixes, Safe file
   operations" a copy or move cancelled mid-file is reported as cancelled, not failed, both linked to #63.

## Docs impact

`README.md`: the lines in task 8, landing in this branch.
`docs/`: no living doc covers file operations, so none becomes untrue; no new section is needed for this change.

## Record

Spec review round 1 (whole): S 3, A 6, D 6; every given fix applied as written. `USER DECISIONS: none`.

AC7 narrowed by the user on 2026-12-11, after round 3 of the final review: "Q1 Retry skipped after a drag onto another
drive: A · Leave out removal failures". A drag-and-drop move's failed source removals are listed but not retried
(decisions 3, 7 and 8).

Decision 11 added after round 4 of the final review (F-a, F-b; the favorites list's third fix-induced A, after round 2's
A-1 and round 3's F2), on advisor consult CONSULT-8a713a7a. No AC changes.
