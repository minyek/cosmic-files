# item-errors-for-delete-and-restore: Retry, Skip and Apply to all for delete, permanently delete, delete from trash and restore

Issue: minyek/cosmic-files#68. Slug: item-errors-for-delete-and-restore. Path: full (a new public type, more than 3
source files).

## Goal

Delete, permanently delete, delete from trash and restore ask Retry, Skip or Cancel (with Apply to all for Skip) at a
failing item, carry on with the rest, and end by listing what they skipped, with a button that runs just those again.
Copy and move already do this (minyek/cosmic-files#63); this is the second user of that handling, so its shared part
is extracted here.

## Findings that shape the design

- Each of the four operations loops over its items inside `Operation::perform` (`src/operation/mod.rs`) and ends the
  operation at the first failing item with `OperationError::from_err`. Delete and Restore loop on the runtime thread
  with `spawn_blocking` per item, DeleteTrash inside one `spawn_blocking`, PermanentlyDelete with
  `tokio::task::spawn_blocking` per item (a Tokio context only the app's compio thread enters).
- `perform`'s future must be `Send` (`compio_tx` carries `Pin<Box<dyn Future + Send>>`); `OnError` and its future are
  not. `copy_or_move` gets around this with `compio::runtime::spawn`.
- DeleteTrash's outer `map_err(OperationError::from_err)` turns a cancel inside its loop into Failed
  (`from_err` sets Failed unconditionally); Empty trash has the same re-wrap.
- `Context::answer` (`recursive.rs`) asks, then checks the controller, then applies the answer. It is the part to share.
- The dialog title is `item-error-title = Can't copy or move "{$filename}"`.
- `retry_operations` (`item_error.rs`) builds the retry of a Copy or Move and returns nothing for any other operation.
- `TrashItem` has no unique name: on gvfs its `name` is the original file name, its `file` is private, and the
  fallback backend has no unique field. It is `Clone + Eq` and already crosses to the UI in `Message::UndoTrashStart`.
- `Trash::trash`, `purge` and `restore` return `Result<(), String>` and need a real trash, so tests reach them only
  through a failing call: `Trash::trash` of a missing path fails (`delete_surfaces_error_when_trash_fails`), and a
  `TrashItem::for_test` entry whose file does not exist fails to purge and to restore.
- Restore pushes an item's original path to its selection before the attempt.

## Decisions

1. **Two shared functions in `item_error.rs`.** `answer_item_error(controller, policy, on_error, failure) ->
   Result<Answer, OperationError>` asks unless Skip with Apply to all was chosen, checks the controller after the answer,
   records skip-all and turns Cancel into the cancelled ending; `Context::answer` calls it and copy keeps its own
   `skip_tree` and `removal` handling. `run_item(controller, policy, on_error, action, path, attempt)` runs `attempt`
   until it succeeds, is skipped or the operation ends: it checks the controller before each attempt, classifies a
   failure, checks the controller again before it asks (a cancel made during a long failing attempt ends the operation
   without a question, and a pause holds the question until resume), calls `answer_item_error`, and on Skip calls
   `policy.skip`. `Answer` and `OnError` move to `item_error.rs`. Options: (a) shared free functions (chosen: no change
   to `Context`'s state, one place for skip-all and cancel); (b) a struct that owns the policy and callback and `Context`
   embeds (rejected: touches every use of `policy` in the copy for no new behaviour).
2. **The four operations use `run_item` per item and end the way copy and move do**: nothing skipped is a success;
   skipped items end the operation as `OperationErrorType::Skipped` (the existing `end_with_skips`, which checks the
   controller so a cancel is never reported as a failure) listing each path and error. Restore's selection lists only
   the items it restored: the original path is pushed after `run_item` succeeds.
3. **`ItemFailure` gains `action: ItemAction`** (`CopyMove`, `Delete`, `PermanentlyDelete`, `DeleteFromTrash(TrashItem)`,
   `Restore(TrashItem)`); `ItemFailure::new` keeps meaning copy or move, and `run_item` sets the action with
   `ItemFailure { action, ..classify(err, path, path)? }`. For the four new actions `path` is the item's path (a trash
   item's original path) and `to` equals `path`; only copy and move read `to`. The dialog title is chosen from the action,
   with a localized title per action keeping `{$filename}`; the body is unchanged.
4. **Retry skipped for the four operations.** Delete and PermanentlyDelete retry the skipped paths, in the order they
   failed. DeleteTrash and Restore retry the `TrashItem`s their failures carry, in that order: two trash items can share
   an original path and a name, so only the item itself tells them apart. Retry skipped runs without the confirmation
   dialog: the user chose it in the list of skipped items. Empty trash (minyek/cosmic-files#70) builds its retry the
   same way.
5. **Cancel and pause** work as they do for copy: the check before each attempt, after a failed attempt and after each
   answer. DeleteTrash's restructure (decision 7) drops the outer `from_err` re-wrap, so a cancel inside its loop ends
   cancelled, not failed.
6. **Progress and notification text are unchanged**; progress is `i/total` before each item, also after a skip.
7. **Where the four loops run.** Each of the four arms runs its loop in a `compio::runtime::spawn` task on the runtime
   thread, as `copy_or_move` does, builds its `OnError` there from `msg_tx` with `handle_item_error`, and runs each
   attempt as `compio::runtime::spawn_blocking(move || ...)` awaited inside `run_item`: `Trash::trash(path)`,
   PermanentlyDelete's remove (moved off `tokio::task::spawn_blocking`), `Trash::purge(item.clone())` and
   `Trash::restore(item.clone())`. DeleteTrash leaves its single `spawn_blocking` and `block_on` checks, so a pause or an
   open dialog holds no blocking thread. A `JoinError` ends the operation (`operation_error_from_join`, passed through by
   `classify`). One helper in `mod.rs` holds the loop for the four (progress, `run_item`, the `end_with_skips` ending).
   Options: (a) this (chosen); (b) keep DeleteTrash in one `spawn_blocking` and `block_on(run_item)` (rejected: holds a
   blocking thread while asked or paused, keeps the re-wrap).
8. **Doc comments** that say "copy or move" for an item (`ErrorResolution`, `ItemFailure`, `ErrorPolicy`,
   `OperationErrorType::Skipped`) say "an operation's item".

## Writers

| State | Writer | When | Readers |
|---|---|---|---|
| The operation's `ErrorPolicy` (skip-all choice, skipped list) | the operation task only | after a failed attempt: Skip, Skip with Apply to all | the task (`answer_item_error`); after the end the UI through `OperationErrorType::Skipped`: `retry_skipped`, the failed-operations dialog |
| Controller state | UI: `PendingCancel`, `PendingCancelAll`, `PendingPause*` | any time, also during a blocking attempt and while a dialog waits | the task: `check()` before each attempt, after a failed attempt, after each answer, in `end_with_skips` |
| Controller state | the task: the dialog's Cancel (`cancel()`), `end_with_skips` (`fail()`, Running only) | at the end | the UI: `handle_operation_errors` (`is_cancelled()`) |
| An item-error dialog's answer | UI: `ItemErrorResult`, or the dialog closed (drops its sender, which is Cancel) | once per dialog | the task in `handle_item_error` |

Interleaving tests: a cancel made while asked beats a Skip and a Retry answer; a pause made while asked holds the
answer until resume; a cancel made during a failing attempt ends cancelled with no question; a cancel made before an
attempt runs no attempt; a pause holds the next attempt until resume.

## Not in this issue

- The issue's last two acceptance clauses are two issues that build on this one, both fixed in this run: a delete to
  Trash that the Trash cannot take offers Delete permanently (minyek/cosmic-files#77), and restore onto an existing path
  offers Replace, Keep both and Skip (minyek/cosmic-files#78). #68's body points to them.
- Empty trash (minyek/cosmic-files#70) reuses `run_item`; extract and compress (#69) reuse `answer_item_error`, and
  `run_item` where their loop is async; the single-operation failed dialog (#71) is its own issue.
- A Delete that ends with skipped items offers no Undo for what it trashed, as a failed Delete does today, and Undo
  matches trash items by original path: minyek/cosmic-files#79.

## Acceptance criteria

1. Each operation asks Retry, Skip or Cancel at a failing item and carries on with the others.
2. Skip with Apply to all skips every later failure of that operation without asking again.
3. Retry runs the failed item again and succeeds once its cause is gone.
4. An operation that skipped items ends listing each skipped path with its error and offers Retry skipped, which runs
   only those items; it is not reported as a plain success.
5. Cancel ends the operation as cancelled, not failed, also when it arrives while the dialog is open or during a failing
   attempt.
6. The dialog title names the action.
7. The README describes the behaviour.

## Verification

| Clause | Test |
|---|---|
| 1 | `run_item` unit tests with a scripted `OnError`; Delete of two missing paths, DeleteTrash and Restore of two `TrashItem::for_test` entries with missing files, and PermanentlyDelete over a good file and two bad paths, each answered Skip, end listing the failures; `delete_surfaces_error_when_trash_fails` and `a_resumed_delete_carries_on` answer Skip and assert the Skipped ending |
| 2 | Skip-all asks once |
| 3 | `run_item` retry succeeds on the second attempt; a PermanentlyDelete whose answer hook creates the missing file before answering Retry succeeds (`retry_deletes_the_item_once_its_cause_is_gone`). DeleteTrash, Restore and Delete retry through the same `run_items` and `run_item` path, so these two tests cover them (Delete's Retry stays at `run_item` level, since a succeeding `Trash::trash` writes to the user's Trash) |
| 4 | `retry_operations` for the four operations; two trash items sharing an original path, one skipped, retry only that item; under `gvfs`, a Restore with one skipped item selects only the restored one (`a_restore_that_skipped_an_item_selects_only_what_it_restored`) |
| 5 | a cancel answer ends cancelled and not failed; a cancel made before an attempt runs no attempt and a pause holds the next attempt until resume; a cancel made while asked beats a Skip and a Retry answer; a cancel made during a failing attempt ends cancelled with no question; a DeleteTrash cancelled from the dialog asserts `controller.is_cancelled()`; a pause made while asked holds the answer until resume |
| 6 | the title function per action |
| 7 | review: a README line under New features and improvements linked to #68 |
