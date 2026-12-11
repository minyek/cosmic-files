# copy-move-item-errors implementation plan

Issue: minyek/cosmic-files#63. Spec: docs/archive/copy-move-item-errors/copy-move-item-errors-spec.md (decisions and AC numbers refer to it).
Worktree: .worktrees/copy-move-item-errors. Gate: the three-feature cargo test matrix through `arm-run` (CLAUDE.md, Gate).

## Module map

| Module | Responsibility | Size |
|---|---|---|
| `src/operation/item_error.rs` (new) | `ErrorResolution`, `ItemFailure`, `ErrorPolicy` (skip-all flag, skipped list, kept-sources set with the ancestor test), `classify` (cancel passthrough by downcast) | about 150 lines |
| `src/operation/walk.rs` (new) | The source walk as a work list: yields ops and walk failures, supports a retry of one path | about 200 lines |
| `src/operation/recursive.rs` | Already about 914 lines. Grows by the error loop only (about 60 lines); the walk moves out to `walk.rs`, so the file ends smaller | about 850 lines |
| `src/operation/mod.rs` | Already past 2000 lines (mostly tests). Grows by `handle_item_error`, `Skipped`, tests | about +120 lines |
| `src/app.rs` | Already huge; grows by one `DialogPage` variant, its view, one message, the `Skipped` branch. Splitting it is out of scope and upstream's | about +150 lines |

## Tasks

Independent groups: {1} then {2}; {3, 4} depend on 2 and touch disjoint files except `recursive.rs`, so they run serially. {6} depends on 2 only and touches `app.rs`, `i18n/`.

1. **Move-skip test (red) and kept-sources fix.** Touch: `recursive.rs`, `item_error.rs` (the kept-sources set), `mod.rs` tests. Test first: `move_with_a_replace_skip_keeps_its_source_and_folder` fails on master (the regression only it catches: a Replace skip in a move makes the parent's `Rmdir` fail). Then implement decision 6. Depends on: none.
2. **Types and callback.** Touch: `item_error.rs`, `mod.rs` (`OperationErrorType::Skipped`, its Display), `recursive.rs` (`Context::on_error`, `OnError`). Test first: `cancelled_errors_pass_through_on_both_copy_paths` (unit, red: no `classify`). Depends on: 1.
3. **The error loop.** Touch: `recursive.rs`. Tests first, all red: `copy_continues_after_a_failed_item_and_leaves_no_partial_file`, `retry_runs_the_failed_item_again`, `move_retry_removes_the_source`, `skip_all_asks_once_for_several_failures`, `file_onto_directory_offers_the_choice`, `directory_onto_file_offers_the_choice`, `directory_onto_file_asks_once_for_its_subtree`, `cancel_while_the_last_item_error_dialog_is_open_ends_cancelled`, `cancel_inside_a_file_copy_ends_cancelled_without_asking`. Implements decisions 1, 2, 4, 6a and moves the cleanup-cell set from `Op::run` to the Skip branch. Depends on: 2.
4. **The walk work list.** Touch: `walk.rs`, `recursive.rs`. Tests first, red: `unreadable_directory_offers_the_choice_before_any_copy`, `fifo_in_the_source_offers_the_choice_and_retry_reads_its_type_again`, `unreadable_symlink_retry_copies_it_once_readable`, `unreadable_symlink_skip_leaves_it_out`, `move_with_a_fifo_keeps_its_folder`, `move_with_an_unreadable_directory_keeps_it`. Depends on: 3.
5. **Wiring and the first end-to-end case.** Touch: `mod.rs` (`handle_item_error`, `Skipped` ending with the controller check, tests), `app.rs` (a stub `DialogPage::ItemError` variant that compiles). Test first: the acceptance case (`Operation::Copy::perform` over a tree with a FIFO and a good file, message loop answering `ItemError` with `Skip(false)`), `cancel_from_the_dialog_ends_cancelled`, `skipped_items_end_the_operation_with_their_list`. Depends on: 4.
6. **The dialog.** Touch: `app.rs`, `i18n/en/cosmic_files.ftl`. Tests first: `item_error_dialog_routes_its_result_to_the_operation`, `closing_the_item_error_dialog_cancels`. Implements the view, `Message::ItemErrorResult`, close-means-cancel. Depends on: 5.
7. **Skipped in the history and Retry skipped.** Touch: `app.rs` (history type keeps `OperationError`, `handle_operation_errors` for `Skipped`, the dialog button), `mod.rs` if needed. Tests first: `retry_skipped_requeues_one_operation_per_destination`, `retry_skipped_of_a_move_leaves_no_source_folder`. Depends on: 6.
8. **Documentation.** Touch: `README.md`. Adds the two lines of spec task 8, linked to #63. Depends on: 7.
9. **End to end last.** Re-run the task 5 acceptance case and the full three-feature gate on the finished branch; run the real app against a folder with an unreadable file (live-only items: dialog look and focus). Depends on: 8.

## Coverage check

AC1,6: 3. AC2: 3. AC3: 3. AC4: 4. AC5: 1, 4. AC7: 5, 7. AC8: 2, 3, 5. AC9: 3. AC10: 8. The interleaving test is in task 3. No task depends on a later one.
