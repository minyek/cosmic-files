# cosmic-files
File manager for the COSMIC desktop environment

## Why this fork exists

We maintain this fork because System76 no longer accepts LLM-generated changes. Our first pull request upstream,
[pop-os/cosmic-files#1879](https://github.com/pop-os/cosmic-files/pull/1879), which kept filesystem I/O off the GUI thread to
remove a minute-long startup delay and a 12-second freeze after deleting files, was closed without converting it to an issue, despite it reporting and fixing a bug. I have found many significant issues in my use of cosmic-files, so I'm maintaining this fork to fix them all together with a small number of usability improvements.

## Fork improvements

Each change below is tracked as an issue in this repository, with its cause, its fix and the tests that pin it.

### Bug fixes

Defects present in upstream cosmic-files.

#### Large folders

- Reading a file in the open folder no longer rescans it; a write refreshes only that entry, and only added, removed or renamed entries rescan. ([#3](https://github.com/minyek/cosmic-files/issues/3))
- Text previews are built only for the gallery and the preview pane, and capped at 16 KiB, so scrolling past text files no longer freezes the window. ([#8](https://github.com/minyek/cosmic-files/issues/8))
- Drawing icons never waits for a file being read by a scan. ([#11](https://github.com/minyek/cosmic-files/issues/11))

#### Responsive browsing

The filesystem and metadata work below moved off the UI thread, so slow disks and network mounts no longer freeze the window for it.

- The details pane looks up each distinct owner and group once, instead of once per selected file on every frame, so a large selection no longer freezes the window. ([#1](https://github.com/minyek/cosmic-files/issues/1))
- Whether the Trash is empty is cached and refreshed in the background, so startup and the sidebar no longer walk every mount's trash. ([#12](https://github.com/minyek/cosmic-files/issues/12))
- Navigation resolves paths in the background, and a symlinked favourite stays highlighted. ([#13](https://github.com/minyek/cosmic-files/issues/13))
- Deciding whether files go to the Trash runs in the background, so deleting no longer freezes the window. ([#14](https://github.com/minyek/cosmic-files/issues/14))
- The details pane and the gallery reuse image dimensions instead of re-reading the file. ([#15](https://github.com/minyek/cosmic-files/issues/15))
- The details pane shows network files from cached metadata, without touching the network on every frame. ([#16](https://github.com/minyek/cosmic-files/issues/16))
- A sidebar context menu loads its entry's details once, in the background. ([#17](https://github.com/minyek/cosmic-files/issues/17))
- Name dialogs check for clashes against the listing instead of the disk on every keystroke. ([#18](https://github.com/minyek/cosmic-files/issues/18))
- A launcher's context menu parses its .desktop file once, in the background. ([#19](https://github.com/minyek/cosmic-files/issues/19))
- Opening files reads their types in the background. ([#20](https://github.com/minyek/cosmic-files/issues/20))
- Pasted images, video and text are written in the background, and two pastes never take the same name. ([#21](https://github.com/minyek/cosmic-files/issues/21))
- Clicking a network favourite checks it in the background, and a favourite that is a file opens the file. ([#22](https://github.com/minyek/cosmic-files/issues/22))
- The Open-with application list is built and saved in the background. ([#23](https://github.com/minyek/cosmic-files/issues/23))
- Open in terminal uses a cached default terminal instead of running xdg-mime each time. ([#24](https://github.com/minyek/cosmic-files/issues/24))
- A path typed in the location bar is resolved in the background. ([#25](https://github.com/minyek/cosmic-files/issues/25))
- Open in new tab or window, Rename, Open in the preview and drag-and-drop use the scanned metadata instead of checking the disk again. ([#26](https://github.com/minyek/cosmic-files/issues/26))
- The file watcher is updated in the background, in the main window and the file picker. ([#27](https://github.com/minyek/cosmic-files/issues/27))
- Paths given at launch are resolved in the background, and a missing path opens an empty tab. ([#28](https://github.com/minyek/cosmic-files/issues/28))
- Search results are prepared in the search worker, so large searches no longer stutter. ([#29](https://github.com/minyek/cosmic-files/issues/29))
- Sidebar Open with and Preview, and breadcrumb Preview, read the item in the background. ([#30](https://github.com/minyek/cosmic-files/issues/30))
- Launching a .desktop file parses it in the background. ([#31](https://github.com/minyek/cosmic-files/issues/31))
- Recent files are recorded by one ordered background writer that finishes before the app or the picker closes. ([#32](https://github.com/minyek/cosmic-files/issues/32))
- The open and save dialogs do their file checks in the background. ([#33](https://github.com/minyek/cosmic-files/issues/33))
- The overwrite dialog keeps blocking file calls off the async workers. ([#34](https://github.com/minyek/cosmic-files/issues/34))

#### Reliable background work

Background work no longer piles up, applies stale results or grows without bound.

- At most one rescan runs per folder with one follow-up queued, and an older scan can never replace a newer listing. ([#35](https://github.com/minyek/cosmic-files/issues/35))
- A folder whose file watch failed is watched again on the next update. ([#36](https://github.com/minyek/cosmic-files/issues/36))
- Recent files are recorded on a fresh profile, by creating the history file first. ([#37](https://github.com/minyek/cosmic-files/issues/37))
- The operation history keeps the newest 256 entries. ([#38](https://github.com/minyek/cosmic-files/issues/38))
- The gallery clears all of its per-image state together, so memory no longer grows with every image viewed. ([#39](https://github.com/minyek/cosmic-files/issues/39))
- Pausing a delete no longer freezes every other file operation until it resumes. ([#57](https://github.com/minyek/cosmic-files/issues/57))
- Pausing or resuming never restarts an operation that was just cancelled or had failed. ([#57](https://github.com/minyek/cosmic-files/issues/57))
- A pause, resume or cancel that arrives just as an operation checks its state is never lost. ([#57](https://github.com/minyek/cosmic-files/issues/57))
- Cancelling a paused copy to or from a phone, camera or other gvfs mount ends it, instead of leaving it waiting for a resume. ([#57](https://github.com/minyek/cosmic-files/issues/57))
- Resuming a paused copy to or from a phone, camera or other gvfs mount no longer freezes every file operation. ([#57](https://github.com/minyek/cosmic-files/issues/57))

#### Safe file operations

File operations no longer overwrite or truncate files unexpectedly, and they report what actually happened.

- A test pins that a move to Trash that fails is reported as an error, not as success. ([#40](https://github.com/minyek/cosmic-files/issues/40))
- Rename refuses to replace a file that appeared under the new name. ([#42](https://github.com/minyek/cosmic-files/issues/42))
- Compress never overwrites an existing file, and a failed or cancelled compress leaves no partial archive. ([#43](https://github.com/minyek/cosmic-files/issues/43))
- A compress that fails while finishing the archive reports the error. ([#44](https://github.com/minyek/cosmic-files/issues/44))
- Archives keep files whose names are not valid UTF-8 (tar.gz), or refuse with an error (zip). ([#45](https://github.com/minyek/cosmic-files/issues/45))
- Default-application changes replace mimeapps.list atomically, in order, keeping its permissions and symlink. ([#46](https://github.com/minyek/cosmic-files/issues/46))
- The file picker shows an error when it cannot create a folder. ([#47](https://github.com/minyek/cosmic-files/issues/47))
- Every "Delete permanently" menu entry deletes permanently, and holding Shift offers it in every menu, matching Shift+Delete. ([#54](https://github.com/minyek/cosmic-files/issues/54))
- Files the Trash cannot take, on network mounts or in a folder opened from the Trash, read "Delete permanently" in every menu, and the Delete key no longer moves trashed files back into the Trash. ([#55](https://github.com/minyek/cosmic-files/issues/55))
- A copy or move cancelled while a file is being copied is reported as cancelled, not failed. ([#63](https://github.com/minyek/cosmic-files/issues/63))
- A move that skips a file keeps that file and its folder in the source, instead of failing to remove the folder. ([#63](https://github.com/minyek/cosmic-files/issues/63))
- Favorites follow only what a move removed: a file or folder a move keeps, such as one dragged onto another drive or one holding a file you chose not to replace, keeps its favorites instead of their pointing at the destination. ([#63](https://github.com/minyek/cosmic-files/issues/63))

#### Other fixes

- Trashed images show their own dimensions. ([#48](https://github.com/minyek/cosmic-files/issues/48))
- Files without an extension on network mounts and in the Trash are no longer shown as empty files. ([#49](https://github.com/minyek/cosmic-files/issues/49))
- Files in network listings get their real type instead of all being folders. ([#50](https://github.com/minyek/cosmic-files/issues/50))
- The launcher menu appears only for a single selected .desktop file. ([#51](https://github.com/minyek/cosmic-files/issues/51))
- Default terminal ids keep a .desktop segment in the middle of the name. ([#52](https://github.com/minyek/cosmic-files/issues/52))
- A launcher action always runs the command its menu showed. ([#53](https://github.com/minyek/cosmic-files/issues/53))
- An idle cosmic-files is no longer counted as waiting on IO on Linux 6.15 and later, so it no longer makes its login session report IO pressure. ([#56](https://github.com/minyek/cosmic-files/issues/56))
- The SVG preview's 8 MB size limit has a name of its own, next to the text preview's. ([#59](https://github.com/minyek/cosmic-files/issues/59))
- A notification task that fails to run is logged instead of crashing the app. ([#60](https://github.com/minyek/cosmic-files/issues/60))
- An unused tab helper is removed. ([#61](https://github.com/minyek/cosmic-files/issues/61))
- Copying or moving onto a name that is already a symbolic link asks whether to replace it, as it does for a file; a duplicate skips a name that a broken symbolic link holds; and a failed copy no longer deletes a symbolic link or other item it did not create. ([#64](https://github.com/minyek/cosmic-files/issues/64))
- Cancelling the Replace dialog during a copy or move ends it as cancelled instead of completed. ([#65](https://github.com/minyek/cosmic-files/issues/65))
- A drag and drop onto another drive leaves its source whole, its symbolic links and empty folders included, as a copy does, and no longer asks about removing its folders. ([#66](https://github.com/minyek/cosmic-files/issues/66))
- When the window is closed while file operations run, an operation that fails or is cancelled closes the in-progress notification once no other operation is pending, and Files then exits, as after a completed one. ([#75](https://github.com/minyek/cosmic-files/issues/75))
- A file operation that fails after the window was closed shows a notification saying so before Files exits, instead of ending unseen. ([#82](https://github.com/minyek/cosmic-files/issues/82))
- An operation that needs an answer (a replace, an item error) while the window is closed, also one whose question was still open when the window closed, is cancelled at once, with a notification saying why, instead of waiting for good; an archive that needs a password says so in a notification. ([#83](https://github.com/minyek/cosmic-files/issues/83))
- A zip archive that holds a link whose target is not in the archive is extracted, with the link made, instead of failing. ([#109](https://github.com/minyek/cosmic-files/issues/109))
- Extracting archives or compressing files asks Retry, Skip or Cancel (with Apply to all) when an archive, an entry inside an archive or a source fails, carries on with the rest, and ends listing what it skipped; a skipped archive leaves no partial folder, a skipped entry leaves no partial file and a skipped source is left out of the archive. ([#69](https://github.com/minyek/cosmic-files/issues/69))
- A zip archive can no longer write a file, or change a folder's permissions, outside the folder it is extracted into through a link among its entries; such an entry asks Retry, Skip or Cancel. ([#110](https://github.com/minyek/cosmic-files/issues/110))
- Retrying an extract with a password extracts only the archive that needed it and those after it, and lists what was skipped before it; an archive whose name is not valid UTF-8 is extracted instead of silently ignored; and a pause pressed while an archive step fails is no longer lost. ([#111](https://github.com/minyek/cosmic-files/issues/111))
- An operation that was paused when the window closed is resumed so that Files exits, and a failure or password dialog that was left when the window closed, shown or queued behind another, is notified. ([#112](https://github.com/minyek/cosmic-files/issues/112))
- With the notify feature, the desktop no longer shows an in-progress notification for its operations (one that arrived after the last operation ended was never closed); the app still shows one while its window is closed. ([#97](https://github.com/minyek/cosmic-files/issues/97))
- In the desktop, a dialog window that the compositor closes opens again while dialogs are waiting, and the window closes after the last Replace answer instead of staying open empty. ([#115](https://github.com/minyek/cosmic-files/issues/115))
- A favorite of a file or folder that is moved or renamed is saved at its new path exactly, with no trailing separator, and an item-by-item move onto a filesystem without hard links (some FUSE mounts) copies and removes the item instead of failing with "failed to link". ([#116](https://github.com/minyek/cosmic-files/issues/116))
- Keep both in a copy or move gives the item a name that no other item of the same operation is to be written under, also where the two names differ only in letter case (ß and SS too), in how an accented letter is composed or by an invisible character such as a zero-width space, which a drive that ignores case can treat as one, so a later Replace can no longer remove the item that was just placed, which in a move lost the source's content. ([#122](https://github.com/minyek/cosmic-files/issues/122))
- Moving or copying two sources of one name from different folders (a search or Recents selection) into one folder, or duplicating an item together with a source named like the duplicate, keeps both: a later source that meets an item the same operation placed, also under a name that differs only in letter case on a drive that ignores case, is kept beside it under another name, unasked, and no answer to a conflict can remove it, which in a move lost the source's content. A folder that meets a link of its name that the same operation placed is reported as an item that could not be moved or copied, to retry or skip, instead of replacing the link. ([#123](https://github.com/minyek/cosmic-files/issues/123))
- A move that fails outright after renaming some sources whole now points the favorites of those sources at their new place, and a retry runs only the sources it did not move. ([#124](https://github.com/minyek/cosmic-files/issues/124))
- Moving a file or folder into its own folder through a symbolic link, a bind mount of the folder or a differently-cased path on a drive that ignores case no longer deletes it when Replace is answered: the destination is the item itself, so the move leaves it as it is and asks nothing. Copying it there no longer offers to replace it with itself either, and makes a copy beside it, as copying it into its own folder does. ([#126](https://github.com/minyek/cosmic-files/issues/126))
- Retry skipped after a drag-and-drop move on one drive finishes the sources whose removal failed, with the folders kept for them, as it does for a keyboard move, and neither asks about an item that the first try already linked into its destination under its own name. ([#125](https://github.com/minyek/cosmic-files/issues/125))
- Compressing sources from different folders (a Recents or search selection) no longer fails with "prefix not found": a source from outside the archive's folder goes at the archive's top under its own name, one below that folder keeps its path below it, and a source is asked about when an earlier one already took its name, or when one of the two would sit inside an entry that the other names, such as a file named like the folder of another source. A file selected together with the folder that holds it is archived once, inside that folder, and skipping a folder, such as one that a zip cannot name, leaves out what is under it without asking about each file. ([#119](https://github.com/minyek/cosmic-files/issues/119))
- Compressing to a zip asks Retry, Skip or Cancel about a source whose name is not valid UTF-8 and leaves it out when skipped, instead of failing the whole archive. ([#118](https://github.com/minyek/cosmic-files/issues/118))
- Restoring several items that were deleted from one path restores each of them, the newest at the path and the older ones beside it, instead of asking whether to replace the copy it just restored; and an item whose original folder was deleted is restored by making the folder again, while its drive is mounted there. ([#113](https://github.com/minyek/cosmic-files/issues/113))
- The Replace dialog of a copy or move offers Keep both for a file or link, beside Replace, Skip and Cancel; it answers that one conflict, so it cannot be pressed while Apply to all is ticked. ([#113](https://github.com/minyek/cosmic-files/issues/113))
- With the window closed, Files exits and closes its in-progress notification once the last operation ends, also when the notification appeared after the operation ended or could not be shown. ([#81](https://github.com/minyek/cosmic-files/issues/81))
- A move cancelled from the progress panel or the item error dialog points the favorites of the sources it had already moved at their new place, as one cancelled in the Replace dialog does. ([#74](https://github.com/minyek/cosmic-files/issues/74))
- A new file never empties an existing file of the same name: it fails and leaves it as it was. ([#84](https://github.com/minyek/cosmic-files/issues/84))
- A copy that runs through gio (a phone or other gvfs location) is shown as not pausable instead of appearing paused while it carries on, and a failure of gio's copy thread fails that copy instead of crashing the file operations. ([#58](https://github.com/minyek/cosmic-files/issues/58))
- A gio copy (a phone or other gvfs location) that crashes inside gio's copy thread no longer leaves that thread running after the copy fails. ([#76](https://github.com/minyek/cosmic-files/issues/76))
- Copying or moving a folder onto a name that is a symbolic link asks whether to replace the link, instead of filling the folder it points at, and extracting an archive skips a folder name that a broken symbolic link holds. ([#72](https://github.com/minyek/cosmic-files/issues/72))
- A move no longer replaces a file or folder that appears at its destination while the move runs: it asks instead. ([#73](https://github.com/minyek/cosmic-files/issues/73))
- A move onto a drive that cannot refuse to replace a file (NFS, and FUSE drives such as rclone mounts) asks too when another program creates a file or folder at the destination while the move runs: it takes the name first and then renames over it. A program that writes into that name, or renames its own file or an empty folder onto it, in the instant between those two steps still loses it; on an rclone mount, which moves a folder onto the taken name file by file, so does a program that creates a file in that folder, under a name the moved folder also holds, while the folder moves. ([#80](https://github.com/minyek/cosmic-files/issues/80))
- Moving two items with the same name into one folder asks before the second replaces the first, and a move asks when another program creates a file or folder at its destination while it runs. ([#73](https://github.com/minyek/cosmic-files/issues/73))
- A delete that skipped some items offers Undo for the ones it moved to the Trash once the dialog listing the skipped items, and any dialog waiting behind it, has closed, and Undo restores the item that delete trashed, not an older one from the same place. ([#79](https://github.com/minyek/cosmic-files/issues/79))
- The file chooser ignores an answer or update sent by a dialog that has just closed (two New folder dialogs queued, then a second Enter in the same batch of events), as the app does. ([#121](https://github.com/minyek/cosmic-files/issues/121))
- An answer or update sent by a dialog of the app that has just closed (a second Enter in the same batch of events) no longer acts on the dialog behind it: every message of a dialog carries its serial number. ([#120](https://github.com/minyek/cosmic-files/issues/120))
- A toast of a finished operation is held while a dialog or the gallery hides it and shown in full once it closes, including one that a dialog hides within its time; and an update sent by a dialog that has just closed no longer replaces the dialog behind it, in the app and in the file chooser. ([#114](https://github.com/minyek/cosmic-files/issues/114))
- Undo of a delete restores exactly the item that delete trashed, found by the identity of its file, also when the same path was trashed again within the same second or later; and a delete that is cancelled part-way offers Undo for the items it had trashed, as one that skipped items does. ([#117](https://github.com/minyek/cosmic-files/issues/117))

### Known limits

- Two restores running at once each guard only what they put back themselves: Replace for all in one can replace an item the other has just restored. ([#113](https://github.com/minyek/cosmic-files/issues/113))
- Replace for all in a restore recognises what it put back by path and by device and inode, so a folder mounted at a second place (a bind mount) hides it: reached through the other mount, an item it put back can be replaced without a question. ([#113](https://github.com/minyek/cosmic-files/issues/113))
- A toast closed with its close button comes back for its full time when a dialog or the gallery opens within its five seconds and then closes. ([#114](https://github.com/minyek/cosmic-files/issues/114))
- Keep both avoids the names that the operation's other items are written under where two names match after upper-casing, decomposing and case-folding them and leaving out the invisible characters that Unicode marks as default ignorable; on a drive that treats further names as one (by its own case table, for example), a later item can still find its name taken by the kept item, and a Replace for it removes the kept item, which in a move loses the source's content. ([#122](https://github.com/minyek/cosmic-files/issues/122))
- On a drive that ignores letter case in a folder but tells it apart in a folder inside it, a later item of a copy or move whose name and folder name differ only in letter case from an item the operation placed, and that was there before, is kept beside it under another name without a question instead of being offered for Replace. ([#123](https://github.com/minyek/cosmic-files/issues/123))
- A copy or move recognises an item that it placed under another spelling only where the two names match after upper-casing, decomposing and case-folding them and leaving out the invisible characters that Unicode marks as default ignorable; on a drive that treats further names as one (by its own case table, for example), a later item of the same operation can meet the placed item under such a name, and a Replace for it removes the placed item, which in a move loses the source's content. ([#123](https://github.com/minyek/cosmic-files/issues/123))
- On a kernel that reports no mount ids, such as Linux before 5.8, Retry skipped after a move asks about an item that the first try already linked into its destination, since it cannot tell that link from the source file mounted over the name. ([#125](https://github.com/minyek/cosmic-files/issues/125))
- A move that fails to remove a source after Keep both placed it under a new name asks Replace again about the original name when Retry skipped runs, and a Replace answer there replaces the file that was already in the destination. It needs a name collision, Keep both and a failed source removal together. ([#128](https://github.com/minyek/cosmic-files/issues/128))

### New features and improvements

#### Usability

- Symlinked folders carry a link badge in list, grid and compact views and while dragging, so a link can be told from a real folder. ([#2](https://github.com/minyek/cosmic-files/issues/2))
- The failed-operations dialog has a Copy to clipboard button for its error text. ([#41](https://github.com/minyek/cosmic-files/issues/41))
- A copy or move that meets a file or folder it cannot read or write asks whether to retry, skip or cancel, and carries on with the rest, instead of stopping. "Apply to all" skips every later failure of that operation, and the operation ends by listing what it skipped, with a button to try those again. ([#63](https://github.com/minyek/cosmic-files/issues/63))
- Moving to the Trash, deleting permanently, deleting from the Trash and restoring ask whether to retry, skip or cancel when an item fails, and carry on with the rest, instead of stopping at the first one. "Apply to all" skips every later failure of that operation, and the operation ends by listing what it skipped, with a button to try those again. ([#68](https://github.com/minyek/cosmic-files/issues/68))
- When the Trash cannot take an item, the dialog for a delete also offers to delete it permanently. ([#77](https://github.com/minyek/cosmic-files/issues/77))
- Emptying the Trash asks whether to retry, skip or cancel when an item cannot be deleted, carries on with the rest, and ends by listing each item it skipped with its error, with a button to try those again. ([#70](https://github.com/minyek/cosmic-files/issues/70))
- The dialog for an operation that failed names the operation and the error in plain words, with a localized title, and offers Retry. ([#71](https://github.com/minyek/cosmic-files/issues/71))
- Restoring an item whose original place is already taken asks whether to replace what is there (a file, a link or a whole folder), keep both under a new name, or skip it, with Apply to all, instead of failing; a restore that fails after Replace gives back what was there. ([#78](https://github.com/minyek/cosmic-files/issues/78))

#### Performance

Large folders open, scroll and update faster.

- Subfolder item counts are read only for visible rows (or all rows when sorting by size), not for every subfolder during the scan. ([#4](https://github.com/minyek/cosmic-files/issues/4))
- A rescan keeps the thumbnails, sizes and checksums of entries that did not change. ([#5](https://github.com/minyek/cosmic-files/issues/5))
- The sort order is cached and rebuilt only when the sorted field changes, not on every frame. ([#6](https://github.com/minyek/cosmic-files/issues/6))
- List and grid views build widgets only for visible rows, with stable ids so focus follows the item while scrolling. ([#7](https://github.com/minyek/cosmic-files/issues/7))
- Folder entries are processed in parallel, so large folders on slow disks list sooner. ([#9](https://github.com/minyek/cosmic-files/issues/9))
- A file whose name decides its type is typed from the name, without opening it. ([#10](https://github.com/minyek/cosmic-files/issues/10))

See the [local build and installation guide](docs/guides/local-build-and-install.md) for this fork's release workflow.

## Build the project from source

```sh
# Clone this fork using `git`
git clone https://github.com/minyek/cosmic-files.git
# Change to the directory that was created by `git`
cd cosmic-files
# Build an optimized version using `cargo`, this may take a while
cargo build --release
# Run the optimized version using `cargo`
cargo run --release
```

## Build and install a Fedora RPM

`packaging/build-rpm.sh` builds an RPM of this checkout for Fedora 45, including the fork's committed changes.

```sh
# Install the build dependencies
sudo dnf5 install git rpm-build rust cargo just glib2-devel libxkbcommon-devel lld desktop-file-utils
# Fetch the upstream epoch tags the version is derived from
git remote add upstream https://github.com/pop-os/cosmic-files.git  # once per clone
git fetch upstream 'refs/tags/epoch-*:refs/tags/epoch-*'
# Build the RPM
./packaging/build-rpm.sh
# Install it, or update an earlier one
sudo dnf5 install ./target/rpm/cosmic-files-local.rpm
```

- **Version:** taken from the nearest `epoch-*` tag and the current commit, never from `Cargo.toml`. A commit after `epoch-1.11.0` builds as `1.11.0^git<date>.<distance>.g<commit>`, which sorts above `1.11.0` and orders successive snapshots. Without a reachable `epoch-*` tag the build stops and says how to fetch the tags.
- **Source:** the archive is made from the checkout's committed files. The build refuses to run while application files are modified or untracked.
- **Output:** the build files and Cargo cache go under `target/rpm/`. The RPM is written to `target/rpm/rpmbuild/RPMS/<arch>/` and copied to `target/rpm/cosmic-files-local.rpm`. The first build downloads the Rust dependencies. Everything the build leaves under `target/rpm/` is group-writable, so accounts that share the checkout through its group can each build. If a killed build left entries another account cannot change, the account that owns them reruns the script, which restores group write on exit even when it refuses to build.

## Community and Contributing

The COSMIC desktop environment is maintained by System76 for use in Pop!_OS. A list of all COSMIC projects can be found in the
[cosmic-epoch](https://github.com/pop-os/cosmic-epoch) project's README. If you would like to discuss COSMIC and Pop!_OS, please
consider joining the [Pop!_OS Chat](https://chat.pop-os.org/). More information and links can be found on the
[Pop!_OS Website](https://pop.system76.com).

## License

This project is licensed under [GPLv3](LICENSE)
