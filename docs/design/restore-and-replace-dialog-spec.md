# Restore and Replace dialog follow-ups (spec)

Fork issue minyek/cosmic-files#113 (replaces #98 to #102). Full path (several decisions, a dialog contract, three items). Advisor spec review round 1: S 1, A 6, D 6, all applied below.

## Goal

1. A plain Restore of several items that share one original path restores every one, never loses one (#98).
2. A restore whose original folder no longer exists can be completed (#99).
3. The Replace dialog of a copy or move offers Keep both for a conflict with a file or link (#100).
4. #101 (two restores at once) and #102 (a bind mount) are documented as known limits, not fixed (#113's own option: "may be closed as documented limits instead of fixed"; the user's answer to Q13 in the decision panel, 2026-12-15: "A · Merge into the groups proposed", whose proposal said the two rare cases become documented known limits).

## Decisions

- **D1 (#98) Items sharing a path.** A restore takes its items in the order of their original paths, and within one path the most recently deleted first, so a folder is restored before what was once inside it and the newest copy keeps the original name (the one Undo restores through `newest_trashed`). When the holder of an item's original path is an item this restore put back (the path is in `placed`, or the holder's identity is in `placed_on_disk.items`), the item is restored beside it by Keep both, without a question, whatever Apply to all holds and also when the trashed copy cannot be found (the name is then numbered by the holder's type). A holder inside or around a placed item is still asked about, as since #78. Undo is unchanged: it restores one item per path, so it never meets this case; the closing comment says the AC (a plain Restore) is met. Options: (a) automatic Keep both (chosen: nothing is lost, no question that can only be answered by losing a copy); (b) hide Replace in the dialog (a new dialog field; the user must still choose); (c) leave: Replace loses the first copy by the user's choice. Skip for all and Replace for all: the copies of a shared path were not counted in "Apply to all (N)", and Keep both loses nothing, so it applies whatever the user chose.
- **D2 (#99) Missing folder.** The missing folders above the original path are made before the restore, only when the nearest existing folder above the original path is on the same device (st_dev) as the item's trashed copy (`trashed_path()`): a trash holds the items of its own filesystem (inferred: GLib trashes a file from another device into that device's `.Trash-$uid`; other tools can copy it into the home trash), so a different device, or no trashed copy found, means the original filesystem is not mounted there now and no folder is made (the restore fails as before); this keeps a restore from filling the folder underneath an unmounted mount point. The folders are made one at a time from the nearest existing folder down, each with `create_dir`, each one made recorded with its device and inode; one that exists when its turn comes is used and not recorded. On failure the recorded folders are removed deepest first with `remove_dir`, each only while its identity matches the record and while it is empty, stopping at the first not removed. This runs in `restore_replacing`'s blocking task before `B::restore_to`, so a Retry makes them again. Options: (a) recreate (chosen: the item returns to its own path; inferred, not checked: Nautilus also remakes missing folders); (b) ask to restore elsewhere (a new dialog and a path picker); (c) leave.
- **D3 (#100) Keep both in copy and move.** Today copy and move never offer Keep both: `copy_or_move` asks with `multiple: true, keep_both: false`; the single-conflict layout is reached only by a one-item restore. The dialog offers Keep both for a conflict with a file or link, not for a folder: `keep_both` is `!matches!(op.kind, OpKind::Mkdir)` in the `on_replace` of `copy_or_move`, through a helper in `recursive.rs`. A folder whose destination name is a symlink keeps Replace, Skip and Cancel, since every op under it is planned with a destination under the old name before any op runs, so a folder renamed by Keep both would be filled through the link. Keep both applies to the one conflict, because `ReplaceResult::KeepBoth` has no "all" form; while Apply to all is ticked, Keep both is disabled (no press) in the copy, move and restore dialogs. Options: (a) chosen; (b) Keep both for all (a new `KeepBoth(bool)` answer through three operations and the dialog).
- **D4 (#101, #102) Known limits.** Not fixed. A new README `### Known limits` section lists both cases, each linked to #113; at closing both checklist items are ticked as documented limits and the closing comment names the section.

## Acceptance criteria

1. Restoring several trashed items with one original path restores all of them, the newest at the path and the older ones beside it, asking nothing for them, Skip for all and Replace for all included (tests `items_sharing_an_original_path_are_all_restored`, `a_folder_is_restored_before_what_was_inside_it`, `skip_for_all_still_puts_a_later_copy_of_a_path_beside_the_first`, `replace_for_all_never_removes_an_item_the_restore_put_back`).
2. A restore whose folder is missing makes the folders and restores when the nearest existing folder is on the trashed copy's device, and makes none otherwise; a failed restore removes only the folders it made while they are empty (tests `a_restore_makes_the_missing_folders`, `a_failed_restore_removes_the_folders_it_made`, `a_failed_restore_keeps_a_made_folder_that_another_program_filled`, `folders_are_made_only_on_the_trashed_copys_device`, `a_made_folder_replaced_meanwhile_is_kept`, `folders_made_before_one_that_cannot_be_made_are_removed`).
3. A copy or move offers Keep both for a conflict with a file or link and a Keep both answer puts the item beside the holder; a folder conflict does not offer it (tests `keep_both_is_not_offered_for_a_folder_conflict`, `a_move_with_several_conflicts_keeps_both`, `a_copy_keeps_both_for_a_file_and_a_link`, `a_move_that_keeps_both_selects_only_what_it_moved`); a favorite of the item follows it to its new name (tests `a_move_reports_a_kept_both_item_in_a_folder_by_its_new_name`, `a_move_kept_both_then_skipped_reports_nothing_moved`, `a_move_follows_the_favorite_of_an_item_kept_both_to_its_new_name`); Keep both is disabled while Apply to all is ticked.
4. The standing safety invariant: nothing is removed that the operation did not replace by the user's answer; the folders removed after a failed restore are only the ones it made, empty and of the recorded identity.
5. The README's Known limits section names both cases (review).

## Invariants

I1. A placed item is never removed by a Replace for all.
I2. A restore removes a folder only if it made it, it is empty and its identity matches the record.
I3. A folder conflict in a copy or move is never answered by renaming the folder.

## Writers

| Writer | Reads | Writes | Rule | Gap |
|---|---|---|---|---|
| Made folders (D2) | the filesystem | makes them; removes them on failure | `create_dir`; `remove_dir` refuses a folder that is not empty, guarded by the recorded identity | another program can add entries: the cleanup stops at the first folder not removed |
| `placed`, `placed_on_disk`, `apply_to_all` | this restore | this restore | single owner | none |
| `OperationSelection.kept_both` (D3) | the name Keep both gave each source of a move (`Context.kept_both`) | `recursive_copy_or_move`, once the item's cleanup has run; read once by `follow_moved_favorites` after a success, a cancel or skips | single owner: the move's task, returned once | none |

## Tests

As named under the acceptance criteria, plus the existing restore and copy tests.

## Live-only items

- Keep both cannot be pressed in the copy, move and restore Replace dialogs while Apply to all is ticked, and can be once it is unticked (AC3; the dialog view has no test seam).

## Docs impact

README lines under Bug fixes and a new Known limits section.
