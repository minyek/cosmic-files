# Delete to Trash and Undo (spec)

Fork issue minyek/cosmic-files#117 (replaces #89 and #90). Full path: it adds a field to `OperationSelection` (a public struct), changes the Undo message and the error path of a delete.

## Goal

1. Undo restores exactly the item this delete trashed, also when the same path was trashed again within the second or later (#89).
2. A delete that is cancelled, or ends with skipped items, offers Undo for the items it trashed (#90).

## Decisions

- **D1 (#89) Identity.** Before it trashes a path, the delete records the path's device and inode (`symlink_metadata`, without following a link). A trash on the same filesystem takes an item by rename, so the trashed file keeps its inode. The delete reports each trashed path with that identity in a new `OperationSelection.trashed: Vec<(PathBuf, Option<Identity>)>`. Undo restores, for each path reported with an identity, only the trash item of that original path whose stored copy (`trashed_path()`, `symlink_metadata`) has that identity; when none has it (the item has left the Trash, or its stored copy cannot be found) it restores nothing for that path and logs a warning. Only a path reported without an identity falls back to the newest item of the path, as now. GLib trashes a local file only by rename and fails rather than copy across filesystems (scratch probe by the spec review: (dev, ino) kept for a file, a folder, a link and a numbered `a.2.txt`; libgio carries "Unable to trash file %s across filesystem boundaries"), so this delete's own items keep their identity; `trashed_path()` through gvfs resolves the real file (`standard::target-uri`), whose identity equals gio's. The identity read is not race free: an item swapped in between the read and the trash, and an inode reused after this delete's item was purged, are narrow windows (inferred). On a filesystem that does not keep inode numbers across a rename (FUSE without `use_ino` once the kernel forgets the node, cifs with `noserverino`), Undo restores nothing for that item and logs the warning (inferred, live-only). Options: (a) identity (chosen: no extra scan of the Trash at delete time); (b) list the Trash before and after (a scan of the whole Trash per delete); (c) leave.
- **D2 (#90) What a delete reports.** `trashed` is filled as each item is trashed and carried by every ending: success (selection), `Skipped { selection }` (replacing `trashed_by_skipped_delete`'s subtraction of `paths`), and a cancel as `Cancelled { selection }`, which a move already uses; `handle_operation_errors` offers the Undo toast for a delete's cancel and skip endings. A delete fails part-way only by skipping: `run_item` asks about every item failure, the controller fails only in `end_with_skips` after the run or with a join failure (a panic, a bug), which keeps no list. AC2's "ended with skipped items" is the issue's "failed part-way". The user's Cancel and a window closed on a question (`cancel_unseen`) end it as cancelled. The Delete arm maps `Err(_) if controller.is_cancelled()` to `Cancelled { selection }` built from its own lists, as the move does; the run's selection copies the lists rather than taking them, so a cancel that lands after the run ended (during its last item, or after `end_with_skips` failed it) reports them too; `perform_items_with` stays unchanged for the other operations. `handle_operation_errors` puts the Undo of every delete ending `Cancelled { selection }` or `Skipped { selection, .. }` with a non-empty `trashed` into `undo_after_dialogs`, whether or not its controller is cancelled, and returns `held_undo_toasts()` after pushing any failed-operations dialog, so the toast shows once no dialog is left, as #79's does; `skipped_delete_toasts` is removed, each of its callers calling `held_undo_toasts()`. Options: (a) chosen; (b) a `trashed` field on `OperationError` itself (every constructor changes); (c) leave.
- **D3 Undo toast.** `Message::UndoTrash` carries the reported `(path, identity)` pairs instead of the operation's paths. `operation_toast` takes the delete's `trashed` pairs: its text is that of `Operation::Delete { paths: <the trashed paths> }`, so a cancelled or skipped delete counts only what went to the Trash, and its Undo carries the pairs; with `trashed` empty there is no toast. `undo_after_dialogs` holds the pairs; `trashed_by_skipped_delete` is removed; `without_permanent_deletes` stays for the history entry only. `Identity` becomes `pub` for the new field. The Undo match is a pure function over `(TrashItem, Option<Identity>)` candidates, the caller reading, inside the existing blocking scan, the identity of the stored copy of only the candidates of reported paths (`trash_candidates`, from the stored path the scan already resolved).
- **D4 Test seam.** The delete's loop becomes `trash_paths::<B: TrashExt>(paths, msg_tx, controller)`, as `purge_trash_items::<B>`, called with `Trash` by the Delete arm; the delete tests use a stand-in whose `trash` renames the path into a sibling and fails for a `broken-` name, answered Skip or Cancel through `perform_answering`.

## Acceptance criteria

1. Undo restores the item this delete trashed, not a newer or tied item of the same path, and nothing when that item has left the Trash (tests `undo_restores_the_item_with_the_recorded_identity`, `undo_restores_nothing_when_its_item_left_the_trash`, `undo_falls_back_to_the_newest_item_without_an_identity`, `undo_reads_the_identity_of_each_stored_copy`).
2. A delete cancelled part-way, or ended with skipped items, offers Undo for exactly the items it trashed, also when its controller is cancelled after it ended, and a delete that trashed nothing offers none (tests `a_cancelled_delete_reports_what_it_trashed`, `a_skipped_delete_reports_what_it_trashed`, `a_delete_cancelled_at_its_last_item_reports_what_it_trashed`, `a_cancelled_delete_offers_undo_for_what_it_trashed`, whose cases include a skipped delete cancelled after it ended, `a_skipped_delete_holds_undo_for_exactly_what_it_trashed`, `a_completed_delete_counts_only_what_it_trashed`, `a_delete_that_trashed_nothing_offers_no_undo`).
3. The standing safety invariant: Undo restores only items that this delete reported; with an identity it restores only an item whose stored copy has that identity (the narrow windows of D1 aside).

## Invariants

I1. `trashed` holds exactly the paths whose trash call returned success, each with the identity read just before it.
I2. A delete never reports a permanently deleted path as trashed.

## Writers

| Writer | Reads | Writes | Rule | Gap |
|---|---|---|---|---|
| The delete's attempt | the path's identity | the `trashed` list | one attempt at a time; copied, not taken, by the selection after the run and again by a cancel's mapping | none; a cancel during the last attempt is the interleaving test `a_delete_cancelled_at_its_last_item_reports_what_it_trashed` |
| The Trash, items of one original path | Undo's match | this delete (a rename that keeps (dev, ino)), this app's other deletes, restores, purges and Empty trash which run at once, and other programs | Undo's match, guarded by the recorded identity | an item swapped in between the identity read and the trash, and an inode reused by a later item after this delete's item was purged (inferred, narrow, not tested) |

The interleaving test is the Undo test with two items of one path tied on the deletion date.

## Live-only items

- Undo after two deletes of one path within one second, through gvfs on the desktop Trash: the identity that `trashed_path()` resolves equals the one recorded.
- Undo on a FUSE or cifs mount whose inode numbers may change across a rename (D1).

## Tests

As named under the acceptance criteria, plus the existing delete and Undo tests.

## Docs impact

README line under Bug fixes.
