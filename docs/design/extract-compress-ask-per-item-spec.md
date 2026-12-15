# extract-compress-ask-per-item: Retry, Skip or Cancel per archive, per entry and per source

Issue: minyek/cosmic-files#69. Path: full (user's answer Q11: build per-entry extract; source files: operation/mod.rs,
archive.rs, item_error.rs, app.rs). Builds on #63 and #68 (landed): run_items, ItemAction, ErrorPolicy.

## Goal

A failing archive, entry inside an archive, or compress source asks Retry, Skip or Cancel with Apply to all, carries on,
and ends listing what it skipped. A skipped item leaves no partial output.

## Decisions

1. Compress (built, reviewed in rounds 1 to 4 of the earlier branch): each source and each file under a folder is checked
   readable before writing; skipped ones are left out; none left, no archive.
2. Extract is per archive (built) and now per entry. `archive::extract` takes an `on_entry_error` callback
   (`&mut dyn FnMut(EntryFailure) -> EntryAnswer`, Retry | Skip, a Cancel is an `Err`). The extract step runs on a blocking
   thread, where the callback asks through the dialog with `futures::executor::block_on` of the same `answer_item_error` the
   other items use (one `ErrorPolicy` for the operation, so Apply to all spans archives and entries).
3. Zip: the loop body per index becomes a function; an error that is not a stop (cancel, password) asks; Retry runs the
   index again, Skip removes the partial output of that entry (a file it created) and goes on. Post-passes (permissions,
   mtimes, syncs) ignore paths a skipped entry never made.
4. Tar family (tar, gz, bz2, xz): the loop of `tar::Archive::_unpack` is replicated: non-directory entries are unpacked
   in order with `unpack_in`, directory entries are held and unpacked last in reverse path order, so directory
   permissions never block their children. An entry that fails asks; Skip removes what it wrote; Retry reopens the archive
   and unpacks the entry again by index (a stream cannot be rewound). An error of the stream itself (a corrupt or truncated
   archive found while iterating) ends the archive as before: a failure of the archive item.
5. The failure is listed as the archive's path with the entry name and error in its message; retrying the skipped items
   extracts those archives again (once per archive), as every item retry does.
6. Password required and cancel still end the operation. The failed archive, as a whole, still removes its folder; an
   archive with skipped entries keeps what it extracted.

## Decisions added by the spec review (advisor: S 2, A 6, D 5)

- **Stream errors (S1).** A cut or corrupt tar-family stream ends the archive as a failure of the archive item and asks no
  entry question: the stream is read through a reader that records a read that failed or returned end of stream, cleared
  before each `unpack_in`; an `unpack_in` error with the record set is the archive's. (Probe: a cut tar fails the entry's
  `unpack_in` first, then the iteration.)
- **Links (S2).** A link's time is set on the link, not through it: its own issue, landed first (minyek/cosmic-files#109).
- **Policy (A1).** `ErrorPolicy` is a shared handle (an `Arc<Mutex<..>>`, every method `&self`, the lock held for one call,
  never across an await), so the extract step asks on its blocking thread, from `ask_through(msg_tx)` built there, with
  `futures::executor::block_on`, under the operation's one policy. The runtime thread awaits the step, so it never asks
  meanwhile. Writers: the loop of `run_items` (archive questions, runtime thread) and the entry asker (blocking thread),
  never at once.
- **Stops (A2).** Before it asks, the entry asker runs `controller.check()`; a stop ends the archive without a question. No
  entry failure goes through `OperationError::from_err`, which sets the controller Failed. A Cancel in an entry question
  removes the archive's folder, as a Cancel in the archive's question does.
- **Listing (A3, A6).** Entry skips are added to the policy only when the archive attempt succeeds; a failed attempt drops
  them. Retrying lists each archive once (`retry_operations` de-duplicates) and extracts it again into a new folder (user's
  answer Q12 pending; recommended: whole archive again).
- **Removal (A4).** A skipped entry removes only the file or link it made at its path, never a folder and never anything
  outside the archive's folder, where a link among its entries can lead the path. A tar entry tells what it made by
  device and inode (not what stood there); a zip entry removes only the file it opened for writing, which it writes in
  place, so a link entry that failed removes nothing. A skipped directory entry stays as its children made it.
- **Zip post-passes (A5).** An entry's deferred records (folder mode, time, the file to sync) are kept only when the entry
  succeeds; the batched sync and the post-passes are the archive's own failure.
- **Callback (D1).** `FnMut(&EntryFailure) -> Result<EntryAnswer, OperationError>`; Retry | Skip; a stop is the `Err`.
- **Tar retry (D2).** One `open` function per mime type serves the first pass and each retry; a retry reopens the stream and
  takes the entry by index, which must have the same path. The loop copies tar 0.4.46's `Archive::_unpack` and is
  re-checked when the lock moves tar.
- **Contract changes (D4).** `archive::extract`, `item_error::{run_item, answer_item_error}` (policy by reference),
  `ErrorPolicy`, `retry_operations`. Depends on minyek/cosmic-files#109.
- **D5.** An archive whose every entry was skipped keeps its folder and is selected.

## Acceptance criteria

1. A failing entry inside a zip or tar-family archive asks Retry, Skip or Cancel; Apply to all spans entries and archives.
2. Skipped entries are listed with the archive and their error; the operation ends as failed with the list.
3. A skipped entry leaves no partial file; the rest of the archive is extracted, with the same permissions, directory
   modes and times as before.
4. A failing archive (not an entry) behaves as in the per-archive design; password and cancel end the operation.
5. A failing compress source or entry asks and is left out; no archive is made when all are skipped.
6. A tar-family archive cut or corrupt inside an entry asks one question, about the archive, and leaves no folder; a link to a
   skipped entry does not fail its archive.

## Writers

None beyond the existing controller and ErrorPolicy: the callback runs on the one blocking thread of the step, and
the ErrorPolicy is shared through a mutex held only for one answer.

## Verification

Zip with a failing entry in the middle (an entry whose output path is blocked by a directory of the same name, or an
unreadable compressed stream), tar with the same, Skip, Retry then Skip, Apply to all, Cancel, directories with
restrictive modes still extract, entry skipped leaves no file, password and cancel unchanged. Mutation checks on each arm.

## Follow-ups

minyek/cosmic-files#106 (password retry duplicates), #107 (non-UTF-8 archive names), #108 (pause lost on failure).
