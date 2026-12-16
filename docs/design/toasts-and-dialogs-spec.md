# Toasts and dialogs (spec)

Fork issue minyek/cosmic-files#114 (replaces #91, #92, #95). Full path: it replaces a field and a method of `App`, changes the behaviour of `DialogPages::update_front` and of the file chooser's update, and covers three items.

## Goal

1. A toast of a finished operation is shown for its full time: held while anything hides toasts, pushed once nothing does (#91, #92).
2. A dialog update that a closed dialog sent never replaces the dialog now in front (#95), in the app and in the file chooser.

## Facts

- libcosmic draws toasts only through the toaster overlay, and `App::dialog` shows only the dialog or the gallery while one is open, so a toast pushed then is never seen (libcosmic `toaster/mod.rs` `Duration::duration`, `Toasts::push`; `app/mod.rs` 885–892; `popover.rs` 241–285); a toast lasts 5 seconds, and its timer runs from the push. Only the main view draws `dialog()`; in `Mode::Desktop` a dialog has its own window (`WindowKind::Dialogs`) and each desktop window draws its toaster with no dialog.
- `Toasts::push` gives no id back, so a shown toast cannot be taken out by id; `Toasts` is rebuilt (`Toasts::new`) to drop the shown ones. A rebuilt `Toasts` hands out the same keys again (a fresh `SlotMap` gives its first toast `1v1`; the spec review's probe). So each push maps its timer's close to `ToastTimedOut(generation, id)`, every rebuild raises `App::toast_generation`, and a timer of an older generation is ignored.
- The gallery hides toasts as a dialog does (`App::dialog` returns it first).

## Decisions

- **D1 Hidden.** `App::toasts_hidden()` is true in `Mode::App` when a dialog page is queued or the active tab's gallery is open, and false in `Mode::Desktop`, where a dialog has its own window and the desktop windows draw their toasters. One predicate, used by every toast path.
- **D2 Held list.** `undo_after_dialogs` is replaced by `held_toasts: Vec<ToastRecord>`, each a sequence number and a `HeldToast`: `Text(String)`, the toast text of a finished operation that has one, or `Undo(Vec<(PathBuf, Option<Identity>)>)`, a delete's Undo with what it trashed. `App::show_toast(toast)` only appends it to `held_toasts`; `toast_step` (D3) pushes the held ones once nothing hides toasts. Every operation toast (the former `operation_toast` and `undo_toast` callers) goes through `show_toast`.
- **D3 Where release runs.** The `Application::update` body becomes `App::handle_message`; `update` calls it and then `App::toast_step(Instant::now())`, and `on_escape` ends with `toast_step` too (libcosmic calls it outside `update`). `toast_step` reads only state, so the nested `self.update(..)` calls run it harmlessly and the outermost call's run decides. When toasts are hidden it takes out the shown toasts within their time (D4); otherwise it pushes the held ones in order. `show_toast` only appends to `held_toasts`, so a toast raised in the same message as a dialog (`PendingResults`: completed before errors) waits for it. The explicit `held_undo_toasts` calls are removed. Options: (a) release after every message (chosen: one place, cheap: two checks); (b) keep the explicit calls per close path and add the gallery ones (the mistake class that #92 reports: a new path forgets); (c) leave.
- **D4 A shown toast that a later dialog hides.** `App::shown_toasts` records each toast pushed (time, sequence number, toast), keeps the last 5 (libcosmic's limit) and none older than `TOAST_TIME` (5 s, also each toast's `.duration`, so one value; `toast_step(now)` takes the time, no test sleeps). When `toast_step` finds toasts hidden and `shown_toasts` holds a toast within its time, those toasts are taken out (`Toasts` rebuilt, new generation) and held again, to be pushed in full once nothing hides them. The Undo action carries the generation and the sequence number: `UndoTrash` removes its toast only in the current generation and drops that record from `shown_toasts` and `held_toasts`, so an undone delete is never offered again. A toast closed by its close button names no record and can come back if a dialog hides it within its time: a known limit. Options: (a) chosen; (b) push a copy on close and let the original run out (a duplicate for the rest of its time); (c) leave (#92's second case).
- **D5 Dialog updates.** `DialogPage::is_updated_by(&self, update: &DialogPage) -> bool`: the same kind and, where a kind has several queued at once, the same key (Compress: paths and destination; ExtractPassword: id; NetworkAuth: mounter key and uri, and the same `auth_tx` channel; NewItem: parent and dir; OpenWith: path; ChangeSidebarLabel: entity; RenameItem: from; Replace and ItemError: the same answer channel (`tx.same_channel`); the others, MountError and NetworkError among them, which no update is sent for: the kind). `DialogPages::update_front` replaces the front page only when it `is_updated_by` the update and returns whether it did; a rejected update changes nothing, and `DialogUpdateComplete` sends `DialogComplete` only when the update applied. The file chooser's `DialogUpdate` does the same with its own two kinds (NewFolder: parent; Replace: request id; minyek/cosmic-files#121 replaced both keys by the serial number each page gets when it is queued, which two New folder dialogs of one folder do not share). Options: (a) kind and key (chosen: also covers several Rename dialogs queued by one Rename); (b) kind only (misses the Rename queue); (c) a generation number on every page (larger change).

## Acceptance criteria

1. A toast for an operation that finishes while a dialog is open or the gallery is open is not pushed then, and is pushed once neither is, also when the gallery is closed by Escape or a key and the dialog by any answer (tests `a_toast_finished_under_a_dialog_is_shown_when_it_closes`, `a_toast_finished_under_the_gallery_is_shown_when_it_closes`, the existing Undo-held tests).
1b. In desktop mode a toast is pushed at once while a dialog is open, and a dialog does not take a shown toast out (`a_desktop_toast_is_not_held_by_a_dialog`); a toast and a dialog raised in one message (a finished copy and a password question): the toast waits for the dialog (`a_toast_and_a_dialog_raised_in_one_message_wait_for_the_dialog`).
2. A toast that a dialog or the gallery hides within its time is held again and shown in full when nothing hides it (test `a_shown_toast_that_a_dialog_hides_is_shown_again`); one older than its time is not shown again (`an_expired_toast_is_not_shown_again`); the first push's timer does not close the toast shown again (`a_stale_toast_timer_leaves_the_toast_shown_again`); an undone toast is not shown again (`an_undone_toast_is_not_shown_again`).
3. An update from a dialog that has closed leaves the dialog now in front unchanged, in the app and in the file chooser; an update from the front dialog still replaces it; of several queued Rename dialogs only the front one's own update applies (tests `an_update_from_a_closed_dialog_leaves_the_front_dialog`, `an_update_from_the_front_dialog_replaces_it`, `an_update_for_another_rename_dialog_is_ignored`, and the file chooser's `a_chooser_update_from_a_closed_dialog_leaves_the_front_dialog`).
   A rejected update followed by a complete leaves the front dialog alone (`a_rejected_update_and_complete_leaves_the_front_dialog`).
4. The standing safety invariant: no toast and no queued dialog (a failed-operations dialog, a Replace or item-error question) is lost to this mechanism (verified by the tests of criteria 1–3 and the final review).

## Invariants

I1. A toast is pushed to `Toasts` only while nothing hides toasts.
I2. Each time a toast is held it is pushed exactly once, when nothing hides toasts; no held toast is dropped, and a toast whose Undo was used is never held or pushed again.
I3. `update_front` changes the front page only to a page that updates it.

## Transitions (held toasts)

| State | Event | Guard | Next | Effect |
|---|---|---|---|---|
| shown, within time | a message ends | hidden | held | Toasts rebuilt (new generation), the toast kept for later |
| held | a message ends | hidden | held | none |
| shown, older | a dialog opens | | gone | nothing |
| new | an operation finishes | hidden | held | none |
| new | an operation finishes | not hidden | shown | pushed, recorded with its time |
| held | a message ends | not hidden | shown | pushed, recorded |

## Writers

| Writer | Reads | Writes | Rule | Gap |
|---|---|---|---|---|
| `handle_operation_errors`, `handle_completed_operations` | hidden | held_toasts or Toasts | through `show_toast` | none (one thread, one message at a time) |
| `toast_step` (end of every `update`, nested ones included, and of `on_escape`) | hidden, shown_toasts | Toasts (rebuild), held_toasts, shown_toasts | idempotent | the timers of rebuilt toasts fire later with keys the rebuilt `Toasts` reuses: a `ToastTimedOut` of an older generation is ignored |
| `UndoTrash` and the close messages | generation, sequence, id | Toasts, shown_toasts, held_toasts | removes in the current generation, drops the record | a close click handled after a rebuild in the same batch removes nothing |

## Live-only items

- A toast pushed after a dialog closed is drawn by libcosmic for its full time; a dialog raised 2 seconds after a toast takes it away and it comes back in full after.
- The file chooser's Enter then a key in one batch of events leaves the dialog behind unchanged.
- A toast closed with its close button, then a dialog within its time, comes back (known limit).
- Releasing more than 5 held toasts at once leaves libcosmic's last 5, as when six operations end within 5 s with no dialog.

## Out of scope

- A stale `DialogComplete`, `DialogCancel` or answer from a closed dialog acting on the dialog behind it: minyek/cosmic-files#120, and in the file chooser minyek/cosmic-files#121.

## Tests

As named under the acceptance criteria, plus the existing toast, Undo and dialog tests, and: `an_update_from_another_operations_question_is_ignored` (criterion 4: the Replace and item-error answer channels), `a_toast_taken_back_comes_before_the_ones_held_after_it` (D3's order), `an_operation_toast_finished_under_a_dialog_is_shown_when_it_closes` (criterion 1 for a toast without Undo), `an_undo_of_a_toast_taken_back_is_not_shown_again` (I2 for a held toast) and the file chooser's `a_chooser_update_through_update_leaves_another_front_dialog` (criterion 3 through its update).

## Docs impact

README lines under Bug fixes, and D4's close-button limit under Known limits.
