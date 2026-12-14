# restore-onto-existing-path-asks: Replace, Keep both and Skip for a restore whose original path is taken

Issue: minyek/cosmic-files#78. Path: full (operation/mod.rs, trash/mod.rs, gvfs.rs, fallback.rs, app.rs).
Builds on minyek/cosmic-files#68 (landed). Revision 2, after the advisor spec review and the user's answer on folders.

## Goal

Restoring a trashed item whose original path already holds a file, folder or link (also a dangling link) offers the Replace
dialog (Replace, Keep both, Skip, Cancel, with Apply to all for Replace and Skip), as copy and move do, instead of failing
with a plain error.

## Findings

- `Trash::restore(item)` (gvfs) moves the trash file to `item.original_path` with `FileCopyFlags::NONE`, which fails when the
  path is taken; the fallback backend cannot restore at all.
- `TrashItem::for_test(trashed, original, size)` wraps a plain path, so under gvfs a restore of a temp file is a real move.
- The Replace dialog shows two `Item`s built from paths; the trashed copy is a path (`TrashItem::trashed_path()`).
- No existing dialog variant offered Replace, Keep both and Skip together: with several items it showed Replace, Skip and
  Cancel only.

## Decisions

1. **Ask at each item, just before its restore** (not in a pre-pass): inside the item's attempt, on the operation task
   (`restore_items`), so a Retry asks again about what is taken then, and a path freed meanwhile asks nothing. A count pass
   before the loop gives the conflict count beside Apply to all. Rejected: a pre-pass of questions (the answers go stale
   while earlier items restore).
2. **`DialogPage::Replace` gains `keep_both`**: with several items and `keep_both`, the dialog shows Replace, Keep both,
   Skip and Cancel. Copy and move pass false and look as before.
3. **Replace sets what holds the path aside, restores, then removes it whole** (user's answer, Q5: remove a folder whole
   after restoring). The existing entry is renamed to a hidden name beside it (`.replaced-<pid>-<n>`, numbered across the
   process and short whatever the entry's name), the item is restored with
   `FileCopyFlags::NONE` (which refuses a taken name), and on success the aside entry is removed (a link without its
   target, a folder with everything in it); on failure it is renamed back. A restore that fails never costs the user what
   held the path. If removing the aside entry fails after the restore, the restore stands and a warning names the entry.
4. **Keep both** restores to a free name in the folder made from the item's original name, as a copy of it would be named
   (`unique_path_in(folder, original name, trashed copy is a folder)`): the new name follows the type of the trashed item,
   never the name the Trash stored it under (`a.2.txt` for a second `a.txt`).
5. **`TrashExt::restore_to(item, dest)`** (gvfs: move with NONE; fallback: error); `restore(item)` is provided and calls it
   with the original path. `TrashItem::trashed_path()` gives the stored copy: the entry's own path, or for an entry of the `trash:///` listing, which has none, the path its `standard::target-uri` names, looked up off the runtime thread (None on the fallback, which then skips the
   question and reports the taken name as an item error).
6. **Skip** leaves the trashed copy and the holder, selects nothing and is not listed as failed. **Cancel** ends the
   operation cancelled; a cancel or pause that arrives while the dialog is open wins over its answer.
7. A restore that fails after the answers is the existing item error (Retry, Skip, Cancel).

## Writers

| Writer | Reads | Writes | Gap |
|---|---|---|---|
| The operation task (`restore_items`) | the path's state (`name_is_taken`), the user's answer | the plans' outcomes, the apply-to-all choice, the paths it placed, the holder (aside, removal), the restored item | name check to dialog answer to restore: another program may take or free the path |
| The UI | the dialog | one answer through the channel | none |
| Another program | the path | the path | between the name check and the aside rename |

Closers: a path taken after the check makes the restore fail on the taken name (nothing unshown is overwritten) and the item
error dialog follows; a holder swapped between the question and the aside rename is what the aside step removes, which the
user is told about in the dialog only for the holder they saw (accepted: the window is the length of one rename); Replace
for all never covers a path that the restore itself placed an item at, in or around (a folder it put back that holds the
path, or an item it put inside what holds the path), which is asked about instead, so a second item with the same original
path, or one inside or around it, never removes the first one unseen (minyek/cosmic-files#98 defines restoring such items).
Interleaving test: the holder taken after the answer, covered by the failing-restore test (Replace gives the holder back).

Replace for all asks instead of replacing when the holder is an item this restore put back, lies inside one, or holds
one, judged by path and again by what the entries are on disk (device and inode of the entry and of every real folder
above it); an entry that cannot be identified is asked about. The tested cases are the same path, a folder around it and
an item inside it, each also reached through a symlinked folder; nothing else is claimed. A folder mounted at a second
place (a bind mount) still hides the overlap: an item put back through one mount is removed unseen by Replace for all of
a folder that holds it at the other. A link whose target is a restored folder is replaced without a question, removing
only the link.
A second restore running at the same time keeps its own record (follow-up).

## Acceptance criteria

1. A restore whose original path is taken (file, folder, link, dangling link) offers Replace, Keep both and Skip; with a
   single item, whose dialog has no Skip, Cancel leaves both as Skip does.
2. Replace puts the item at its original path and removes only what held the name (a link, not its target; a folder whole).
3. Keep both restores it beside, under a new name; the original holder is untouched.
4. Skip leaves both untouched and does not list it as failed.
5. Apply to all covers every conflict with what held a path before the restore, and the count beside it is the number of
   those conflicts; Replace for all never covers an item that the restore itself put back, which is asked about.
6. Cancel ends the operation as cancelled and restores nothing more.
7. A restore with no conflict behaves as before.
8. A restore that fails after Replace gives the holder back.
9. The README describes it.

## Verification

gvfs-feature operation tests with real temp files (a stand-in Trash that moves them): free path asks nothing; Replace for a
file, a link, a link to a folder, a dangling link and a folder; Keep both; Skip; Apply to all asks once with the count; Cancel; a failing restore after Replace
gives the holder back; Replace for all asks again about an item the restore put back, at the path, around it or inside
what holds it; Keep both names the item after its own name and type, a file and a folder; a set-aside name held by an
earlier entry is passed over; Replace of a name as long as a folder allows; a cancel during the question wins over its answer; and,
under gvfs, `Trash::restore_to` refuses a taken name (file, folder, link, dangling link). Mutation checks on the
give-back and on apply-to-all.

## Live-only items

The restore's Replace dialog with several items shows Replace, Keep both, Skip, Cancel and Apply to all (n); a copy or move
with several conflicts shows no Keep both. Restoring from the real Trash in Files onto a taken path shows the question (the
stored copy of a `trash:///` entry comes from its target URI, which no offline test reaches).

## Follow-ups

minyek/cosmic-files#98 (items sharing an original path), #99 (restore into a missing folder), #100 (Keep both for copy and move with several conflicts).
