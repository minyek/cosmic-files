use compio::runtime::JoinError;
use cosmic::iced::futures::channel::mpsc::Sender;
use cosmic::iced::futures::{self, SinkExt, StreamExt, stream};
use icu::casemap::CaseMapper;
use icu::normalizer::DecomposingNormalizer;
use icu::properties::CodePointSetData;
use icu::properties::props::DefaultIgnorableCodePoint;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::ops::{Bound, ControlFlow};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use tokio::sync::{Mutex as TokioMutex, mpsc};
use walkdir::WalkDir;
use zip::AesMode::Aes256;

use crate::app::{ArchiveType, DialogPage, ITEM_ERROR_RETRY_BUTTON_ID, Message, REPLACE_BUTTON_ID};
use crate::config::IconSizes;
use crate::spawn_detached::spawn_detached;
use crate::trash::{Trash, TrashExt, TrashItem};
use crate::{archive, fl};

pub use self::controller::{Controller, ControllerState};
pub mod controller;

#[cfg(all(test, unix))]
mod test_faults;

pub use notifiers::*;
mod notifiers;

pub use self::reader::OpReader;
pub mod reader;

pub mod item_error;
mod walk;

use self::item_error::{
    AttemptMode, ErrorPolicy, ErrorResolution, ItemAction, ItemFailure, OnError,
};
use self::recursive::{Context, Method, OpFlow};
pub mod recursive;

/// Builds the item shown for one side of a replace prompt, on compio's blocking pool because
/// it stats the path and would otherwise stall the executor on a slow mount. A symlink whose
/// target cannot be read is shown as the link itself.
async fn build_replace_item(path: PathBuf) -> Option<Box<crate::item::Item>> {
    match compio::runtime::spawn_blocking(move || -> Result<crate::item::Item, String> {
        let name = crate::item::get_filename_from_path(&path)?;
        let metadata = fs::symlink_metadata(&path)
            .map_err(|err| format!("failed to read metadata for {}: {}", path.display(), err))?;
        Ok(crate::item::item_from_entry(
            path,
            name,
            metadata,
            IconSizes::default(),
        ))
    })
    .await
    {
        Ok(Ok(item)) => Some(Box::new(item)),
        Ok(Err(err)) => {
            log::warn!("{err}");
            None
        }
        Err(err) => {
            log::error!("compio task failed while building replace item: {err}");
            None
        }
    }
}

fn already_exists_error(to: &Path) -> io::Error {
    let message = if to.is_dir() {
        fl!("folder-already-exists")
    } else {
        fl!("file-already-exists")
    };
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

async fn rename_noreplace(from: PathBuf, to: PathBuf) -> io::Result<()> {
    if from == to {
        // Confirming the dialog with the name unchanged renames a path onto itself.
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let from_c = CString::new(from.as_os_str().as_bytes())?;
        let to_c = CString::new(to.as_os_str().as_bytes())?;
        compio::runtime::spawn_blocking(move || {
            let rc = unsafe {
                libc::renameat2(
                    libc::AT_FDCWD,
                    from_c.as_ptr(),
                    libc::AT_FDCWD,
                    to_c.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            // Telling a file from a folder stats the target, so it stays off the async runtime.
            Err(match err.raw_os_error() {
                Some(libc::EEXIST | libc::ENOTEMPTY) => already_exists_error(&to),
                _ => err,
            })
        })
        .await
        .map_err(|err| io::Error::other(format!("compio task failed while renaming: {err}")))?
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "renaming without replacing an existing file is not supported on this platform",
        ))
    }
}

/// Renames `from` to `to` so that nothing already at `to` is replaced, also when it appeared
/// after the caller looked: a refusal because `to` is taken is an error, so the caller moves the
/// item by the path that asks. On a filesystem that cannot refuse to replace, it takes the name
/// first and renames over what it took, since moving item by item there would walk a folder entry
/// by entry.
async fn rename_noreplace_where_supported(from: &Path, to: &Path) -> io::Result<()> {
    match rename_noreplace(from.to_path_buf(), to.to_path_buf()).await {
        Err(err) if rename_noreplace_unsupported(&err) => {
            rename_over_reservation(from.to_path_buf(), to.to_path_buf()).await
        }
        result => result,
    }
}

/// Renames `from` to `to` after creating `to` empty, as a folder for a folder and as a file for
/// anything else. Creating it fails when the name is taken, so an entry that another program put
/// at the name before then is not replaced. In the instant before the rename, a file that it
/// writes into the reservation, or a file or empty folder that it renames onto it, is replaced;
/// where renaming a folder onto a folder merges them file by file, as on an rclone mount, so is a
/// file that it creates in the reserved folder before the merge reaches that name. The
/// reservation is removed again when the rename fails.
async fn rename_over_reservation(from: PathBuf, to: PathBuf) -> io::Result<()> {
    compio::runtime::spawn_blocking(move || {
        let is_folder = fs::symlink_metadata(&from)?.is_dir();
        let reservation = reserve_name(&to, is_folder)?;
        rename_over(&from, &to, &reservation)
    })
    .await
    .map_err(|err| io::Error::other(format!("compio task failed while renaming: {err}")))?
}

/// Creates `to` empty, as a folder or as a file, and returns what it created; a taken name is an
/// error.
fn reserve_name(to: &Path, is_folder: bool) -> io::Result<fs::Metadata> {
    let reserved = if is_folder {
        fs::create_dir(to).and_then(|()| fs::symlink_metadata(to))
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)
            .and_then(|file| file.metadata())
    };
    reserved.map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            already_exists_error(to)
        } else {
            err
        }
    })
}

/// Renames `from` over the reservation at `to`. When the rename fails, the reservation is removed
/// only while it is still empty, so that a file another program wrote into it, or a folder it
/// filled, stays, and only while its inode number is still the one created: an empty entry that
/// another program put at the name stays too, except where inode numbers follow the path, as on
/// an rclone mount.
fn rename_over(from: &Path, to: &Path, reservation: &fs::Metadata) -> io::Result<()> {
    fs::rename(from, to).inspect_err(|_| {
        let Ok(now) = fs::symlink_metadata(to) else {
            return;
        };
        if !same_entry(&now, reservation) {
            return;
        }
        // A folder that another program filled is not empty, so removing it fails.
        _ = if now.is_dir() {
            fs::remove_dir(to)
        } else if now.len() == 0 {
            fs::remove_file(to)
        } else {
            Ok(())
        };
    })
}

/// Whether two reads of metadata are of one entry, by device and inode number.
#[cfg(unix)]
fn same_entry(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Off unix only the kind of entry is compared, so an empty entry of the same kind that another
/// program put at the name passes for the reservation.
#[cfg(not(unix))]
fn same_entry(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.file_type() == b.file_type()
}

/// Whether renameat2 refused the no-replace flag rather than the rename: NFS, 9p, CephFS and FUSE
/// without RENAME2 report EINVAL, kernels before 3.15 ENOSYS, some FUSE servers EOPNOTSUPP, and
/// other systems Unsupported.
fn rename_noreplace_unsupported(err: &io::Error) -> bool {
    #[cfg(unix)]
    if matches!(
        err.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
    ) {
        return true;
    }
    err.kind() == io::ErrorKind::Unsupported
}

async fn handle_replace(
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    file_from: PathBuf,
    file_to: PathBuf,
    multiple: bool,
    conflict_count: usize,
    keep_both: bool,
) -> ReplaceResult {
    let Some(item_from) = build_replace_item(file_from).await else {
        return ReplaceResult::Cancel;
    };
    let Some(item_to) = build_replace_item(file_to).await else {
        return ReplaceResult::Cancel;
    };

    let (tx, mut rx) = mpsc::channel(1);
    let _ = msg_tx
        .lock()
        .await
        .send(Message::DialogPush(
            DialogPage::Replace {
                from: item_from,
                to: item_to,
                multiple,
                keep_both,
                apply_to_all: false,
                conflict_count,
                tx,
            },
            Some(REPLACE_BUTTON_ID.clone()),
        ))
        .await;
    rx.recv().await.unwrap_or(ReplaceResult::Cancel)
}

pub(crate) async fn handle_item_error(
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    failure: ItemFailure,
) -> ErrorResolution {
    let (tx, mut rx) = mpsc::channel(1);
    let _ = msg_tx
        .lock()
        .await
        .send(Message::DialogPush(
            DialogPage::ItemError {
                failure,
                apply_to_all: false,
                tx,
            },
            Some(ITEM_ERROR_RETRY_BUTTON_ID.clone()),
        ))
        .await;
    // A dialog closed without an answer drops its sender, which cancels.
    rx.recv().await.unwrap_or(ErrorResolution::Cancel)
}

/// Ends an operation that skipped items as failed, listing them, unless it was cancelled
/// meanwhile: a cancel is never reported as a failure, and keeps what the operation did.
async fn end_with_skips(
    controller: &Controller,
    failures: Vec<ItemFailure>,
    selection: OperationSelection,
) -> Result<OperationSelection, OperationError> {
    // A pause between the check and the failure fails the transition; the next check waits it out.
    loop {
        match controller.check().await {
            Ok(()) => {}
            Err(ControllerState::Cancelled) => {
                return Err(OperationError {
                    kind: OperationErrorType::Cancelled { selection },
                });
            }
            Err(state) => return Err(OperationError::from_state(state, controller)),
        }
        if controller.fail() {
            break;
        }
    }
    Err(OperationError {
        kind: OperationErrorType::Skipped {
            failures,
            selection,
        },
    })
}

/// What a loop over items did: the items it finished, and the failures the user skipped.
struct ItemRun<T> {
    done: Vec<T>,
    failures: Vec<ItemFailure>,
}

/// The answer to an item error, asked through the dialog of the message channel.
fn ask_through(msg_tx: Arc<TokioMutex<Sender<Message>>>) -> impl OnError {
    move |failure| Box::pin(handle_item_error(msg_tx.clone(), failure.clone()))
}

/// A blocking task that did not finish, as the error of an attempt: it ends the operation.
fn join_failure(err: JoinError) -> Box<dyn Error> {
    Box::new(operation_error_from_join(err))
}

/// Runs `attempt` on each of `items` with the Retry, Skip, Delete permanently and Cancel handling
/// of `run_item`, passing each attempt its mode; `describe` gives each item's action and path. Progress is the share of items reached.
async fn run_items<T, Fut>(
    items: Vec<T>,
    controller: &Controller,
    on_error: impl OnError,
    describe: impl Fn(&T) -> (ItemAction, PathBuf),
    attempt: impl Fn(T, AttemptMode) -> Fut,
) -> Result<ItemRun<T>, OperationError>
where
    T: Clone,
    Fut: Future<Output = Result<(), Box<dyn Error>>>,
{
    run_items_with(
        ErrorPolicy::default(),
        items,
        controller,
        on_error,
        describe,
        attempt,
    )
    .await
}

/// [`run_items`] under `policy`, which an attempt may share to ask and to list failures of its own.
async fn run_items_with<T, Fut>(
    policy: ErrorPolicy,
    items: Vec<T>,
    controller: &Controller,
    on_error: impl OnError,
    describe: impl Fn(&T) -> (ItemAction, PathBuf),
    attempt: impl Fn(T, AttemptMode) -> Fut,
) -> Result<ItemRun<T>, OperationError>
where
    T: Clone,
    Fut: Future<Output = Result<(), Box<dyn Error>>>,
{
    let total = items.len();
    let mut done = Vec::with_capacity(total);
    for (i, item) in items.into_iter().enumerate() {
        controller.set_progress(i as f32 / total as f32);
        let (action, path) = describe(&item);
        if item_error::run_item(controller, &policy, &on_error, &action, &path, |mode| {
            attempt(item.clone(), mode)
        })
        .await?
        {
            done.push(item);
        }
    }
    Ok(ItemRun {
        done,
        failures: policy.into_skipped(),
    })
}

/// The selection after a restore: where it put each item it restored. An item the user skipped is
/// not in it.
fn restored_selection(placed: Vec<PathBuf>) -> OperationSelection {
    OperationSelection {
        deleted: Vec::new(),
        ignored: Vec::new(),
        selected: placed,
        moved: Vec::new(),
        kept_both: Vec::new(),
        trashed: Vec::new(),
    }
}

/// What the user chose for every later conflict of one restore.
#[derive(Clone, Copy)]
enum ApplyToAll {
    Replace,
    Skip,
}

/// What a restore does with one item.
enum RestoreStep {
    Restore { dest: PathBuf, replace: bool },
    Skip,
}

/// Moves `entry` aside to a hidden name beside it, so that what held a name can be put back if
/// the restore that needs the name fails. None when nothing holds the name any more. The hidden
/// name does not grow with the entry's, so that an entry whose name is as long as a folder allows
/// can be set aside too, and it is numbered across the process, so that two restores never pick
/// the same one.
fn set_aside(entry: &Path) -> io::Result<Option<PathBuf>> {
    static SET_ASIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (Some(parent), Some(_)) = (entry.parent(), entry.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path has no parent folder or name",
        ));
    };
    loop {
        let aside = parent.join(format!(
            ".replaced-{}-{}",
            std::process::id(),
            SET_ASIDE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if fs::symlink_metadata(&aside).is_ok() {
            continue;
        }
        return match fs::rename(entry, &aside) {
            Ok(()) => Ok(Some(aside)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        };
    }
}

/// Makes the folders above `dest` that do not exist, so that an item whose folder was deleted can
/// go back to its path, and returns each one it made with its identity. A folder is made only where
/// the nearest existing folder is on the same device as the trashed copy: a trash holds the items
/// of its own filesystem, so another device means the original filesystem is not mounted there
/// now, and making the folders would fill the folder underneath its mount point. Nothing is made
/// where the devices cannot be told. `trashed` finds the trashed copy, which can ask gvfs, so it is
/// called only when a folder is missing.
fn make_missing_folders(
    trashed: impl FnOnce() -> Option<PathBuf>,
    dest: &Path,
) -> io::Result<Vec<(PathBuf, Identity)>> {
    let Some(parent) = dest.parent() else {
        return Ok(Vec::new());
    };
    let mut missing = Vec::new();
    let mut existing = parent;
    while fs::symlink_metadata(existing).is_err() {
        missing.push(existing.to_path_buf());
        match existing.parent() {
            Some(above) => existing = above,
            None => return Ok(Vec::new()),
        }
    }
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let device = |path: &Path| identity_of(&fs::metadata(path).ok()?).map(|(device, _)| device);
    let trashed_device = trashed()
        .and_then(|trashed| identity_of(&fs::symlink_metadata(trashed).ok()?))
        .map(|(device, _)| device);
    if trashed_device.is_none() || trashed_device != device(existing) {
        return Ok(Vec::new());
    }
    let mut made = Vec::new();
    for folder in missing.into_iter().rev() {
        match fs::create_dir(&folder) {
            Ok(()) => match identity(&folder) {
                Some(id) => made.push((folder, id)),
                None => {
                    remove_made_folders(&made);
                    return Ok(Vec::new());
                }
            },
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                remove_made_folders(&made);
                return Err(err);
            }
        }
    }
    Ok(made)
}

/// Removes the folders `made`, deepest first, each only while it is still the folder that was
/// made and is empty, and stops at the first that is not removed, since the ones above it hold it.
fn remove_made_folders(made: &[(PathBuf, Identity)]) {
    for (folder, made_identity) in made.iter().rev() {
        if identity(folder) != Some(*made_identity) || fs::remove_dir(folder).is_err() {
            break;
        }
    }
}

/// Restores `item` of the Trash `B` to `dest`, first making the folders above it that were
/// deleted, which a failed restore removes again (see [`make_missing_folders`]).
fn restore_replacing<B: TrashExt>(
    item: TrashItem,
    dest: &Path,
    replace: bool,
) -> Result<(), String> {
    let made = make_missing_folders(|| item.trashed_path(), dest).map_err(crate::err_str)?;
    let result = restore_over::<B>(item, dest, replace);
    if result.is_err() {
        remove_made_folders(&made);
    }
    result
}

/// Restores `item` of the Trash `B` to `dest`. With `replace`, what holds `dest` is set aside
/// first, removed whole once the restore has succeeded, and put back if it fails, so that a failed
/// restore never costs the user what was there.
fn restore_over<B: TrashExt>(item: TrashItem, dest: &Path, replace: bool) -> Result<(), String> {
    if !replace {
        return B::restore_to(item, dest);
    }
    let aside = set_aside(dest).map_err(crate::err_str)?;
    match B::restore_to(item, dest) {
        Ok(()) => {
            if let Some(aside) = aside
                && let Err(err) = remove_path(aside.clone())
            {
                log::warn!(
                    "restored {} but could not remove what it replaced, kept at {}: {err}",
                    dest.display(),
                    aside.display()
                );
            }
            Ok(())
        }
        Err(err) => {
            if let Some(aside) = aside {
                let put_back = if fs::symlink_metadata(dest).is_ok() {
                    Err(io::Error::from(io::ErrorKind::AlreadyExists))
                } else {
                    fs::rename(&aside, dest)
                };
                if let Err(rename_err) = put_back {
                    log::warn!(
                        "could not put {} back from {}: {rename_err}",
                        dest.display(),
                        aside.display()
                    );
                }
            }
            Err(err)
        }
    }
}

/// Everything one restore shares between its items.
struct RestoreContext {
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
    multiple: bool,
    conflict_count: usize,
    apply_to_all: Cell<Option<ApplyToAll>>,
    /// Where each item went, or None for an item the user skipped.
    outcomes: RefCell<HashMap<TrashItem, Option<PathBuf>>>,
    /// Every path this restore put an item at, in path order, so that those inside a folder are
    /// found together.
    placed: RefCell<BTreeSet<PathBuf>>,
    /// The same items by what they are on disk, so that a symlinked folder or a name spelled another
    /// way does not hide them; a folder mounted at a second place still can.
    placed_on_disk: RefCell<PlacedOnDisk>,
}

/// A file's device and inode number: what it is, whatever path names it.
pub type Identity = (u64, u64);

/// The identity that `meta` describes; None where there are no inode numbers.
fn identity_of(meta: &fs::Metadata) -> Option<Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// The identity of the entry at `path`, without following a final link; None when it cannot be
/// read, or where there are no inode numbers.
pub(crate) fn identity(path: &Path) -> Option<Identity> {
    identity_of(&fs::symlink_metadata(path).ok()?)
}

/// The identities of every folder above `path`, by the real path of the folder holding it; None
/// when one cannot be read.
fn folder_identities(path: &Path) -> Option<Vec<Identity>> {
    let parent = fs::canonicalize(path.parent()?).ok()?;
    parent
        .ancestors()
        .map(|folder| identity_of(&fs::metadata(folder).ok()?))
        .collect()
}

/// A path as it is on disk: the entry and the folders above it.
struct OnDisk {
    entry: Option<Identity>,
    folders: Option<Vec<Identity>>,
}

impl OnDisk {
    fn of(path: &Path) -> Self {
        Self {
            entry: identity(path),
            folders: folder_identities(path),
        }
    }
}

/// What this restore put back, by identity.
#[derive(Default)]
struct PlacedOnDisk {
    items: HashSet<Identity>,
    /// Every folder above a placed item.
    folders: HashSet<Identity>,
    /// A placed item could not be identified, so none can be ruled out.
    unknown: bool,
}

impl PlacedOnDisk {
    fn record(&mut self, on_disk: OnDisk) {
        match (on_disk.entry, on_disk.folders) {
            (Some(entry), Some(folders)) => {
                self.items.insert(entry);
                self.folders.extend(folders);
            }
            _ => self.unknown = true,
        }
    }

    /// Whether replacing what is at `holder` could remove a placed item: the holder is one, is
    /// inside one, or holds one. What cannot be identified is asked about.
    fn at_risk_from_replacing(&self, holder: &OnDisk) -> bool {
        let (Some(entry), Some(folders)) = (holder.entry, holder.folders.as_ref()) else {
            return true;
        };
        self.unknown
            || self.items.contains(&entry)
            || self.folders.contains(&entry)
            || folders.iter().any(|folder| self.items.contains(folder))
    }
}

/// Whether replacing what holds `path` would remove an item that `placed` holds: one put at
/// `path`, at a folder that holds it, or inside it.
fn removes_placed(placed: &BTreeSet<PathBuf>, path: &Path) -> bool {
    path.ancestors().any(|ancestor| placed.contains(ancestor))
        || placed
            .range::<Path, _>((Bound::Excluded(path), Bound::Unbounded))
            .next()
            .is_some_and(|next| next.starts_with(path))
}

/// The path beside `original` that an item restored by Keep both goes to. The new name is made
/// from the item's own name, not from the one the Trash stored it under, and numbered as the type
/// of the trashed item, which is what is restored; without its trashed copy, as the type of what
/// holds the path.
async fn keep_both_path(
    original: &Path,
    trashed: Option<PathBuf>,
) -> Result<PathBuf, Box<dyn Error>> {
    let holder = original.to_owned();
    let folder = original.parent().unwrap_or(Path::new(".")).to_owned();
    let name = original.file_name().unwrap_or_default().to_owned();
    Ok(compio::runtime::spawn_blocking(move || {
        let is_dir = trashed.as_ref().unwrap_or(&holder).is_dir();
        unique_path_in(&folder, &name, is_dir)
    })
    .await
    .map_err(join_failure)?)
}

/// Asks what to do with `item`, whose original path is taken and whose trashed copy is at
/// `trashed`, unless the user already chose for all or what holds the path is an item this restore
/// put back, which the item goes beside unasked.
async fn ask_restore_step(
    context: &RestoreContext,
    item: &TrashItem,
    trashed: Option<PathBuf>,
    holder: OnDisk,
) -> Result<RestoreStep, Box<dyn Error>> {
    let original = item.original_path.clone();
    let replace = |dest| RestoreStep::Restore {
        dest,
        replace: true,
    };
    // An item whose path is held by one this restore put back is restored beside it, whatever the
    // user chose for all: replacing it would lose the first copy, and nothing needs asking.
    let held_by_placed = context.placed.borrow().contains(&original)
        || holder
            .entry
            .is_some_and(|entry| context.placed_on_disk.borrow().items.contains(&entry));
    if held_by_placed {
        return Ok(RestoreStep::Restore {
            dest: keep_both_path(&original, trashed).await?,
            replace: false,
        });
    }
    // Replace for all covers what held the paths before this restore, never an item that this
    // restore put back itself around the path or inside it, which it would remove unseen: that
    // one is asked about.
    let for_all = match context.apply_to_all.get() {
        Some(ApplyToAll::Replace)
            if removes_placed(&context.placed.borrow(), &original)
                || context
                    .placed_on_disk
                    .borrow()
                    .at_risk_from_replacing(&holder) =>
        {
            None
        }
        for_all => for_all,
    };
    let answer = match for_all {
        Some(ApplyToAll::Replace) => ReplaceResult::Replace(true),
        Some(ApplyToAll::Skip) => ReplaceResult::Skip(true),
        None => {
            let Some(trashed) = trashed.clone() else {
                // The backend cannot say where the item is, so it cannot show the question; its
                // restore reports the taken name as an item error.
                return Ok(RestoreStep::Restore {
                    dest: original,
                    replace: false,
                });
            };
            handle_replace(
                context.msg_tx.clone(),
                trashed,
                original.clone(),
                context.multiple,
                context.conflict_count,
                true,
            )
            .await
        }
    };
    // A cancel or a pause that came while the dialog was open wins over the answer.
    context.controller.check().await.map_err(|state| {
        Box::new(OperationError::from_state(state, &context.controller)) as Box<dyn Error>
    })?;
    Ok(match answer {
        ReplaceResult::Replace(all) => {
            if all {
                context.apply_to_all.set(Some(ApplyToAll::Replace));
            }
            replace(original)
        }
        ReplaceResult::Skip(all) => {
            if all {
                context.apply_to_all.set(Some(ApplyToAll::Skip));
            }
            RestoreStep::Skip
        }
        ReplaceResult::KeepBoth => RestoreStep::Restore {
            dest: keep_both_path(&original, trashed).await?,
            replace: false,
        },
        ReplaceResult::Cancel => {
            return Err(Box::new(OperationError::from_state(
                ControllerState::Cancelled,
                &context.controller,
            )));
        }
    })
}

/// One attempt to restore `item`: asks first when its original path is taken, then restores.
async fn restore_one<B: TrashExt + 'static>(
    context: &RestoreContext,
    item: TrashItem,
) -> Result<(), Box<dyn Error>> {
    let looked_up = item.clone();
    // Finding the trashed copy can ask gvfs, so it is looked up off the runtime thread, and only
    // for an item whose path is taken.
    let (taken, trashed, holder) = compio::runtime::spawn_blocking(move || {
        let taken = name_is_taken(&looked_up.original_path);
        (
            taken,
            taken.then(|| looked_up.trashed_path()).flatten(),
            OnDisk::of(&looked_up.original_path),
        )
    })
    .await
    .map_err(join_failure)?;
    let step = if taken {
        ask_restore_step(context, &item, trashed, holder).await?
    } else {
        RestoreStep::Restore {
            dest: item.original_path.clone(),
            replace: false,
        }
    };
    match step {
        RestoreStep::Skip => {
            context.outcomes.borrow_mut().insert(item, None);
        }
        RestoreStep::Restore { dest, replace } => {
            let restoring = item.clone();
            let placed = dest.clone();
            let on_disk = compio::runtime::spawn_blocking(move || {
                restore_replacing::<B>(restoring, &dest, replace).map(|()| OnDisk::of(&dest))
            })
            .await
            .map_err(join_failure)?
            .map_err(Box::<dyn Error>::from)?;
            context.placed_on_disk.borrow_mut().record(on_disk);
            context.placed.borrow_mut().insert(placed.clone());
            context.outcomes.borrow_mut().insert(item, Some(placed));
        }
    }
    Ok(())
}

/// Restores each of `items` from the Trash `B`, with the handling of `perform_items`. An item
/// whose original path is taken asks, just before its restore, whether to replace what holds the
/// path, keep both or skip it; one whose path holds an item this restore put back goes beside it
/// unasked.
async fn restore_items<B: TrashExt + 'static>(
    items: Vec<TrashItem>,
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
) -> Result<OperationSelection, OperationError> {
    let originals: Vec<PathBuf> = items
        .iter()
        .map(|item| item.original_path.clone())
        .collect();
    let conflict_count = compio::runtime::spawn_blocking(move || {
        originals.iter().filter(|path| name_is_taken(path)).count()
    })
    .await
    .map_err(operation_error_from_join)?;
    compio::runtime::spawn(async move {
        // A folder is restored before what was once inside it, and of the copies of one path the
        // newest first, so that it keeps the name and the older ones go beside it.
        let mut items = items;
        items.sort_by(|a, b| {
            a.original_path
                .cmp(&b.original_path)
                .then(b.time_deleted.cmp(&a.time_deleted))
        });
        let context = Rc::new(RestoreContext {
            multiple: items.len() > 1,
            conflict_count,
            apply_to_all: Cell::new(None),
            outcomes: RefCell::new(HashMap::new()),
            placed: RefCell::new(BTreeSet::new()),
            placed_on_disk: RefCell::new(PlacedOnDisk::default()),
            msg_tx: msg_tx.clone(),
            controller: controller.clone(),
        });
        let run = run_items(
            items,
            &controller,
            ask_through(msg_tx),
            |item| {
                (
                    ItemAction::Restore(item.clone()),
                    item.original_path.clone(),
                )
            },
            |item, _| {
                let context = context.clone();
                async move { restore_one::<B>(&context, item).await }
            },
        )
        .await?;
        let outcomes = context.outcomes.borrow();
        let placed = run
            .done
            .iter()
            .filter_map(|item| outcomes.get(item).cloned().flatten())
            .collect();
        let selection = restored_selection(placed);
        if run.failures.is_empty() {
            Ok(selection)
        } else {
            end_with_skips(&controller, run.failures, selection).await
        }
    })
    .await
    .map_err(operation_error_from_join)?
}

/// Runs `attempt` on each of `items` on a blocking thread, with the handling of `run_items`, in
/// a task of its own on the runtime thread, where the dialog callback, which is not `Send`, can
/// live. A success selects what `select` gives for the finished items; skipped items end it as a
/// failure listing them.
async fn perform_items<T, E>(
    items: Vec<T>,
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
    describe: impl Fn(&T) -> (ItemAction, PathBuf) + Send + 'static,
    attempt: impl Fn(T, AttemptMode) -> Result<(), E> + Clone + Send + 'static,
    select: impl FnOnce(Vec<T>) -> OperationSelection + Send + 'static,
) -> Result<OperationSelection, OperationError>
where
    T: Clone + Send + 'static,
    E: Send + 'static,
    Box<dyn Error>: From<E>,
{
    perform_items_with(
        ErrorPolicy::default(),
        items,
        msg_tx,
        controller,
        describe,
        attempt,
        select,
    )
    .await
}

/// [`perform_items`] under `policy`, which an attempt may share to ask and to list failures of
/// its own.
async fn perform_items_with<T, E>(
    policy: ErrorPolicy,
    items: Vec<T>,
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
    describe: impl Fn(&T) -> (ItemAction, PathBuf) + Send + 'static,
    attempt: impl Fn(T, AttemptMode) -> Result<(), E> + Clone + Send + 'static,
    select: impl FnOnce(Vec<T>) -> OperationSelection + Send + 'static,
) -> Result<OperationSelection, OperationError>
where
    T: Clone + Send + 'static,
    E: Send + 'static,
    Box<dyn Error>: From<E>,
{
    compio::runtime::spawn(async move {
        let run = run_items_with(
            policy,
            items,
            &controller,
            ask_through(msg_tx),
            describe,
            |item, mode| {
                let attempt = attempt.clone();
                async move {
                    compio::runtime::spawn_blocking(move || attempt(item, mode))
                        .await
                        .map_err(join_failure)?
                        .map_err(Box::<dyn Error>::from)
                }
            },
        )
        .await?;
        let selection = select(run.done);
        if run.failures.is_empty() {
            Ok(selection)
        } else {
            end_with_skips(&controller, run.failures, selection).await
        }
    })
    .await
    .map_err(operation_error_from_join)?
}

/// What a delete has done so far: the paths it deleted for good and the ones it moved to the
/// Trash, each with its identity from just before.
#[derive(Default)]
struct Deleted {
    for_good: Vec<PathBuf>,
    trashed: Vec<(PathBuf, Option<Identity>)>,
}

impl Deleted {
    /// What the delete has done so far, as its selection. It copies the lists, so that a cancel
    /// which ends the delete after the run has read them still reports them.
    fn selection(this: &std::sync::Mutex<Self>) -> OperationSelection {
        let this = this
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        OperationSelection {
            deleted: this.for_good.clone(),
            trashed: this.trashed.clone(),
            ..OperationSelection::default()
        }
    }
}

/// Moves each of `paths` to the Trash `B`, with the handling of `perform_items`, and reports what
/// it did, also when it is cancelled, so that Undo can restore exactly the items it trashed.
async fn trash_paths<B: TrashExt + 'static>(
    paths: Vec<PathBuf>,
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
) -> Result<OperationSelection, OperationError> {
    let done = Arc::new(std::sync::Mutex::new(Deleted::default()));
    let (attempting, selecting) = (Arc::clone(&done), Arc::clone(&done));
    let result = perform_items(
        paths,
        msg_tx,
        controller.clone(),
        |path| (ItemAction::Delete, path.clone()),
        move |path: PathBuf, mode| {
            match mode {
                AttemptMode::Normal => {
                    let before = identity(&path);
                    B::trash(&path)?;
                    attempting
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .trashed
                        .push((path, before));
                }
                AttemptMode::Permanently => {
                    remove_path(path.clone()).map_err(|err| err.to_string())?;
                    attempting
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .for_good
                        .push(path);
                }
            }
            Ok::<(), String>(())
        },
        move |_| Deleted::selection(&selecting),
    )
    .await;
    match result {
        // A cancel reports what the delete had trashed, as a move's does, whether it stopped the
        // run or came once the run had ended.
        Err(_) if controller.is_cancelled() => Err(OperationError {
            kind: OperationErrorType::Cancelled {
                selection: Deleted::selection(&done),
            },
        }),
        other => other,
    }
}

/// Deletes each of `items` from the Trash `B` for good, with the handling of `perform_items`.
async fn purge_trash_items<B: TrashExt + 'static>(
    items: Vec<TrashItem>,
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
) -> Result<OperationSelection, OperationError> {
    perform_items(
        items,
        msg_tx,
        controller,
        |item| {
            (
                ItemAction::DeleteFromTrash(item.clone()),
                item.original_path.clone(),
            )
        },
        |item, _| B::purge(item),
        |_| OperationSelection::default(),
    )
    .await
}

/// Deletes everything the Trash `B` holds, listed on a blocking thread; a Trash that cannot be
/// listed fails the operation.
async fn empty_trash<B: TrashExt + 'static>(
    msg_tx: Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
) -> Result<OperationSelection, OperationError> {
    let items = compio::runtime::spawn_blocking(B::list)
        .await
        .map_err(operation_error_from_join)?
        .map_err(|e| OperationError::from_err(e, &controller))?;
    purge_trash_items::<B>(items, msg_tx, controller).await
}

/// Removes the file, link or folder at `path` for good.
fn remove_path(path: PathBuf) -> io::Result<()> {
    if path.is_symlink() || path.is_file() {
        fs::remove_file(path)
    } else if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "File to delete is not symlink, file or directory",
        ))
    }
}

/// An error of an archive step as the error of its item: a failure the user can skip, which leaves
/// the operation's state as it was, unless it is a cancel or a missing password, which end it.
fn item_failure(err: OperationError, controller: &Controller) -> StepError {
    match err.kind {
        OperationErrorType::Generic(message) if !controller.is_cancelled() => {
            StepError::Failed(message)
        }
        kind => StepError::Stop(OperationError { kind }),
    }
}

/// The error of a step run on a blocking thread, which must be `Send`: a failure of its item, or
/// a stop of the whole operation.
enum StepError {
    Failed(String),
    Stop(OperationError),
}

impl From<StepError> for Box<dyn Error> {
    fn from(err: StepError) -> Self {
        match err {
            StepError::Failed(message) => message.into(),
            StepError::Stop(stop) => Box::new(stop),
        }
    }
}

/// Extracts the archive `path` into a new folder in `to`, remembering the folder in `placed`. A
/// failed extract leaves no folder behind.
fn extract_archive(
    path: &Path,
    to: &Path,
    password: &Option<String>,
    controller: &Controller,
    placed: &std::sync::Mutex<HashMap<PathBuf, PathBuf>>,
    policy: &ErrorPolicy,
    msg_tx: &Arc<TokioMutex<Sender<Message>>>,
) -> Result<(), StepError> {
    // A name that is not valid UTF-8 is only the label of the folder, so its lossy form names it.
    let Some(file_name) = path.file_name().map(|f| f.to_string_lossy()) else {
        return Ok(());
    };
    let file_name = file_name.as_ref();
    // Without its extension `.zip` is empty, `..zip` is `.` and `...zip` is `..`: `to` itself or
    // the folder above rather than a new one, so such an archive's folder is named after its
    // whole name.
    let stem = get_directory_name(file_name);
    let folder_name = if is_entry_name(stem) { stem } else { file_name };
    let new_dir =
        reserve_folder(to, folder_name).map_err(|err| StepError::Failed(err.to_string()))?;
    // Each entry that fails asks, on this thread, as the archive itself does. Its skip is listed
    // only once the archive is extracted: a failed attempt removes its folder and is asked about
    // as a whole, and a retry asks about its entries again.
    let ask = ask_through(msg_tx.clone());
    let mut entry_skips = Vec::new();
    let mut on_entry_error = |entry: &archive::EntryFailure| {
        let failure = ItemFailure {
            action: ItemAction::Extract,
            path: path.to_path_buf(),
            to: new_dir.clone(),
            message: format!("{}: {}", entry.entry, entry.message),
            removal: false,
        };
        match futures::executor::block_on(item_error::answer_item_error(
            controller, policy, &ask, &failure,
        ))? {
            item_error::Answer::Skip => {
                entry_skips.push(failure);
                Ok(archive::EntryAnswer::Skip)
            }
            item_error::Answer::Retry | item_error::Answer::DeletePermanently => {
                Ok(archive::EntryAnswer::Retry)
            }
        }
    };
    let extracted = archive::extract(path, &new_dir, password, controller, &mut on_entry_error);
    drop(on_entry_error);
    match extracted {
        Ok(()) => {
            for skipped in entry_skips {
                policy.skip(skipped);
            }
            placed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path.to_path_buf(), new_dir);
            Ok(())
        }
        Err(err) => {
            let _ = remove_path(new_dir);
            Err(item_failure(err, controller))
        }
    }
}

/// Makes the folder `name` in `to`, or one named as its next free copy while `name` is taken,
/// and returns it. Making it claims the name, so no other extract picks it meanwhile and a failed
/// extract removes only the folder it made. It fails for a name that is not one entry of a folder,
/// and when each of the [`RESERVE_ATTEMPTS`] names it tries is taken.
fn reserve_folder(to: &Path, name: &str) -> io::Result<PathBuf> {
    reserve_folder_with(to, name, copy_unique_path)
}

/// [`reserve_folder`], with `copy` giving the next free copy of a taken name in `to`. A name
/// that is freed again before its copy is chosen is tried again.
fn reserve_folder_with(
    to: &Path,
    name: &str,
    copy: impl Fn(&Path, &Path) -> PathBuf,
) -> io::Result<PathBuf> {
    if !is_entry_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not the name of a folder"),
        ));
    }
    let base = to.join(name);
    let mut folder = base.clone();
    for _ in 0..RESERVE_ATTEMPTS {
        match fs::create_dir(&folder) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                folder = copy(&base, to);
            }
            result => return result.map(|()| folder),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// How many names a reservation tries before it gives up: a name is only ever taken again by
/// another program making that very name, so a few tries are all it takes.
const RESERVE_ATTEMPTS: usize = 100;

/// Whether `name` is one entry of a folder: not empty, `.` or `..`, and without a separator.
fn is_entry_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
}

/// The sources of a compress and everything under each folder among them, in the order they are
/// archived.
fn expand_sources(sources: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = sources.to_vec();
    for path in sources {
        if path.is_dir() {
            // A folder that cannot be read is listed itself, and fails its own check.
            paths.extend(
                WalkDir::new(path)
                    .into_iter()
                    .skip(1)
                    .filter_map(Result::ok)
                    .map(walkdir::DirEntry::into_path),
            );
        }
    }
    paths
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The sources of a compress, each once and without any that another source holds: the folder
/// that holds it brings it into the archive already.
fn outermost_sources(sources: &[PathBuf]) -> Vec<PathBuf> {
    let all: HashSet<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let mut seen = HashSet::new();
    sources
        .iter()
        .filter(|source| {
            !source
                .ancestors()
                .skip(1)
                .any(|folder| all.contains(folder))
        })
        .filter(|source| seen.insert(source.as_path()))
        .cloned()
        .collect()
}

/// The name of the entry that `path` becomes in an archive made in `folder` of `sources`, none
/// of which holds another: its path below `folder` when its source is in that folder, as a
/// selection from one folder is named, and otherwise its path below its source's own folder, so
/// that a source from another folder (a Recents or search selection) sits at the archive's top.
fn entry_name(folder: Option<&Path>, sources: &HashSet<PathBuf>, path: &Path) -> Option<PathBuf> {
    let source = path
        .ancestors()
        .find(|ancestor| sources.contains(*ancestor))?;
    let base = match folder {
        Some(folder) if source != folder && source.starts_with(folder) => folder,
        _ => source.parent()?,
    };
    path.strip_prefix(base).ok().map(Path::to_path_buf)
}

/// The entry names that the sources of an archive have taken: each source's own entry, and each
/// folder that one of them is in.
#[derive(Default)]
struct TakenNames {
    sources: HashSet<PathBuf>,
    folders: HashSet<PathBuf>,
}

impl TakenNames {
    /// Takes `entry`, the entry of a source, unless an earlier source's entry has its name, holds it
    /// or is in it; then gives the name that clashes. One name is one entry, and a file cannot
    /// also be the folder of another entry.
    fn take(&mut self, entry: &Path) -> Result<(), PathBuf> {
        if let Some(name) = entry.ancestors().find(|name| self.sources.contains(*name)) {
            return Err(name.to_path_buf());
        }
        if self.folders.contains(entry) {
            return Err(entry.to_path_buf());
        }
        self.folders
            .extend(entry.ancestors().skip(1).map(Path::to_path_buf));
        self.sources.insert(entry.to_path_buf());
        Ok(())
    }
}

/// Whether `path` can be read into an archive, through a symbolic link as the archive's writer
/// reads it: a file opens and a folder lists. Neither writer can archive anything else. A zip also
/// needs the entry's name to be UTF-8, which a tar names with the bytes of the path.
fn check_archivable(
    path: &Path,
    archive_type: crate::app::ArchiveType,
    entry: Option<&Path>,
) -> io::Result<()> {
    if archive_type == crate::app::ArchiveType::Zip
        && let Some(relative) = entry
        && relative.to_str().is_none()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "path {} cannot be represented in a ZIP archive",
                path.display()
            ),
        ));
    }
    let metadata = fs::metadata(path)?;
    if metadata.is_dir() {
        fs::read_dir(path).map(drop)
    } else if metadata.is_file() {
        fs::File::open(path).map(drop)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{} cannot be archived", path.display()),
        ))
    }
}

fn get_directory_name(file_name: &str) -> &str {
    // TODO: Chain with COMPOUND_EXTENSIONS once more formats are supported
    for ext in crate::archive::SUPPORTED_EXTENSIONS {
        if let Some(stripped) = file_name.strip_suffix(ext) {
            return stripped;
        }
    }
    file_name
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ReplaceResult {
    Replace(bool),
    KeepBoth,
    Skip(bool),
    Cancel,
}

async fn copy_or_move(
    paths: Vec<PathBuf>,
    to: PathBuf,
    method: Method,
    msg_tx: &Arc<TokioMutex<Sender<Message>>>,
    controller: Controller,
) -> Result<OperationSelection, OperationError> {
    let msg_tx = msg_tx.clone();
    let controller_c = controller.clone();

    compio::runtime::spawn(async move {
        let controller = controller_c;
        log::info!(
            "{} {:?} to {}",
            match method {
                Method::Copy => "Copy",
                Method::Move { .. } => "Move",
            },
            paths,
            to.display()
        );

        // Handle duplicate file names by renaming paths
        let from_to_pairs_iter = paths
            .into_iter()
            .zip(std::iter::repeat(to.as_path()))
            .filter_map(|(from, to)| {
                if matches!(method, Method::Copy)
                    && from
                        .parent()
                        .is_some_and(|parent| is_same_folder(parent, to))
                {
                    // `from`'s parent is `to`, by path or by what both reach on disk, which means
                    // we're copying to the same directory (duplicating files)
                    let to = copy_unique_path(&from, to);
                    Some((from, to))
                } else if let Some(name) = from.file_name() {
                    let to = to.join(name);
                    Some((from, to))
                } else {
                    //TODO: how to handle from missing file name?
                    None
                }
            });

        // Attempt quick and simple renames
        //TODO: allow rename to be used for directories in recursive context?

        // The sources renamed whole, and the pairs left to move item by item.
        let (renamed_pairs, from_to_pairs): (Vec<(PathBuf, PathBuf)>, Vec<(PathBuf, PathBuf)>) =
            if matches!(method, Method::Move { .. }) {
                // One rename at a time, so that each check sees the names earlier renames took.
                stream::iter(from_to_pairs_iter)
                    .then(|(from, to)| async move {
                        //TODO: show replace dialog here?
                        // A taken name goes to the path that asks without a rename, which would
                        // report a path moved onto itself as renamed.
                        if name_is_taken(&to) {
                            return ControlFlow::Continue((from, to));
                        }

                        match rename_noreplace_where_supported(&from, &to).await {
                            Ok(()) => {
                                log::info!("renamed {} to {}", from.display(), to.display());
                                ControlFlow::Break((from, to))
                            }
                            Err(err) => {
                                log::info!(
                                    "failed to rename {} to {}, fallback to recursive move: {}",
                                    from.display(),
                                    to.display(),
                                    err
                                );
                                ControlFlow::Continue((from, to))
                            }
                        }
                    })
                    .fold(
                        (Vec::new(), Vec::new()),
                        |(mut renamed, mut pairs), pair| async move {
                            match pair {
                                ControlFlow::Break(renamed_pair) => renamed.push(renamed_pair),
                                ControlFlow::Continue(from_to) => pairs.push(from_to),
                            }
                            (renamed, pairs)
                        },
                    )
                    .await
            } else {
                (Vec::new(), from_to_pairs_iter.collect())
            };

        // What the renames placed is this operation's own: no later conflict replaces it.
        let renamed: Vec<PathBuf> = renamed_pairs.iter().map(|(from, _)| from.clone()).collect();
        let mut context =
            Context::new(controller.clone()).placed(renamed_pairs.into_iter().map(|(_, to)| to));

        {
            let controller = controller.clone();
            context = context.on_progress(move |_op, progress| {
                let item_progress = match progress.total_bytes {
                    Some(total_bytes) => {
                        if total_bytes == 0 {
                            1.0
                        } else {
                            progress.current_bytes as f32 / total_bytes as f32
                        }
                    }
                    None => 0.0,
                };
                let total_progress =
                    (item_progress + progress.current_ops as f32) / progress.total_ops as f32;
                controller.set_progress(total_progress);
            });
        }

        {
            let msg_tx = msg_tx.clone();
            context = context.on_replace(move |op, conflict_count| {
                let msg_tx = msg_tx.clone();
                Box::pin(handle_replace(
                    msg_tx,
                    op.from.clone(),
                    op.to.clone(),
                    true,
                    conflict_count,
                    op.offers_keep_both(),
                ))
            });
        }

        {
            let msg_tx = msg_tx.clone();
            context = context.on_error(move |failure| {
                Box::pin(handle_item_error(msg_tx.clone(), failure.clone()))
            });
        }

        let result = context.recursive_copy_or_move(from_to_pairs, method).await;
        let (mut selection, failures) = context.into_outcome();
        selection.moved.extend(renamed);
        // A cancel from the progress panel or the item error dialog ends the walk with an error;
        // like one in the replace dialog it keeps what the move had already done.
        let flow = match result {
            Ok(flow) => flow,
            Err(_) if controller.is_cancelled() => {
                return Err(OperationError {
                    kind: OperationErrorType::Cancelled { selection },
                });
            }
            // A failure after some sources were renamed whole keeps what the move did.
            Err(OperationError {
                kind: OperationErrorType::Generic(message),
            }) if !selection.moved.is_empty() || !selection.kept_both.is_empty() => {
                return Err(OperationError {
                    kind: OperationErrorType::Failed { message, selection },
                });
            }
            Err(err) => return Err(err),
        };
        if flow == OpFlow::Cancelled {
            // A cancel in the replace dialog leaves the rest of the items unrun, so neither a
            // success nor a list of the skipped ones alone would show them.
            controller.cancel();
            Err(OperationError {
                kind: OperationErrorType::Cancelled { selection },
            })
        } else if failures.is_empty() {
            Ok(selection)
        } else {
            end_with_skips(&controller, failures, selection).await
        }
    })
    .await
    .map_err(operation_error_from_join)?
}

pub const SYNC_BATCH: usize = 64;

/// Sync file descriptor wrappers to disk.
pub async fn sync_to_disk(fds: Vec<(compio::fs::File, PathBuf)>) -> Result<(), SyncError> {
    // Sync files and dirs to disk.
    // Each future is attempted to be driven to conclusion which is why the results are collected
    // rather than using try_collect(). try_collect() short circuits.
    let errors: Vec<_> = stream::iter(fds.into_iter().map(|(fd, path)| async move {
        // See write(2) which recommends fsync before closing to ensure write errors propagate.
        if let Err(e) = fd.sync_all().await {
            // Slightly ugly because borrowck wants path to be cloned.
            return Some((e, path));
        }
        // close(2) is unlikely to fail after fsync.
        fd.close().await.err().map(|e| (e, path))
    }))
    .buffer_unordered(32)
    .filter_map(futures::future::ready)
    .collect()
    .await;

    if errors.is_empty() {
        Ok(())
    } else {
        Err(SyncError(errors.into_boxed_slice()))
    }
}

#[derive(Debug)]
pub struct SyncError(pub Box<[(io::Error, PathBuf)]>);

impl Display for SyncError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(f, "failed to sync files to disk\n")?;
        for (e, path) in &self.0 {
            writeln!(f, "{e}: {path:?}")?;
        }

        Ok(())
    }
}

impl std::error::Error for SyncError {}

/// Whether something already holds `path`'s name: a symlink does even when it dangles.
fn name_is_taken(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Whether `a` and `b` name one folder: the same path, or two paths that reach one folder on disk,
/// as through a link to it, a second mount of it or a drive that ignores letter case.
fn is_same_folder(a: &Path, b: &Path) -> bool {
    let folder = |path: &Path| -> Option<Identity> { identity_of(&fs::metadata(path).ok()?) };
    a == b || folder(a).is_some_and(|identity| folder(b) == Some(identity))
}

pub fn copy_unique_path(from: &Path, to: &Path) -> PathBuf {
    copy_unique_path_avoiding(from, to, &HashSet::new())
}

/// Like `copy_unique_path`, and also never a path whose `planned_key` is in `planned`: the
/// destinations of the items of the same operation.
fn copy_unique_path_avoiding(from: &Path, to: &Path, planned: &HashSet<String>) -> PathBuf {
    match from.file_name() {
        Some(name) => unique_path_in_avoiding(to, name, from.is_dir(), planned),
        None => to.to_owned(),
    }
}

/// The key under which an operation plans a destination: its path without the code points that
/// Unicode marks as default ignorable, upper-cased, then decomposed and case-folded, so that names
/// which a drive that ignores letter case holds as one item share a key. FAT and exFAT drives
/// compare names upper-cased; a case-folding ext4 or f2fs folder compares them decomposed and
/// case-folded and skips default ignorable code points, so that ß and SS are one name there, and
/// so are an é written as one code point and one written as two, and a name with a zero-width
/// space and one without. On a drive that tells such names apart, avoiding one only skips a free
/// number.
fn planned_key(path: &Path) -> String {
    let ignorable = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let visible: String = path
        .to_string_lossy()
        .chars()
        .filter(|&c| !ignorable.contains(c))
        .collect();
    let nfd = DecomposingNormalizer::new_nfd();
    let upper = visible.to_uppercase();
    let folded = CaseMapper::new()
        .fold_string(&nfd.normalize(&upper))
        .into_owned();
    nfd.normalize(&folded).into_owned()
}

/// A path in `folder` for an item called `name` that nothing holds: the name itself while it is
/// free, else the name numbered as a copy, a folder's after the whole name and a file's before
/// its extension.
fn unique_path_in(folder: &Path, name: &OsStr, is_dir: bool) -> PathBuf {
    unique_path_in_avoiding(folder, name, is_dir, &HashSet::new())
}

fn unique_path_in_avoiding(
    folder: &Path,
    name: &OsStr,
    is_dir: bool,
    planned: &HashSet<String>,
) -> PathBuf {
    // List of compound extensions to check
    const COMPOUND_EXTENSIONS: &[&str] = &[
        ".tar.gz",
        ".tar.bz2",
        ".tar.xz",
        ".tar.zst",
        ".tar.lz",
        ".tar.lzma",
        ".tar.sz",
        ".tar.lzo",
        ".tar.br",
        ".tar.Z",
        ".tar.pz",
    ];

    let mut to = folder.to_owned();
    if let Some(file_name) = name.to_str() {
        let name = Path::new(name);
        let (stem, ext) = if is_dir {
            (file_name.to_string(), None)
        } else {
            let file_name = file_name.to_string();
            COMPOUND_EXTENSIONS
                .iter()
                .copied()
                .find(|&ext| file_name.ends_with(ext))
                .map(|ext| {
                    (
                        file_name.strip_suffix(ext).unwrap().to_string(),
                        Some(ext[1..].to_string()),
                    )
                })
                .unwrap_or_else(|| {
                    name.file_stem()
                        .and_then(|s| s.to_str())
                        .map_or((file_name, None), |stem| {
                            (
                                stem.to_string(),
                                name.extension()
                                    .and_then(|e| e.to_str())
                                    .map(str::to_string),
                            )
                        })
                })
        };

        for n in 0.. {
            let new_name = if n == 0 {
                file_name.to_string()
            } else {
                match ext {
                    Some(ref ext) => format!("{} ({} {}).{}", stem, fl!("copy_noun"), n, ext),
                    None => format!("{} ({} {})", stem, fl!("copy_noun"), n),
                }
            };

            to.push(&new_name);

            if !name_is_taken(&to) && !planned.contains(&planned_key(&to)) {
                break;
            }
            // Continue if a copy with index exists
            to.pop();
        }
    }
    to
}

fn file_name(path: &Path) -> Cow<'_, str> {
    path.file_name()
        .map_or_else(|| fl!("unknown-folder").into(), |x| x.to_string_lossy())
}

fn parent_name(path: &Path) -> Cow<'_, str> {
    let Some(parent) = path.parent() else {
        return fl!("unknown-folder").into();
    };

    file_name(parent)
}

fn paths_parent_name(paths: &[PathBuf]) -> Cow<'_, str> {
    let Some(first_path) = paths.first() else {
        return fl!("unknown-folder").into();
    };

    let Some(parent) = first_path.parent() else {
        return fl!("unknown-folder").into();
    };

    for path in paths {
        //TODO: is it possible to have different parents, and what should be returned?
        if path.parent() != Some(parent) {
            return fl!("unknown-folder").into();
        }
    }

    file_name(parent)
}

#[derive(Clone, Debug, Default)]
pub struct OperationSelection {
    // Paths to ignore if they are already selected
    pub ignored: Vec<PathBuf>,
    // Paths to select
    pub selected: Vec<PathBuf>,
    // Sources a move was given that it removed: renamed whole, or moved item by item and then
    // removed. One it kept, or copied onto another device, is not here, nor one in `kept_both`.
    pub moved: Vec<PathBuf>,
    // Items a move removed after Keep both had put them under another name, at any depth, each
    // with that name.
    pub kept_both: Vec<(PathBuf, PathBuf)>,
    // Paths a delete to the Trash deleted for good instead, at the user's Delete permanently.
    pub deleted: Vec<PathBuf>,
    // Paths a delete moved to the Trash, each with the device and inode it had just before, which
    // the trashed item keeps (a trash takes an item by rename), so that Undo finds this delete's
    // item. None where the identity could not be read.
    pub trashed: Vec<(PathBuf, Option<Identity>)>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
    /// Compress files
    Compress {
        paths: Vec<PathBuf>,
        to: PathBuf,
        archive_type: ArchiveType,
        password: Option<String>,
    },
    /// Copy items
    Copy {
        paths: Vec<PathBuf>,
        to: PathBuf,
    },
    /// Move items to the trash
    Delete {
        paths: Vec<PathBuf>,
    },
    /// Delete a path from the trash
    DeleteTrash {
        items: Vec<TrashItem>,
    },
    /// Empty the trash
    EmptyTrash,
    /// Uncompress files
    Extract {
        paths: Box<[PathBuf]>,
        to: PathBuf,
        password: Option<String>,
    },
    /// Move items
    Move {
        paths: Vec<PathBuf>,
        to: PathBuf,
        cross_device_copy: bool,
    },
    NewFile {
        path: PathBuf,
    },
    NewFolder {
        path: PathBuf,
    },
    /// Permanently delete items, skipping the trash
    PermanentlyDelete {
        paths: Box<[PathBuf]>,
    },
    RemoveFromRecents {
        paths: Box<[PathBuf]>,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    /// Restore a path from the trash
    Restore {
        items: Vec<TrashItem>,
    },
    /// Set executable and launch
    SetExecutableAndLaunch {
        path: PathBuf,
    },
    /// Set permissions
    SetPermissions {
        path: PathBuf,
        mode: u32,
    },
}

#[derive(Clone, Debug)]
pub enum OperationErrorType {
    Generic(String),
    /// An extract stopped at `archive`, which needs its password, after skipping `skipped`.
    PasswordRequired {
        archive: PathBuf,
        skipped: Vec<item_error::ItemFailure>,
    },
    /// An operation left these items behind and finished the rest, selecting what it did.
    Skipped {
        failures: Vec<item_error::ItemFailure>,
        selection: OperationSelection,
    },
    /// An operation cancelled, with what it did before the cancel.
    Cancelled {
        selection: OperationSelection,
    },
    /// An operation failed outright after doing part of its work, which stands: a move that
    /// renamed some sources whole before it failed.
    Failed {
        message: String,
        selection: OperationSelection,
    },
}
#[derive(Clone, Debug)]
pub struct OperationError {
    pub kind: OperationErrorType,
}

impl OperationError {
    pub fn from_state(state: ControllerState, controller: &Controller) -> Self {
        let message = if state == ControllerState::Failed {
            controller.fail_unless_cancelled();
            fl!("failed")
        } else {
            controller.cancel();
            fl!("cancelled")
        };

        Self {
            kind: OperationErrorType::Generic(message),
        }
    }

    pub fn from_err<T: ToString>(err: T, controller: &Controller) -> Self {
        // An error that a cancel caused, such as a read the cancel stopped, leaves it cancelled.
        controller.fail_unless_cancelled();

        Self {
            kind: OperationErrorType::Generic(err.to_string()),
        }
    }

    pub fn from_kind(kind: OperationErrorType, controller: &Controller) -> Self {
        controller.fail_unless_cancelled();
        Self { kind }
    }

    pub fn from_msg(m: impl Into<String>) -> Self {
        Self {
            kind: OperationErrorType::Generic(m.into()),
        }
    }
}

impl std::error::Error for OperationError {}

impl std::fmt::Display for OperationError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            OperationErrorType::Generic(s) | OperationErrorType::Failed { message: s, .. } => {
                s.fmt(f)
            }
            OperationErrorType::PasswordRequired { skipped, .. } => {
                f.write_str("Password required")?;
                if !skipped.is_empty() {
                    write!(f, "\n{}", fl!("items-skipped", items = skipped.len()))?;
                }
                for failure in skipped {
                    write!(f, "\n{}: {}", failure.path.display(), failure.message)?;
                }
                Ok(())
            }
            OperationErrorType::Cancelled { .. } => f.write_str(&fl!("cancelled")),
            OperationErrorType::Skipped { failures, .. } => {
                f.write_str(&fl!("items-skipped", items = failures.len()))?;
                for failure in failures {
                    write!(f, "\n{}: {}", failure.path.display(), failure.message)?;
                }
                Ok(())
            }
        }
    }
}

impl Operation {
    pub fn pending_text(&self, ratio: f32, state: ControllerState) -> String {
        let percent = (ratio * 100.0) as i32;
        let progress = || match state {
            ControllerState::Running => fl!("progress", percent = percent),
            ControllerState::Paused => fl!("progress-paused", percent = percent),
            ControllerState::Cancelled => fl!("progress-cancelled", percent = percent),
            ControllerState::Failed => fl!("progress-failed", percent = percent),
        };
        match self {
            Self::Compress { paths, to, .. } => fl!(
                "compressing",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to),
                progress = progress()
            ),
            Self::Copy { paths, to } => fl!(
                "copying",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to),
                progress = progress()
            ),
            Self::Delete { paths } => fl!(
                "moving",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = fl!("trash"),
                progress = progress()
            ),
            Self::DeleteTrash { items } => {
                fl!("deleting", items = items.len(), progress = progress())
            }
            Self::EmptyTrash => fl!("emptying-trash", progress = progress()),
            Self::Extract {
                paths,
                to,
                password: _,
            } => fl!(
                "extracting",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to),
                progress = progress()
            ),
            Self::Move { paths, to, .. } => fl!(
                "moving",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to),
                progress = progress()
            ),
            Self::NewFile { path } => fl!(
                "creating",
                name = file_name(path),
                parent = parent_name(path)
            ),
            Self::NewFolder { path } => fl!(
                "creating",
                name = file_name(path),
                parent = parent_name(path)
            ),
            Self::PermanentlyDelete { paths } => fl!("permanently-deleting", items = paths.len()),
            Self::Rename { from, to } => {
                fl!("renaming", from = file_name(from), to = file_name(to))
            }
            Self::RemoveFromRecents { paths } => fl!("removing-from-recents", items = paths.len()),
            Self::Restore { items } => fl!("restoring", items = items.len(), progress = progress()),
            Self::SetExecutableAndLaunch { path } => {
                fl!("setting-executable-and-launching", name = file_name(path))
            }
            Self::SetPermissions { path, mode } => {
                fl!(
                    "setting-permissions",
                    name = file_name(path),
                    mode = format!("{:#03o}", mode)
                )
            }
        }
    }

    /// The operation as a failure names it, in plain words.
    pub fn failed_text(&self) -> String {
        match self {
            Self::Compress { paths, to, .. } => fl!(
                "failed-compress",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::Copy { paths, to } => fl!(
                "failed-copy",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::Delete { paths } => fl!(
                "failed-move",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = fl!("trash")
            ),
            Self::DeleteTrash { items } => fl!("failed-delete-trash", items = items.len()),
            Self::EmptyTrash => fl!("failed-empty-trash"),
            Self::Extract {
                paths,
                to,
                password: _,
            } => fl!(
                "failed-extract",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::Move { paths, to, .. } => fl!(
                "failed-move",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::NewFile { path } | Self::NewFolder { path } => fl!(
                "failed-create",
                name = file_name(path),
                parent = parent_name(path)
            ),
            Self::PermanentlyDelete { paths } => {
                fl!("failed-permanently-delete", items = paths.len())
            }
            Self::RemoveFromRecents { paths } => {
                fl!("failed-remove-from-recents", items = paths.len())
            }
            Self::Rename { from, to } => {
                fl!("failed-rename", from = file_name(from), to = file_name(to))
            }
            Self::Restore { items } => fl!("failed-restore", items = items.len()),
            Self::SetExecutableAndLaunch { path } => {
                fl!("failed-set-executable-and-launch", name = file_name(path))
            }
            Self::SetPermissions { path, mode } => fl!(
                "failed-set-permissions",
                name = file_name(path),
                mode = format!("{:#03o}", mode)
            ),
        }
    }

    pub fn completed_text(&self) -> String {
        match self {
            Self::Compress { paths, to, .. } => fl!(
                "compressed",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::Copy { paths, to } => fl!(
                "copied",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::Delete { paths } => fl!(
                "moved",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = fl!("trash")
            ),
            Self::DeleteTrash { items } => fl!("deleted", items = items.len()),
            Self::EmptyTrash => fl!("emptied-trash"),
            Self::Extract {
                paths,
                to,
                password: _,
            } => fl!(
                "extracted",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::Move { paths, to, .. } => fl!(
                "moved",
                items = paths.len(),
                from = paths_parent_name(paths),
                to = file_name(to)
            ),
            Self::NewFile { path } => fl!(
                "created",
                name = file_name(path),
                parent = parent_name(path)
            ),
            Self::NewFolder { path } => fl!(
                "created",
                name = file_name(path),
                parent = parent_name(path)
            ),
            Self::PermanentlyDelete { paths } => fl!("permanently-deleted", items = paths.len()),
            Self::RemoveFromRecents { paths } => fl!("removed-from-recents", items = paths.len()),
            Self::Rename { from, to } => fl!("renamed", from = file_name(from), to = file_name(to)),
            Self::Restore { items } => fl!("restored", items = items.len()),
            Self::SetExecutableAndLaunch { path } => {
                fl!("set-executable-and-launched", name = file_name(path))
            }
            Self::SetPermissions { path, mode } => {
                fl!(
                    "set-permissions",
                    name = file_name(path),
                    mode = format!("{:#03o}", mode)
                )
            }
        }
    }

    pub const fn show_progress_notification(&self) -> bool {
        // Long running operations show a progress notification
        match self {
            Self::Compress { .. }
            | Self::Copy { .. }
            | Self::Delete { .. }
            | Self::DeleteTrash { .. }
            | Self::EmptyTrash
            | Self::Extract { .. }
            | Self::Move { .. }
            | Self::PermanentlyDelete { .. }
            | Self::Restore { .. } => true,
            Self::NewFile { .. }
            | Self::NewFolder { .. }
            | Self::RemoveFromRecents { .. }
            | Self::Rename { .. }
            | Self::SetExecutableAndLaunch { .. }
            | Self::SetPermissions { .. } => false,
        }
    }

    pub fn toast(&self) -> Option<String> {
        match self {
            Self::Compress { .. } => Some(self.completed_text()),
            Self::Delete { .. } => Some(self.completed_text()),
            Self::Extract { .. } => Some(self.completed_text()),
            //TODO: more toasts
            _ => None,
        }
    }

    /// Perform the operation
    pub async fn perform(
        self,
        msg_tx: &Arc<TokioMutex<Sender<Message>>>,
        controller: Controller,
    ) -> Result<OperationSelection, OperationError> {
        let controller_clone = controller.clone();

        //TODO: IF ERROR, RETURN AN Operation THAT CAN UNDO THE CURRENT STATE
        let paths: Result<OperationSelection, OperationError> = match self {
            Self::Compress {
                paths,
                to,
                archive_type,
                password,
            } => {
                let controller_c = controller.clone();
                let sources = paths;
                let outermost = outermost_sources(&sources);
                let named = Arc::new(outermost.iter().cloned().collect::<HashSet<_>>());
                let folder = to.parent().map(Path::to_path_buf);
                // The items whose last attempt failed, of which one the user skipped takes what is
                // under it with it, unasked; and the entry names taken.
                let failed = Arc::new(std::sync::Mutex::new(HashSet::<PathBuf>::new()));
                let taken = Arc::new(std::sync::Mutex::new(TakenNames::default()));
                let run = {
                    let msg_tx = msg_tx.clone();
                    let controller = controller.clone();
                    let named = Arc::clone(&named);
                    let folder = folder.clone();
                    let failed = Arc::clone(&failed);
                    let taken = Arc::clone(&taken);
                    compio::runtime::spawn(async move {
                        run_items(
                            expand_sources(&outermost),
                            &controller,
                            ask_through(msg_tx),
                            |path| (ItemAction::Compress, path.clone()),
                            |path, _| {
                                let named = Arc::clone(&named);
                                let folder = folder.clone();
                                let failed = Arc::clone(&failed);
                                let taken = Arc::clone(&taken);
                                async move {
                                    {
                                        let mut failed = lock(&failed);
                                        // An item attempted again is not skipped.
                                        failed.remove(&path);
                                        if path
                                            .ancestors()
                                            .skip(1)
                                            .any(|above| failed.contains(above))
                                        {
                                            return Ok(());
                                        }
                                    }
                                    let entry = entry_name(folder.as_deref(), &named, &path);
                                    let archive_path = path.clone();
                                    let checked = compio::runtime::spawn_blocking(move || {
                                        check_archivable(
                                            &archive_path,
                                            archive_type,
                                            entry.as_deref(),
                                        )
                                        .map(|()| entry)
                                    })
                                    .await
                                    .map_err(join_failure)?;
                                    let refusal = match checked {
                                        // Only a source's own entry is checked: what is under a
                                        // source is named below that entry, which no other
                                        // source's entry has, holds or is in.
                                        Ok(Some(entry)) if named.contains(&path) => lock(&taken)
                                            .take(&entry)
                                            .err()
                                            .map(|name| {
                                                io::Error::new(
                                                    io::ErrorKind::AlreadyExists,
                                                    format!(
                                                        "an item named {} is already in the archive",
                                                        name.display()
                                                    ),
                                                )
                                            }),
                                        Ok(_) => None,
                                        Err(err) => Some(err),
                                    };
                                    let Some(err) = refusal else {
                                        return Ok(());
                                    };
                                    lock(&failed).insert(path);
                                    Err(Box::<dyn Error>::from(err))
                                }
                            },
                        )
                        .await
                    })
                    .await
                    .map_err(operation_error_from_join)??
                };
                let (mut paths, failures) = (run.done, run.failures);
                let failed = std::mem::take(&mut *lock(&failed));
                paths.retain(|path| !path.ancestors().skip(1).any(|above| failed.contains(above)));
                let selection = if paths.is_empty() && !failures.is_empty() {
                    OperationSelection::default()
                } else {
                    compio::runtime::spawn_blocking(
                        move || -> Result<OperationSelection, OperationError> {
                            let controller = controller_c;
                            let op_sel = OperationSelection {
                                deleted: Vec::new(),
                                ignored: sources,
                                selected: vec![to.clone()],
                                moved: Vec::new(),
                                kept_both: Vec::new(),
                                trashed: Vec::new(),
                            };

                            let mut staged = crate::atomic_file::stage(&to)
                                .map_err(|e| OperationError::from_err(e, &controller))?;
                            match archive_type {
                                ArchiveType::Tgz => {
                                    let writer = io::BufWriter::new(staged.as_file_mut());
                                    let encoder = flate2::write::GzEncoder::new(
                                        writer,
                                        flate2::Compression::default(),
                                    );
                                    let mut archive = tar::Builder::new(encoder);

                                    let total_paths = paths.len();
                                    for (i, path) in paths.iter().enumerate() {
                                        futures::executor::block_on(async {
                                            controller.check().await.map_err(|e| {
                                                OperationError::from_state(e, &controller)
                                            })
                                        })?;

                                        controller.set_progress((i as f32) / total_paths as f32);

                                        let relative_path =
                                            entry_name(folder.as_deref(), &named, path)
                                                .ok_or_else(|| {
                                                    OperationError::from_err(
                                                        format!(
                                                            "{} is not under a source",
                                                            path.display()
                                                        ),
                                                        &controller,
                                                    )
                                                })?;
                                        archive
                                            .append_path_with_name(path, relative_path)
                                            .map_err(|e| {
                                                OperationError::from_err(e, &controller)
                                            })?;
                                    }

                                    archive
                                        .into_inner()
                                        .and_then(flate2::write::GzEncoder::finish)
                                        .and_then(|mut writer| writer.flush())
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
                                }
                                ArchiveType::Zip => {
                                    let writer = io::BufWriter::new(staged.as_file_mut());
                                    let mut archive = zip::ZipWriter::new(writer);

                                    let total_paths = paths.len();
                                    let mut buffer = vec![0; 4 * 1024 * 1024];
                                    for (i, path) in paths.iter().enumerate() {
                                        futures::executor::block_on(async {
                                            controller.check().await.map_err(|s| {
                                                OperationError::from_state(s, &controller)
                                            })
                                        })?;

                                        controller.set_progress((i as f32) / total_paths as f32);

                                        let mut zip_options =
                                            zip::write::SimpleFileOptions::default();
                                        if password.is_some() {
                                            zip_options = zip_options.with_aes_encryption(
                                                Aes256,
                                                password.as_deref().unwrap(),
                                            );
                                        }
                                        let relative_path =
                                            entry_name(folder.as_deref(), &named, path)
                                                .ok_or_else(|| {
                                                    OperationError::from_err(
                                                        format!(
                                                            "{} is not under a source",
                                                            path.display()
                                                        ),
                                                        &controller,
                                                    )
                                                })?;
                                        let relative_path =
                                        relative_path.to_str().ok_or_else(|| {
                                            let message = format!(
                                                "path {} cannot be represented in a ZIP archive",
                                                path.display()
                                            );
                                            OperationError::from_err(message, &controller)
                                        })?;
                                        let mut file = fs::File::open(path).map_err(|e| {
                                            OperationError::from_err(e, &controller)
                                        })?;
                                        let metadata = file.metadata().map_err(|e| {
                                            OperationError::from_err(e, &controller)
                                        })?;

                                        if let Ok(modified) = metadata.modified()
                                            && let Some(last_modified) =
                                                archive::system_time_to_zip_date_time(modified)
                                        {
                                            zip_options =
                                                zip_options.last_modified_time(last_modified);
                                        }

                                        #[cfg(unix)]
                                        {
                                            use std::os::unix::fs::MetadataExt;
                                            let mode = metadata.mode();
                                            zip_options = zip_options.unix_permissions(mode);
                                        }

                                        if path.is_file() {
                                            let total = metadata.len();
                                            if total >= 4 * 1024 * 1024 * 1024 {
                                                // The large file option must be enabled for files above 4 GiB
                                                zip_options = zip_options.large_file(true);
                                            }
                                            archive
                                                .start_file(relative_path, zip_options)
                                                .map_err(|e| {
                                                    OperationError::from_err(e, &controller)
                                                })?;
                                            let mut current = 0;
                                            loop {
                                                futures::executor::block_on(async {
                                                    controller.check().await.map_err(|s| {
                                                        OperationError::from_state(s, &controller)
                                                    })
                                                })?;

                                                let count =
                                                    file.read(&mut buffer).map_err(|e| {
                                                        OperationError::from_err(e, &controller)
                                                    })?;
                                                if count == 0 {
                                                    break;
                                                }
                                                archive.write_all(&buffer[..count]).map_err(
                                                    |e| OperationError::from_err(e, &controller),
                                                )?;
                                                current += count;

                                                let file_progress = current as f32 / total as f32;
                                                let total_progress =
                                                    (i as f32 + file_progress) / total_paths as f32;
                                                controller.set_progress(total_progress);
                                            }
                                        } else {
                                            archive
                                                .add_directory(relative_path, zip_options)
                                                .map_err(|e| {
                                                    OperationError::from_err(e, &controller)
                                                })?;
                                        }
                                    }

                                    archive
                                        .finish()
                                        .map_err(|e| OperationError::from_err(e, &controller))?
                                        .flush()
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
                                }
                            }

                            staged
                                .as_file()
                                .sync_all()
                                .map_err(|e| OperationError::from_err(e, &controller))?;
                            futures::executor::block_on(controller.check())
                                .map_err(|e| OperationError::from_state(e, &controller))?;
                            staged
                                .persist_noclobber(&to)
                                .map_err(|e| OperationError::from_err(e.error, &controller))?;

                            Ok(op_sel)
                        },
                    )
                    .await
                    .map_err(operation_error_from_join)??
                };
                if failures.is_empty() {
                    Ok(selection)
                } else {
                    end_with_skips(&controller, failures, selection).await
                }
            }
            Self::Copy { paths, to } => {
                copy_or_move(paths, to, Method::Copy, msg_tx, controller).await
            }
            Self::Delete { paths } => {
                trash_paths::<Trash>(paths, msg_tx.clone(), controller.clone()).await
            }
            Self::DeleteTrash { items } => {
                purge_trash_items::<Trash>(items, msg_tx.clone(), controller.clone()).await
            }
            Self::EmptyTrash => empty_trash::<Trash>(msg_tx.clone(), controller.clone()).await,
            Self::Extract {
                paths,
                to,
                password,
            } => {
                let policy = ErrorPolicy::default();
                let entry_policy = policy.clone();
                let stop_policy = policy.clone();
                let placed = Arc::new(std::sync::Mutex::new(HashMap::new()));
                let placing = Arc::clone(&placed);
                let extract_controller = controller.clone();
                let asking = msg_tx.clone();
                perform_items_with(
                    policy,
                    paths.into_vec(),
                    msg_tx.clone(),
                    controller.clone(),
                    |path| (ItemAction::Extract, path.clone()),
                    move |path: PathBuf, _| {
                        extract_archive(
                            &path,
                            &to,
                            &password,
                            &extract_controller,
                            &placing,
                            &entry_policy,
                            &asking,
                        )
                    },
                    move |done| {
                        let placed = placed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut selection = OperationSelection::default();
                        for path in done {
                            if let Some(new_dir) = placed.get(&path) {
                                selection.ignored.push(path);
                                selection.selected.push(new_dir.clone());
                            }
                        }
                        selection
                    },
                )
                .await
                .map_err(|mut err| {
                    // The stop for a password ends the run before its skip list is taken, so the
                    // items skipped until then go with it.
                    if let OperationErrorType::PasswordRequired { skipped, .. } = &mut err.kind {
                        *skipped = stop_policy.into_skipped();
                    }
                    err
                })
            }
            Self::Move {
                paths,
                to,
                cross_device_copy,
            } => {
                copy_or_move(
                    paths,
                    to,
                    Method::Move { cross_device_copy },
                    msg_tx,
                    controller,
                )
                .await
            }
            Self::NewFolder { path } => {
                let controller_clone = controller.clone();
                compio::runtime::spawn(async move {
                    let controller = controller_clone;
                    controller
                        .check()
                        .await
                        .map_err(|s| OperationError::from_state(s, &controller))?;
                    compio::fs::create_dir(&path)
                        .await
                        .map_err(|e| OperationError::from_err(e, &controller))?;
                    Result::<_, OperationError>::Ok(OperationSelection {
                        deleted: Vec::new(),
                        ignored: Vec::new(),
                        selected: vec![path],
                        moved: Vec::new(),
                        kept_both: Vec::new(),
                        trashed: Vec::new(),
                    })
                })
            }
            .await
            .map_err(operation_error_from_join)?,
            Self::NewFile { path } => {
                let controller_clone = controller.clone();
                compio::runtime::spawn(async move {
                    let controller = controller_clone;
                    controller
                        .check()
                        .await
                        .map_err(|s| OperationError::from_state(s, &controller))?;
                    compio::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .await
                        .map_err(|e| OperationError::from_err(e, &controller))?;
                    Result::<_, OperationError>::Ok(OperationSelection {
                        deleted: Vec::new(),
                        ignored: Vec::new(),
                        selected: vec![path],
                        moved: Vec::new(),
                        kept_both: Vec::new(),
                        trashed: Vec::new(),
                    })
                })
            }
            .await
            .map_err(operation_error_from_join)?,
            Self::PermanentlyDelete { paths } => {
                perform_items(
                    paths.into_vec(),
                    msg_tx.clone(),
                    controller.clone(),
                    |path| (ItemAction::PermanentlyDelete, path.clone()),
                    |path, _| remove_path(path),
                    |_| OperationSelection::default(),
                )
                .await
            }
            Self::RemoveFromRecents { paths } => {
                tokio::task::spawn_blocking(move || {
                    let path_refs = paths.iter().map(PathBuf::as_path).collect::<Box<[_]>>();
                    crate::recents::remove_recently_used(&path_refs)
                })
                .await
                .map_err(|e| OperationError::from_err(e, &controller))?
                .map_err(|e| OperationError::from_err(e, &controller))?;

                Ok(OperationSelection::default())
            }
            Self::Rename { from, to } => {
                let controller_clone = controller.clone();

                compio::runtime::spawn(async move {
                    let controller = controller_clone;
                    controller
                        .check()
                        .await
                        .map_err(|s| OperationError::from_state(s, &controller))?;
                    rename_noreplace(from.clone(), to.clone())
                        .await
                        .map_err(|e| OperationError::from_err(e, &controller))?;
                    Result::<_, OperationError>::Ok(OperationSelection {
                        deleted: Vec::new(),
                        ignored: vec![from],
                        selected: vec![to],
                        moved: Vec::new(),
                        kept_both: Vec::new(),
                        trashed: Vec::new(),
                    })
                })
            }
            .await
            .map_err(operation_error_from_join)?,
            Self::Restore { items } => {
                restore_items::<Trash>(items, msg_tx.clone(), controller.clone()).await
            }
            Self::SetExecutableAndLaunch { path } => {
                controller
                    .check()
                    .await
                    .map_err(|s| OperationError::from_state(s, &controller))?;

                let controller_clone = controller.clone();
                compio::runtime::spawn_blocking(move || -> Result<(), OperationError> {
                    let controller = controller_clone;
                    //TODO: what to do on non-Unix systems?
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;

                        let mut perms = fs::metadata(&path)
                            .map_err(|e| OperationError::from_err(e, &controller))?
                            .permissions();
                        let current_mode = perms.mode();
                        let new_mode = current_mode | 0o111;
                        perms.set_mode(new_mode);
                        fs::set_permissions(&path, perms)
                            .map_err(|e| OperationError::from_err(e, &controller))?;
                    }

                    let mut command = std::process::Command::new(path);
                    spawn_detached(&mut command)
                        .map_err(|e| OperationError::from_err(e, &controller))?;

                    Ok(())
                })
                .await
                .map_err(operation_error_from_join)?
                .map_err(|e| OperationError::from_err(e, &controller))?;
                Ok(OperationSelection::default())
            }
            Self::SetPermissions { path, mode } => {
                controller
                    .check()
                    .await
                    .map_err(|s| OperationError::from_state(s, &controller))?;

                let controller_clone = controller.clone();
                let path_clone = path.clone();
                compio::runtime::spawn_blocking(move || -> Result<(), OperationError> {
                    let controller = controller_clone;
                    let path = path_clone;
                    //TODO: what to do on non-Unix systems?
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let perms = fs::Permissions::from_mode(mode);
                        fs::set_permissions(&path, perms)
                            .map_err(|e| OperationError::from_err(e, &controller))?;
                    }

                    Ok(())
                })
                .await
                .map_err(operation_error_from_join)?
                .map_err(|e| OperationError::from_err(e, &controller))?;
                Ok(OperationSelection {
                    deleted: Vec::new(),
                    ignored: Vec::new(),
                    selected: vec![path],
                    moved: Vec::new(),
                    kept_both: Vec::new(),
                    trashed: Vec::new(),
                })
            }
        };

        controller_clone.set_progress(1.0);

        paths
    }
}

/// The error for a compio task that did not run to completion. A panic whose payload is already
/// an [`OperationError`] passes that error through unchanged.
fn operation_error_from_join(err: JoinError) -> OperationError {
    match err {
        JoinError::Panicked(payload) => {
            log::error!(
                "compio task panicked: {}",
                std::backtrace::Backtrace::capture()
            );
            match payload.downcast::<OperationError>() {
                Ok(err) => *err,
                Err(_) => OperationError::from_msg("compio task panicked"),
            }
        }
        JoinError::Cancelled => {
            let err = OperationError::from_msg("compio task was cancelled");
            log::error!("{err}");
            err
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{self, Write};
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use cosmic::iced::futures::channel::mpsc;
    use cosmic::iced::futures::{StreamExt, future};
    use log::debug;
    use regex::Regex;
    use tempfile::tempdir;
    use test_log::test;
    use tokio::sync;

    use super::item_error::{self, ErrorResolution, ItemAction, ItemFailure};
    use super::{
        Controller, JoinError, Operation, OperationError, OperationErrorType, OperationSelection,
        ReplaceResult, ask_through, operation_error_from_join, rename_noreplace_unsupported,
        rename_noreplace_where_supported, rename_over, reserve_name, restored_selection, run_items,
    };
    use crate::app::test_utils::{
        NAME_LEN, NUM_DIRS, NUM_FILES, NUM_HIDDEN, NUM_NESTED, empty_fs, filter_dirs, filter_files,
        simple_fs,
    };
    use crate::app::{DialogPage, Message};
    use crate::config::IconSizes;
    use crate::fl;
    use crate::item::{Item, SearchItem};
    use crate::trash::{TrashExt, TrashItem, TrashItemSize};

    /// Simple wrapper around `[Operation::Copy]`
    pub async fn operation_copy(
        paths: Vec<PathBuf>,
        to: PathBuf,
    ) -> Result<OperationSelection, OperationError> {
        let id = fastrand::u64(0..u64::MAX);
        let (tx, mut rx) = mpsc::channel(1);
        let paths_clone = paths.clone();
        let to_clone = to.clone();

        // Wrap this into its own future so that it may be polled concurerntly with the message handler.
        let handle_copy = async move {
            Operation::Copy {
                paths: paths_clone,
                to: to_clone,
            }
            .perform(&sync::Mutex::new(tx).into(), Controller::default())
            .await
        };

        // Concurrently handling messages will prevent the mpsc channel from blocking when full.
        let handle_messages = async move {
            while let Some(msg) = rx.next().await {
                match msg {
                    Message::DialogPush(DialogPage::Replace { tx, .. }, _id_to_focus) => {
                        debug!("[{id}] Replace request");
                        tx.send(ReplaceResult::Cancel)
                            .await
                            .expect("Sending a response to a replace request should succeed");
                    }
                    _ => unreachable!("these copies only ask to replace an existing file"),
                }
            }
        };

        future::join(handle_messages, handle_copy).await.1
    }

    /// How the user answers every prompt of an operation.
    #[derive(Clone, Copy)]
    struct Answers {
        replace: ReplaceResult,
        item_error: ErrorResolution,
    }

    impl Answers {
        const fn skip_failed_items() -> Self {
            Self {
                replace: ReplaceResult::Cancel,
                item_error: ErrorResolution::Skip(false),
            }
        }
    }

    /// Performs `operation` under `controller`, answering its prompts with `answers`.
    async fn perform_answering(
        operation: Operation,
        controller: Controller,
        answers: Answers,
    ) -> Result<OperationSelection, OperationError> {
        perform_answering_after(operation, controller, answers, || {}).await
    }

    /// Performs `operation` like `perform_answering`, calling `before_replace` before it answers
    /// each replace prompt.
    async fn perform_answering_after(
        operation: Operation,
        controller: Controller,
        answers: Answers,
        before_replace: impl Fn(),
    ) -> Result<OperationSelection, OperationError> {
        let (tx, mut rx) = mpsc::channel(1);
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), controller)
                .await
        };
        let answer = async move {
            while let Some(msg) = rx.next().await {
                match msg {
                    Message::DialogPush(DialogPage::Replace { tx, .. }, _) => {
                        before_replace();
                        tx.send(answers.replace)
                            .await
                            .expect("the operation waits for the replace answer");
                    }
                    Message::DialogPush(DialogPage::ItemError { tx, .. }, _) => tx
                        .send(answers.item_error)
                        .await
                        .expect("the operation waits for the item error answer"),
                    _ => {}
                }
            }
        };
        future::join(run, answer).await.0
    }

    /// Performs `operation`, answering each replace prompt with `answer` and each item error with
    /// Skip, and returns the result and whether each prompt offered Keep both.
    async fn perform_recording_keep_both(
        operation: Operation,
        answer: ReplaceResult,
    ) -> (Result<OperationSelection, OperationError>, Vec<bool>) {
        let (tx, mut rx) = mpsc::channel(1);
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), Controller::default())
                .await
        };
        let answering = async move {
            let mut offered = Vec::new();
            while let Some(msg) = rx.next().await {
                match msg {
                    Message::DialogPush(DialogPage::Replace { tx, keep_both, .. }, _) => {
                        offered.push(keep_both);
                        tx.send(answer)
                            .await
                            .expect("the operation waits for the replace answer");
                    }
                    Message::DialogPush(DialogPage::ItemError { tx, .. }, _) => tx
                        .send(ErrorResolution::Skip(false))
                        .await
                        .expect("the operation waits for the item error answer"),
                    _ => {}
                }
            }
            offered
        };
        future::join(run, answering).await
    }

    // A move into a folder that names the source's own folder through a symbolic link leaves the
    // item whole, also when the file has another link elsewhere: the destination is the source
    // itself, not another name of it that keeps the file once the source goes.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_move_into_its_own_folder_through_a_link_keeps_the_item() -> io::Result<()> {
        for cross_device_copy in [false, true] {
            let root = empty_fs()?;
            let folder = root.path().join("folder");
            fs::create_dir_all(folder.join("sub"))?;
            fs::write(folder.join("a.txt"), b"a")?;
            fs::hard_link(folder.join("a.txt"), root.path().join("a-link.txt"))?;
            fs::write(folder.join("sub/b.txt"), b"b")?;
            let link = root.path().join("link");
            std::os::unix::fs::symlink(&folder, &link)?;

            for source in [folder.join("a.txt"), folder.join("sub")] {
                let moving = Operation::Move {
                    paths: vec![source],
                    to: link.clone(),
                    cross_device_copy,
                };
                let _ =
                    perform_answering(moving, Controller::default(), Answers::skip_failed_items())
                        .await;
            }

            assert_eq!(
                fs::read(folder.join("a.txt")).ok().as_deref(),
                Some(&b"a"[..]),
                "drag: {cross_device_copy}"
            );
            assert_eq!(
                fs::read(folder.join("sub/b.txt")).ok().as_deref(),
                Some(&b"b"[..]),
                "drag: {cross_device_copy}"
            );
        }
        Ok(())
    }

    // A move into a folder that names the source's own folder through a symbolic link is a move
    // onto itself, as it is when both paths name one folder: nothing is asked, so no answer to a
    // Replace question can remove the file, and the move succeeds.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn replacing_an_item_with_itself_through_a_link_keeps_it() -> io::Result<()> {
        for cross_device_copy in [false, true] {
            let root = empty_fs()?;
            let folder = root.path().join("folder");
            fs::create_dir_all(folder.join("sub"))?;
            fs::write(folder.join("a.txt"), b"a")?;
            fs::write(folder.join("sub/b.txt"), b"b")?;
            let link = root.path().join("link");
            std::os::unix::fs::symlink(&folder, &link)?;

            for source in [folder.join("a.txt"), folder.join("sub")] {
                let moving = Operation::Move {
                    paths: vec![source],
                    to: link.clone(),
                    cross_device_copy,
                };
                let (result, offered) =
                    perform_recording_keep_both(moving, ReplaceResult::Replace(true)).await;
                result.expect("a move onto itself succeeds");
                assert!(
                    offered.is_empty(),
                    "asked to replace the item with itself, drag: {cross_device_copy}"
                );
            }

            assert_eq!(
                fs::read(folder.join("a.txt")).ok().as_deref(),
                Some(&b"a"[..]),
                "drag: {cross_device_copy}"
            );
            assert_eq!(
                fs::read(folder.join("sub/b.txt")).ok().as_deref(),
                Some(&b"b"[..]),
                "drag: {cross_device_copy}"
            );
        }
        Ok(())
    }

    // Copying an item into its own folder through a symbolic link duplicates it, as copying it into
    // its own folder does: nothing is asked, and the item stays beside its copy.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn copying_an_item_into_its_own_folder_through_a_link_duplicates_it() -> io::Result<()> {
        let root = empty_fs()?;
        let folder = root.path().join("folder");
        fs::create_dir_all(folder.join("sub"))?;
        fs::write(folder.join("a.txt"), b"a")?;
        fs::write(folder.join("sub/b.txt"), b"b")?;
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&folder, &link)?;
        let file_copy = super::copy_unique_path(&folder.join("a.txt"), &folder);
        let folder_copy = super::copy_unique_path(&folder.join("sub"), &folder);

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![folder.join("a.txt"), folder.join("sub")],
                to: link,
            },
            ReplaceResult::Replace(true),
        )
        .await;

        result.expect("the copy succeeds");
        assert!(offered.is_empty(), "asked to replace the item with itself");
        assert_eq!(fs::read(folder.join("a.txt"))?, b"a");
        assert_eq!(fs::read(&file_copy)?, b"a");
        assert_eq!(fs::read(folder.join("sub/b.txt"))?, b"b");
        assert_eq!(fs::read(folder_copy.join("b.txt"))?, b"b");
        Ok(())
    }

    // A move of a file onto a hard link of it in another folder is a move, not a move onto itself:
    // the source goes and the file stays at the destination.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_move_onto_a_hard_link_of_the_file_removes_the_source() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(&src)?;
        fs::create_dir_all(&dst)?;
        fs::write(src.join("a.txt"), b"a")?;
        fs::hard_link(src.join("a.txt"), dst.join("a.txt"))?;
        let moving = Operation::Move {
            paths: vec![src.join("a.txt")],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let answers = Answers {
            replace: ReplaceResult::Replace(false),
            item_error: ErrorResolution::Skip(false),
        };

        perform_answering(moving, Controller::default(), answers)
            .await
            .expect("the move succeeds");

        assert!(!src.join("a.txt").exists());
        assert_eq!(fs::read(dst.join("a.txt"))?, b"a");
        Ok(())
    }

    // Retry skipped finishes a move whose items reached their destination on its own drive but
    // whose sources could not be removed, a drag as a keyboard move: each source goes from where
    // it was, a folder kept for its item included, nothing is asked, and what it held stays at
    // the destination.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn retry_skipped_finishes_a_move_whose_sources_could_not_be_removed() -> io::Result<()> {
        for cross_device_copy in [false, true] {
            let root = empty_fs()?;
            let (src, dst) = (root.path().join("src"), root.path().join("dst"));
            fs::create_dir_all(src.join("folder"))?;
            fs::create_dir_all(src.join("locked"))?;
            fs::create_dir(&dst)?;
            fs::write(src.join("folder/a.txt"), b"a")?;
            fs::write(src.join("locked/b.txt"), b"b")?;
            let read_only = [src.join("folder"), src.join("locked")];
            for folder in &read_only {
                fs::set_permissions(folder, fs::Permissions::from_mode(0o555))?;
            }
            let moving = Operation::Move {
                paths: vec![src.join("folder"), src.join("locked/b.txt")],
                to: dst.clone(),
                cross_device_copy,
            };

            let err = perform_answering(
                moving.clone(),
                Controller::default(),
                Answers::skip_failed_items(),
            )
            .await
            .expect_err("the sources that cannot be removed are skipped");
            for folder in &read_only {
                fs::set_permissions(folder, fs::Permissions::from_mode(0o755))?;
            }
            let OperationErrorType::Skipped { failures, .. } = &err.kind else {
                panic!("the move lists what it skipped: {err:?}");
            };
            assert!(
                failures.iter().all(|failure| failure.removal),
                "{failures:?}"
            );
            for retry in item_error::retry_operations(&moving, failures) {
                perform_answering(retry, Controller::default(), Answers::skip_failed_items())
                    .await
                    .expect("the retry finishes the move unasked");
            }

            assert!(
                !src.join("folder").exists(),
                "drag: {cross_device_copy}: the source folder stayed"
            );
            assert!(
                !src.join("locked/b.txt").exists(),
                "drag: {cross_device_copy}"
            );
            assert_eq!(fs::read(dst.join("folder/a.txt"))?, b"a");
            assert_eq!(fs::read(dst.join("b.txt"))?, b"b");
        }
        Ok(())
    }

    // A move that meets several conflicts offers Keep both for each, and the answer puts each
    // source beside what holds its name, which stays as it was.
    #[test(compio::test)]
    async fn a_move_with_several_conflicts_keeps_both() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(&src)?;
        fs::create_dir(&dst)?;
        for name in ["a.txt", "b.txt"] {
            fs::write(src.join(name), format!("new {name}"))?;
            fs::write(dst.join(name), format!("old {name}"))?;
        }

        let (result, offered) = perform_recording_keep_both(
            Operation::Move {
                paths: vec![src.join("a.txt"), src.join("b.txt")],
                to: dst.clone(),
                cross_device_copy: false,
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        result.expect("the move succeeds");
        assert_eq!(offered, [true, true]);
        assert_eq!(fs::read_to_string(dst.join("a.txt"))?, "old a.txt");
        assert_eq!(fs::read_to_string(dst.join("b.txt"))?, "old b.txt");
        assert_eq!(fs::read_dir(&dst)?.count(), 4);
        assert_eq!(fs::read_dir(&src)?.count(), 0, "a source was left behind");
        Ok(())
    }

    // A folder whose destination name is a symlink is not offered Keep both: its contents are
    // planned under its name, so a folder put under another name would be filled through the link.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn keep_both_is_not_offered_for_a_folder_conflict() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst, elsewhere) = (
            root.path().join("src"),
            root.path().join("dst"),
            root.path().join("elsewhere"),
        );
        fs::create_dir_all(src.join("f"))?;
        fs::write(src.join("f/a.txt"), "new")?;
        fs::create_dir_all(&dst)?;
        fs::create_dir(&elsewhere)?;
        std::os::unix::fs::symlink(&elsewhere, dst.join("f"))?;

        let (_, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![src.join("f")],
                to: dst.clone(),
            },
            ReplaceResult::Skip(false),
        )
        .await;

        assert_eq!(offered, [false]);
        assert_eq!(
            fs::read_dir(&elsewhere)?.count(),
            0,
            "written through the link"
        );
        Ok(())
    }

    // A move answered by Keep both selects the item it moved under its new name, and not what held
    // the name, which it left as it was.
    #[test(compio::test)]
    async fn a_move_that_keeps_both_selects_only_what_it_moved() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(&src)?;
        fs::create_dir(&dst)?;
        fs::write(src.join("a.txt"), "new")?;
        fs::write(dst.join("a.txt"), "old")?;

        let (result, _) = perform_recording_keep_both(
            Operation::Move {
                paths: vec![src.join("a.txt")],
                to: dst.clone(),
                cross_device_copy: false,
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        let selection = result.expect("the move succeeds");
        assert!(
            selection.moved.is_empty(),
            "reported as moved to the name that held it: {:?}",
            selection.moved
        );
        assert!(
            !selection.selected.contains(&dst.join("a.txt")),
            "what held the name is selected: {:?}",
            selection.selected
        );
        assert!(
            selection
                .selected
                .iter()
                .any(|path| fs::read_to_string(path).is_ok_and(|text| text == "new")),
            "the moved item is not selected: {:?}",
            selection.selected
        );
        // The source is reported with the name Keep both gave it, which its favorite follows.
        assert_eq!(
            selection.kept_both,
            [(src.join("a.txt"), selection.selected[0].clone())]
        );
        Ok(())
    }

    // Inside a folder that a move merges into one already there, item by item, the name that
    // Keep both gives an item is never one that an item of a later source is moved in under.
    #[test(compio::test)]
    async fn keep_both_in_a_merged_folder_avoids_a_later_item_name() -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir_all(dir.join("sub"))?;
        }
        let later = format!("a ({} 1).txt", fl!("copy_noun"));
        fs::write(one.join("sub/a.txt"), "first")?;
        fs::write(two.join("sub").join(&later), "second")?;
        fs::write(dst.join("sub/a.txt"), "old")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Move {
                paths: vec![one.join("sub"), two.join("sub")],
                to: dst.clone(),
                cross_device_copy: false,
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        result.expect("the move succeeds");
        assert_eq!(offered.len(), 1, "the later item was asked about");
        let merged = dst.join("sub");
        assert_eq!(fs::read_to_string(merged.join("a.txt"))?, "old");
        assert_eq!(fs::read_to_string(merged.join(&later))?, "second");
        let mut contents: Vec<String> = fs::read_dir(&merged)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, ["first", "old", "second"]);
        Ok(())
    }

    // An item that an operation placed is never replaced by another of its own items, whatever
    // the answer to a conflict would be: the later one is kept beside it, unasked. A move places
    // its first source by renaming it whole, a copy writes it, and either way two sources of one
    // name from different folders both survive.
    async fn same_named_sources_both_survive(move_them: bool) -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        fs::write(one.join("a.txt"), "first")?;
        fs::write(two.join("a.txt"), "second")?;
        let paths = vec![one.join("a.txt"), two.join("a.txt")];
        let operation = if move_them {
            Operation::Move {
                paths,
                to: dst.clone(),
                cross_device_copy: false,
            }
        } else {
            Operation::Copy {
                paths,
                to: dst.clone(),
            }
        };

        let (result, offered) =
            perform_recording_keep_both(operation, ReplaceResult::Replace(true)).await;

        result.expect("the operation succeeds");
        assert!(offered.is_empty(), "asked about an item it placed");
        let mut contents: Vec<String> = fs::read_dir(&dst)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, ["first", "second"]);
        Ok(())
    }

    #[test(compio::test)]
    async fn a_move_keeps_both_of_two_same_named_sources() -> io::Result<()> {
        same_named_sources_both_survive(true).await
    }

    #[test(compio::test)]
    async fn a_copy_keeps_both_of_two_same_named_sources() -> io::Result<()> {
        same_named_sources_both_survive(false).await
    }

    // A folder cannot be kept beside a symlink of its name that the same operation placed, and
    // replacing the link would lose it: the folder fails as an item instead, unasked, and skipping
    // it leaves the link and the folder's source as they were.
    #[cfg(unix)]
    async fn a_folder_meeting_a_placed_symlink_fails(move_them: bool) -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        std::os::unix::fs::symlink("anywhere", one.join("x"))?;
        fs::create_dir(two.join("x"))?;
        fs::write(two.join("x/a.txt"), "a")?;
        let paths = vec![one.join("x"), two.join("x")];
        let operation = if move_them {
            Operation::Move {
                paths,
                to: dst.clone(),
                cross_device_copy: false,
            }
        } else {
            Operation::Copy {
                paths,
                to: dst.clone(),
            }
        };

        let (result, offered) =
            perform_recording_keep_both(operation, ReplaceResult::Replace(true)).await;

        assert!(offered.is_empty(), "asked to replace a symlink it placed");
        let err = result.expect_err("the folder is skipped");
        assert_eq!(skipped_paths(&err), [two.join("x")]);
        assert_eq!(fs::read_link(dst.join("x"))?, Path::new("anywhere"));
        assert_eq!(fs::read_dir(&dst)?.count(), 1);
        assert_eq!(fs::read_to_string(two.join("x/a.txt"))?, "a");
        Ok(())
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_move_never_replaces_a_symlink_it_placed_with_a_folder() -> io::Result<()> {
        a_folder_meeting_a_placed_symlink_fails(true).await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_copy_never_replaces_a_symlink_it_placed_with_a_folder() -> io::Result<()> {
        a_folder_meeting_a_placed_symlink_fails(false).await
    }

    // An item that the user skipped at a conflict stays where it was and is not the operation's
    // own: a later source of its name is asked about it again.
    #[test(compio::test)]
    async fn a_later_source_is_asked_about_an_item_an_earlier_one_skipped() -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        fs::write(one.join("a.txt"), "first")?;
        fs::write(two.join("a.txt"), "second")?;
        fs::write(dst.join("a.txt"), "old")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("a.txt"), two.join("a.txt")],
                to: dst.clone(),
            },
            ReplaceResult::Skip(false),
        )
        .await;

        result.expect("skipped conflicts are not failures");
        assert_eq!(offered, [true, true]);
        assert_eq!(fs::read_dir(&dst)?.count(), 1);
        assert_eq!(fs::read_to_string(dst.join("a.txt"))?, "old");
        Ok(())
    }

    // Duplicating an item in its own folder together with a source from elsewhere that has the
    // duplicate's name keeps both: the later source meets the duplicate this copy placed.
    #[test(compio::test)]
    async fn a_duplicate_and_a_source_with_its_name_both_survive() -> io::Result<()> {
        let root = empty_fs()?;
        let (here, there) = (root.path().join("here"), root.path().join("there"));
        fs::create_dir(&here)?;
        fs::create_dir(&there)?;
        fs::write(here.join("a.txt"), "a")?;
        let duplicate = super::copy_unique_path(&here.join("a.txt"), &here);
        let named_like_it = there.join(duplicate.file_name().expect("the duplicate has a name"));
        fs::write(&named_like_it, "there")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![here.join("a.txt"), named_like_it],
                to: here.clone(),
            },
            ReplaceResult::Replace(true),
        )
        .await;

        result.expect("the copy succeeds");
        assert!(offered.is_empty(), "asked about the duplicate it placed");
        assert_eq!(fs::read_to_string(&duplicate)?, "a");
        let mut contents: Vec<String> = fs::read_dir(&here)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, ["a", "a", "there"]);
        Ok(())
    }

    // Replace for all replaces every later item that held its name before the operation, and
    // never one that the operation placed: that one is kept beside it.
    #[test(compio::test)]
    async fn replace_for_all_replaces_what_was_there_and_keeps_what_the_copy_placed()
    -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        fs::write(one.join("a.txt"), "first")?;
        fs::write(one.join("b.txt"), "b")?;
        fs::write(two.join("a.txt"), "second")?;
        fs::write(dst.join("a.txt"), "old")?;
        fs::write(dst.join("b.txt"), "old")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("a.txt"), one.join("b.txt"), two.join("a.txt")],
                to: dst.clone(),
            },
            ReplaceResult::Replace(true),
        )
        .await;

        result.expect("the copy succeeds");
        assert_eq!(offered.len(), 1, "Replace for all asked again");
        assert_eq!(fs::read_to_string(dst.join("a.txt"))?, "first");
        assert_eq!(fs::read_to_string(dst.join("b.txt"))?, "b");
        let mut contents: Vec<String> = fs::read_dir(&dst)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, ["b", "first", "second"]);
        Ok(())
    }

    // On a drive that tells letter case apart, an item whose name differs only in letter case from
    // one that the operation placed held its name before the operation: it is asked about, and
    // Replace for all replaces it.
    #[test(compio::test)]
    async fn a_case_variant_that_was_there_before_is_asked_about_where_case_counts()
    -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        fs::write(one.join("A.txt"), "first")?;
        fs::write(two.join("a.txt"), "second")?;
        fs::write(dst.join("a.txt"), "old")?;
        if dst.join("A.txt").exists() {
            writeln!(
                io::stderr(),
                "skipped: the temporary drive ignores letter case"
            )?;
            return Ok(());
        }

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("A.txt"), two.join("a.txt")],
                to: dst.clone(),
            },
            ReplaceResult::Replace(true),
        )
        .await;

        result.expect("the copy succeeds");
        assert_eq!(offered, [true]);
        assert_eq!(fs::read_to_string(dst.join("A.txt"))?, "first");
        assert_eq!(fs::read_to_string(dst.join("a.txt"))?, "second");
        assert_eq!(fs::read_dir(&dst)?.count(), 2);
        Ok(())
    }

    // On a drive that tells letter case apart, a source that meets exactly the name of an item the
    // operation placed is kept beside it unasked, though another placed item differs from that name
    // only in letter case.
    #[test(compio::test)]
    async fn a_source_meeting_a_placed_spelling_keeps_both_where_case_counts() -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, three, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("three"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &three, &dst] {
            fs::create_dir(dir)?;
        }
        fs::write(one.join("A.txt"), "1")?;
        fs::write(two.join("a.txt"), "2")?;
        fs::write(three.join("A.txt"), "3")?;
        if one.join("a.txt").exists() {
            writeln!(
                io::stderr(),
                "skipped: the temporary drive ignores letter case"
            )?;
            return Ok(());
        }

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("A.txt"), two.join("a.txt"), three.join("A.txt")],
                to: dst.clone(),
            },
            ReplaceResult::Replace(true),
        )
        .await;

        result.expect("the copy succeeds");
        assert!(offered.is_empty(), "asked about an item it placed");
        let mut contents: Vec<String> = fs::read_dir(&dst)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, ["1", "2", "3"]);
        Ok(())
    }

    // On a drive that tells letter case apart, an item under a folder whose name differs only in
    // letter case from a folder that the operation filled held its name before the operation: it
    // is asked about, and Replace for all replaces it.
    #[test(compio::test)]
    async fn an_item_under_a_case_variant_folder_that_was_there_before_is_asked_about_where_case_counts()
    -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [one.join("Sub"), two.join("sub"), dst.join("sub")] {
            fs::create_dir_all(dir)?;
        }
        fs::write(one.join("Sub/x.txt"), "first")?;
        fs::write(two.join("sub/x.txt"), "second")?;
        fs::write(dst.join("sub/x.txt"), "old")?;
        if dst.join("Sub").exists() {
            writeln!(
                io::stderr(),
                "skipped: the temporary drive ignores letter case"
            )?;
            return Ok(());
        }

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("Sub"), two.join("sub")],
                to: dst.clone(),
            },
            ReplaceResult::Replace(true),
        )
        .await;

        result.expect("the copy succeeds");
        assert_eq!(offered, [true]);
        assert_eq!(fs::read_to_string(dst.join("Sub/x.txt"))?, "first");
        assert_eq!(fs::read_to_string(dst.join("sub/x.txt"))?, "second");
        assert_eq!(fs::read_dir(dst.join("sub"))?.count(), 1);
        Ok(())
    }

    // A move that fails outright after renaming some sources whole keeps what it did: the error
    // names the sources it moved, so that their favorites follow them and a retry leaves them be.
    #[test(compio::test)]
    async fn a_move_that_fails_after_renaming_reports_what_it_moved() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(&src)?;
        fs::create_dir(&dst)?;
        fs::write(src.join("a.txt"), "a")?;
        fs::write(src.join("b.txt"), "b")?;
        fs::write(dst.join("b.txt"), "old")?;
        let controller = Controller::default();
        assert!(controller.fail(), "the controller fails");

        let err = perform_answering(
            Operation::Move {
                paths: vec![src.join("a.txt"), src.join("b.txt")],
                to: dst.clone(),
                cross_device_copy: false,
            },
            controller,
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("the move fails");

        let OperationErrorType::Failed { selection, .. } = err.kind else {
            panic!("expected a failure that keeps what the move did, got {err:?}");
        };
        assert_eq!(selection.moved, [src.join("a.txt")]);
        assert!(dst.join("a.txt").exists() && src.join("b.txt").exists());
        Ok(())
    }

    // A name that Keep both gives an item is never one that a later source of the same operation
    // is to be written under: that source finds the name free, is not asked about, and no answer
    // for the first item can remove it.
    #[test(compio::test)]
    async fn keep_both_never_takes_the_name_of_a_later_source() -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        let later = format!("a ({} 1).txt", fl!("copy_noun"));
        fs::write(one.join("a.txt"), "first")?;
        fs::write(two.join(&later), "second")?;
        fs::write(dst.join("a.txt"), "old")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("a.txt"), two.join(&later)],
                to: dst.clone(),
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        result.expect("the copy succeeds");
        assert_eq!(offered.len(), 1, "the later source was asked about");
        assert_eq!(fs::read_to_string(dst.join("a.txt"))?, "old");
        assert_eq!(fs::read_to_string(dst.join(&later))?, "second");
        let mut contents: Vec<String> = fs::read_dir(&dst)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, ["first", "old", "second"]);
        Ok(())
    }

    // On a drive that ignores letter case, a name that differs from a later source's only in case
    // is that source's name, so Keep both avoids it too: no two items end up with names that
    // differ only in case.
    #[test(compio::test)]
    async fn keep_both_never_takes_a_later_source_name_in_another_case() -> io::Result<()> {
        let root = empty_fs()?;
        let (one, two, dst) = (
            root.path().join("one"),
            root.path().join("two"),
            root.path().join("dst"),
        );
        for dir in [&one, &two, &dst] {
            fs::create_dir(dir)?;
        }
        let later = format!("A ({} 1).TXT", fl!("copy_noun").to_uppercase());
        fs::write(one.join("a.txt"), "first")?;
        fs::write(two.join(&later), "second")?;
        fs::write(dst.join("a.txt"), "old")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![one.join("a.txt"), two.join(&later)],
                to: dst.clone(),
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        result.expect("the copy succeeds");
        assert_eq!(offered.len(), 1);
        let mut names: Vec<String> = fs::read_dir(&dst)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().to_lowercase()))
            .collect::<io::Result<_>>()?;
        names.sort();
        names.dedup();
        assert_eq!(
            names.len(),
            3,
            "two items have names that differ only in case"
        );
        Ok(())
    }

    // A drive that ignores letter case can hold as one item names that differ in more than ASCII
    // case: ß, ẞ and SS, a dotless ı and I, an é written as one code point or as two, or a
    // zero-width space. Keep both avoids a later source's name in each of these forms.
    #[test(compio::test)]
    async fn keep_both_never_takes_a_later_source_name_in_another_form() -> io::Result<()> {
        let copy = fl!("copy_noun");
        let upper = copy.to_uppercase();
        let cases = [
            ("stra\u{df}e", format!("STRASSE ({upper} 1).TXT")),
            ("stra\u{df}e", format!("STRA\u{1e9e}E ({upper} 1).TXT")),
            ("kay\u{131}t", format!("KAYIT ({upper} 1).TXT")),
            ("caf\u{e9}", format!("cafe\u{301} ({copy} 1).txt")),
            ("note", format!("note\u{200b} ({copy} 1).txt")),
        ];
        for (stem, later) in cases {
            let root = empty_fs()?;
            let (one, two, dst) = (
                root.path().join("one"),
                root.path().join("two"),
                root.path().join("dst"),
            );
            for dir in [&one, &two, &dst] {
                fs::create_dir(dir)?;
            }
            let first = format!("{stem}.txt");
            fs::write(one.join(&first), "first")?;
            fs::write(two.join(&later), "second")?;
            fs::write(dst.join(&first), "old")?;

            let (result, _) = perform_recording_keep_both(
                Operation::Copy {
                    paths: vec![one.join(&first), two.join(&later)],
                    to: dst.clone(),
                },
                ReplaceResult::KeepBoth,
            )
            .await;

            result.expect("the copy succeeds");
            let names: Vec<std::ffi::OsString> = fs::read_dir(&dst)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<_>>()?;
            let later_name = std::ffi::OsString::from(format!("{stem} ({copy} 1).txt"));
            assert!(
                !names.contains(&later_name),
                "Keep both gave {first:?} the name of {later:?}"
            );
        }
        Ok(())
    }

    // A move that puts an item inside a moved folder under another name by Keep both reports it
    // with that name, so that its favorite follows it and not what holds its old name, which the
    // folder's own change would point it at.
    #[test(compio::test)]
    async fn a_move_reports_a_kept_both_item_in_a_folder_by_its_new_name() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(src.join("d"))?;
        fs::create_dir_all(dst.join("d"))?;
        fs::write(src.join("d/a.txt"), "new")?;
        fs::write(dst.join("d/a.txt"), "old")?;

        let (result, _) = perform_recording_keep_both(
            Operation::Move {
                paths: vec![src.join("d")],
                to: dst.clone(),
                cross_device_copy: false,
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        let selection = result.expect("the move succeeds");
        assert_eq!(selection.moved, [src.join("d")]);
        let [(from, to)] = selection.kept_both.as_slice() else {
            panic!("expected the item reported with its new name, got {selection:?}");
        };
        assert_eq!(*from, src.join("d/a.txt"));
        assert_eq!(fs::read_to_string(to)?, "new");
        assert_eq!(fs::read_to_string(dst.join("d/a.txt"))?, "old");
        Ok(())
    }

    // A copy offers Keep both for a file and for a link that meet a taken name, and puts each
    // beside what holds the name, which stays as it was.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_copy_keeps_both_for_a_file_and_a_link() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(&src)?;
        fs::create_dir(&dst)?;
        fs::write(src.join("a.txt"), "new")?;
        std::os::unix::fs::symlink("a.txt", src.join("link"))?;
        fs::write(dst.join("a.txt"), "old")?;
        fs::write(dst.join("link"), "old link")?;

        let (result, offered) = perform_recording_keep_both(
            Operation::Copy {
                paths: vec![src.join("a.txt"), src.join("link")],
                to: dst.clone(),
            },
            ReplaceResult::KeepBoth,
        )
        .await;

        result.expect("the copy succeeds");
        assert_eq!(offered, [true, true]);
        assert_eq!(fs::read_to_string(dst.join("a.txt"))?, "old");
        assert_eq!(fs::read_to_string(dst.join("link"))?, "old link");
        let links = fs::read_dir(&dst)?
            .filter(|entry| entry.as_ref().is_ok_and(|entry| entry.path().is_symlink()))
            .count();
        assert_eq!(links, 1, "the link was not put beside what held its name");
        assert_eq!(fs::read_dir(&dst)?.count(), 4);
        Ok(())
    }

    /// Performs `operation` under `controller`, answering each item error with what `answer`
    /// returns for it, and returns the result and the number of item errors asked.
    async fn perform_asking(
        operation: Operation,
        controller: Controller,
        mut answer: impl FnMut(&ItemFailure) -> ErrorResolution,
    ) -> (Result<OperationSelection, OperationError>, usize) {
        let (tx, mut rx) = mpsc::channel(1);
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), controller)
                .await
        };
        let answering = async move {
            let mut asked = 0;
            while let Some(msg) = rx.next().await {
                if let Message::DialogPush(DialogPage::ItemError { failure, tx, .. }, _) = msg {
                    asked += 1;
                    tx.send(answer(&failure))
                        .await
                        .expect("the operation waits for the item error answer");
                }
            }
            asked
        };
        let (result, asked) = future::join(run, answering).await;
        (result, asked)
    }

    /// A folder to copy holding a good file and a FIFO, which a copy cannot read, and an empty
    /// destination folder.
    #[cfg(unix)]
    fn source_with_a_fifo() -> io::Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let fs = empty_fs()?;
        let (src, dst) = (fs.path().join("src"), fs.path().join("dst"));
        fs::create_dir(&src)?;
        fs::create_dir(&dst)?;
        fs::write(src.join("good.txt"), b"good")?;
        super::test_faults::mkfifo(&src.join("pipe"))?;
        Ok((fs, src, dst))
    }

    fn skipped_paths(err: &OperationError) -> Vec<PathBuf> {
        let OperationErrorType::Skipped { failures, .. } = &err.kind else {
            panic!("expected the skipped items, got {err:?}");
        };
        let mut paths: Vec<_> = failures.iter().map(|f| f.path.clone()).collect();
        paths.sort();
        paths
    }

    // A copy over a FIFO and a good file copies the file and ends listing the FIFO the user
    // skipped, not as a plain success.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn copy_with_a_skipped_fifo_copies_the_rest_and_lists_it() -> io::Result<()> {
        let (_fs, src, dst) = source_with_a_fifo()?;
        let copy = Operation::Copy {
            paths: vec![src.clone()],
            to: dst.clone(),
        };

        let err = perform_answering(copy, Controller::default(), Answers::skip_failed_items())
            .await
            .expect_err("a copy that skipped an item is not a plain success");

        assert_eq!(fs::read(dst.join("src/good.txt"))?, b"good");
        assert_eq!(skipped_paths(&err), [src.join("pipe")]);
        Ok(())
    }

    // Cancel in the item error dialog ends the operation as cancelled, not failed.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn cancel_from_the_dialog_ends_cancelled() -> io::Result<()> {
        let (_fs, src, dst) = source_with_a_fifo()?;
        let controller = Controller::default();
        let answers = Answers {
            item_error: ErrorResolution::Cancel,
            ..Answers::skip_failed_items()
        };

        let result = perform_answering(
            Operation::Copy {
                paths: vec![src],
                to: dst,
            },
            controller.clone(),
            answers,
        )
        .await;

        assert!(result.is_err());
        assert!(controller.is_cancelled(), "a cancel was reported as failed");
        Ok(())
    }

    // An operation that skipped items ends failed, listing each skipped path with its error,
    // and selects what it did copy.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn skipped_items_end_the_operation_with_their_list() -> io::Result<()> {
        let (_fs, src, dst) = source_with_a_fifo()?;
        fs::write(src.join("onto-folder"), b"file")?;
        fs::create_dir_all(dst.join("src/onto-folder"))?;
        let controller = Controller::default();

        let err = perform_answering(
            Operation::Copy {
                paths: vec![src.clone()],
                to: dst.clone(),
            },
            controller.clone(),
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("a copy that skipped items is not a plain success");

        assert!(controller.is_failed());
        assert_eq!(
            skipped_paths(&err),
            [src.join("onto-folder"), src.join("pipe")]
        );
        let OperationErrorType::Skipped {
            failures,
            selection,
        } = &err.kind
        else {
            unreachable!("skipped_paths checked the kind");
        };
        assert!(failures.iter().all(|failure| !failure.message.is_empty()));
        assert_eq!(selection.selected, [dst.join("src")]);
        Ok(())
    }

    /// A copy of a folder holding a FIFO, then of a file that clashes with one already at the
    /// destination: an item error comes before the replace prompt of the copy's last item.
    #[cfg(unix)]
    fn skipped_item_then_last_item_replace() -> io::Result<(tempfile::TempDir, Operation)> {
        let (fs, src, dst) = source_with_a_fifo()?;
        let clash = fs.path().join("clash.txt");
        fs::write(&clash, b"source")?;
        fs::write(dst.join("clash.txt"), b"existing")?;
        let copy = Operation::Copy {
            paths: vec![src, clash],
            to: dst,
        };
        Ok((fs, copy))
    }

    fn assert_ended_cancelled(
        result: Result<OperationSelection, OperationError>,
        controller: &Controller,
    ) {
        let err = result.expect_err("a cancelled copy is not a success");
        assert!(
            !matches!(err.kind, OperationErrorType::Skipped { .. }),
            "a cancelled copy ended listing its skips: {err:?}"
        );
        assert!(controller.is_cancelled(), "a cancel was reported as failed");
    }

    // A copy onto a name that is a dangling symlink shows the replace prompt, as for a file,
    // and Replace puts the copied file in the link's place.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn copy_onto_a_dangling_symlink_shows_the_replace_prompt() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src.txt"), root.path().join("dst"));
        fs::write(&src, b"source")?;
        fs::create_dir(&dst)?;
        std::os::unix::fs::symlink(root.path().join("missing"), dst.join("src.txt"))?;
        let prompts = std::cell::Cell::new(0);
        let copy = Operation::Copy {
            paths: vec![src],
            to: dst.clone(),
        };
        let answers = Answers {
            replace: ReplaceResult::Replace(false),
            ..Answers::skip_failed_items()
        };

        let result = perform_answering_after(copy, Controller::default(), answers, || {
            prompts.set(prompts.get() + 1);
        })
        .await;

        result.expect("the copy replaces the link");
        assert_eq!(prompts.get(), 1);
        assert_eq!(fs::read(dst.join("src.txt"))?, b"source");
        Ok(())
    }

    // A rename of a move never replaces what holds the name, also when the check that the name
    // was free is out of date: the entry appeared after it.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_whole_rename_refuses_a_name_that_is_taken() -> io::Result<()> {
        let root = empty_fs()?;
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::write(&from, b"new")?;
        fs::write(&to, b"old")?;

        let err = rename_noreplace_where_supported(&from, &to)
            .await
            .expect_err("the rename must not replace the file");

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to)?, b"old");
        assert_eq!(fs::read(&from)?, b"new");
        Ok(())
    }

    // The same holds for a folder that appeared at the name, even an empty one.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_whole_rename_refuses_a_name_taken_by_an_empty_folder() -> io::Result<()> {
        let root = empty_fs()?;
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::create_dir(&from)?;
        fs::create_dir(&to)?;

        let err = rename_noreplace_where_supported(&from, &to)
            .await
            .expect_err("the rename must not replace the folder");

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(from.is_dir() && to.is_dir());
        Ok(())
    }

    // A rename onto a free name still renames.
    #[test(compio::test)]
    async fn a_whole_rename_onto_a_free_name_renames() -> io::Result<()> {
        let root = empty_fs()?;
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::write(&from, b"data")?;

        rename_noreplace_where_supported(&from, &to).await?;

        assert!(!from.exists());
        assert_eq!(fs::read(&to)?, b"data");
        Ok(())
    }

    // A move whose rename finds the name taken moves the item by the path that asks, also when
    // the check found the name free: a FIFO, which only a whole rename moves, is asked about.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_move_whose_rename_finds_the_name_taken_moves_item_by_item() -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            super::test_faults::assert_rename_fault();
            let (src, dst) = (dir.join("src"), dir.join("dst"));
            let moving = Operation::Move {
                paths: vec![src.clone()],
                to: dst.clone(),
                cross_device_copy: false,
            };
            let err =
                perform_answering(moving, Controller::default(), Answers::skip_failed_items())
                    .await
                    .expect_err("the move asks about the FIFO and lists it as skipped");
            assert_eq!(skipped_paths(&err), [src.join("pipe")]);
            assert_eq!(fs::read(dst.join("src/good.txt"))?, b"good");
            return Ok(());
        }

        let (root, _src, _dst) = source_with_a_fifo()?;
        super::test_faults::run_child(
            "a_move_whose_rename_finds_the_name_taken_moves_item_by_item",
            root.path(),
            super::test_faults::Fault::RenameError(libc::EEXIST),
        )
    }

    // A move item by item copies a file that no hard link can bring to its destination, and
    // removes its source, also for a drag: only a link refused across devices keeps a dragged
    // source, as a drag onto another device copies. A link refused for another reason fails the
    // item, and nothing is copied.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_move_where_no_hard_link_can_be_made_copies_the_file() -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            let errno = super::test_faults::assert_link_fault(&dir).await;
            for cross_device_copy in [false, true] {
                let from = dir.join(format!("{cross_device_copy}.txt"));
                let to = dir.join(format!("dst/{cross_device_copy}.txt"));
                let mut ctx = super::Context::new(Controller::default());
                let result = ctx
                    .recursive_copy_or_move(
                        [(from.clone(), to.clone())],
                        super::Method::Move { cross_device_copy },
                    )
                    .await;
                if errno == libc::EACCES {
                    assert!(
                        result.is_err(),
                        "a link refused for another reason fails the item"
                    );
                    assert!(from.exists() && !to.exists(), "drag: {cross_device_copy}");
                    continue;
                }
                result.expect("the move copies the file that it cannot link");
                assert!(ctx.into_outcome().1.is_empty(), "the move skipped an item");
                assert_eq!(fs::read(&to)?, b"data");
                let kept = cross_device_copy && errno == libc::EXDEV;
                assert_eq!(
                    from.exists(),
                    kept,
                    "errno {errno}, drag: {cross_device_copy}"
                );
            }
            return Ok(());
        }

        for errno in [
            libc::EXDEV,
            libc::EPERM,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EACCES,
        ] {
            let root = empty_fs()?;
            fs::create_dir(root.path().join("dst"))?;
            for cross_device_copy in [false, true] {
                fs::write(
                    root.path().join(format!("{cross_device_copy}.txt")),
                    b"data",
                )?;
            }
            super::test_faults::run_child(
                "a_move_where_no_hard_link_can_be_made_copies_the_file",
                root.path(),
                super::test_faults::Fault::LinkError(errno),
            )?;
        }
        Ok(())
    }

    // On a filesystem that cannot refuse to replace, the rename of a move still renames the item
    // whole when its name is free.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_whole_rename_where_noreplace_is_unsupported_renames() -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            super::test_faults::assert_rename_fault();
            return rename_noreplace_where_supported(&dir.join("from"), &dir.join("to")).await;
        }

        for errno in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            let root = empty_fs()?;
            let (from, to) = (root.path().join("from"), root.path().join("to"));
            fs::write(&from, b"data")?;
            super::test_faults::run_child(
                "a_whole_rename_where_noreplace_is_unsupported_renames",
                root.path(),
                super::test_faults::Fault::RenameError(errno),
            )?;
            assert!(!from.exists());
            assert_eq!(fs::read(&to)?, b"data");
        }
        Ok(())
    }

    // Where the filesystem cannot refuse to replace, a rename of a move still never replaces an
    // entry that holds the name, a file or a folder, and a rename that fails leaves no empty entry
    // at the name behind.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_fallback_rename_never_replaces_a_name_that_is_taken() -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            super::test_faults::assert_rename_fault();

            let (from, to) = (dir.join("file-from"), dir.join("file-to"));
            fs::write(&from, b"new")?;
            fs::write(&to, b"old")?;
            let err = rename_noreplace_where_supported(&from, &to)
                .await
                .expect_err("a taken file is not replaced");
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&to)?, b"old");
            assert_eq!(fs::read(&from)?, b"new");

            let (from, to) = (dir.join("folder-from"), dir.join("folder-to"));
            fs::create_dir(&from)?;
            fs::create_dir(&to)?;
            let err = rename_noreplace_where_supported(&from, &to)
                .await
                .expect_err("a taken empty folder is not replaced");
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert!(from.is_dir() && to.is_dir());

            // A folder renames onto a free name whole, with what it holds.
            let (from, to) = (dir.join("whole-from"), dir.join("whole-to"));
            fs::create_dir(&from)?;
            fs::write(from.join("inner"), b"inner")?;
            rename_noreplace_where_supported(&from, &to).await?;
            assert!(!from.exists());
            assert_eq!(fs::read(to.join("inner"))?, b"inner");

            // A rename that fails after the name was taken gives it back.
            let locked = dir.join("locked");
            fs::create_dir(&locked)?;
            fs::write(locked.join("stuck"), b"stuck")?;
            let free = dir.join("free-name");
            let mode = fs::metadata(&locked)?.permissions();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555))?;
            let result = rename_noreplace_where_supported(&locked.join("stuck"), &free).await;
            fs::set_permissions(&locked, mode)?;
            // A superuser can rename out of it, so only a failure is checked.
            if result.is_err() {
                assert!(!free.exists(), "the reservation stayed at the name");
                assert_eq!(fs::read(locked.join("stuck"))?, b"stuck");
            }
            return Ok(());
        }

        let root = empty_fs()?;
        super::test_faults::run_child(
            "a_fallback_rename_never_replaces_a_name_that_is_taken",
            root.path(),
            super::test_faults::Fault::RenameError(libc::EINVAL),
        )
    }

    // A rename over a reservation that fails gives the name back, but keeps what another program
    // made of it meanwhile: a reservation that it wrote into, or an entry that it put at the name.
    #[cfg(unix)]
    #[test]
    fn a_failed_rename_removes_only_the_untouched_reservation() -> io::Result<()> {
        let root = empty_fs()?;
        let missing = root.path().join("missing");

        let untouched = root.path().join("untouched");
        let reservation = reserve_name(&untouched, false)?;
        rename_over(&missing, &untouched, &reservation).expect_err("the source is missing");
        assert!(!untouched.exists(), "the reserved file stayed at the name");

        let folder = root.path().join("folder");
        let reservation = reserve_name(&folder, true)?;
        rename_over(&missing, &folder, &reservation).expect_err("the source is missing");
        assert!(!folder.exists(), "the reserved folder stayed at the name");

        let written = root.path().join("written");
        let reservation = reserve_name(&written, false)?;
        fs::write(&written, b"theirs")?;
        rename_over(&missing, &written, &reservation).expect_err("the source is missing");
        assert_eq!(fs::read(&written)?, b"theirs");

        let replaced = root.path().join("replaced");
        let reservation = reserve_name(&replaced, false)?;
        let theirs = root.path().join("theirs");
        File::create(&theirs)?;
        fs::rename(&theirs, &replaced)?;
        rename_over(&missing, &replaced, &reservation).expect_err("the source is missing");
        assert!(
            replaced.exists(),
            "an empty file that another program put at the name was removed"
        );

        let their_folder = root.path().join("their-folder");
        let reservation = reserve_name(&their_folder, true)?;
        let theirs = root.path().join("theirs-empty");
        fs::create_dir(&theirs)?;
        fs::rename(&theirs, &their_folder)?;
        rename_over(&missing, &their_folder, &reservation).expect_err("the source is missing");
        assert!(
            their_folder.is_dir(),
            "an empty folder that another program put at the name was removed"
        );
        Ok(())
    }

    // Off Linux, renaming without replacing reports Unsupported, which must count as a filesystem
    // that cannot refuse to replace, so that the rename takes the name before renaming over it.
    #[test]
    fn an_unsupported_error_counts_as_noreplace_unsupported() {
        assert!(rename_noreplace_unsupported(&io::Error::from(
            io::ErrorKind::Unsupported
        )));
    }

    // Two items with one name moved into one folder where the filesystem cannot refuse to
    // replace: the first takes the name after the second's check found it free, and the second,
    // finding an item this move placed, is kept beside it unasked.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_move_of_two_items_with_one_name_keeps_both() -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            super::test_faults::assert_rename_fault();
            let prompts = std::cell::Cell::new(0);
            let moving = Operation::Move {
                paths: vec![dir.join("a/notes.txt"), dir.join("b/notes.txt")],
                to: dir.join("dst"),
                cross_device_copy: false,
            };
            let answers = Answers {
                replace: ReplaceResult::Skip(false),
                ..Answers::skip_failed_items()
            };
            perform_answering_after(moving, Controller::default(), answers, || {
                prompts.set(prompts.get() + 1);
            })
            .await
            .expect("the move ends without an error");
            assert_eq!(prompts.get(), 0, "asked about an item the move placed");
            return Ok(());
        }

        let root = empty_fs()?;
        for name in ["a", "b", "dst"] {
            fs::create_dir(root.path().join(name))?;
        }
        fs::write(root.path().join("a/notes.txt"), b"a")?;
        fs::write(root.path().join("b/notes.txt"), b"b")?;
        super::test_faults::run_child(
            "a_move_of_two_items_with_one_name_keeps_both",
            root.path(),
            super::test_faults::Fault::RenameError(libc::EINVAL),
        )?;
        assert_eq!(fs::read(root.path().join("dst/notes.txt"))?, b"a");
        assert!(!root.path().join("b/notes.txt").exists());
        let mut contents: Vec<Vec<u8>> = fs::read_dir(root.path().join("dst"))?
            .map(|entry| fs::read(entry?.path()))
            .collect::<io::Result<_>>()?;
        contents.sort();
        assert_eq!(contents, [b"a".to_vec(), b"b".to_vec()]);
        Ok(())
    }

    // A folder moved to a free name on the same drive is renamed whole: a FIFO inside it moves
    // with it, and nothing is asked.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_folder_moved_to_a_free_name_is_renamed_whole() -> io::Result<()> {
        use std::os::unix::fs::FileTypeExt;
        let (_root, src, dst) = source_with_a_fifo()?;
        let moving = Operation::Move {
            paths: vec![src.clone()],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let answers = Answers {
            replace: ReplaceResult::Cancel,
            item_error: ErrorResolution::Cancel,
        };

        let selection = perform_answering(moving, Controller::default(), answers)
            .await
            .expect("a folder renamed whole moves without a prompt");

        assert_eq!(selection.moved, [src.clone()]);
        assert!(
            fs::symlink_metadata(dst.join("src/pipe"))?
                .file_type()
                .is_fifo()
        );
        assert!(!src.exists());
        Ok(())
    }

    // Cancel in the replace dialog ends the operation as cancelled, as a cancel from the progress
    // panel does, not as a completed copy.
    #[test(compio::test)]
    async fn cancel_in_the_replace_dialog_ends_cancelled() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src.txt"), root.path().join("dst"));
        fs::write(&src, b"new")?;
        fs::create_dir(&dst)?;
        fs::write(dst.join("src.txt"), b"old")?;
        let controller = Controller::default();
        let copy = Operation::Copy {
            paths: vec![src],
            to: dst.clone(),
        };
        let answers = Answers {
            replace: ReplaceResult::Cancel,
            ..Answers::skip_failed_items()
        };

        let result = perform_answering(copy, controller.clone(), answers).await;

        assert_ended_cancelled(result, &controller);
        assert_eq!(fs::read(dst.join("src.txt"))?, b"old");
        Ok(())
    }

    // A move cancelled in the replace dialog reports as moved each source it had already
    // renamed whole, so that the favorites under it follow it.
    #[test(compio::test)]
    async fn a_move_cancelled_in_the_replace_dialog_reports_what_it_moved() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(src.join("free"))?;
        fs::write(src.join("clash.txt"), b"new")?;
        fs::create_dir(&dst)?;
        fs::write(dst.join("clash.txt"), b"old")?;
        let controller = Controller::default();
        let moving = Operation::Move {
            paths: vec![src.join("free"), src.join("clash.txt")],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let answers = Answers {
            replace: ReplaceResult::Cancel,
            ..Answers::skip_failed_items()
        };

        let err = perform_answering(moving, controller.clone(), answers)
            .await
            .expect_err("a cancelled move is not a success");

        assert!(controller.is_cancelled(), "the cancel was not recorded");
        let OperationErrorType::Cancelled { selection } = &err.kind else {
            panic!("expected a cancel carrying what the move did, got {err:?}");
        };
        assert_eq!(selection.moved, [src.join("free")]);
        Ok(())
    }

    // A move cancelled in the item error dialog reports as moved each source it had already
    // renamed whole, so that the favorites under it follow it.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_move_cancelled_in_the_item_error_dialog_reports_what_it_moved() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(src.join("free"))?;
        fs::create_dir_all(src.join("busy"))?;
        fs::write(src.join("busy/good.txt"), b"good")?;
        super::test_faults::mkfifo(&src.join("busy/pipe"))?;
        fs::create_dir_all(dst.join("busy"))?;
        let controller = Controller::default();
        let moving = Operation::Move {
            paths: vec![src.join("free"), src.join("busy")],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let answers = Answers {
            item_error: ErrorResolution::Cancel,
            ..Answers::skip_failed_items()
        };

        let err = perform_answering(moving, controller.clone(), answers)
            .await
            .expect_err("a cancelled move is not a success");

        assert!(controller.is_cancelled(), "the cancel was not recorded");
        let OperationErrorType::Cancelled { selection } = &err.kind else {
            panic!("expected a cancel carrying what the move did, got {err:?}");
        };
        assert_eq!(selection.moved, [src.join("free")]);
        Ok(())
    }

    // A move cancelled from the progress panel while it runs keeps what it had already moved.
    #[test(compio::test)]
    async fn a_move_cancelled_from_the_panel_reports_what_it_renamed() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(src.join("free"))?;
        fs::write(src.join("clash.txt"), b"new")?;
        fs::create_dir(&dst)?;
        fs::write(dst.join("clash.txt"), b"old")?;
        let controller = Controller::default();
        let cancelling = controller.clone();
        let moving = Operation::Move {
            paths: vec![src.join("free"), src.join("clash.txt")],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let answers = Answers {
            replace: ReplaceResult::Skip(false),
            ..Answers::skip_failed_items()
        };

        // The replace prompt is the first point after the rename where the move waits: the
        // panel's cancel arrives while it is open, and Skip, which cancels nothing itself, leaves
        // the move to see that cancel at its next check.
        let err = perform_answering_after(moving, controller.clone(), answers, move || {
            cancelling.cancel();
        })
        .await
        .expect_err("a cancelled move is not a success");

        let OperationErrorType::Cancelled { selection } = &err.kind else {
            panic!("expected a cancel carrying what the move did, got {err:?}");
        };
        assert_eq!(selection.moved, [src.join("free")]);
        Ok(())
    }

    // A move that fails, rather than being cancelled, reports the failure and not a cancel. A
    // controller that has failed stands in for a failure the walk meets, such as a sync error.
    #[test(compio::test)]
    async fn a_failed_move_is_not_reported_as_cancelled() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src"), root.path().join("dst"));
        fs::create_dir_all(src.join("free"))?;
        fs::write(src.join("clash.txt"), b"new")?;
        fs::create_dir(&dst)?;
        fs::write(dst.join("clash.txt"), b"old")?;
        let controller = Controller::default();
        controller.set_state(super::ControllerState::Failed);
        let moving = Operation::Move {
            paths: vec![src.join("free"), src.join("clash.txt")],
            to: dst.clone(),
            cross_device_copy: false,
        };

        let err = perform_answering(moving, controller.clone(), Answers::skip_failed_items())
            .await
            .expect_err("a failed move is not a success");

        // It reports the failure, and keeps what the move had renamed.
        assert!(
            matches!(err.kind, OperationErrorType::Failed { .. }),
            "{err:?}"
        );
        assert!(controller.is_failed());
        Ok(())
    }

    // A cancel that the end of an operation that skipped items sees ends it as cancelled with
    // what it did, as a cancel during a move's items does, so that the favorites of what a
    // cancelled move removed follow it.
    #[test(compio::test)]
    async fn a_cancel_seen_at_the_end_keeps_what_the_operation_did() {
        let controller = Controller::default();
        controller.cancel();
        let selection = OperationSelection {
            moved: vec![PathBuf::from("/src/free")],
            ..OperationSelection::default()
        };
        let failures = vec![ItemFailure::new(
            Path::new("/src/busy/pipe"),
            Path::new("/dst/busy/pipe"),
            "not a file, folder or symbolic link".to_string(),
        )];

        let err = super::end_with_skips(&controller, failures, selection)
            .await
            .expect_err("a cancelled operation is not a success");

        let OperationErrorType::Cancelled { selection } = &err.kind else {
            panic!("expected a cancel carrying what the operation did, got {err:?}");
        };
        assert_eq!(selection.moved, [PathBuf::from("/src/free")]);
        assert!(controller.is_cancelled());
    }

    // A move onto a name that is a dangling symlink asks before replacing it, and Skip leaves
    // both the link and the source as they were.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn move_onto_a_dangling_symlink_shows_the_replace_prompt() -> io::Result<()> {
        let root = empty_fs()?;
        let (src, dst) = (root.path().join("src.txt"), root.path().join("dst"));
        fs::write(&src, b"source")?;
        fs::create_dir(&dst)?;
        let missing = root.path().join("missing");
        std::os::unix::fs::symlink(&missing, dst.join("src.txt"))?;
        let prompts = std::cell::Cell::new(0);
        let moving = Operation::Move {
            paths: vec![src.clone()],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let answers = Answers {
            replace: ReplaceResult::Skip(false),
            ..Answers::skip_failed_items()
        };

        let result = perform_answering_after(moving, Controller::default(), answers, || {
            prompts.set(prompts.get() + 1);
        })
        .await;

        result.expect("skipping the replace ends the move without an error");
        assert_eq!(prompts.get(), 1);
        assert_eq!(fs::read_link(dst.join("src.txt"))?, missing);
        assert_eq!(fs::read(&src)?, b"source");
        Ok(())
    }

    // Cancel in the replace dialog, after an earlier item was skipped, ends the operation as
    // cancelled, not as a copy that skipped items.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn replace_cancel_after_a_skipped_item_ends_cancelled() -> io::Result<()> {
        let (_fs, copy) = skipped_item_then_last_item_replace()?;
        let controller = Controller::default();
        let answers = Answers {
            replace: ReplaceResult::Cancel,
            ..Answers::skip_failed_items()
        };

        let result = perform_answering(copy, controller.clone(), answers).await;

        assert_ended_cancelled(result, &controller);
        Ok(())
    }

    // A cancel made during the last item of a copy that skipped items ends it as cancelled: no
    // later item's check sees it, so the ending must.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn cancel_during_the_last_item_after_a_skip_ends_cancelled() -> io::Result<()> {
        let (_fs, copy) = skipped_item_then_last_item_replace()?;
        let controller = Controller::default();
        let canceller = controller.clone();
        let answers = Answers {
            replace: ReplaceResult::Skip(false),
            ..Answers::skip_failed_items()
        };

        let result =
            perform_answering_after(copy, controller.clone(), answers, || canceller.cancel()).await;

        assert_ended_cancelled(result, &controller);
        Ok(())
    }

    // Retry skipped of a move, once the cause is gone, moves what was skipped and removes the
    // source folders the first move had to keep for it.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn retry_skipped_of_a_move_leaves_no_source_folder() -> io::Result<()> {
        let (_fs, src, dst) = source_with_a_fifo()?;
        // A folder already at the destination makes the move go item by item, as a move onto
        // another device does, instead of renaming the source whole.
        fs::create_dir(dst.join("src"))?;
        let first_move = Operation::Move {
            paths: vec![src.clone()],
            to: dst.clone(),
            cross_device_copy: false,
        };
        let err = perform_answering(
            first_move.clone(),
            Controller::default(),
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("a move that skipped an item is not a plain success");
        // The user replaces what could not be moved with a file that can be.
        fs::remove_file(src.join("pipe"))?;
        fs::write(src.join("pipe"), b"pipe")?;
        let OperationErrorType::Skipped { failures, .. } = &err.kind else {
            panic!("expected the skipped items, got {err:?}");
        };

        let retries = item_error::retry_operations(&first_move, failures);
        assert_eq!(retries.len(), 1);
        for retry in retries {
            perform_answering(retry, Controller::default(), Answers::skip_failed_items())
                .await
                .expect("the retry moves what was skipped");
        }

        assert!(!src.exists(), "the source folder was left behind");
        assert_eq!(fs::read(dst.join("src/pipe"))?, b"pipe");
        assert_eq!(fs::read(dst.join("src/good.txt"))?, b"good");
        Ok(())
    }

    // A move keeps a file the user chose not to replace in its source, and with it every folder
    // that holds it; the other files still move and the move ends as a success.
    #[test(compio::test)]
    async fn move_with_a_replace_skip_keeps_its_source_and_folder() -> io::Result<()> {
        let fs = empty_fs()?;
        let source = fs.path().join("source");
        let dest = fs.path().join("dest");
        fs::create_dir_all(source.join("outer/inner"))?;
        fs::create_dir_all(dest.join("outer/inner"))?;
        fs::write(source.join("outer/inner/conflict.txt"), b"source")?;
        fs::write(source.join("outer/inner/free.txt"), b"free")?;
        fs::write(dest.join("outer/inner/conflict.txt"), b"existing")?;

        perform_answering(
            Operation::Move {
                paths: vec![source.join("outer")],
                to: dest.clone(),
                cross_device_copy: false,
            },
            Controller::default(),
            Answers {
                replace: ReplaceResult::Skip(false),
                item_error: ErrorResolution::Cancel,
            },
        )
        .await
        .expect("a move whose only skips are replace skips succeeds");

        assert_eq!(
            fs::read(source.join("outer/inner/conflict.txt"))?,
            b"source"
        );
        assert_eq!(
            fs::read(dest.join("outer/inner/conflict.txt"))?,
            b"existing"
        );
        assert_eq!(fs::read(dest.join("outer/inner/free.txt"))?, b"free");
        assert!(!source.join("outer/inner/free.txt").exists());
        Ok(())
    }

    // A move reports as moved only the sources it removed: one renamed whole and one moved item by
    // item, not a folder it kept for a file the user chose not to replace, nor such a file.
    #[test(compio::test)]
    async fn a_move_reports_as_moved_only_the_sources_it_removed() -> io::Result<()> {
        let fs = empty_fs()?;
        let (src, dst) = (fs.path().join("src"), fs.path().join("dst"));
        for folder in ["renamed", "walked", "kept"] {
            fs::create_dir_all(src.join(folder))?;
            fs::write(src.join(folder).join("free.txt"), b"free")?;
        }
        // A folder already at the destination makes the move go item by item.
        fs::create_dir_all(dst.join("walked"))?;
        fs::create_dir_all(dst.join("kept"))?;
        for clash in ["kept/conflict.txt", "clash.txt"] {
            fs::write(src.join(clash), b"source")?;
            fs::write(dst.join(clash), b"existing")?;
        }
        let paths = ["renamed", "walked", "kept", "clash.txt"].map(|name| src.join(name));

        let selection = perform_answering(
            Operation::Move {
                paths: paths.to_vec(),
                to: dst.clone(),
                cross_device_copy: false,
            },
            Controller::default(),
            Answers {
                replace: ReplaceResult::Skip(false),
                item_error: ErrorResolution::Cancel,
            },
        )
        .await
        .expect("a move whose only skips are replace skips succeeds");

        let mut moved = selection.moved;
        moved.sort();
        assert_eq!(moved, [src.join("renamed"), src.join("walked")]);
        assert_eq!(fs::read(src.join("kept/conflict.txt"))?, b"source");
        assert_eq!(fs::read(src.join("clash.txt"))?, b"source");
        Ok(())
    }

    // A drag on one drive that skips an item reports as moved each source it removed, whether
    // renamed whole or moved item by item, and not the one still holding the skipped item.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_drag_that_skipped_an_item_reports_the_sources_it_removed() -> io::Result<()> {
        let (fs, src, dst) = source_with_a_fifo()?;
        let (renamed, walked) = (fs.path().join("renamed"), fs.path().join("walked"));
        for folder in [&renamed, &walked] {
            fs::create_dir(folder)?;
            fs::write(folder.join("a.txt"), b"a")?;
        }
        // A folder already at the destination makes the move go item by item instead of
        // renaming the source whole.
        fs::create_dir(dst.join("walked"))?;
        fs::create_dir(dst.join("src"))?;
        let drag = Operation::Move {
            paths: vec![renamed.clone(), walked.clone(), src.clone()],
            to: dst.clone(),
            cross_device_copy: true,
        };

        let err = perform_answering(drag, Controller::default(), Answers::skip_failed_items())
            .await
            .expect_err("a drag that skipped an item is not a plain success");

        assert_eq!(skipped_paths(&err), [src.join("pipe")]);
        let OperationErrorType::Skipped { selection, .. } = &err.kind else {
            unreachable!("skipped_paths checked the kind");
        };
        let mut moved = selection.moved.clone();
        moved.sort();
        assert_eq!(moved, [renamed.clone(), walked.clone()]);
        assert!(!renamed.exists() && !walked.exists());
        assert!(src.join("pipe").exists());
        Ok(())
    }

    async fn compress_existing_target(archive_type: crate::app::ArchiveType) -> io::Result<()> {
        let dir = empty_fs()?;
        let source = dir.path().join("source.txt");
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        fs::write(&source, b"source")?;
        fs::write(&target, b"existing archive")?;
        let (tx, mut rx) = mpsc::channel(1);
        let operation = Operation::Compress {
            paths: vec![source.clone()],
            to: target.clone(),
            archive_type,
            password: None,
        };
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), Controller::default())
                .await
        };
        let drain = async move { while rx.next().await.is_some() {} };
        let result = future::join(run, drain).await.0;
        assert!(result.is_err());
        assert_eq!(fs::read(&target)?, b"existing archive");
        assert_eq!(fs::read(&source)?, b"source");
        Ok(())
    }

    #[test(compio::test)]
    async fn compress_preserves_an_existing_zip() -> io::Result<()> {
        compress_existing_target(crate::app::ArchiveType::Zip).await
    }

    #[test(compio::test)]
    async fn compress_preserves_an_existing_tgz() -> io::Result<()> {
        compress_existing_target(crate::app::ArchiveType::Tgz).await
    }

    async fn compress_missing_source(archive_type: crate::app::ArchiveType) -> io::Result<()> {
        let dir = empty_fs()?;
        let source = dir.path().join("source.txt");
        fs::write(&source, b"source")?;
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        let (tx, mut rx) = mpsc::channel(1);
        let operation = Operation::Compress {
            paths: vec![source, dir.path().join("missing.txt")],
            to: target.clone(),
            archive_type,
            password: None,
        };
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), Controller::default())
                .await
        };
        let drain = async move { while rx.next().await.is_some() {} };
        assert!(future::join(run, drain).await.0.is_err());
        assert!(
            !target.exists(),
            "failed compression published a partial archive"
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test(compio::test)]
    async fn failed_zip_leaves_no_destination() -> io::Result<()> {
        compress_missing_source(crate::app::ArchiveType::Zip).await
    }

    #[test(compio::test)]
    async fn failed_tgz_leaves_no_destination() -> io::Result<()> {
        compress_missing_source(crate::app::ArchiveType::Tgz).await
    }

    #[cfg(unix)]
    async fn compress_finalization_failure(
        archive_type: crate::app::ArchiveType,
        test_name: &str,
    ) -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            let (tx, mut rx) = mpsc::channel(1);
            let operation = Operation::Compress {
                paths: Vec::new(),
                to: dir.join(format!("archive{}", archive_type.extension())),
                archive_type,
                password: None,
            };
            let run = async move {
                operation
                    .perform(&sync::Mutex::new(tx).into(), Controller::default())
                    .await
            };
            let drain = async move { while rx.next().await.is_some() {} };
            let err = future::join(run, drain)
                .await
                .0
                .expect_err("archive finalization should report the write failure");
            assert!(
                err.to_string()
                    .contains(&io::Error::from_raw_os_error(libc::EFBIG).to_string()),
                "unexpected compression error: {err}"
            );
            return Ok(());
        }

        let dir = empty_fs()?;
        super::test_faults::run_child(
            test_name,
            dir.path(),
            super::test_faults::Fault::FileSizeLimit,
        )?;
        assert_eq!(
            fs::read_dir(dir.path())?.count(),
            0,
            "failed finalization left a destination or staging file"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn zip_finalization_failure_leaves_no_destination_or_staging_file() -> io::Result<()> {
        compress_finalization_failure(
            crate::app::ArchiveType::Zip,
            "zip_finalization_failure_leaves_no_destination_or_staging_file",
        )
        .await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn tgz_finalization_failure_leaves_no_destination_or_staging_file() -> io::Result<()> {
        compress_finalization_failure(
            crate::app::ArchiveType::Tgz,
            "tgz_finalization_failure_leaves_no_destination_or_staging_file",
        )
        .await
    }

    async fn compress_cancelled(archive_type: crate::app::ArchiveType) -> io::Result<()> {
        let dir = empty_fs()?;
        let source = dir.path().join("source.txt");
        fs::write(&source, b"source")?;
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        let controller = Controller::default();
        controller.cancel();
        let (tx, mut rx) = mpsc::channel(1);
        let operation = Operation::Compress {
            paths: vec![source],
            to: target.clone(),
            archive_type,
            password: None,
        };
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), controller)
                .await
        };
        let drain = async move { while rx.next().await.is_some() {} };
        assert!(future::join(run, drain).await.0.is_err());
        assert!(
            !target.exists(),
            "cancelled compression published an archive"
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test(compio::test)]
    async fn cancelled_zip_leaves_no_destination() -> io::Result<()> {
        compress_cancelled(crate::app::ArchiveType::Zip).await
    }

    #[test(compio::test)]
    async fn cancelled_tgz_leaves_no_destination() -> io::Result<()> {
        compress_cancelled(crate::app::ArchiveType::Tgz).await
    }

    async fn compressed_fixture(
        archive_type: crate::app::ArchiveType,
    ) -> io::Result<(tempfile::TempDir, PathBuf)> {
        let dir = empty_fs()?;
        let source = dir.path().join("source.txt");
        fs::write(&source, b"source payload")?;
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        let (tx, mut rx) = mpsc::channel(1);
        let operation = Operation::Compress {
            paths: vec![source],
            to: target.clone(),
            archive_type,
            password: None,
        };
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), Controller::default())
                .await
        };
        let drain = async move { while rx.next().await.is_some() {} };
        assert!(future::join(run, drain).await.0.is_ok());
        Ok((dir, target))
    }

    #[test(compio::test)]
    async fn published_zip_is_readable() -> io::Result<()> {
        use std::io::Read;

        let (_dir, target) = compressed_fixture(crate::app::ArchiveType::Zip).await?;
        let mut archive = zip::ZipArchive::new(File::open(target)?)?;
        assert_eq!(archive.len(), 1);
        let mut payload = Vec::new();
        archive.by_name("source.txt")?.read_to_end(&mut payload)?;
        assert_eq!(payload, b"source payload");
        Ok(())
    }

    #[test(compio::test)]
    async fn published_tgz_is_readable() -> io::Result<()> {
        use std::io::Read;

        let (_dir, target) = compressed_fixture(crate::app::ArchiveType::Tgz).await?;
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(File::open(target)?).read_to_end(&mut decoded)?;
        let mut archive = tar::Archive::new(io::Cursor::new(decoded));
        let mut entries = archive.entries()?;
        let mut entry = entries.next().unwrap()?;
        assert_eq!(entry.path()?.as_ref(), std::path::Path::new("source.txt"));
        let mut payload = Vec::new();
        entry.read_to_end(&mut payload)?;
        assert_eq!(payload, b"source payload");
        assert!(entries.next().is_none());
        Ok(())
    }

    #[cfg(unix)]
    async fn compress_non_utf8_source(
        archive_type: crate::app::ArchiveType,
    ) -> io::Result<(
        tempfile::TempDir,
        PathBuf,
        Result<OperationSelection, OperationError>,
    )> {
        use std::os::unix::ffi::OsStrExt;

        let dir = empty_fs()?;
        let source = dir.path().join(std::ffi::OsStr::from_bytes(b"source-\xff"));
        fs::write(&source, b"source payload")?;
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        let (tx, mut rx) = mpsc::channel(1);
        let operation = Operation::Compress {
            paths: vec![source],
            to: target.clone(),
            archive_type,
            password: None,
        };
        let run = async move {
            operation
                .perform(&sync::Mutex::new(tx).into(), Controller::default())
                .await
        };
        let drain = async move { while rx.next().await.is_some() {} };
        let result = future::join(run, drain).await.0;
        Ok((dir, target, result))
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn tgz_preserves_non_utf8_source_names() -> io::Result<()> {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;

        let (_dir, target, result) = compress_non_utf8_source(crate::app::ArchiveType::Tgz).await?;
        assert!(result.is_ok());
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(File::open(target)?));
        let mut entries = archive.entries()?;
        let mut entry = entries.next().expect("source missing from archive")?;
        assert_eq!(entry.path()?.as_os_str().as_bytes(), b"source-\xff");
        let mut payload = Vec::new();
        entry.read_to_end(&mut payload)?;
        assert_eq!(payload, b"source payload");
        Ok(())
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn zip_rejects_non_utf8_source_names_without_publishing() -> io::Result<()> {
        let (_dir, target, result) = compress_non_utf8_source(crate::app::ArchiveType::Zip).await?;
        assert!(
            result.is_err(),
            "ZIP silently omitted an unrepresentable name"
        );
        assert!(!target.exists());
        Ok(())
    }

    #[test(compio::test)]
    async fn rename_preserves_an_empty_destination_directory() -> io::Result<()> {
        let dir = empty_fs()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        fs::create_dir(&source)?;
        fs::create_dir(&target)?;
        assert!(
            operation_rename(source.clone(), target.clone())
                .await
                .is_err()
        );
        assert!(source.is_dir());
        assert!(target.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn rename_preserves_a_dangling_destination_symlink() -> io::Result<()> {
        let dir = empty_fs()?;
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        let missing = dir.path().join("missing");
        fs::write(&source, b"source")?;
        std::os::unix::fs::symlink(&missing, &target)?;
        assert!(
            operation_rename(source.clone(), target.clone())
                .await
                .is_err()
        );
        assert_eq!(fs::read(&source)?, b"source");
        assert_eq!(fs::read_link(&target)?, missing);
        Ok(())
    }

    async fn operation_rename(
        from: PathBuf,
        to: PathBuf,
    ) -> Result<OperationSelection, OperationError> {
        let (tx, mut rx) = mpsc::channel(4);
        let handle_rename = async move {
            Operation::Rename { from, to }
                .perform(&sync::Mutex::new(tx).into(), Controller::default())
                .await
        };
        let handle_messages = async move { while rx.next().await.is_some() {} };
        future::join(handle_messages, handle_rename).await.1
    }

    #[test(compio::test)]
    async fn rename_refuses_to_replace_an_existing_file() -> io::Result<()> {
        let fs = empty_fs()?;
        let from = fs.path().join("draft.txt");
        let to = fs.path().join("report.txt");
        fs::write(&from, b"draft")?;
        fs::write(&to, b"report")?;

        operation_rename(from.clone(), to.clone())
            .await
            .expect_err("Renaming onto an existing file should fail");

        assert_eq!(fs::read(&from)?, b"draft", "Source should be untouched");
        assert_eq!(fs::read(&to)?, b"report", "Target should be untouched");
        Ok(())
    }

    #[test(compio::test)]
    async fn rename_refuses_to_replace_an_existing_folder() -> io::Result<()> {
        let fs = empty_fs()?;
        let from = fs.path().join("drafts");
        let to = fs.path().join("reports");
        fs::create_dir(&from)?;
        fs::create_dir(&to)?;
        fs::write(to.join("kept.txt"), b"kept")?;

        operation_rename(from.clone(), to.clone())
            .await
            .expect_err("Renaming onto an existing folder should fail");

        assert!(from.exists(), "Source should be untouched");
        assert_eq!(fs::read(to.join("kept.txt"))?, b"kept");
        Ok(())
    }

    #[test(compio::test)]
    async fn rename_onto_itself_succeeds_and_changes_nothing() -> io::Result<()> {
        let fs = empty_fs()?;
        let path = fs.path().join("draft.txt");
        fs::write(&path, b"draft")?;

        operation_rename(path.clone(), path.clone())
            .await
            .expect("Confirming an unchanged name should be a no-op");

        assert_eq!(fs::read(&path)?, b"draft");
        Ok(())
    }

    #[test(compio::test)]
    async fn rename_moves_when_the_target_is_free() -> io::Result<()> {
        let fs = empty_fs()?;
        let from = fs.path().join("draft.txt");
        let to = fs.path().join("report.txt");
        fs::write(&from, b"draft")?;

        operation_rename(from.clone(), to.clone())
            .await
            .expect("Renaming to a free name should succeed");

        assert!(!from.exists(), "Source should be gone");
        assert_eq!(fs::read(&to)?, b"draft");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn rename_fails_closed_when_atomic_rename_is_unsupported() -> io::Result<()> {
        if let Some(dir) = super::test_faults::child_directory() {
            super::test_faults::assert_rename_fault();
            operation_rename(dir.join("source"), dir.join("target"))
                .await
                .expect_err("unsupported atomic rename should fail closed");
            return Ok(());
        }

        for errno in [libc::ENOSYS, libc::EINVAL, libc::EOPNOTSUPP] {
            for target_exists in [false, true] {
                let dir = empty_fs()?;
                let source = dir.path().join("source");
                let target = dir.path().join("target");
                fs::write(&source, b"source")?;
                if target_exists {
                    fs::write(&target, b"target")?;
                }
                super::test_faults::run_child(
                    "rename_fails_closed_when_atomic_rename_is_unsupported",
                    dir.path(),
                    super::test_faults::Fault::RenameError(errno),
                )?;
                assert_eq!(fs::read(&source)?, b"source");
                if target_exists {
                    assert_eq!(fs::read(&target)?, b"target");
                } else {
                    assert!(
                        !target.exists(),
                        "unsupported rename published a destination"
                    );
                }
            }
        }
        Ok(())
    }

    fn spawn_paused_delete(
        path: PathBuf,
        controller: &Controller,
    ) -> compio::runtime::JoinHandle<Result<OperationSelection, OperationError>> {
        let (tx, mut rx) = mpsc::channel(1);
        compio::runtime::spawn(async move {
            while let Some(msg) = rx.next().await {
                if let Message::DialogPush(DialogPage::ItemError { tx, .. }, _) = msg {
                    tx.send(ErrorResolution::Skip(false))
                        .await
                        .expect("the delete waits for the item error answer");
                }
            }
        })
        .detach();
        controller.pause();
        let controller = controller.clone();
        compio::runtime::spawn(async move {
            Operation::Delete { paths: vec![path] }
                .perform(&sync::Mutex::new(tx).into(), controller)
                .await
        })
    }

    // A paused delete waits without holding the runtime thread, so the other operations on that
    // runtime keep running. A delete that blocked the thread while paused hangs this test while
    // it awaits the other operation.
    #[test(compio::test)]
    async fn a_paused_delete_leaves_the_runtime_free() -> io::Result<()> {
        let fs = empty_fs()?;
        let controller = Controller::default();
        let delete = spawn_paused_delete(fs.path().join("not-reached"), &controller);

        compio::runtime::spawn(async {})
            .await
            .expect("another task runs while the delete is paused");

        controller.cancel();
        let err = delete
            .await
            .expect("the delete task should finish")
            .expect_err("a delete cancelled while paused must not succeed");
        assert_eq!(err.to_string(), fl!("cancelled"));
        Ok(())
    }

    // Resuming from another thread, as the UI does, wakes the paused delete, which carries on to
    // the trash step and fails there exactly as a delete of the same path that never paused.
    #[test(compio::test)]
    async fn a_resumed_delete_carries_on() -> io::Result<()> {
        let fs = empty_fs()?;
        let missing = fs.path().join("does-not-exist");
        let controller = Controller::default();
        let delete = spawn_paused_delete(missing.clone(), &controller);
        // Tasks run in spawn order, so once this one has run the delete is parked on its pause.
        compio::runtime::spawn(async {})
            .await
            .expect("another task runs while the delete is paused");

        let resumer = controller.clone();
        std::thread::spawn(move || resumer.unpause())
            .join()
            .expect("the resuming thread should not panic");

        let err = delete
            .await
            .expect("the delete task should finish")
            .expect_err("trashing a path that does not exist is skipped, which fails the delete");
        let unpaused = perform_answering(
            Operation::Delete {
                paths: vec![missing.clone()],
            },
            Controller::default(),
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("a delete that never paused skips the missing path");
        assert_eq!(skipped_paths(&err), [missing]);
        assert_eq!(err.to_string(), unpaused.to_string());
        Ok(())
    }

    #[test(compio::test)]
    async fn delete_surfaces_error_when_trash_fails() -> io::Result<()> {
        // `trash::delete` fails on a path that does not exist, and that failure has to reach
        // the caller: reporting success would show the delete as done with nothing trashed.
        let fs = empty_fs()?;
        let missing = fs.path().join("does-not-exist");
        assert!(!missing.exists());

        let result = perform_answering(
            Operation::Delete {
                paths: vec![missing.clone()],
            },
            Controller::default(),
            Answers::skip_failed_items(),
        )
        .await;

        let err = result.expect_err("Delete of a nonexistent path should not report success");
        assert_eq!(skipped_paths(&err), [missing]);

        Ok(())
    }

    // Delete, permanently delete, delete from trash and restore each carry on past a failing item
    // and end listing the ones the user skipped.
    #[test(compio::test)]
    async fn each_item_operation_ends_listing_the_items_it_skipped() -> io::Result<()> {
        let fs = empty_fs()?;
        let (one, two) = (fs.path().join("missing-1"), fs.path().join("missing-2"));
        let trashed = |name: &str, original: &PathBuf| {
            TrashItem::for_test(
                fs.path().join("trash").join(name),
                original.clone(),
                TrashItemSize::Entries(0),
            )
        };
        let operations = [
            Operation::Delete {
                paths: vec![one.clone(), two.clone()],
            },
            Operation::PermanentlyDelete {
                paths: vec![one.clone(), two.clone()].into(),
            },
            Operation::DeleteTrash {
                items: vec![trashed("1", &one), trashed("2", &two)],
            },
            Operation::Restore {
                items: vec![trashed("1", &one), trashed("2", &two)],
            },
        ];

        for operation in operations {
            let name = format!("{operation:?}");
            let err = perform_answering(
                operation,
                Controller::default(),
                Answers::skip_failed_items(),
            )
            .await
            .expect_err("skipped items end the operation listing them");

            let OperationErrorType::Skipped { failures, .. } = &err.kind else {
                panic!("{name} did not end listing its skipped items: {err:?}");
            };
            assert_eq!(
                failures.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
                [one.clone(), two.clone()],
                "{name} did not list both skipped items in the order they failed"
            );
        }
        Ok(())
    }

    // The good item is deleted while the failing ones around it are skipped.
    #[test(compio::test)]
    async fn a_permanent_delete_removes_what_it_can_and_lists_the_rest() -> io::Result<()> {
        let fs = empty_fs()?;
        let (first, good, last) = (
            fs.path().join("missing-1"),
            fs.path().join("good.txt"),
            fs.path().join("missing-2"),
        );
        fs::write(&good, b"good")?;

        let err = perform_answering(
            Operation::PermanentlyDelete {
                paths: vec![first.clone(), good.clone(), last.clone()].into(),
            },
            Controller::default(),
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("the two missing paths are skipped");

        assert!(!good.exists());
        assert_eq!(skipped_paths(&err), [first, last]);
        Ok(())
    }

    // Skip with Apply to all asks once for every failing item of the operation.
    #[test(compio::test)]
    async fn skip_all_asks_once_for_a_whole_operation() -> io::Result<()> {
        let fs = empty_fs()?;
        let paths: Vec<PathBuf> = (0..3)
            .map(|i| fs.path().join(format!("missing-{i}")))
            .collect();

        let (result, asked) = perform_asking(
            Operation::PermanentlyDelete {
                paths: paths.clone().into(),
            },
            Controller::default(),
            |_| ErrorResolution::Skip(true),
        )
        .await;

        assert_eq!(asked, 1);
        assert_eq!(
            skipped_paths(&result.expect_err("every item was skipped")),
            paths
        );
        Ok(())
    }

    // Retry runs the failed item again, and it succeeds once what stopped it is gone.
    #[test(compio::test)]
    async fn retry_deletes_the_item_once_its_cause_is_gone() -> io::Result<()> {
        let fs = empty_fs()?;
        let later = fs.path().join("appears-later");
        let created = later.clone();

        let (result, asked) = perform_asking(
            Operation::PermanentlyDelete {
                paths: vec![later.clone()].into(),
            },
            Controller::default(),
            move |_| {
                fs::write(&created, b"now here").expect("the test file is written");
                ErrorResolution::Retry
            },
        )
        .await;

        result.expect("the retried delete succeeds");
        assert_eq!(asked, 1);
        assert!(!later.exists());
        Ok(())
    }

    // A restore selects where it put each item it restored, in order.
    #[test]
    fn a_restore_selects_only_what_it_restored() {
        let selection =
            restored_selection(vec![PathBuf::from("/home/a"), PathBuf::from("/home/b")]);

        assert_eq!(
            selection.selected,
            [PathBuf::from("/home/a"), PathBuf::from("/home/b")]
        );
        assert!(selection.ignored.is_empty() && selection.moved.is_empty());
    }

    // Only the items that were not skipped count as done, which is what Restore selects.
    #[test(compio::test)]
    async fn a_loop_over_items_finishes_only_the_items_it_did_not_skip() {
        let controller = Controller::default();
        let (tx, mut rx) = mpsc::channel(1);
        let answers = async move {
            while let Some(msg) = rx.next().await {
                if let Message::DialogPush(DialogPage::ItemError { tx, .. }, _) = msg {
                    tx.send(ErrorResolution::Skip(false))
                        .await
                        .expect("the loop waits for the answer");
                }
            }
        };
        let run = async move {
            run_items(
                vec![1, 2, 3],
                &controller,
                ask_through(sync::Mutex::new(tx).into()),
                |n| (ItemAction::Delete, PathBuf::from(format!("/item-{n}"))),
                |n, _| async move {
                    if n == 2 {
                        Err("not this one".into())
                    } else {
                        Ok(())
                    }
                },
            )
            .await
        };

        let (run, ()) = future::join(run, answers).await;

        let run = run.expect("a skipped item does not end the loop");
        assert_eq!(run.done, [1, 3]);
        assert_eq!(
            run.failures
                .iter()
                .map(|f| f.path.clone())
                .collect::<Vec<_>>(),
            [PathBuf::from("/item-2")]
        );
    }

    // A restore that skipped an item selects only the items it restored.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_that_skipped_an_item_selects_only_what_it_restored() -> io::Result<()> {
        let fs = empty_fs()?;
        let trash = fs.path().join("trash");
        fs::create_dir(&trash)?;
        fs::write(trash.join("restored"), b"restored")?;
        let (missing, restored) = (fs.path().join("missing"), fs.path().join("restored"));
        let items = vec![
            TrashItem::for_test(
                trash.join("missing"),
                missing.clone(),
                TrashItemSize::Bytes(0),
            ),
            TrashItem::for_test(
                trash.join("restored"),
                restored.clone(),
                TrashItemSize::Bytes(8),
            ),
        ];

        let err = perform_answering(
            Operation::Restore { items },
            Controller::default(),
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("the missing item is skipped");

        let OperationErrorType::Skipped { selection, .. } = &err.kind else {
            panic!("expected the skipped items, got {err:?}");
        };
        assert_eq!(fs::read(&restored)?, b"restored");
        assert_eq!(skipped_paths(&err), [missing]);
        assert_eq!(selection.selected, [restored]);
        Ok(())
    }

    // Delete permanently after the Trash failed asks again if that fails too, as a permanent delete,
    // and lists what is skipped then.
    #[test(compio::test)]
    async fn a_delete_the_trash_cannot_take_can_be_made_permanent() -> io::Result<()> {
        let fs = empty_fs()?;
        let missing = fs.path().join("missing");
        let mut actions = Vec::new();

        let (result, asked) = perform_asking(
            Operation::Delete {
                paths: vec![missing.clone()],
            },
            Controller::default(),
            |failure| {
                actions.push(failure.action.clone());
                if actions.len() == 1 {
                    ErrorResolution::DeletePermanently
                } else {
                    ErrorResolution::Skip(false)
                }
            },
        )
        .await;

        assert_eq!(asked, 2);
        assert_eq!(
            skipped_paths(&result.expect_err("the second failure is skipped")),
            [missing]
        );
        assert_eq!(actions, [ItemAction::Delete, ItemAction::PermanentlyDelete]);
        Ok(())
    }

    // Where the Trash takes nothing, Delete permanently deletes the item for good after one
    // question, and the selection says so; a delete that removed it without asking would be asked
    // nothing.
    #[cfg(not(feature = "gvfs"))]
    #[test(compio::test)]
    async fn delete_permanently_deletes_what_the_trash_cannot_take() -> io::Result<()> {
        let fs = empty_fs()?;
        let file = fs.path().join("file.txt");
        fs::write(&file, b"file")?;
        let mut answers = vec![ErrorResolution::DeletePermanently].into_iter();
        let controller = Controller::default();
        let (tx, mut rx) = mpsc::channel(1);
        let operation = Operation::Delete {
            paths: vec![file.clone()],
        };
        let run = async {
            operation
                .perform(&sync::Mutex::new(tx).into(), controller)
                .await
        };
        let asked = async {
            let mut asked = 0;
            while let Some(msg) = rx.next().await {
                if let Message::DialogPush(DialogPage::ItemError { tx, .. }, _) = msg {
                    asked += 1;
                    tx.send(answers.next().unwrap_or(ErrorResolution::Skip(false)))
                        .await
                        .expect("the operation waits for the answer");
                }
            }
            asked
        };

        let (result, asked) = future::join(run, asked).await;

        assert_eq!(asked, 1);
        let selection = result.expect("the permanent delete succeeds");
        assert!(!file.exists());
        assert_eq!(selection.deleted, [file]);
        Ok(())
    }

    // Cancel in the dialog ends a delete from the trash as cancelled, not failed.
    #[test(compio::test)]
    async fn cancelling_the_dialog_ends_a_delete_from_trash_cancelled() -> io::Result<()> {
        let fs = empty_fs()?;
        let item = TrashItem::for_test(
            fs.path().join("trash/1"),
            fs.path().join("missing"),
            TrashItemSize::Entries(0),
        );
        let controller = Controller::default();

        let result = perform_answering(
            Operation::DeleteTrash { items: vec![item] },
            controller.clone(),
            Answers {
                replace: ReplaceResult::Cancel,
                item_error: ErrorResolution::Cancel,
            },
        )
        .await;

        assert!(result.is_err());
        assert!(controller.is_cancelled());
        assert!(!controller.is_failed());
        Ok(())
    }

    /// A Trash that moves a path by rename into a `trashed` folder beside it and refuses one named
    /// `broken-…`. It stands in for the gio Trash, the user's own, which a test must never fill.
    struct RenamingTrash;

    impl TrashExt for RenamingTrash {
        fn entries() -> usize {
            unimplemented!()
        }

        fn list() -> Result<Vec<TrashItem>, String> {
            unimplemented!()
        }

        fn purge(_item: TrashItem) -> Result<(), String> {
            unimplemented!()
        }

        fn restore_to(_item: TrashItem, _dest: &Path) -> Result<(), String> {
            unimplemented!()
        }

        fn trash<P: AsRef<Path>>(path: P) -> Result<(), String> {
            let path = path.as_ref();
            let name = path.file_name().ok_or("no name")?;
            if name.to_string_lossy().starts_with("broken-") {
                return Err("the Trash refused it".into());
            }
            let folder = path.parent().ok_or("no folder")?.join("trashed");
            fs::create_dir_all(&folder).map_err(|err| err.to_string())?;
            fs::rename(path, folder.join(name)).map_err(|err| err.to_string())
        }

        fn scan(_sizes: IconSizes) -> Vec<Item> {
            unimplemented!()
        }

        fn scan_search<F: Fn(SearchItem) -> bool + Sync>(_callback: F, _regex: &Regex) {
            unimplemented!()
        }
    }

    /// Files named `names` in a new folder, as the paths of a delete.
    fn files_to_delete(names: &[&str]) -> io::Result<(tempfile::TempDir, Vec<PathBuf>)> {
        let root = empty_fs()?;
        let paths = names
            .iter()
            .map(|name| {
                let path = root.path().join(name);
                fs::write(&path, name)?;
                Ok(path)
            })
            .collect::<io::Result<_>>()?;
        Ok((root, paths))
    }

    /// Deletes `paths` to a `RenamingTrash`, answering each item error with `on_error`.
    async fn trash_answering(
        paths: Vec<PathBuf>,
        on_error: ErrorResolution,
    ) -> (Result<OperationSelection, OperationError>, Controller) {
        let controller = Controller::default();
        let result =
            trash_answering_under::<RenamingTrash>(paths, on_error, controller.clone()).await;
        (result, controller)
    }

    /// Deletes `paths` to the Trash `B` under `controller`, answering each item error with
    /// `on_error`.
    async fn trash_answering_under<B: TrashExt + 'static>(
        paths: Vec<PathBuf>,
        on_error: ErrorResolution,
        controller: Controller,
    ) -> Result<OperationSelection, OperationError> {
        let (tx, mut rx) = mpsc::channel(1);
        let run = super::trash_paths::<B>(paths, sync::Mutex::new(tx).into(), controller);
        let answering = async move {
            while let Some(msg) = rx.next().await {
                match msg {
                    Message::DialogPush(DialogPage::ItemError { tx, .. }, _) => tx
                        .send(on_error)
                        .await
                        .expect("the delete waits for the answer"),
                    other => panic!("unexpected message {other:?}"),
                }
            }
        };
        let (result, ()) = future::join(run, answering).await;
        result
    }

    fn trashed_paths(selection: &OperationSelection) -> Vec<&Path> {
        selection
            .trashed
            .iter()
            .map(|(path, _)| path.as_path())
            .collect()
    }

    // A delete reports each path it trashed with the identity the path had just before, which the
    // trashed item keeps, so that Undo can tell this delete's item from another of the same path.
    #[test(compio::test)]
    async fn a_delete_reports_each_trashed_path_with_the_identity_it_had() -> io::Result<()> {
        let (_root, paths) = files_to_delete(&["a", "b"])?;
        let before: Vec<_> = paths
            .iter()
            .map(|path| (path.clone(), super::identity(path)))
            .collect();

        let (result, _) = trash_answering(paths, ErrorResolution::Cancel).await;

        let selection = result.expect("the delete succeeds");
        assert_eq!(selection.trashed, before);
        #[cfg(unix)]
        assert!(
            selection
                .trashed
                .iter()
                .all(|(_, identity)| identity.is_some())
        );
        Ok(())
    }

    // A delete that is cancelled part-way reports what it had trashed.
    #[test(compio::test)]
    async fn a_cancelled_delete_reports_what_it_trashed() -> io::Result<()> {
        let (_root, paths) = files_to_delete(&["a", "broken-b", "c"])?;

        let (result, controller) = trash_answering(paths.clone(), ErrorResolution::Cancel).await;

        let Err(OperationError {
            kind: OperationErrorType::Cancelled { selection },
        }) = result
        else {
            panic!("expected a cancelled delete, got {result:?}");
        };
        assert!(controller.is_cancelled());
        assert_eq!(trashed_paths(&selection), [paths[0].as_path()]);
        assert!(paths[2].exists(), "the item after the cancel was trashed");
        Ok(())
    }

    // A delete that ends with skipped items reports what it trashed, not the skipped items.
    #[test(compio::test)]
    async fn a_skipped_delete_reports_what_it_trashed() -> io::Result<()> {
        let (_root, paths) = files_to_delete(&["a", "broken-b", "c"])?;

        let (result, _) = trash_answering(paths.clone(), ErrorResolution::Skip(false)).await;

        let Err(OperationError {
            kind: OperationErrorType::Skipped { selection, .. },
        }) = result
        else {
            panic!("expected skipped items, got {result:?}");
        };
        assert_eq!(
            trashed_paths(&selection),
            [paths[0].as_path(), paths[2].as_path()]
        );
        Ok(())
    }

    // A path that the user deleted for good instead is reported as deleted, never as trashed.
    #[test(compio::test)]
    async fn a_permanently_deleted_path_is_not_reported_as_trashed() -> io::Result<()> {
        let (_root, paths) = files_to_delete(&["a", "broken-b"])?;

        let (result, _) = trash_answering(paths.clone(), ErrorResolution::DeletePermanently).await;

        let selection = result.expect("the delete succeeds");
        assert_eq!(trashed_paths(&selection), [paths[0].as_path()]);
        assert_eq!(selection.deleted, [paths[1].clone()]);
        assert!(!paths[1].exists());
        Ok(())
    }

    /// The delete that `CancellingTrash` cancels.
    static CANCELLED_BY_TRASH: std::sync::Mutex<Option<Controller>> = std::sync::Mutex::new(None);

    /// A `RenamingTrash` that cancels the delete in `CANCELLED_BY_TRASH` as it takes an item named
    /// `cancel-…`, as the user's Cancel does while that item goes to the Trash.
    struct CancellingTrash;

    impl TrashExt for CancellingTrash {
        fn entries() -> usize {
            unimplemented!()
        }

        fn list() -> Result<Vec<TrashItem>, String> {
            unimplemented!()
        }

        fn purge(_item: TrashItem) -> Result<(), String> {
            unimplemented!()
        }

        fn restore_to(_item: TrashItem, _dest: &Path) -> Result<(), String> {
            unimplemented!()
        }

        fn trash<P: AsRef<Path>>(path: P) -> Result<(), String> {
            let path = path.as_ref();
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("cancel-"))
            {
                CANCELLED_BY_TRASH
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .expect("a delete to cancel")
                    .cancel();
            }
            RenamingTrash::trash(path)
        }

        fn scan(_sizes: IconSizes) -> Vec<Item> {
            unimplemented!()
        }

        fn scan_search<F: Fn(SearchItem) -> bool + Sync>(_callback: F, _regex: &Regex) {
            unimplemented!()
        }
    }

    // A cancel made while the last item goes to the Trash, in a delete that skipped an earlier
    // item, comes after the run has ended and read what it did: what the delete trashed is still
    // reported.
    #[test(compio::test)]
    async fn a_delete_cancelled_at_its_last_item_reports_what_it_trashed() -> io::Result<()> {
        let (_root, paths) = files_to_delete(&["a", "broken-b", "cancel-c"])?;
        let controller = Controller::default();
        *CANCELLED_BY_TRASH
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(controller.clone());

        let result = trash_answering_under::<CancellingTrash>(
            paths.clone(),
            ErrorResolution::Skip(false),
            controller,
        )
        .await;

        let Err(OperationError {
            kind: OperationErrorType::Cancelled { selection },
        }) = result
        else {
            panic!("expected a cancelled delete, got {result:?}");
        };
        assert_eq!(
            trashed_paths(&selection),
            [paths[0].as_path(), paths[2].as_path()]
        );
        Ok(())
    }

    /// A Trash of two items whose first cannot be deleted. It stands in for the gio Trash, the
    /// user's own, which a test must never empty.
    struct StuckTrash;

    impl StuckTrash {
        fn items() -> [TrashItem; 2] {
            [("stuck", "/home/stuck"), ("gone", "/home/gone")].map(|(name, original)| {
                TrashItem::for_test(
                    Path::new("/trash/files").join(name),
                    original.into(),
                    TrashItemSize::Entries(0),
                )
            })
        }
    }

    impl TrashExt for StuckTrash {
        fn entries() -> usize {
            Self::items().len()
        }

        fn list() -> Result<Vec<TrashItem>, String> {
            Ok(Self::items().into())
        }

        fn purge(item: TrashItem) -> Result<(), String> {
            if item.original_path == Path::new("/home/stuck") {
                Err("permission denied".into())
            } else {
                Ok(())
            }
        }

        fn restore_to(_item: TrashItem, _dest: &Path) -> Result<(), String> {
            unimplemented!()
        }

        fn trash<P: AsRef<Path>>(_path: P) -> Result<(), String> {
            unimplemented!()
        }

        fn scan(_sizes: IconSizes) -> Vec<Item> {
            unimplemented!()
        }

        fn scan_search<F: Fn(SearchItem) -> bool + Sync>(_callback: F, _regex: &Regex) {
            unimplemented!()
        }
    }

    /// A Trash of plain folders, so that a restore moves a real temp file: the trashed copy of an
    /// item is where `for_test` put it. It stands in for the gio Trash, the user's own.
    #[cfg(feature = "gvfs")]
    struct MovingTrash;

    #[cfg(feature = "gvfs")]
    impl TrashExt for MovingTrash {
        fn entries() -> usize {
            unimplemented!()
        }

        fn list() -> Result<Vec<TrashItem>, String> {
            unimplemented!()
        }

        fn purge(_item: TrashItem) -> Result<(), String> {
            unimplemented!()
        }

        fn restore_to(item: TrashItem, dest: &Path) -> Result<(), String> {
            let trashed = item.trashed_path().ok_or("the item has no stored copy")?;
            // A rename onto a taken name replaces it, which the real restore refuses.
            if fs::symlink_metadata(dest).is_ok() {
                return Err("the destination is taken".into());
            }
            if item.name.to_string_lossy().starts_with("broken-") {
                return Err("the restore failed".into());
            }
            // Another program takes the name between the set-aside and the restore.
            if item.name.to_string_lossy().starts_with("raced-") {
                fs::write(dest, "taken meanwhile").map_err(|err| err.to_string())?;
                return Err("the destination is taken".into());
            }
            fs::rename(trashed, dest).map_err(|err| err.to_string())
        }

        fn trash<P: AsRef<Path>>(_path: P) -> Result<(), String> {
            unimplemented!()
        }

        fn scan(_sizes: IconSizes) -> Vec<Item> {
            unimplemented!()
        }

        fn scan_search<F: Fn(SearchItem) -> bool + Sync>(_callback: F, _regex: &Regex) {
            unimplemented!()
        }
    }

    /// What a restore asked: the number of Replace questions, the conflict count and the Keep both
    /// offer each showed.
    #[cfg(feature = "gvfs")]
    #[derive(Debug, Default)]
    struct RestoreQuestions {
        asked: usize,
        conflict_counts: Vec<usize>,
        keep_both_offered: Vec<bool>,
    }

    /// Restores `items` from a `MovingTrash`, answering the Replace questions in order from
    /// `answers` (Cancel when they run out) and every item error with `on_error`.
    #[cfg(feature = "gvfs")]
    async fn restore_answering(
        items: Vec<TrashItem>,
        controller: Controller,
        answers: Vec<ReplaceResult>,
        on_error: ErrorResolution,
    ) -> (Result<OperationSelection, OperationError>, RestoreQuestions) {
        let (tx, mut rx) = mpsc::channel(1);
        let run =
            super::restore_items::<MovingTrash>(items, sync::Mutex::new(tx).into(), controller);
        let answering = async move {
            let mut answers = answers.into_iter();
            let mut questions = RestoreQuestions::default();
            while let Some(msg) = rx.next().await {
                match msg {
                    Message::DialogPush(
                        DialogPage::Replace {
                            tx,
                            conflict_count,
                            keep_both,
                            ..
                        },
                        _,
                    ) => {
                        questions.asked += 1;
                        questions.conflict_counts.push(conflict_count);
                        questions.keep_both_offered.push(keep_both);
                        tx.send(answers.next().unwrap_or(ReplaceResult::Cancel))
                            .await
                            .expect("the restore waits for the answer");
                    }
                    Message::DialogPush(DialogPage::ItemError { tx, .. }, _) => {
                        tx.send(on_error)
                            .await
                            .expect("the restore waits for the answer");
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
            questions
        };
        let (result, questions) = future::join(run, answering).await;
        (result, questions)
    }

    /// An item that `MovingTrash` restores: its trashed copy holds `content`.
    #[cfg(feature = "gvfs")]
    fn stored_item(
        root: &Path,
        name: &str,
        original: &Path,
        content: &str,
    ) -> io::Result<TrashItem> {
        let trashed = root.join("trash").join(name);
        fs::create_dir_all(trashed.parent().unwrap())?;
        fs::write(&trashed, content)?;
        Ok(TrashItem::for_test(
            trashed,
            original.to_path_buf(),
            TrashItemSize::Bytes(content.len() as u64),
        ))
    }

    // A restore whose original path is free asks nothing and puts the item there.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_onto_a_free_path_asks_nothing() -> io::Result<()> {
        let root = empty_fs()?;
        let original = root.path().join("home/a.txt");
        fs::create_dir_all(original.parent().unwrap())?;
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;

        let (result, questions) = restore_answering(
            vec![item],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        assert_eq!(
            result.expect("the restore succeeds").selected,
            [original.clone()]
        );
        assert_eq!(questions.asked, 0);
        assert_eq!(fs::read_to_string(original)?, "trashed");
        Ok(())
    }

    // Replace puts the item at its path and removes what held it: a file, a link without its
    // target, a link to a folder without the folder, a link that dangles, and a folder with
    // everything in it. Nothing is left beside it.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_with_replace_removes_what_held_the_path() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let target = root.path().join("target.txt");
        fs::write(&target, "target")?;
        let target_folder = root.path().join("target-folder");
        fs::create_dir_all(&target_folder)?;
        fs::write(target_folder.join("kept"), "kept")?;
        fs::write(home.join("file.txt"), "old file")?;
        std::os::unix::fs::symlink(&target, home.join("link.txt"))?;
        std::os::unix::fs::symlink(&target_folder, home.join("folder-link.txt"))?;
        std::os::unix::fs::symlink(root.path().join("missing"), home.join("dangling.txt"))?;
        fs::create_dir_all(home.join("folder.txt/inner"))?;
        fs::write(home.join("folder.txt/inner/deep"), "deep")?;
        let names = [
            "dangling.txt",
            "file.txt",
            "folder-link.txt",
            "folder.txt",
            "link.txt",
        ];
        let items = names
            .into_iter()
            .map(|name| stored_item(root.path(), name, &home.join(name), "trashed"))
            .collect::<io::Result<Vec<_>>>()?;

        let (result, questions) = restore_answering(
            items,
            Controller::default(),
            vec![ReplaceResult::Replace(false); names.len()],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(questions.asked, names.len());
        for name in names {
            let path = home.join(name);
            assert!(!path.is_symlink(), "{name} is still a link");
            assert_eq!(fs::read_to_string(&path)?, "trashed", "{name}");
        }
        assert_eq!(fs::read_to_string(&target)?, "target");
        assert_eq!(fs::read_to_string(target_folder.join("kept"))?, "kept");
        let mut left: Vec<_> = fs::read_dir(&home)?
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, names);
        Ok(())
    }

    /// An item that `MovingTrash` restores, deleted at second `deleted` of the epoch.
    #[cfg(feature = "gvfs")]
    fn stored_item_at(
        root: &Path,
        name: &str,
        original: &Path,
        content: &str,
        deleted: u64,
    ) -> io::Result<TrashItem> {
        let mut item = stored_item(root, name, original, content)?;
        item.time_deleted =
            Some(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(deleted));
        Ok(item)
    }

    // Items that share an original path are all restored: the newest keeps the path, whatever the
    // order they came in, and the older ones go beside it without a question.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn items_sharing_an_original_path_are_all_restored() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        let oldest = stored_item_at(root.path(), "a1.txt", &original, "oldest", 1)?;
        let newest = stored_item_at(root.path(), "a3.txt", &original, "newest", 3)?;
        let middle = stored_item_at(root.path(), "a2.txt", &original, "middle", 2)?;

        let (result, questions) = restore_answering(
            vec![oldest, newest, middle],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("every copy is restored");
        assert_eq!(questions.asked, 0);
        assert_eq!(fs::read_to_string(&original)?, "newest");
        let mut beside: Vec<String> = fs::read_dir(&home)?
            .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        beside.sort();
        assert_eq!(beside, ["middle", "newest", "oldest"]);
        assert_eq!(selection.selected.len(), 3);
        Ok(())
    }

    // Skip for all covers what held the paths before the restore: a later copy of a path that the
    // restore put back goes beside it all the same.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn skip_for_all_still_puts_a_later_copy_of_a_path_beside_the_first() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        // Its path sorts first, so Skip for all is chosen before the copies are restored.
        fs::write(home.join("0.txt"), "holder")?;
        let skipped = stored_item(root.path(), "0.txt", &home.join("0.txt"), "skipped")?;
        let original = home.join("a.txt");
        let newer = stored_item_at(root.path(), "a2.txt", &original, "newer", 2)?;
        let older = stored_item_at(root.path(), "a1.txt", &original, "older", 1)?;

        let (result, questions) = restore_answering(
            vec![older, newer, skipped],
            Controller::default(),
            vec![ReplaceResult::Skip(true)],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("the restore succeeds");
        assert_eq!(questions.asked, 1);
        assert_eq!(fs::read_to_string(home.join("0.txt"))?, "holder");
        assert_eq!(fs::read_to_string(&original)?, "newer");
        let [_, beside] = selection.selected.as_slice() else {
            panic!("expected both copies restored, got {selection:?}");
        };
        assert_eq!(fs::read_to_string(beside)?, "older");
        Ok(())
    }

    // A folder is restored before what was once inside it, whatever order they came in, so that a
    // folder that was deleted is not made by its contents and then found taken.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_folder_is_restored_before_what_was_inside_it() -> io::Result<()> {
        let root = empty_fs()?;
        let folder = root.path().join("home/folder");
        let child = stored_item(root.path(), "child.txt", &folder.join("child.txt"), "child")?;
        let trashed_folder = root.path().join("trash/folder");
        fs::create_dir_all(&trashed_folder)?;
        let folder_item =
            TrashItem::for_test(trashed_folder, folder.clone(), TrashItemSize::Entries(0));
        fs::create_dir_all(folder.parent().unwrap())?;

        let (result, questions) = restore_answering(
            vec![child, folder_item],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("both are restored");
        assert_eq!(questions.asked, 0);
        assert_eq!(fs::read_to_string(folder.join("child.txt"))?, "child");
        Ok(())
    }

    // The folders above an item's original path that were deleted are made, and the item goes
    // back to its path.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_makes_the_missing_folders() -> io::Result<()> {
        let root = empty_fs()?;
        let original = root.path().join("home/x/y/a.txt");
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;

        let (result, questions) = restore_answering(
            vec![item],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(questions.asked, 0);
        assert_eq!(fs::read_to_string(&original)?, "trashed");
        Ok(())
    }

    // A restore that fails removes the folders it made, and only those.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_failed_restore_removes_the_folders_it_made() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("x/y/broken-a.txt");
        let item = stored_item(root.path(), "broken-a.txt", &original, "trashed")?;

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(result.is_err(), "the failed item is listed");
        assert!(
            !home.join("x").exists(),
            "a folder this restore made was left"
        );
        assert!(home.exists(), "a folder that was there was removed");
        Ok(())
    }

    // A made folder that another program put something in meanwhile is kept, with the folders
    // above it, since a folder is removed only while it is empty.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_failed_restore_keeps_a_made_folder_that_another_program_filled() -> io::Result<()> {
        let root = empty_fs()?;
        let original = root.path().join("home/x/y/raced-a.txt");
        let item = stored_item(root.path(), "raced-a.txt", &original, "trashed")?;

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(result.is_err(), "the failed item is listed");
        assert_eq!(fs::read_to_string(&original)?, "taken meanwhile");
        Ok(())
    }

    // Folders are made only where the nearest existing folder is on the trashed copy's device: on
    // another device the original filesystem is not mounted there, and making them would fill the
    // folder under its mount point.
    #[cfg(target_os = "linux")]
    #[test]
    fn folders_are_made_only_on_the_trashed_copys_device() -> io::Result<()> {
        let root = empty_fs()?;
        let trashed = root.path().join("trashed.txt");
        fs::write(&trashed, "x")?;
        let dest = root.path().join("gone/a.txt");

        let made = super::make_missing_folders(|| Some(trashed.clone()), &dest)?;
        assert_eq!(made.len(), 1);
        assert!(root.path().join("gone").is_dir());
        fs::remove_dir(root.path().join("gone"))?;

        // The trashed copy of another device (the process table) or none found: nothing is made.
        for other in [Some(PathBuf::from("/proc/self")), None] {
            let made = super::make_missing_folders(move || other, &dest)?;
            assert!(made.is_empty());
            assert!(!root.path().join("gone").exists());
        }
        Ok(())
    }

    // Where no folder is missing, the trashed copy, which can mean asking gvfs, is not looked up.
    #[test]
    fn the_trashed_copy_is_looked_up_only_when_a_folder_is_missing() -> io::Result<()> {
        let root = empty_fs()?;

        let made = super::make_missing_folders(
            || panic!("the trashed copy was looked up"),
            &root.path().join("a.txt"),
        )?;

        assert!(made.is_empty());
        Ok(())
    }

    // A made folder that another program replaced meanwhile with an empty one of the same name is
    // kept: it is not the folder the restore made.
    #[cfg(unix)]
    #[test]
    fn a_made_folder_replaced_meanwhile_is_kept() -> io::Result<()> {
        let root = empty_fs()?;
        let made = root.path().join("made");
        fs::create_dir(&made)?;
        let made_identity = super::identity(&made).expect("a made folder has an identity");
        // The first folder is kept aside while the second is made, so that the two never share an
        // inode number.
        fs::rename(&made, root.path().join("aside"))?;
        fs::create_dir(&made)?;

        super::remove_made_folders(&[(made.clone(), made_identity)]);

        assert!(
            made.is_dir(),
            "a folder this restore did not make was removed"
        );
        Ok(())
    }

    // Folders made before one that cannot be made are removed again, and the restore reports why.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn folders_made_before_one_that_cannot_be_made_are_removed() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        // A name longer than a folder allows cannot be made.
        let original = home.join("x").join("n".repeat(300)).join("a.txt");
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            Vec::new(),
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(result.is_err(), "the failed item is listed");
        assert!(
            !home.join("x").exists(),
            "a folder this restore made was left"
        );
        Ok(())
    }

    // Keep both restores the item under a new name beside what holds the path, which stays as it
    // was; the name follows the type of the trashed item.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_with_keep_both_restores_beside_the_holder() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;

        let (result, questions) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::KeepBoth],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("the restore succeeds");
        assert_eq!(questions.keep_both_offered, [true]);
        assert_eq!(fs::read_to_string(&original)?, "holder");
        let [beside] = selection.selected.as_slice() else {
            panic!("expected one restored item, got {selection:?}");
        };
        assert_ne!(beside, &original);
        assert_eq!(beside.parent(), original.parent());
        assert_eq!(fs::read_to_string(beside)?, "trashed");
        Ok(())
    }

    // Skip leaves the holder and the trashed copy where they are, selects nothing and does not
    // list the item as failed.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_with_skip_leaves_both_and_is_not_a_failure() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;
        let trashed = item.trashed_path().unwrap();

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::Skip(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("a skipped conflict is not a failure");
        assert!(selection.selected.is_empty());
        assert_eq!(fs::read_to_string(&original)?, "holder");
        assert_eq!(fs::read_to_string(trashed)?, "trashed");
        Ok(())
    }

    // Apply to all answers every conflict of the restore, which is asked once, with the count of
    // conflicts beside it.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_asks_once_when_the_answer_applies_to_all() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let items = ["a.txt", "b.txt", "c.txt"]
            .into_iter()
            .map(|name| {
                fs::write(home.join(name), "holder")?;
                stored_item(root.path(), name, &home.join(name), "trashed")
            })
            .collect::<io::Result<Vec<_>>>()?;

        let (result, questions) = restore_answering(
            items,
            Controller::default(),
            vec![ReplaceResult::Replace(true)],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(questions.asked, 1);
        assert_eq!(questions.conflict_counts, [3]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            assert_eq!(fs::read_to_string(home.join(name))?, "trashed");
        }
        Ok(())
    }

    // Cancel in the question ends the restore cancelled and restores nothing more.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_cancelled_in_its_question_restores_nothing_more() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        fs::write(home.join("a.txt"), "holder")?;
        let items = vec![
            stored_item(root.path(), "a.txt", &home.join("a.txt"), "trashed")?,
            stored_item(root.path(), "b.txt", &home.join("b.txt"), "trashed")?,
        ];
        let controller = Controller::default();

        let (result, _) = restore_answering(
            items,
            controller.clone(),
            vec![ReplaceResult::Cancel],
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(result.is_err());
        assert!(controller.is_cancelled());
        assert_eq!(fs::read_to_string(home.join("a.txt"))?, "holder");
        assert!(!home.join("b.txt").exists());
        Ok(())
    }

    // A restore that fails after Replace gives back what it set aside: the user's holder is
    // never lost to a restore that did not happen.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_failed_restore_after_replace_gives_the_holder_back() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let item = stored_item(root.path(), "broken-a.txt", &original, "trashed")?;

        let (result, questions) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::Replace(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        let err = result.expect_err("the restore failed and was skipped");
        assert_eq!(skipped_paths(&err), [original.clone()]);
        assert_eq!(questions.asked, 1);
        assert_eq!(fs::read_to_string(&original)?, "holder");
        assert_eq!(
            fs::read_dir(&home)?.count(),
            1,
            "something was left beside it"
        );
        Ok(())
    }

    // Replace for all covers what held the paths before the restore, never an item that the
    // restore put back itself: a second item with the same original path is put beside the first,
    // so the first one is not removed unseen, and nothing is asked for it.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn replace_for_all_never_removes_an_item_the_restore_put_back() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let first = stored_item_at(root.path(), "a.txt", &original, "first", 2)?;
        let second = stored_item_at(root.path(), "a.2.txt", &original, "second", 1)?;

        let (result, questions) = restore_answering(
            vec![first, second],
            Controller::default(),
            vec![ReplaceResult::Replace(true), ReplaceResult::Skip(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("the restore succeeds");
        assert_eq!(
            questions.asked, 1,
            "only the holder that was there before is asked"
        );
        assert_eq!(fs::read_to_string(&original)?, "first");
        let [_, beside] = selection.selected.as_slice() else {
            panic!("expected both items restored, got {selection:?}");
        };
        assert_eq!(fs::read_to_string(beside)?, "second");
        Ok(())
    }

    // Keep both names the item after its own name, as a copy of it would be named, whatever name
    // the Trash stored it under and whatever holds its path: here a file stored as a.2.txt whose
    // path a folder holds.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn keep_both_names_the_item_after_its_own_name_and_type() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        let original = home.join("a.txt");
        fs::create_dir_all(original.join("inner"))?;
        let a_file = root.path().join("elsewhere/a.txt");
        fs::create_dir_all(a_file.parent().unwrap())?;
        fs::write(&a_file, "a file")?;
        let expected = super::copy_unique_path(&a_file, &home);
        let item = stored_item(root.path(), "a.2.txt", &original, "trashed")?;

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::KeepBoth],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("the restore succeeds");
        assert_eq!(selection.selected, [expected.clone()]);
        assert_eq!(fs::read_to_string(&expected)?, "trashed");
        assert!(original.join("inner").is_dir());
        Ok(())
    }

    // Replace works for a name as long as a folder allows: what holds it is set aside under a
    // name no longer than the folder allows.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_with_replace_takes_a_name_of_the_longest_length() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let name = "a".repeat(255);
        let original = home.join(&name);
        fs::write(&original, "holder")?;
        let item = stored_item(root.path(), &name, &original, "trashed")?;

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::Replace(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(fs::read_to_string(&original)?, "trashed");
        assert_eq!(
            fs::read_dir(&home)?.count(),
            1,
            "something was left beside it"
        );
        Ok(())
    }

    // A cancel made while the question is open wins over its answer: the restore ends cancelled,
    // what holds the path stays and the item stays in the Trash.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_cancel_made_during_the_question_wins_over_its_answer() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;
        let trashed = item.trashed_path().unwrap();
        let controller = Controller::default();
        let (tx, mut rx) = mpsc::channel(1);
        let run = super::restore_items::<MovingTrash>(
            vec![item],
            sync::Mutex::new(tx).into(),
            controller.clone(),
        );
        let canceller = controller.clone();
        let answering = async move {
            while let Some(msg) = rx.next().await {
                match msg {
                    Message::DialogPush(DialogPage::Replace { tx, .. }, _) => {
                        canceller.cancel();
                        tx.send(ReplaceResult::Replace(false))
                            .await
                            .expect("the restore waits for the answer");
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
        };
        let (result, ()) = future::join(run, answering).await;

        assert!(result.is_err());
        assert!(controller.is_cancelled());
        assert_eq!(fs::read_to_string(&original)?, "holder");
        assert_eq!(fs::read_to_string(trashed)?, "trashed");
        Ok(())
    }

    // Skip with Apply to all answers every later conflict of the restore: it is asked once, and
    // each item whose path is taken stays in the Trash beside its holder.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn skip_for_all_skips_every_conflict_after_one_question() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let items = ["a.txt", "b.txt"]
            .into_iter()
            .map(|name| {
                fs::write(home.join(name), "holder")?;
                stored_item(root.path(), name, &home.join(name), "trashed")
            })
            .collect::<io::Result<Vec<_>>>()?;

        let (result, questions) = restore_answering(
            items,
            Controller::default(),
            vec![ReplaceResult::Skip(true)],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("skipped conflicts are not failures");
        assert!(selection.selected.is_empty());
        assert_eq!(questions.asked, 1);
        for name in ["a.txt", "b.txt"] {
            assert_eq!(fs::read_to_string(home.join(name))?, "holder");
            assert_eq!(
                fs::read_to_string(root.path().join("trash").join(name))?,
                "trashed"
            );
        }
        Ok(())
    }

    // Replace for all never removes an item that the restore put back, also when that item lies
    // inside what holds a later item's path: a folder is restored before a file once inside it,
    // and the file asks, so that what the folder put back is not removed unseen.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn replace_for_all_never_removes_an_item_the_restore_put_inside_or_around()
    -> io::Result<()> {
        {
            let root = empty_fs()?;
            let home = root.path().join("home");
            let folder = home.join("folder");
            fs::create_dir_all(&folder)?;
            fs::write(home.join("other.txt"), "holder")?;
            let other = stored_item(root.path(), "other.txt", &home.join("other.txt"), "other")?;
            let file = stored_item(root.path(), "file.txt", &folder.join("file.txt"), "file")?;
            let trashed_folder = root.path().join("trash/folder");
            fs::create_dir_all(&trashed_folder)?;
            fs::write(trashed_folder.join("file.txt"), "inside")?;
            let folder_item =
                TrashItem::for_test(trashed_folder, folder.clone(), TrashItemSize::Entries(1));
            let (items, kept) = (vec![other, file, folder_item], "inside");

            let (result, questions) = restore_answering(
                items,
                Controller::default(),
                vec![ReplaceResult::Replace(true), ReplaceResult::Skip(false)],
                ErrorResolution::Skip(false),
            )
            .await;

            result.expect("the restore succeeds");
            assert_eq!(questions.asked, 2);
            assert_eq!(fs::read_to_string(folder.join("file.txt"))?, kept);
        }
        Ok(())
    }

    // The same holds when the paths differ in spelling only: an item put back through a symlinked
    // folder is found inside the real folder that Replace for all would remove.
    #[cfg(all(feature = "gvfs", unix))]
    #[test(compio::test)]
    async fn replace_for_all_sees_through_a_symlinked_folder() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        let real = home.join("real");
        let folder = real.join("folder");
        fs::create_dir_all(&folder)?;
        std::os::unix::fs::symlink(&real, home.join("link"))?;
        fs::write(home.join("other.txt"), "holder")?;
        let other = stored_item(root.path(), "other.txt", &home.join("other.txt"), "other")?;
        // Put back through the link, into the folder that the next item replaces.
        let file = stored_item(
            root.path(),
            "file.txt",
            &home.join("link/folder/file.txt"),
            "file",
        )?;
        let trashed_folder = root.path().join("trash/folder");
        fs::create_dir_all(&trashed_folder)?;
        let folder_item =
            TrashItem::for_test(trashed_folder, folder.clone(), TrashItemSize::Entries(0));

        let (result, questions) = restore_answering(
            vec![other, file, folder_item],
            Controller::default(),
            vec![ReplaceResult::Replace(true), ReplaceResult::Skip(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(questions.asked, 2);
        assert_eq!(fs::read_to_string(folder.join("file.txt"))?, "file");
        Ok(())
    }

    // A set-aside name that an entry left by an earlier run already holds is passed over, so that
    // what an interrupted restore left there is never replaced.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_restore_with_replace_never_replaces_an_earlier_set_aside_entry() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        // More entries than this test binary makes set-aside names, so that the next name is held
        // whatever the count has reached.
        let earlier: Vec<_> = (0..1024)
            .map(|n| home.join(format!(".replaced-{}-{n}", std::process::id())))
            .collect();
        for path in &earlier {
            fs::write(path, "earlier")?;
        }
        let item = stored_item(root.path(), "a.txt", &original, "trashed")?;

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::Replace(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(fs::read_to_string(&original)?, "trashed");
        for path in &earlier {
            assert_eq!(fs::read_to_string(path)?, "earlier", "{}", path.display());
        }
        Ok(())
    }

    // Keep both numbers a trashed folder after its whole name, as a copy of a folder is numbered,
    // whatever holds its path: here a folder called a.txt whose path a file holds.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn keep_both_numbers_a_trashed_folder_after_its_whole_name() -> io::Result<()> {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let a_folder = root.path().join("elsewhere/a.txt");
        fs::create_dir_all(&a_folder)?;
        let expected = super::copy_unique_path(&a_folder, &home);
        let trashed = root.path().join("trash/a.txt");
        fs::create_dir_all(trashed.join("inner"))?;
        let item = TrashItem::for_test(trashed, original.clone(), TrashItemSize::Entries(1));

        let (result, _) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::KeepBoth],
            ErrorResolution::Skip(false),
        )
        .await;

        let selection = result.expect("the restore succeeds");
        assert_eq!(selection.selected, [expected.clone()]);
        assert!(expected.join("inner").is_dir());
        assert_eq!(fs::read_to_string(&original)?, "holder");
        Ok(())
    }

    // Replace for all never removes an item the restore put back however its path is spelled: the
    // holder is that item reached through a symlinked folder, which puts the later item beside it
    // without a question, or lies inside a restored folder reached that way, which asks.
    #[cfg(all(feature = "gvfs", unix))]
    #[test(compio::test)]
    async fn replace_for_all_asks_about_a_restored_item_spelled_through_a_symlinked_folder()
    -> io::Result<()> {
        for inside in [false, true] {
            let root = empty_fs()?;
            let home = root.path().join("home");
            let real = home.join("real");
            fs::create_dir_all(&real)?;
            std::os::unix::fs::symlink(&real, home.join("link"))?;
            fs::write(home.join("other.txt"), "holder")?;
            let other = stored_item(root.path(), "other.txt", &home.join("other.txt"), "other")?;
            let (restored, holder) = if inside {
                let trashed_folder = root.path().join("trash/folder");
                fs::create_dir_all(&trashed_folder)?;
                fs::write(trashed_folder.join("a.txt"), "restored")?;
                let folder = TrashItem::for_test(
                    trashed_folder,
                    home.join("link/folder"),
                    TrashItemSize::Entries(1),
                );
                (folder, real.join("folder/a.txt"))
            } else {
                let file = stored_item(root.path(), "a.txt", &home.join("link/a.txt"), "restored")?;
                (file, real.join("a.txt"))
            };
            let later = stored_item(root.path(), "later.txt", &holder, "later")?;

            let (result, questions) = restore_answering(
                vec![other, restored, later],
                Controller::default(),
                vec![ReplaceResult::Replace(true), ReplaceResult::Skip(false)],
                ErrorResolution::Skip(false),
            )
            .await;

            result.expect("the restore succeeds");
            assert_eq!(
                questions.asked,
                if inside { 2 } else { 1 },
                "inside: {inside}"
            );
            assert_eq!(fs::read_to_string(&holder)?, "restored", "inside: {inside}");
        }
        Ok(())
    }

    // Replace for all covers a link that held its path before the restore, also when the link
    // leads to a folder the restore put back: the link is replaced without a question, and the
    // folder stays.
    #[cfg(all(feature = "gvfs", unix))]
    #[test(compio::test)]
    async fn replace_for_all_replaces_a_link_to_a_restored_folder_without_asking() -> io::Result<()>
    {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let folder = home.join("folder");
        std::os::unix::fs::symlink(&folder, home.join("link"))?;
        fs::write(home.join("other.txt"), "holder")?;
        let other = stored_item(root.path(), "other.txt", &home.join("other.txt"), "other")?;
        let trashed_folder = root.path().join("trash/folder");
        fs::create_dir_all(&trashed_folder)?;
        fs::write(trashed_folder.join("inner.txt"), "inner")?;
        let folder_item =
            TrashItem::for_test(trashed_folder, folder.clone(), TrashItemSize::Entries(1));
        let link = stored_item(root.path(), "link", &home.join("link"), "link")?;

        let (result, questions) = restore_answering(
            vec![other, folder_item, link],
            Controller::default(),
            vec![ReplaceResult::Replace(true)],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the restore succeeds");
        assert_eq!(questions.asked, 1);
        assert!(!home.join("link").is_symlink());
        assert_eq!(fs::read_to_string(home.join("link"))?, "link");
        assert_eq!(fs::read_to_string(folder.join("inner.txt"))?, "inner");
        Ok(())
    }

    // Replacing a holder risks an item the restore put back when the holder is that item, holds
    // it or lies inside it, judged by identity, and whenever either side cannot be identified; an
    // entry beside a restored item is no risk. The identities are made up: on device 1, the root
    // (1) holds home (2), which holds the restored item (3), with an entry (4) inside it and a
    // sibling (5) beside it, and the root holds another folder (6).
    #[test]
    fn replacing_risks_a_restored_item_only_by_identity_or_when_unknown() {
        use super::{OnDisk, PlacedOnDisk};
        let on_disk = |entry: u64, folders: &[u64]| OnDisk {
            entry: Some((1, entry)),
            folders: Some(folders.iter().map(|&inode| (1, inode)).collect()),
        };
        let mut placed = PlacedOnDisk::default();
        placed.record(on_disk(3, &[2, 1]));
        let unreadable_entry = OnDisk {
            entry: None,
            folders: Some(vec![(1, 2), (1, 1)]),
        };
        let unreadable_folders = OnDisk {
            entry: Some((1, 5)),
            folders: None,
        };
        for (holder, at_risk, case) in [
            (on_disk(5, &[2, 1]), false, "a sibling of the restored item"),
            (
                on_disk(6, &[1]),
                false,
                "a folder beside the one that holds it",
            ),
            (on_disk(3, &[2, 1]), true, "the restored item"),
            (on_disk(2, &[1]), true, "the folder that holds it"),
            (on_disk(4, &[3, 2, 1]), true, "an entry inside it"),
            (unreadable_entry, true, "an entry that cannot be read"),
            (unreadable_folders, true, "folders that cannot be read"),
        ] {
            assert_eq!(placed.at_risk_from_replacing(&holder), at_risk, "{case}");
        }
        placed.record(OnDisk {
            entry: Some((1, 7)),
            folders: None,
        });
        assert!(
            placed.at_risk_from_replacing(&on_disk(5, &[2, 1])),
            "a restored item that cannot be identified rules nothing out"
        );
    }

    // Replacing what holds a path removes what the restore put at that path, at a folder above it
    // or inside it, and nothing else: not an entry whose name only starts like the path's.
    #[test]
    fn removes_placed_finds_an_item_at_above_or_inside_the_path() {
        let placed: std::collections::BTreeSet<PathBuf> = ["/h/a", "/h/b/c", "/h/d.txt"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        for (path, removes) in [
            ("/h/a", true),
            ("/h/a/x", true),
            ("/h/b", true),
            ("/h", true),
            ("/h/d", false),
            ("/h/e", false),
        ] {
            assert_eq!(
                super::removes_placed(&placed, Path::new(path)),
                removes,
                "{path}"
            );
        }
    }

    // A restore that fails after Replace never puts the holder back over what took the path
    // meanwhile: that stays, and the holder is kept beside it under its set-aside name.
    #[cfg(feature = "gvfs")]
    #[test(compio::test)]
    async fn a_failed_restore_never_puts_the_holder_back_over_what_took_the_path() -> io::Result<()>
    {
        let root = empty_fs()?;
        let home = root.path().join("home");
        fs::create_dir_all(&home)?;
        let original = home.join("a.txt");
        fs::write(&original, "holder")?;
        let item = stored_item(root.path(), "raced-a.txt", &original, "trashed")?;

        let (result, questions) = restore_answering(
            vec![item],
            Controller::default(),
            vec![ReplaceResult::Replace(false)],
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect_err("the restore failed and was skipped");
        assert_eq!(questions.asked, 1);
        assert_eq!(fs::read_to_string(&original)?, "taken meanwhile");
        let mut kept = fs::read_dir(&home)?
            .map(|entry| fs::read_to_string(entry?.path()))
            .collect::<io::Result<Vec<_>>>()?;
        kept.sort();
        assert_eq!(kept, ["holder", "taken meanwhile"]);
        Ok(())
    }

    /// Performs `operation`, answering each item error with `answer`; also gives the paths asked about.
    async fn perform_asking_items(
        operation: Operation,
        answer: ErrorResolution,
    ) -> (Result<OperationSelection, OperationError>, Vec<PathBuf>) {
        let mut asked = Vec::new();
        let (result, _) = perform_asking(operation, Controller::default(), |failure| {
            asked.push(failure.path.clone());
            answer
        })
        .await;
        (result, asked)
    }

    // An archive that cannot be extracted asks Retry, Skip or Cancel and the rest are extracted;
    // the operation ends listing the skipped archive, which leaves no folder behind.
    #[test(compio::test)]
    async fn extract_skips_a_failing_archive_and_carries_on() -> io::Result<()> {
        let dir = empty_fs()?;
        let bad = dir.path().join("bad.zip");
        fs::write(&bad, b"not an archive")?;
        let good = dir.path().join("good.zip");
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(&good)?);
            archive.start_file("a.txt", zip::write::SimpleFileOptions::default())?;
            archive.write_all(b"a")?;
            archive.finish()?;
        }
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: vec![bad.clone(), good.clone()].into(),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let err = result.expect_err("a skipped archive ends the extract listing it");
        assert_eq!(skipped_paths(&err), [bad.clone()]);
        let OperationErrorType::Skipped { selection, .. } = &err.kind else {
            unreachable!("skipped_paths checked the kind");
        };
        assert_eq!(selection.selected, [dir.path().join("good")]);
        assert_eq!(asked, [bad]);
        assert_eq!(fs::read_to_string(dir.path().join("good/a.txt"))?, "a");
        assert!(
            !dir.path().join("bad").exists(),
            "a partial folder was left"
        );
        let retried = item_error::retry_operations(
            &Operation::Extract {
                paths: Box::new([]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            match &err.kind {
                OperationErrorType::Skipped { failures, .. } => failures.as_slice(),
                _ => unreachable!(),
            },
        );
        assert!(
            matches!(retried.as_slice(), [Operation::Extract { paths, .. }] if paths.len() == 1)
        );
        Ok(())
    }

    // An archive that fails after it began to write leaves no folder, so that skipping it leaves
    // nothing partial.
    #[test(compio::test)]
    async fn extract_removes_what_a_failing_archive_wrote() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("cut.tar");
        {
            let mut archive = tar::Builder::new(Vec::new());
            for name in ["one.txt", "two.txt"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(2000);
                header.set_cksum();
                archive.append_data(&mut header, name, &[b'x'; 2000][..])?;
            }
            let mut bytes = archive.into_inner()?;
            bytes.truncate(2600);
            fs::write(&archive_path, bytes)?;
        }
        let (result, _) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert_eq!(skipped_paths(&result.expect_err("skipped")), [archive_path]);
        assert!(
            !dir.path().join("cut").exists(),
            "a partial folder was left"
        );
        Ok(())
    }

    // The files under a folder source are archived with it.
    #[test(compio::test)]
    async fn compress_archives_what_is_under_a_folder() -> io::Result<()> {
        let dir = empty_fs()?;
        fs::create_dir_all(dir.path().join("folder"))?;
        fs::write(dir.path().join("folder/f.txt"), b"f")?;
        let target = dir.path().join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![dir.path().join("folder")],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Cancel,
        )
        .await;
        result.expect("nothing failed");
        assert!(asked.is_empty());
        let archive = zip::ZipArchive::new(fs::File::open(&target)?)?;
        assert_eq!(archive.len(), 2);
        Ok(())
    }

    /// A zip archive of `entries`, each a name and its content.
    fn zip_of(path: &Path, entries: &[(&str, &str)]) -> io::Result<()> {
        let mut archive = zip::ZipWriter::new(fs::File::create(path)?);
        for (name, content) in entries {
            archive.start_file(*name, zip::write::SimpleFileOptions::default())?;
            archive.write_all(content.as_bytes())?;
        }
        archive.finish()?;
        Ok(())
    }

    /// A tar archive of `entries`, each a name and its content.
    fn tar_of(path: &Path, entries: &[(&str, &str)]) -> io::Result<()> {
        let mut archive = tar::Builder::new(Vec::new());
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, name, content.as_bytes())?;
        }
        fs::write(path, archive.into_inner()?)
    }

    /// The entries that an extract skipped, as the messages say, and the archives it listed.
    fn skipped_entries(err: &OperationError) -> Vec<(PathBuf, String)> {
        let OperationErrorType::Skipped { failures, .. } = &err.kind else {
            panic!("expected the skipped items, got {err:?}");
        };
        failures
            .iter()
            .map(|failure| (failure.path.clone(), failure.message.clone()))
            .collect()
    }

    // The entries in these archives: the file "b" cannot be made where the folder "b" is.
    const BLOCKED: &[(&str, &str)] = &[
        ("a.txt", "a"),
        ("b/x.txt", "x"),
        ("b", "blocked"),
        ("c.txt", "c"),
    ];

    // An entry that fails asks, and once skipped is listed with its archive while the rest of the
    // archive is extracted, leaving no file where the entry failed.
    async fn extract_skips_a_failing_entry(name: &str) -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join(name);
        if name.ends_with(".zip") {
            zip_of(&archive_path, BLOCKED)?;
        } else {
            tar_of(&archive_path, BLOCKED)?;
        }
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let err = result.expect_err("a skipped entry ends the extract listing it");
        let skipped = skipped_entries(&err);
        assert_eq!(asked, [archive_path.clone()]);
        let [(path, message)] = skipped.as_slice() else {
            panic!("expected one skipped entry: {skipped:?}");
        };
        assert_eq!(path, &archive_path);
        assert!(message.starts_with("b: "), "{message}");
        let causes: Vec<&str> = message.split(": ").collect();
        assert!(
            causes.windows(2).all(|pair| pair[0] != pair[1]),
            "a cause is repeated: {message}"
        );
        let folder = dir.path().join(name.split('.').next().unwrap());
        assert_eq!(fs::read_to_string(folder.join("a.txt"))?, "a");
        assert_eq!(fs::read_to_string(folder.join("b/x.txt"))?, "x");
        assert_eq!(fs::read_to_string(folder.join("c.txt"))?, "c");
        assert!(
            folder.join("b").is_dir(),
            "the folder that blocked the entry"
        );
        let OperationErrorType::Skipped { selection, .. } = &err.kind else {
            unreachable!()
        };
        assert_eq!(selection.selected, [folder]);
        Ok(())
    }

    #[test(compio::test)]
    async fn zip_skips_a_failing_entry() -> io::Result<()> {
        extract_skips_a_failing_entry("blocked.zip").await
    }

    #[test(compio::test)]
    async fn tar_skips_a_failing_entry() -> io::Result<()> {
        extract_skips_a_failing_entry("blocked.tar").await
    }

    // Skip with Apply to all spans the entries of every archive of the operation: it is asked
    // once.
    #[test(compio::test)]
    async fn skip_for_all_spans_the_entries_of_every_archive() -> io::Result<()> {
        let dir = empty_fs()?;
        let (one, two) = (dir.path().join("one.zip"), dir.path().join("two.tar"));
        zip_of(&one, BLOCKED)?;
        tar_of(&two, BLOCKED)?;
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: vec![one.clone(), two.clone()].into(),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(true),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the entries are listed"));
        assert_eq!(asked, [one.clone()], "asked once");
        assert_eq!(
            skipped
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            [one, two]
        );
        assert_eq!(fs::read_to_string(dir.path().join("two/c.txt"))?, "c");
        Ok(())
    }

    // Retry runs the entry again; it still fails, and Skip then ends it.
    #[test(compio::test)]
    async fn a_retried_entry_asks_again() -> io::Result<()> {
        for name in ["retry.zip", "retry.tar"] {
            let dir = empty_fs()?;
            let archive_path = dir.path().join(name);
            if name.ends_with(".zip") {
                zip_of(&archive_path, BLOCKED)?;
            } else {
                tar_of(&archive_path, BLOCKED)?;
            }
            let answers =
                std::sync::Mutex::new(vec![ErrorResolution::Retry, ErrorResolution::Skip(false)]);
            let (tx, mut rx) = mpsc::channel(1);
            let operation = Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            };
            let run = async move {
                operation
                    .perform(&sync::Mutex::new(tx).into(), Controller::default())
                    .await
            };
            let answering = async move {
                let mut asked = 0;
                while let Some(msg) = rx.next().await {
                    if let Message::DialogPush(DialogPage::ItemError { tx, .. }, _) = msg {
                        asked += 1;
                        let answer = answers.lock().unwrap().remove(0);
                        tx.send(answer).await.expect("the extract waits");
                    }
                }
                asked
            };
            let (result, asked) = future::join(run, answering).await;
            assert_eq!(asked, 2, "{name}");
            assert_eq!(
                skipped_entries(&result.expect_err("listed")).len(),
                1,
                "{name}"
            );
        }
        Ok(())
    }

    // A tar cut inside an entry's data asks one question, about the archive, lists no entry and
    // leaves no folder.
    #[test(compio::test)]
    async fn a_tar_cut_inside_an_entry_asks_about_the_archive_only() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("cut.tar");
        tar_of(
            &archive_path,
            &[("one.txt", &"x".repeat(2000)), ("two.txt", "y")],
        )?;
        let bytes = fs::read(&archive_path)?;
        fs::write(&archive_path, &bytes[..1000])?;
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the archive is skipped"));
        assert_eq!(asked, [archive_path.clone()]);
        assert_eq!(skipped.len(), 1);
        assert!(!skipped[0].1.starts_with("one.txt: "), "{}", skipped[0].1);
        assert!(!dir.path().join("cut").exists(), "a folder was left");
        Ok(())
    }

    // A folder entry with restrictive permissions is applied last, so its files are extracted.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_read_only_folder_entry_does_not_block_its_files() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = empty_fs()?;
        let archive_path = dir.path().join("ro.tar");
        {
            let mut archive = tar::Builder::new(Vec::new());
            let mut folder = tar::Header::new_gnu();
            folder.set_entry_type(tar::EntryType::Directory);
            folder.set_mode(0o555);
            folder.set_size(0);
            folder.set_cksum();
            archive.append_data(&mut folder, "ro/", io::empty())?;
            let mut inner = tar::Header::new_gnu();
            inner.set_entry_type(tar::EntryType::Directory);
            inner.set_mode(0o755);
            inner.set_size(0);
            inner.set_cksum();
            archive.append_data(&mut inner, "ro/sub/", io::empty())?;
            let mut file = tar::Header::new_gnu();
            file.set_size(1);
            file.set_mode(0o644);
            file.set_cksum();
            archive.append_data(&mut file, "ro/sub/f.txt", &b"f"[..])?;
            fs::write(&archive_path, archive.into_inner()?)?;
        }
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Cancel,
        )
        .await;
        result.expect("extracted");
        assert!(asked.is_empty(), "{asked:?}");
        let folder = dir.path().join("ro/ro");
        assert_eq!(fs::read_to_string(folder.join("sub/f.txt"))?, "f");
        assert_eq!(fs::metadata(&folder)?.permissions().mode() & 0o777, 0o555);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    // An archive is listed once for the retry, however many of its entries were skipped.
    #[test]
    fn retrying_skipped_entries_extracts_each_archive_once() {
        let failure = |archive: &str, message: &str| ItemFailure {
            action: ItemAction::Extract,
            path: PathBuf::from(archive),
            to: PathBuf::from("/out"),
            message: message.to_string(),
            removal: false,
        };
        let retried = item_error::retry_operations(
            &Operation::Extract {
                paths: Box::new([]),
                to: PathBuf::from("/out"),
                password: None,
            },
            &[
                failure("/a.zip", "x: bad"),
                failure("/a.zip", "y: bad"),
                failure("/b.tar", "z: bad"),
            ],
        );
        assert!(matches!(
            retried.as_slice(),
            [Operation::Extract { paths, .. }] if paths.as_ref() == [PathBuf::from("/a.zip"), PathBuf::from("/b.tar")]
        ));
    }

    // Cancel in the question ends the extract cancelled, with nothing partial left.
    #[test(compio::test)]
    async fn extract_cancelled_in_its_question_leaves_no_folder() -> io::Result<()> {
        let dir = empty_fs()?;
        let bad = dir.path().join("bad.zip");
        fs::write(&bad, b"not an archive")?;
        let controller = Controller::default();
        let (result, asked) = perform_asking(
            Operation::Extract {
                paths: Box::new([bad]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            controller.clone(),
            |_| ErrorResolution::Cancel,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(asked, 1);
        assert!(controller.is_cancelled(), "{:?}", controller.state());
        assert!(!dir.path().join("bad").exists());
        Ok(())
    }

    // A source that cannot be read asks and, once skipped, is left out of the archive, which is
    // made from the rest; with Apply to all it asks once for several.
    async fn compress_skips_a_failing_source(
        archive_type: crate::app::ArchiveType,
    ) -> io::Result<()> {
        let dir = empty_fs()?;
        let good = dir.path().join("good.txt");
        fs::write(&good, b"good")?;
        let (gone, gone_too) = (dir.path().join("gone.txt"), dir.path().join("gone2.txt"));
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![gone.clone(), good, gone_too.clone()],
                to: target.clone(),
                archive_type,
                password: None,
            },
            ErrorResolution::Skip(true),
        )
        .await;

        let err = result.expect_err("skipped sources end the compress listing them");
        assert_eq!(skipped_paths(&err), [gone.clone(), gone_too]);
        assert_eq!(asked, [gone], "Apply to all asks once");
        let names: Vec<String> = match archive_type {
            crate::app::ArchiveType::Zip => {
                let mut archive = zip::ZipArchive::new(fs::File::open(&target)?)?;
                (0..archive.len())
                    .map(|i| {
                        archive
                            .by_index(i)
                            .and_then(|f| f.name().map(|n| n.into_owned()))
                    })
                    .collect::<Result<_, _>>()?
            }
            crate::app::ArchiveType::Tgz => {
                let decoder = flate2::read::GzDecoder::new(fs::File::open(&target)?);
                tar::Archive::new(decoder)
                    .entries()?
                    .map(|e| Ok(e?.path()?.to_string_lossy().into_owned()))
                    .collect::<io::Result<_>>()?
            }
        };
        assert_eq!(names, ["good.txt"]);
        Ok(())
    }

    // A source whose name is not valid UTF-8 cannot be an entry of a zip: it asks and, once
    // skipped, is left out; a tar names it with the bytes of its path, so it asks nothing.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_source_with_a_non_utf8_name_is_asked_about_for_a_zip_only() -> io::Result<()> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        for archive_type in [crate::app::ArchiveType::Zip, crate::app::ArchiveType::Tgz] {
            let dir = empty_fs()?;
            let good = dir.path().join("good.txt");
            fs::write(&good, b"good")?;
            let odd = dir.path().join(OsStr::from_bytes(b"odd\xff.txt"));
            fs::write(&odd, b"odd")?;
            let target = dir
                .path()
                .join(format!("archive{}", archive_type.extension()));
            let (result, asked) = perform_asking_items(
                Operation::Compress {
                    paths: vec![good, odd.clone()],
                    to: target.clone(),
                    archive_type,
                    password: None,
                },
                ErrorResolution::Skip(false),
            )
            .await;

            if archive_type == crate::app::ArchiveType::Zip {
                let err = result.expect_err("the source is listed as skipped");
                assert_eq!(skipped_paths(&err), [odd.clone()]);
                assert_eq!(asked, [odd]);
                let mut archive = zip::ZipArchive::new(fs::File::open(&target)?)?;
                assert_eq!(archive.len(), 1);
                assert_eq!(archive.by_index(0)?.name()?, "good.txt");
            } else {
                result.expect("a tar holds a name of any bytes");
                assert!(asked.is_empty(), "{asked:?}");
                let decoder = flate2::read::GzDecoder::new(fs::File::open(&target)?);
                let count = tar::Archive::new(decoder).entries()?.count();
                assert_eq!(count, 2);
            }
        }
        Ok(())
    }

    // A zip names each entry by its path below the archive's folder, so files whose names are
    // valid UTF-8 are archived without a question also in a folder whose own name is not.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_zip_in_a_folder_whose_name_is_not_utf8_asks_nothing() -> io::Result<()> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let root = empty_fs()?;
        let dir = root.path().join(OsStr::from_bytes(b"dir\xff"));
        fs::create_dir(&dir)?;
        let source = dir.join("good.txt");
        fs::write(&source, b"good")?;
        let target = dir.join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![source],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect("the name below the archive's folder is valid UTF-8");
        assert!(asked.is_empty(), "{asked:?}");
        let mut archive = zip::ZipArchive::new(fs::File::open(&target)?)?;
        assert_eq!(archive.len(), 1);
        assert_eq!(archive.by_index(0)?.name()?, "good.txt");
        Ok(())
    }

    #[test(compio::test)]
    async fn zip_skips_a_failing_source() -> io::Result<()> {
        compress_skips_a_failing_source(crate::app::ArchiveType::Zip).await
    }

    #[test(compio::test)]
    async fn tgz_skips_a_failing_source() -> io::Result<()> {
        compress_skips_a_failing_source(crate::app::ArchiveType::Tgz).await
    }

    // When every source is skipped no archive is made.
    #[test(compio::test)]
    async fn compress_with_every_source_skipped_makes_no_archive() -> io::Result<()> {
        let dir = empty_fs()?;
        let target = dir.path().join("archive.zip");
        let (result, _) = perform_asking_items(
            Operation::Compress {
                paths: vec![dir.path().join("gone.txt")],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert!(result.is_err());
        assert!(!target.exists());
        Ok(())
    }

    /// Empties the Trash `B` under `controller`, answering every item error with `answer`.
    async fn empty_trash_answering<B: TrashExt + 'static>(
        controller: Controller,
        answer: ErrorResolution,
    ) -> Result<OperationSelection, OperationError> {
        let (tx, mut rx) = mpsc::channel(1);
        let run = super::empty_trash::<B>(sync::Mutex::new(tx).into(), controller);
        let answering = async move {
            while let Some(msg) = rx.next().await {
                if let Message::DialogPush(DialogPage::ItemError { tx, .. }, _) = msg {
                    tx.send(answer)
                        .await
                        .expect("the operation waits for the item error answer");
                }
            }
        };
        future::join(run, answering).await.0
    }

    // Empty trash carries on past an item it cannot delete, ends listing that item with its
    // error, and retries it as a delete from the Trash.
    #[test(compio::test)]
    async fn empty_trash_lists_the_item_it_could_not_delete_and_retries_it() {
        let err = empty_trash_answering::<StuckTrash>(
            Controller::default(),
            ErrorResolution::Skip(false),
        )
        .await
        .expect_err("the skipped item ends the empty trash listing it");

        let OperationErrorType::Skipped { failures, .. } = &err.kind else {
            panic!("empty trash did not list the item it skipped: {err:?}");
        };
        assert_eq!(
            failures
                .iter()
                .map(|failure| (failure.path.clone(), failure.message.clone()))
                .collect::<Vec<_>>(),
            [(PathBuf::from("/home/stuck"), "permission denied".to_owned())]
        );
        // A gio Trash item equals only itself, so the retried item is told by its path.
        let retried = item_error::retry_operations(&Operation::EmptyTrash, failures);
        let [Operation::DeleteTrash { items }] = retried.as_slice() else {
            panic!("empty trash did not retry its skipped item from the Trash: {retried:?}");
        };
        assert_eq!(
            items
                .iter()
                .map(|item| item.original_path.clone())
                .collect::<Vec<_>>(),
            [PathBuf::from("/home/stuck")]
        );
    }

    // Cancel in the dialog ends an empty trash as cancelled, not failed.
    #[test(compio::test)]
    async fn cancelling_the_dialog_ends_an_empty_trash_cancelled() {
        let controller = Controller::default();

        let result =
            empty_trash_answering::<StuckTrash>(controller.clone(), ErrorResolution::Cancel).await;

        assert!(result.is_err());
        assert!(controller.is_cancelled());
        assert!(!controller.is_failed());
    }

    // A Trash that cannot be listed fails the empty trash with the listing's error. Only the
    // fallback Trash, which cannot list, is safe to empty in a test: the gio Trash is the user's.
    #[cfg(not(feature = "gvfs"))]
    #[test(compio::test)]
    async fn empty_trash_fails_when_the_trash_cannot_be_listed() {
        let controller = Controller::default();

        let err = perform_answering(
            Operation::EmptyTrash,
            controller.clone(),
            Answers::skip_failed_items(),
        )
        .await
        .expect_err("a Trash that cannot be listed fails the empty trash");

        assert!(
            matches!(err.kind, OperationErrorType::Generic(_)),
            "{err:?}"
        );
        assert!(controller.is_failed());
    }

    #[test(compio::test)]
    async fn copy_file_to_same_location() -> io::Result<()> {
        let fs = simple_fs(NUM_FILES, 0, 1, 0, NAME_LEN)?;
        let path = fs.path();

        // Get the first file from the first directory
        let first_dir = filter_dirs(path)?
            .next()
            .expect("Should have at least one directory");
        let first_file = filter_files(&first_dir)?
            .next()
            .expect("Should have at least one file");

        // Duplicate that file
        let base_name = first_file
            .file_name()
            .and_then(|name| name.to_str())
            .expect("File name exists and is valid");
        debug!(
            "Duplicating {} in {}",
            first_file.display(),
            first_dir.display()
        );
        operation_copy(vec![first_file.clone()], first_dir.clone())
            .await
            .expect("Copy operation should have succeeded");

        assert!(first_file.exists(), "Original file should still exist");
        let expected = first_dir.join(format!("{base_name} ({} 1)", fl!("copy_noun")));
        assert!(expected.exists(), "File should have been duplicated");

        Ok(())
    }

    #[test(compio::test)]
    async fn copy_file_with_extension_to_same_loc() -> io::Result<()> {
        let fs = empty_fs()?;
        let path = fs.path();

        let base_name = "foo.txt";
        let base_path = path.join(base_name);
        File::create(&base_path)?;
        debug!("Duplicating {}", base_path.display());
        operation_copy(vec![base_path.clone()], path.to_owned())
            .await
            .expect("Copy operation should have succeeded");

        assert!(base_path.exists(), "Original file should still exist");
        let expected = path.join(format!("foo ({} 1).txt", fl!("copy_noun")));
        assert!(expected.exists(), "File should have been duplicated");

        Ok(())
    }

    // A duplicate skips a name that a dangling symlink holds, as it skips a name a file holds,
    // and leaves the link as it was.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn duplicate_skips_a_name_held_by_a_dangling_symlink() -> io::Result<()> {
        let root = empty_fs()?;
        let path = root.path();
        let base_path = path.join("foo.txt");
        File::create(&base_path)?;
        let link = path.join(format!("foo ({} 1).txt", fl!("copy_noun")));
        std::os::unix::fs::symlink(path.join("missing"), &link)?;

        operation_copy(vec![base_path], path.to_owned())
            .await
            .expect("Copy operation should have succeeded");

        assert!(
            path.join(format!("foo ({} 2).txt", fl!("copy_noun")))
                .is_file()
        );
        assert_eq!(fs::read_link(&link)?, path.join("missing"));
        Ok(())
    }

    #[test(compio::test)]
    async fn copy_dir_to_same_location() -> io::Result<()> {
        let fs = simple_fs(NUM_FILES, 0, NUM_DIRS, NUM_NESTED, NAME_LEN)?;
        let path = fs.path();

        // First directory path
        let first_dir = filter_dirs(path)?
            .next()
            .expect("Should have at least one directory");
        let base_name = first_dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("First directory exists and has a valid name");
        debug!("Duplicating directory {}", first_dir.display());
        operation_copy(vec![first_dir.clone()], path.to_owned())
            .await
            .expect("Copy operation should have succeeded");

        assert!(first_dir.exists(), "Original directory should still exist");
        let expected = path.join(format!("{base_name} ({} 1)", fl!("copy_noun")));
        assert!(expected.exists(), "Directory should have been duplicated");

        Ok(())
    }

    #[test(compio::test)]
    async fn copying_file_multiple_times_to_same_location() -> io::Result<()> {
        let fs = empty_fs()?;
        let path = fs.path();

        let base_name = "cosmic";
        let base_path = path.join(base_name);
        File::create(&base_path)?;

        for i in 1..5 {
            debug!("Duplicating {}", base_path.display());
            operation_copy(vec![base_path.clone()], path.to_owned())
                .await
                .expect("Copy operation should have succeeded");
            assert!(base_path.exists(), "Original file should still exist");
            assert!(
                path.join(format!("{base_name} ({} {i})", fl!("copy_noun")))
                    .exists(),
                "File should have been duplicated (copy #{i})"
            );
        }

        Ok(())
    }

    #[test(compio::test)]
    async fn copy_to_diff_dir_doesnt_dupe_files() -> io::Result<()> {
        let fs = simple_fs(NUM_FILES, NUM_HIDDEN, NUM_DIRS, NUM_NESTED, NAME_LEN)?;
        let path = fs.path();

        let (first_dir, second_dir) = {
            let mut dirs = filter_dirs(path)?;
            (
                dirs.next().expect("Should have at least two dirs"),
                dirs.next().expect("Should have at least two dirs"),
            )
        };
        let first_file = filter_files(&first_dir)?
            .next()
            .expect("Should have at least one file");
        // Both directories have a file with the same name.
        let base_name = first_file
            .file_name()
            .and_then(|name| name.to_str())
            .expect("File name exists and is valid");

        debug!(
            "Copying {} to {}",
            first_file.display(),
            second_dir.display()
        );
        operation_copy(vec![first_file.clone()], second_dir.clone())
            .await
            .expect_err(concat!(
                "Copy operation should have been cancelled ",
                "because we're copying to different directories ",
                "without replacement"
            ));
        assert!(
            first_dir.join(base_name).exists(),
            "First file should still exist"
        );
        assert!(
            second_dir.join(base_name).exists(),
            "Second file should still exist"
        );

        Ok(())
    }

    #[test(compio::test)]
    async fn copy_file_with_diff_name_to_diff_dir() -> io::Result<()> {
        let fs = empty_fs()?;
        let path = fs.path();

        let dir_path = path.join("cosmic");
        fs::create_dir(&dir_path)?;
        let file_path = path.join("ferris");
        File::create(&file_path)?;
        let expected = dir_path.join("ferris");

        debug!("Copying {} to {}", file_path.display(), expected.display());
        operation_copy(vec![file_path.clone()], dir_path.clone())
            .await
            .expect("Copy operation should have succeeded");

        assert!(file_path.exists(), "Original file should still exist");
        assert!(expected.exists(), "File should have been copied");

        Ok(())
    }

    // A link whose target the archive does not hold is made, and does not fail the archive.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn extract_zip_with_a_dangling_symlink() -> Result<(), Box<dyn std::error::Error>> {
        let fs = tempdir()?;
        let archive_path = fs.path().join("archive.zip");
        {
            let mut archive = zip::ZipWriter::new(File::create(&archive_path)?);
            let options = zip::write::SimpleFileOptions::default();
            archive.add_symlink("gone", "missing", options)?;
            archive.finish()?;
        }
        let (tx, _rx) = mpsc::channel(1);
        Operation::Extract {
            paths: Box::new([archive_path]),
            to: fs.path().to_path_buf(),
            password: None,
        }
        .perform(&sync::Mutex::new(tx).into(), Controller::default())
        .await?;
        let link = fs.path().join("archive/gone");
        assert_eq!(fs::read_link(&link)?, Path::new("missing"));
        Ok(())
    }

    // A link to a folder in the archive gets its own time, and the folder keeps its own.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn extract_zip_sets_the_time_of_a_link_to_a_folder_on_the_link()
    -> Result<(), Box<dyn std::error::Error>> {
        let fs = tempdir()?;
        let archive_path = fs.path().join("archive.zip");
        {
            let mut archive = zip::ZipWriter::new(File::create(&archive_path)?);
            let options = zip::write::SimpleFileOptions::default();
            let folder_time = zip::DateTime::from_date_and_time(2001, 2, 3, 4, 5, 6)?;
            let link_time = zip::DateTime::from_date_and_time(2002, 2, 3, 4, 5, 6)?;
            archive.add_directory("folder/", options.last_modified_time(folder_time))?;
            archive.add_symlink("link", "folder", options.last_modified_time(link_time))?;
            archive.finish()?;
        }
        let (tx, _rx) = mpsc::channel(1);
        Operation::Extract {
            paths: Box::new([archive_path]),
            to: fs.path().to_path_buf(),
            password: None,
        }
        .perform(&sync::Mutex::new(tx).into(), Controller::default())
        .await?;
        let extracted = fs.path().join("archive");
        let folder = fs::symlink_metadata(extracted.join("folder"))?.modified()?;
        let link = fs::symlink_metadata(extracted.join("link"))?.modified()?;
        // A year apart in the same month, so the time zone's offset cancels out.
        assert_eq!(
            link.duration_since(folder)?,
            std::time::Duration::from_secs(365 * 24 * 60 * 60)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn extract_zip_with_files_and_symlink() -> Result<(), Box<dyn std::error::Error>> {
        let fs = tempdir()?;
        let archive_path = fs.path().join("archive.zip");
        let extract_dir = fs.path().join("archive");

        {
            let file = File::create(&archive_path)?;
            let mut archive = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();

            archive.add_directory("a/", options)?;
            archive.start_file("a/FileA", options)?;
            archive.write_all(b"a")?;
            archive.start_file("FileB", options)?;
            archive.write_all(b"b")?;
            archive.add_symlink("FileC", "a/FileA", options)?;
            archive.finish()?;
        }

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: fs.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert!(asked.is_empty(), "{asked:?}");
        result?;

        assert_eq!(fs::read_to_string(extract_dir.join("a/FileA"))?, "a");
        assert_eq!(fs::read_to_string(extract_dir.join("FileB"))?, "b");

        let link = extract_dir.join("FileC");
        assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert_eq!(fs::read_link(&link)?, Path::new("a/FileA"));
        assert_eq!(fs::read_to_string(&link)?, "a");

        Ok(())
    }

    // Extracting to a folder name that a dangling symlink holds takes the next free name and
    // leaves the link as it was.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn extract_skips_a_folder_name_held_by_a_dangling_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let fs = tempdir()?;
        let archive_path = fs.path().join("archive.zip");
        let link = fs.path().join("archive");
        std::os::unix::fs::symlink(fs.path().join("missing"), &link)?;
        {
            let file = File::create(&archive_path)?;
            let mut archive = zip::ZipWriter::new(file);
            archive.start_file("FileB", zip::write::SimpleFileOptions::default())?;
            archive.write_all(b"b")?;
            archive.finish()?;
        }

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: fs.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert!(asked.is_empty(), "{asked:?}");
        result?;

        assert_eq!(fs::read_link(&link)?, fs.path().join("missing"));
        let extracted = fs.path().join(format!("archive ({} 1)", fl!("copy_noun")));
        assert_eq!(fs::read_to_string(extracted.join("FileB"))?, "b");
        Ok(())
    }

    // A new file never empties a file that already has its name: it fails and leaves it as it
    // was.
    #[test(compio::test)]
    async fn a_new_file_leaves_a_file_of_the_same_name_as_it_was() -> io::Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("notes.txt");
        fs::write(&path, "kept")?;

        let (tx, _rx) = mpsc::channel(1);
        let result = Operation::NewFile { path: path.clone() }
            .perform(&sync::Mutex::new(tx).into(), Controller::default())
            .await;

        assert!(result.is_err(), "a new file over an existing one must fail");
        assert_eq!(fs::read_to_string(&path)?, "kept");
        Ok(())
    }

    // A panic payload that is already an OperationError is passed through unchanged.
    #[test(compio::test)]
    async fn a_panicked_task_keeps_its_operation_error() {
        let err = compio::runtime::spawn_blocking(|| {
            std::panic::panic_any(OperationError::from_msg("disk full"))
        })
        .await
        .map_err(operation_error_from_join)
        .expect_err("a panicking task must report an error");
        assert_eq!(err.to_string(), "disk full");
    }

    // Any other panic payload becomes an OperationError that reads as a panic, not a cancel.
    #[test(compio::test)]
    async fn a_task_panicking_with_another_payload_reports_an_operation_error() {
        let err = compio::runtime::spawn_blocking(|| panic!("unexpected"))
            .await
            .map_err(operation_error_from_join)
            .expect_err("a panicking task must report an error");
        assert!(matches!(err.kind, OperationErrorType::Generic(_)));
        assert_ne!(
            err.to_string(),
            operation_error_from_join(JoinError::Cancelled).to_string()
        );
    }

    // A cancel is reported as itself, not as a panic.
    #[test]
    fn a_cancelled_task_reports_an_operation_error() {
        let cancelled = operation_error_from_join(JoinError::Cancelled);
        let panicked = operation_error_from_join(JoinError::Panicked(Box::new(())));
        assert!(matches!(cancelled.kind, OperationErrorType::Generic(_)));
        assert_ne!(cancelled.to_string(), panicked.to_string());
    }

    // A cancel that stops an extract while it reads the archive ends the extract cancelled: it is
    // not asked about as a failure of the archive.
    #[test]
    fn an_extract_stopped_by_a_cancel_stays_cancelled() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("a.tar");
        {
            let mut archive = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_size(2000);
            header.set_cksum();
            archive.append_data(&mut header, "one.txt", &[b'x'; 2000][..])?;
            fs::write(&archive_path, archive.into_inner()?)?;
        }
        let controller = Controller::default();
        controller.cancel();
        let placed = std::sync::Mutex::new(std::collections::HashMap::new());

        let (tx, _rx) = mpsc::channel(1);
        let result = super::extract_archive(
            &archive_path,
            dir.path(),
            &None,
            &controller,
            &placed,
            &item_error::ErrorPolicy::default(),
            &sync::Mutex::new(tx).into(),
        );

        assert!(matches!(result, Err(super::StepError::Stop(_))));
        assert!(controller.is_cancelled(), "{:?}", controller.state());
        assert!(!dir.path().join("a").exists(), "a partial folder was left");
        Ok(())
    }

    // An archive step that fails changes nothing of the controller's state, so a pause pressed
    // while it fails is kept, as is a run.
    #[test]
    fn a_failing_archive_step_keeps_a_pause() -> io::Result<()> {
        let dir = empty_fs()?;
        let bad = dir.path().join("bad.zip");
        fs::write(&bad, b"not an archive")?;
        for state in [
            super::ControllerState::Paused,
            super::ControllerState::Running,
        ] {
            let controller = Controller::default();
            controller.set_state(state);
            let placed = std::sync::Mutex::new(std::collections::HashMap::new());
            let (tx, _rx) = mpsc::channel(1);

            let result = super::extract_archive(
                &bad,
                dir.path(),
                &None,
                &controller,
                &placed,
                &item_error::ErrorPolicy::default(),
                &sync::Mutex::new(tx).into(),
            );

            assert!(matches!(result, Err(super::StepError::Failed(_))));
            assert_eq!(controller.state(), state);
        }
        Ok(())
    }

    // An error that ends an operation never turns a cancel into a failure, and fails a pause.
    #[test]
    fn an_ending_error_keeps_a_cancel_and_fails_a_pause() {
        let cancelled = Controller::default();
        cancelled.cancel();
        let _ = OperationError::from_err("a read the cancel stopped", &cancelled);
        let _ = OperationError::from_kind(
            OperationErrorType::PasswordRequired {
                archive: PathBuf::from("a.zip"),
                skipped: Vec::new(),
            },
            &cancelled,
        );
        let _ = OperationError::from_state(super::ControllerState::Failed, &cancelled);
        assert!(cancelled.is_cancelled(), "{:?}", cancelled.state());

        let paused = Controller::default();
        paused.set_state(super::ControllerState::Paused);
        let _ = OperationError::from_err("the operation ended", &paused);
        assert!(paused.is_failed(), "{:?}", paused.state());
    }

    // The stop for a password names its archive and carries the archives skipped before it, and
    // the archives after it are left alone.
    #[test(compio::test)]
    async fn a_password_stop_carries_its_archive_and_the_earlier_skips() -> io::Result<()> {
        let dir = empty_fs()?;
        let bad = dir.path().join("bad.zip");
        fs::write(&bad, b"not an archive")?;
        let locked = dir.path().join("locked.zip");
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(&locked)?);
            let options = zip::write::SimpleFileOptions::default()
                .with_aes_encryption(zip::AesMode::Aes256, "password");
            archive.start_file("a.txt", options)?;
            archive.write_all(b"a")?;
            archive.finish()?;
        }
        let after = dir.path().join("after.zip");
        zip_of(&after, &[("a.txt", "a")])?;

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: vec![bad.clone(), locked.clone(), after].into(),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let err = result.expect_err("the extract stops for the password");
        let OperationErrorType::PasswordRequired { archive, skipped } = &err.kind else {
            panic!("expected the password stop, got {err:?}");
        };
        assert_eq!(archive, &locked);
        assert_eq!(
            skipped.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
            [bad.clone()]
        );
        assert_eq!(asked, [bad]);
        assert!(!dir.path().join("after").exists(), "a later archive ran");
        Ok(())
    }

    // An archive whose name is not valid UTF-8 is extracted, into a folder named by its lossy
    // name, whatever its kind.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn an_archive_with_a_non_utf8_name_is_extracted() -> io::Result<()> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        for extension in ["zip", "tar.gz"] {
            let dir = empty_fs()?;
            let name = [b"caf\xe9.", extension.as_bytes()].concat();
            let archive_path = dir.path().join(OsStr::from_bytes(&name));
            if extension == "zip" {
                zip_of(&archive_path, &[("a.txt", "a")])?;
            } else {
                tar_of(&archive_path, &[("a.txt", "a")])?;
                gzip_in_place(&archive_path)?;
            }
            let (result, asked) = perform_asking_items(
                Operation::Extract {
                    paths: Box::new([archive_path]),
                    to: dir.path().to_path_buf(),
                    password: None,
                },
                ErrorResolution::Skip(false),
            )
            .await;

            result.unwrap_or_else(|err| panic!("{extension}: {err:?}"));
            assert!(asked.is_empty(), "{extension}: {asked:?}");
            let folder = dir.path().join("caf\u{FFFD}");
            assert_eq!(
                fs::read_to_string(folder.join("a.txt"))?,
                "a",
                "{extension}"
            );
        }
        Ok(())
    }

    // A password-protected archive ends the extract asking for its password, not as an item
    // error, and leaves no folder.
    #[test(compio::test)]
    async fn an_encrypted_archive_ends_the_extract_asking_for_its_password() -> io::Result<()> {
        let dir = empty_fs()?;
        let locked = dir.path().join("locked.zip");
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(&locked)?);
            let options = zip::write::SimpleFileOptions::default()
                .with_aes_encryption(zip::AesMode::Aes256, "password");
            archive.start_file("a.txt", options)?;
            archive.write_all(b"a")?;
            archive.finish()?;
        }
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([locked.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(asked.is_empty(), "{asked:?}");
        let err = result.expect_err("an encrypted archive needs its password");
        assert!(
            matches!(&err.kind, OperationErrorType::PasswordRequired { archive, skipped }
                if archive == &locked && skipped.is_empty()),
            "{err:?}"
        );
        assert!(
            !dir.path().join("locked").exists(),
            "a partial folder was left"
        );
        Ok(())
    }

    // An extract makes its folder before it writes into it, as the next free copy of the name
    // while the name is taken, so the folder it removes after a failure is always its own.
    #[test]
    fn an_extract_folder_is_made_under_a_free_name() -> io::Result<()> {
        let dir = empty_fs()?;
        let taken = dir.path().join("archive");
        fs::create_dir(&taken)?;
        fs::write(taken.join("mine.txt"), b"mine")?;

        let reserved = super::reserve_folder(dir.path(), "archive")?;

        assert_ne!(reserved, taken);
        assert_eq!(reserved.parent(), Some(dir.path()));
        assert_eq!(fs::read_dir(&reserved)?.count(), 0);
        assert_eq!(fs::read(taken.join("mine.txt"))?, b"mine");
        assert_eq!(
            super::reserve_folder(dir.path(), "free")?,
            dir.path().join("free")
        );
        assert!(dir.path().join("free").is_dir());
        Ok(())
    }

    /// The names of the entries of the archive `target` of `archive_type`.
    fn archive_names(
        archive_type: crate::app::ArchiveType,
        target: &Path,
    ) -> io::Result<Vec<String>> {
        match archive_type {
            crate::app::ArchiveType::Zip => {
                let mut archive = zip::ZipArchive::new(fs::File::open(target)?)?;
                (0..archive.len())
                    .map(|i| {
                        archive
                            .by_index(i)
                            .and_then(|f| f.name().map(|n| n.into_owned()))
                            .map_err(io::Error::other)
                    })
                    .collect()
            }
            crate::app::ArchiveType::Tgz => {
                let decoder = flate2::read::GzDecoder::new(fs::File::open(target)?);
                tar::Archive::new(decoder)
                    .entries()?
                    .map(|e| Ok(e?.path()?.to_string_lossy().into_owned()))
                    .collect()
            }
        }
    }

    /// Compresses a folder holding `good.txt` and the entry `bad` that `make_bad` makes,
    /// answering each question `answer`; gives the result, the paths asked about, `bad` and the
    /// archive's entries.
    #[cfg(unix)]
    async fn compress_folder_with(
        archive_type: crate::app::ArchiveType,
        make_bad: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<(
        Result<OperationSelection, OperationError>,
        Vec<PathBuf>,
        PathBuf,
        Vec<String>,
    )> {
        let dir = empty_fs()?;
        let folder = dir.path().join("folder");
        fs::create_dir(&folder)?;
        fs::write(folder.join("good.txt"), b"good")?;
        let bad = folder.join("bad");
        make_bad(&bad)?;
        let target = dir
            .path()
            .join(format!("archive{}", archive_type.extension()));
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![folder],
                to: target.clone(),
                archive_type,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        let names = archive_names(archive_type, &target)?;
        Ok((result, asked, bad, names))
    }

    // Sources from different folders are all compressed, each at the archive's top under its own
    // name: the archive is not placed relative to the first source's folder alone.
    async fn compress_sources_from_two_folders(
        archive_type: crate::app::ArchiveType,
    ) -> io::Result<()> {
        let dir = empty_fs()?;
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        fs::create_dir(&one)?;
        fs::create_dir_all(two.join("folder"))?;
        fs::write(one.join("a.txt"), b"a")?;
        fs::write(two.join("b.txt"), b"b")?;
        fs::write(two.join("folder").join("c.txt"), b"c")?;
        let target = one.join(format!("archive{}", archive_type.extension()));
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![one.join("a.txt"), two.join("b.txt"), two.join("folder")],
                to: target.clone(),
                archive_type,
                password: None,
            },
            ErrorResolution::Cancel,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(asked.is_empty(), "asked about {asked:?}");
        let mut names = archive_names(archive_type, &target)?;
        names.sort();
        let names: Vec<_> = names.iter().map(|n| n.trim_end_matches('/')).collect();
        assert_eq!(names, ["a.txt", "b.txt", "folder", "folder/c.txt"]);
        Ok(())
    }

    #[test(compio::test)]
    async fn zip_compresses_sources_from_two_folders() -> io::Result<()> {
        compress_sources_from_two_folders(crate::app::ArchiveType::Zip).await
    }

    #[test(compio::test)]
    async fn tgz_compresses_sources_from_two_folders() -> io::Result<()> {
        compress_sources_from_two_folders(crate::app::ArchiveType::Tgz).await
    }

    // Two sources of one name from different folders cannot both be an entry: the second is asked
    // about, and skipped it leaves the archive of the rest.
    #[test(compio::test)]
    async fn compress_asks_about_a_source_whose_name_is_taken() -> io::Result<()> {
        let dir = empty_fs()?;
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        fs::create_dir(&one)?;
        fs::create_dir(&two)?;
        fs::write(one.join("a.txt"), b"first")?;
        fs::write(two.join("a.txt"), b"second")?;
        let target = one.join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![one.join("a.txt"), two.join("a.txt")],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert_eq!(asked, [two.join("a.txt")]);
        assert!(matches!(
            result,
            Err(OperationError {
                kind: OperationErrorType::Skipped { .. }
            })
        ));
        assert_eq!(
            archive_names(crate::app::ArchiveType::Zip, &target)?,
            ["a.txt"]
        );
        Ok(())
    }

    // A folder that a zip cannot name is asked about once: skipping it leaves out what is under
    // it, which is not asked about again.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_folder_a_zip_cannot_name_is_asked_about_once() -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let dir = empty_fs()?;
        let folder = dir.path().join(std::ffi::OsStr::from_bytes(b"folder-\xff"));
        fs::create_dir(&folder)?;
        fs::write(folder.join("one.txt"), b"1")?;
        fs::write(folder.join("two.txt"), b"2")?;
        fs::write(dir.path().join("kept.txt"), b"kept")?;
        let target = dir.path().join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![folder.clone(), dir.path().join("kept.txt")],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert_eq!(asked, [folder.clone()]);
        assert_eq!(
            skipped_paths(&result.expect_err("the skipped folder is listed")),
            [folder]
        );
        assert_eq!(
            archive_names(crate::app::ArchiveType::Zip, &target)?,
            ["kept.txt"]
        );
        Ok(())
    }

    // Sources in a folder below the archive's keep their path below it, as a selection from one
    // folder is named, so that two of one name in different folders are both archived.
    #[test(compio::test)]
    async fn compress_names_sources_below_the_archives_folder_by_their_path() -> io::Result<()> {
        let dir = empty_fs()?;
        fs::create_dir(dir.path().join("sub"))?;
        fs::write(dir.path().join("a.txt"), b"top")?;
        fs::write(dir.path().join("sub").join("a.txt"), b"below")?;
        let target = dir.path().join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![
                    dir.path().join("a.txt"),
                    dir.path().join("sub").join("a.txt"),
                ],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Cancel,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(asked.is_empty(), "asked about {asked:?}");
        assert_eq!(
            archive_names(crate::app::ArchiveType::Zip, &target)?,
            ["a.txt", "sub/a.txt"]
        );
        Ok(())
    }

    // A source in a selected folder is archived once, within that folder, which brings it in: it
    // is neither asked about as a second entry of its name nor put at the archive's top, whichever
    // of the two is selected first, and so holds the archive as the Compress dialog places it.
    async fn compress_a_folder_and_a_file_in_it(
        archive_type: crate::app::ArchiveType,
        file_first: bool,
    ) -> io::Result<()> {
        let dir = empty_fs()?;
        let folder = dir.path().join("folder");
        fs::create_dir(&folder)?;
        fs::write(folder.join("x.txt"), b"x")?;
        let (paths, at) = if file_first {
            (vec![folder.join("x.txt"), folder.clone()], folder.clone())
        } else {
            (
                vec![folder.clone(), folder.join("x.txt")],
                dir.path().to_path_buf(),
            )
        };
        let target = at.join(format!("archive{}", archive_type.extension()));
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths,
                to: target.clone(),
                archive_type,
                password: None,
            },
            ErrorResolution::Cancel,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(asked.is_empty(), "asked about {asked:?}");
        let names = archive_names(archive_type, &target)?;
        let names: Vec<_> = names.iter().map(|n| n.trim_end_matches('/')).collect();
        assert_eq!(names, ["folder", "folder/x.txt"]);
        Ok(())
    }

    #[test(compio::test)]
    async fn zip_compresses_a_file_and_the_folder_it_is_in() -> io::Result<()> {
        compress_a_folder_and_a_file_in_it(crate::app::ArchiveType::Zip, true).await
    }

    #[test(compio::test)]
    async fn tgz_compresses_a_folder_and_a_file_in_it() -> io::Result<()> {
        compress_a_folder_and_a_file_in_it(crate::app::ArchiveType::Tgz, false).await
    }

    // Retry on a folder that a zip cannot name asks about it again, as about any item that still
    // fails; only Skip leaves it out, and lists it.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn compress_asks_again_about_a_folder_a_zip_cannot_name_on_retry() -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let dir = empty_fs()?;
        let folder = dir.path().join(std::ffi::OsStr::from_bytes(b"folder-\xff"));
        fs::create_dir(&folder)?;
        fs::write(folder.join("one.txt"), b"1")?;
        fs::write(dir.path().join("kept.txt"), b"kept")?;
        let target = dir.path().join("archive.zip");
        let mut asked = Vec::new();
        let (result, _) = perform_asking(
            Operation::Compress {
                paths: vec![folder.clone(), dir.path().join("kept.txt")],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            Controller::default(),
            |failure| {
                asked.push(failure.path.clone());
                if asked.len() == 1 {
                    ErrorResolution::Retry
                } else {
                    ErrorResolution::Skip(false)
                }
            },
        )
        .await;
        assert_eq!(asked, [folder.clone(), folder.clone()]);
        assert_eq!(
            skipped_paths(&result.expect_err("the skipped folder is listed")),
            [folder]
        );
        assert_eq!(
            archive_names(crate::app::ArchiveType::Zip, &target)?,
            ["kept.txt"]
        );
        Ok(())
    }

    // Skipping a folder whose name an earlier source took leaves out what is under it, unasked:
    // none of it joins the earlier folder's entry.
    #[test(compio::test)]
    async fn compress_leaves_out_what_is_under_a_folder_whose_name_is_taken() -> io::Result<()> {
        let dir = empty_fs()?;
        let one = dir.path().join("one").join("folder");
        let two = dir.path().join("two").join("folder");
        fs::create_dir_all(&one)?;
        fs::create_dir_all(&two)?;
        fs::write(one.join("x.txt"), b"first")?;
        fs::write(two.join("x.txt"), b"second")?;
        fs::write(two.join("y.txt"), b"second")?;
        let target = dir.path().join("one").join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![one, two.clone()],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert_eq!(asked, [two.clone()]);
        assert_eq!(
            skipped_paths(&result.expect_err("the skipped folder is listed")),
            [two]
        );
        let mut names = archive_names(crate::app::ArchiveType::Zip, &target)?;
        names.sort();
        assert_eq!(names, ["folder/", "folder/x.txt"]);
        Ok(())
    }

    // A source from another folder is asked about when its name is that of a folder an earlier
    // source is in, and so is a source in a folder that an earlier source from another folder is
    // named as: a name is one entry, and a file cannot also be a folder. Sources in one folder
    // below the archive's are not asked about.
    async fn compress_a_file_named_as_the_folder_of_other_sources(
        outside_first: bool,
    ) -> io::Result<()> {
        let dir = empty_fs()?;
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(a.join("sub"))?;
        fs::create_dir_all(&b)?;
        fs::write(a.join("first.txt"), b"first")?;
        fs::write(a.join("sub").join("w.txt"), b"w")?;
        fs::write(a.join("sub").join("x.txt"), b"x")?;
        fs::write(b.join("sub"), b"a file")?;
        let inside = vec![a.join("sub").join("w.txt"), a.join("sub").join("x.txt")];
        let (paths, expected_asked, expected_names) = if outside_first {
            (
                [vec![a.join("first.txt"), b.join("sub")], inside.clone()].concat(),
                inside,
                vec!["first.txt", "sub"],
            )
        } else {
            (
                [vec![a.join("first.txt")], inside, vec![b.join("sub")]].concat(),
                vec![b.join("sub")],
                vec!["first.txt", "sub/w.txt", "sub/x.txt"],
            )
        };
        let target = a.join("archive.zip");
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths,
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        assert_eq!(asked, expected_asked, "{result:?}");
        let mut names = archive_names(crate::app::ArchiveType::Zip, &target)?;
        names.sort();
        assert_eq!(names, expected_names);
        Ok(())
    }

    #[test(compio::test)]
    async fn compress_asks_about_a_file_named_as_the_folder_of_earlier_sources() -> io::Result<()> {
        compress_a_file_named_as_the_folder_of_other_sources(false).await
    }

    #[test(compio::test)]
    async fn compress_asks_about_sources_in_a_folder_an_earlier_file_is_named_as() -> io::Result<()>
    {
        compress_a_file_named_as_the_folder_of_other_sources(true).await
    }

    // The sources of a compress keep their order, each once, without any that a selected folder
    // holds.
    #[test]
    fn outermost_sources_drops_repeated_and_held_sources() {
        let (f, g) = (PathBuf::from("/s/f"), PathBuf::from("/s/g"));
        assert_eq!(
            super::outermost_sources(&[f.join("x"), f.clone(), g.clone(), f.join("x"), f.clone()]),
            [f, g]
        );
    }

    // A folder whose failure is gone when the user answers Retry is archived with what is under
    // it: only a folder skipped after its last attempt takes its contents with it.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn compress_keeps_what_is_under_a_folder_archived_on_retry() -> io::Result<()> {
        let dir = empty_fs()?;
        let folder = dir.path().join("folder");
        fs::create_dir(&folder)?;
        fs::write(folder.join("x.txt"), b"x")?;
        let bad = dir.path().join("bad");
        dangling_link(&bad)?;
        let target = dir.path().join("archive.zip");
        let mut asked = Vec::new();
        let (result, _) = perform_asking(
            Operation::Compress {
                paths: vec![bad.clone(), folder.clone()],
                to: target.clone(),
                archive_type: crate::app::ArchiveType::Zip,
                password: None,
            },
            Controller::default(),
            |failure| {
                asked.push(failure.path.clone());
                // The folder, listed already, fails its check until the user answers about it. A
                // question after that answer is skipped, so that a regression fails the test
                // rather than retrying for ever.
                if failure.path == bad {
                    fs::set_permissions(&folder, fs::Permissions::from_mode(0o000))
                        .expect("the folder's permissions are set");
                    assert!(
                        fs::read_dir(&folder).is_err(),
                        "the test needs a user whose access file permissions limit"
                    );
                    ErrorResolution::Skip(false)
                } else {
                    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))
                        .expect("the folder's permissions are set");
                    if asked.len() == 2 {
                        ErrorResolution::Retry
                    } else {
                        ErrorResolution::Skip(false)
                    }
                }
            },
        )
        .await;
        assert_eq!(asked, [bad.clone(), folder]);
        assert_eq!(
            skipped_paths(&result.expect_err("the skipped link is listed")),
            [bad]
        );
        let mut names = archive_names(crate::app::ArchiveType::Zip, &target)?;
        names.sort();
        assert_eq!(names, ["folder/", "folder/x.txt"]);
        Ok(())
    }

    // An entry that the archive's writer cannot read, though it can be listed, is asked about
    // before anything is written, and once skipped is left out of the archive made of the rest.
    #[cfg(unix)]
    async fn compress_skips_an_unarchivable_entry(
        archive_type: crate::app::ArchiveType,
        make_bad: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let (result, asked, bad, names) = compress_folder_with(archive_type, make_bad).await?;
        assert_eq!(asked, [bad.clone()], "{result:?}");
        assert_eq!(
            skipped_paths(&result.expect_err("a skipped entry ends the compress listing it")),
            [bad]
        );
        assert!(
            names.iter().any(|name| name == "folder/good.txt"),
            "{names:?}"
        );
        assert!(!names.iter().any(|name| name.ends_with("bad")), "{names:?}");
        Ok(())
    }

    #[cfg(unix)]
    fn dangling_link(path: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(path.with_file_name("missing"), path)
    }

    #[cfg(unix)]
    fn socket(path: &Path) -> io::Result<()> {
        std::os::unix::net::UnixListener::bind(path).map(drop)
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn zip_skips_a_dangling_link() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(crate::app::ArchiveType::Zip, dangling_link).await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn tgz_skips_a_dangling_link() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(crate::app::ArchiveType::Tgz, dangling_link).await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn zip_skips_a_socket() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(crate::app::ArchiveType::Zip, socket).await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn tgz_skips_a_socket() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(crate::app::ArchiveType::Tgz, socket).await
    }

    // A named pipe is asked about without being opened: reading it would wait for a writer that
    // never comes.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn zip_skips_a_named_pipe() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(
            crate::app::ArchiveType::Zip,
            super::test_faults::mkfifo,
        )
        .await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn tgz_skips_a_named_pipe() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(
            crate::app::ArchiveType::Tgz,
            super::test_faults::mkfifo,
        )
        .await
    }

    // A link to a readable file is read through, as the archive's writer reads it, and archived
    // with the rest without a question.
    #[cfg(unix)]
    async fn compress_archives_a_link_to_a_file(
        archive_type: crate::app::ArchiveType,
    ) -> io::Result<()> {
        let (result, asked, link, names) = compress_folder_with(archive_type, |path| {
            std::os::unix::fs::symlink("good.txt", path)
        })
        .await?;
        assert!(asked.is_empty(), "{asked:?}");
        result.expect("a link to a readable file is archived");
        let link_name = format!("folder/{}", link.file_name().unwrap().to_string_lossy());
        assert!(names.contains(&link_name), "{names:?}");
        Ok(())
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn zip_archives_a_link_to_a_file() -> io::Result<()> {
        compress_archives_a_link_to_a_file(crate::app::ArchiveType::Zip).await
    }

    #[cfg(unix)]
    #[test(compio::test)]
    async fn tgz_archives_a_link_to_a_file() -> io::Result<()> {
        compress_archives_a_link_to_a_file(crate::app::ArchiveType::Tgz).await
    }

    /// A file no one but root can read. Fails the test when permissions do not apply to the user
    /// running it, since the check would then read the file.
    #[cfg(target_os = "linux")]
    fn unreadable_file(path: &Path) -> io::Result<()> {
        fs::write(path, b"secret")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
        assert!(
            fs::File::open(path).is_err(),
            "the test needs a user whose access file permissions limit"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn zip_skips_an_unreadable_file() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(crate::app::ArchiveType::Zip, unreadable_file).await
    }

    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn tgz_skips_an_unreadable_file() -> io::Result<()> {
        compress_skips_an_unarchivable_entry(crate::app::ArchiveType::Tgz, unreadable_file).await
    }

    // A linked folder is read through its link, as the archive's writer reads it: one that
    // cannot be listed is asked about rather than archived empty or failing the compress.
    #[cfg(target_os = "linux")]
    async fn compress_asks_about_a_linked_folder_it_cannot_list(
        archive_type: crate::app::ArchiveType,
    ) -> io::Result<()> {
        let dir = empty_fs()?;
        let hidden = dir.path().join("hidden");
        fs::create_dir(&hidden)?;
        fs::write(hidden.join("secret.txt"), b"secret")?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&hidden, &link)?;
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000))?;
        assert!(
            fs::read_dir(&hidden).is_err(),
            "the test needs a user whose access file permissions limit"
        );
        let (result, asked) = perform_asking_items(
            Operation::Compress {
                paths: vec![link.clone()],
                to: dir
                    .path()
                    .join(format!("archive{}", archive_type.extension())),
                archive_type,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755))?;

        assert_eq!(asked, [link.clone()], "{result:?}");
        assert_eq!(skipped_paths(&result.expect_err("skipped")), [link]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn zip_asks_about_a_linked_folder_it_cannot_list() -> io::Result<()> {
        compress_asks_about_a_linked_folder_it_cannot_list(crate::app::ArchiveType::Zip).await
    }

    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn tgz_asks_about_a_linked_folder_it_cannot_list() -> io::Result<()> {
        compress_asks_about_a_linked_folder_it_cannot_list(crate::app::ArchiveType::Tgz).await
    }

    // An archive that is only dots before its extension is extracted into a new folder in its
    // destination, as any other archive is.
    #[test(compio::test)]
    async fn an_archive_named_only_by_dots_is_extracted_into_a_folder_of_its_own() -> io::Result<()>
    {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("...zip");
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path)?);
            archive.start_file("a.txt", zip::write::SimpleFileOptions::default())?;
            archive.write_all(b"a")?;
            archive.finish()?;
        }
        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(asked.is_empty(), "{asked:?}");
        let selection = result.expect("the archive is extracted");
        let [folder] = selection.selected.as_slice() else {
            panic!("one folder is selected: {selection:?}");
        };
        assert_eq!(folder.parent(), Some(dir.path()));
        assert_eq!(fs::read_to_string(folder.join("a.txt"))?, "a");
        assert!(
            !dir.path().join("a.txt").exists(),
            "extracted beside the archive"
        );
        Ok(())
    }

    /// Reserves `name` in `to` and gives the kind of its error.
    fn reservation_result(to: &Path, name: &str) -> Result<(), io::ErrorKind> {
        super::reserve_folder(to, name)
            .map(drop)
            .map_err(|err| err.kind())
    }

    // A name that is not one entry of a folder is refused before anything is made.
    #[test]
    fn a_name_that_is_not_a_folder_entry_fails_its_reservation() -> io::Result<()> {
        let dir = empty_fs()?;
        for name in ["", ".", "..", "a/b"] {
            assert_eq!(
                reservation_result(dir.path(), name),
                Err(io::ErrorKind::InvalidInput),
                "{name:?}"
            );
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    // A reservation that is always offered a taken name ends, after a bounded number of tries.
    #[test]
    fn a_reservation_that_is_always_offered_a_taken_name_ends() -> io::Result<()> {
        let dir = empty_fs()?;
        let taken = dir.path().join("archive");
        fs::create_dir(&taken)?;
        let offered = std::cell::Cell::new(0_usize);

        let result = super::reserve_folder_with(dir.path(), "archive", |_, _| {
            offered.set(offered.get() + 1);
            assert!(offered.get() <= 1000, "the reservation does not end");
            taken.clone()
        });

        assert_eq!(
            result.map_err(|err| err.kind()),
            Err(io::ErrorKind::AlreadyExists)
        );
        Ok(())
    }

    // A folder that cannot be made for a reason other than a taken name, as in a missing
    // folder, fails its reservation at once.
    #[test]
    fn a_folder_that_cannot_be_made_fails_its_reservation() -> io::Result<()> {
        let dir = empty_fs()?;
        let missing = dir.path().join("missing");
        assert_eq!(
            reservation_result(&missing, "archive"),
            Err(io::ErrorKind::NotFound)
        );
        assert!(!missing.exists());
        Ok(())
    }

    // A name that another extract frees between the reservation's failed make and its choice of
    // a copy is made again rather than failed.
    #[test]
    fn a_folder_name_freed_meanwhile_is_reserved_again() -> io::Result<()> {
        let dir = empty_fs()?;
        let held = dir.path().join("archive");
        fs::create_dir(&held)?;
        let freed = std::cell::Cell::new(false);

        let reserved = super::reserve_folder_with(dir.path(), "archive", |base, to| {
            // The other extract fails and removes its folder.
            if !freed.replace(true) {
                fs::remove_dir(&held).expect("the other extract's folder is removed");
            }
            super::copy_unique_path(base, to)
        })?;

        assert_eq!(reserved, held);
        assert!(reserved.is_dir());
        Ok(())
    }

    // An archive whose name without its extension is empty, `.` or `..` is extracted into a new
    // folder named after the whole archive name, not after its destination.
    #[test(compio::test)]
    async fn an_archive_named_only_by_dots_gets_a_folder_named_after_it() -> io::Result<()> {
        for name in [".zip", "..zip", "...zip"] {
            let dir = empty_fs()?;
            let archive_path = dir.path().join(name);
            {
                let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path)?);
                archive.start_file("a.txt", zip::write::SimpleFileOptions::default())?;
                archive.write_all(b"a")?;
                archive.finish()?;
            }
            let to = dir.path().join("out");
            fs::create_dir(&to)?;
            let (result, asked) = perform_asking_items(
                Operation::Extract {
                    paths: Box::new([archive_path]),
                    to: to.clone(),
                    password: None,
                },
                ErrorResolution::Skip(false),
            )
            .await;

            assert!(asked.is_empty(), "{name}: {asked:?}");
            let selection = result.expect("the archive is extracted");
            assert_eq!(selection.selected, [to.join(name)], "{name}");
            assert_eq!(
                fs::read_to_string(to.join(name).join("a.txt"))?,
                "a",
                "{name}"
            );
        }
        Ok(())
    }

    /// Lowercase letters in no pattern, which compress poorly, so that a cut of the compressed
    /// archive lands inside them.
    fn noise(len: usize) -> String {
        let mut seed = 1u32;
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                char::from(b'a' + ((seed >> 16) % 26) as u8)
            })
            .collect()
    }

    /// The tar at `path` compressed with gzip in place.
    fn gzip_in_place(path: &Path) -> io::Result<()> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&fs::read(path)?)?;
        fs::write(path, encoder.finish()?)
    }

    /// A zip whose first entry, a.txt, fails on its checksum after it began to write, and whose
    /// second entry, b.txt, is good.
    fn zip_failing_after_a_write(path: &Path) -> io::Result<()> {
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(path)?);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            archive.start_file("a.txt", stored)?;
            archive.write_all("x".repeat(10_000).as_bytes())?;
            archive.start_file("b.txt", stored)?;
            archive.write_all(b"b")?;
            archive.finish()?;
        }
        let mut bytes = fs::read(path)?;
        let data = bytes
            .windows(1000)
            .position(|window| window.iter().all(|byte| *byte == b'x'))
            .expect("the stored data");
        bytes[data + 5000] = b'y';
        fs::write(path, bytes)
    }

    // An entry that fails after it began to write, here on its checksum, leaves no partial file
    // once skipped, and the rest of the archive is extracted.
    #[test(compio::test)]
    async fn a_skipped_entry_leaves_no_partly_written_file() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("crc.zip");
        zip_failing_after_a_write(&archive_path)?;

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the entry is listed"));
        assert_eq!(asked, [archive_path]);
        assert!(skipped[0].1.starts_with("a.txt: "), "{skipped:?}");
        let folder = dir.path().join("crc");
        assert!(!folder.join("a.txt").exists(), "a partial file was left");
        assert_eq!(fs::read_to_string(folder.join("b.txt"))?, "b");
        Ok(())
    }

    // The partial file of a skipped entry is removed also where the destination is reached
    // through a link to a folder.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_skipped_entry_leaves_no_partial_file_under_a_linked_destination() -> io::Result<()> {
        let dir = empty_fs()?;
        let real = dir.path().join("real");
        fs::create_dir(&real)?;
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked)?;
        let archive_path = dir.path().join("crc.zip");
        zip_failing_after_a_write(&archive_path)?;

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: linked,
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        result.expect_err("the entry is listed");
        assert_eq!(asked, [archive_path]);
        assert!(!real.join("crc/a.txt").exists(), "a partial file was left");
        assert_eq!(fs::read_to_string(real.join("crc/b.txt"))?, "b");
        Ok(())
    }

    // A skipped entry removes only a file it wrote: here a link among the entries leads it onto
    // the file of another entry, which stays.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_skipped_entry_keeps_a_file_it_did_not_write() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("aliased.zip");
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path)?);
            let options = zip::write::SimpleFileOptions::default();
            archive.start_file("a.txt", options)?;
            archive.write_all(b"a")?;
            archive.add_symlink("x", ".", options)?;
            archive.add_symlink("x/a.txt", "anything", options)?;
            archive.finish()?;
        }

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the entry is listed"));
        assert_eq!(asked, [archive_path]);
        assert!(skipped[0].1.starts_with("x/a.txt: "), "{skipped:?}");
        assert_eq!(fs::read_to_string(dir.path().join("aliased/a.txt"))?, "a");
        Ok(())
    }

    // Retry runs a failed entry again, here once its path is free, and extracts it; a tar is read
    // again up to the entry, past extension entries such as a long name.
    #[test(compio::test)]
    async fn a_retried_entry_is_extracted_once_its_path_is_free() -> io::Result<()> {
        let long = format!("{}/long.txt", "d".repeat(120));
        let entries = [
            ("a.txt", "a"),
            (long.as_str(), "long"),
            ("b/x.txt", "x"),
            ("b", "blocked"),
            ("c.txt", "c"),
        ];
        for name in ["retried.zip", "retried.tar", "retried.tar.gz"] {
            let dir = empty_fs()?;
            let archive_path = dir.path().join(name);
            if name.ends_with(".zip") {
                zip_of(&archive_path, &entries)?;
            } else {
                tar_of(&archive_path, &entries)?;
            }
            if name.ends_with(".gz") {
                gzip_in_place(&archive_path)?;
            }
            let mut asked = 0;
            let (result, _) = perform_asking(
                Operation::Extract {
                    paths: Box::new([archive_path]),
                    to: dir.path().to_path_buf(),
                    password: None,
                },
                Controller::default(),
                |failure| {
                    asked += 1;
                    if asked > 1 {
                        return ErrorResolution::Skip(false);
                    }
                    fs::rename(failure.to.join("b"), failure.to.join("moved"))
                        .expect("the folder that blocks the entry moves");
                    ErrorResolution::Retry
                },
            )
            .await;

            result.unwrap_or_else(|err| panic!("{name}: {err:?}"));
            assert_eq!(asked, 1, "{name}");
            let folder = dir.path().join("retried");
            assert_eq!(fs::read_to_string(folder.join("b"))?, "blocked", "{name}");
            assert_eq!(
                fs::read_to_string(folder.join("moved/x.txt"))?,
                "x",
                "{name}"
            );
            assert_eq!(fs::read_to_string(folder.join(&long))?, "long", "{name}");
        }
        Ok(())
    }

    // Cancel in an entry's question ends the extract cancelled and leaves no folder.
    #[test(compio::test)]
    async fn cancel_in_an_entry_question_leaves_no_folder() -> io::Result<()> {
        for name in ["cancel.zip", "cancel.tar"] {
            let dir = empty_fs()?;
            let archive_path = dir.path().join(name);
            if name.ends_with(".zip") {
                zip_of(&archive_path, BLOCKED)?;
            } else {
                tar_of(&archive_path, BLOCKED)?;
            }
            let controller = Controller::default();
            let (result, asked) = perform_asking(
                Operation::Extract {
                    paths: Box::new([archive_path]),
                    to: dir.path().to_path_buf(),
                    password: None,
                },
                controller.clone(),
                |_| ErrorResolution::Cancel,
            )
            .await;

            assert!(result.is_err(), "{name}");
            assert_eq!(asked, 1, "{name}");
            assert!(
                controller.is_cancelled(),
                "{name}: {:?}",
                controller.state()
            );
            assert!(
                !dir.path().join("cancel").exists(),
                "{name}: a folder was left"
            );
        }
        Ok(())
    }

    // An archive that fails after one of its entries was skipped is listed once, as the archive:
    // the entry skips of a failed attempt go with its folder.
    #[test(compio::test)]
    async fn an_archive_failing_after_a_skipped_entry_lists_only_the_archive() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("late.tar");
        let big = "z".repeat(2000);
        let mut entries: Vec<(&str, &str)> = BLOCKED.to_vec();
        entries.push(("big.txt", &big));
        tar_of(&archive_path, &entries)?;
        let mut bytes = fs::read(&archive_path)?;
        // Past the end blocks and into the data of the last entry.
        bytes.truncate(bytes.len() - 1024 - 1500);
        fs::write(&archive_path, bytes)?;

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the archive is listed"));
        assert_eq!(asked, [archive_path.clone(), archive_path.clone()]);
        let [(path, message)] = skipped.as_slice() else {
            panic!("expected the archive alone: {skipped:?}");
        };
        assert_eq!(path, &archive_path);
        assert!(!message.starts_with("b: "), "{message}");
        assert!(!dir.path().join("late").exists(), "a folder was left");
        Ok(())
    }

    // A zip entry is never written through a link among the entries: it fails, is asked about, and
    // what is outside the extracted folder stays as it was. The link is above a file entry, above
    // one in a folder, at a folder entry's name, at a folder entry's name marked as a link, and at
    // a file entry's name that the zip writes another way.
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_zip_entry_is_never_written_through_a_link_out_of_the_folder() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for case in ["under", "nested", "folder", "folder link", "named"] {
            let dir = empty_fs()?;
            let outside = dir.path().join("elsewhere");
            fs::create_dir(&outside)?;
            let mine = outside.join("f.txt");
            fs::write(&mine, b"mine")?;
            fs::create_dir(dir.path().join("out"))?;
            let outside_mode = fs::metadata(&outside)?.permissions().mode();
            let archive_path = dir.path().join("through.zip");
            {
                let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path)?);
                let options = zip::write::SimpleFileOptions::default();
                let to_outside = outside.to_string_lossy();
                match case {
                    "under" => {
                        archive.add_symlink("link", &to_outside, options)?;
                        archive.start_file("link/f.txt", options)?;
                        archive.write_all(b"new")?;
                    }
                    "nested" => {
                        archive.add_directory("a/", options)?;
                        archive.add_symlink("a/link", &to_outside, options)?;
                        archive.start_file("a/link/f.txt", options)?;
                        archive.write_all(b"new")?;
                    }
                    "folder" => {
                        archive.add_symlink("d", &to_outside, options)?;
                        archive.add_directory("d/", options.unix_permissions(0o500))?;
                    }
                    // A name ending in "/" makes a folder entry, whatever its mode says.
                    "folder link" => {
                        archive.add_symlink("d", &to_outside, options)?;
                        archive.add_symlink("d/", "anything", options)?;
                    }
                    // "./g" names the path "g".
                    _ => {
                        archive.add_symlink("g", mine.to_string_lossy(), options)?;
                        archive.start_file("./g", options)?;
                        archive.write_all(b"new")?;
                    }
                }
                archive.finish()?;
            }
            let (result, asked) = perform_asking_items(
                Operation::Extract {
                    paths: Box::new([archive_path.clone()]),
                    to: dir.path().join("out"),
                    password: None,
                },
                ErrorResolution::Skip(false),
            )
            .await;
            let skipped = skipped_entries(&result.expect_err(case));
            assert_eq!(asked, [archive_path], "{case}");
            assert_eq!(skipped.len(), 1, "{case}: {skipped:?}");
            assert!(
                skipped[0].1.contains("goes through a link"),
                "{case}: {skipped:?}"
            );
            assert_eq!(fs::read_to_string(&mine)?, "mine", "{case}");
            assert_eq!(
                fs::metadata(&outside)?.permissions().mode(),
                outside_mode,
                "{case}"
            );
        }
        Ok(())
    }

    // A skipped entry that a link in the archive leads outside the extracted folder removes
    // nothing there: not a file that stood there (zip), nor one saved there while the question
    // was open (tar).
    #[cfg(unix)]
    #[test(compio::test)]
    async fn a_skipped_entry_never_removes_a_file_outside_the_extracted_folder() -> io::Result<()> {
        for name in ["outside.zip", "outside.tar"] {
            let dir = empty_fs()?;
            let outside = dir.path().join("elsewhere");
            fs::create_dir(&outside)?;
            let mine = outside.join("f.txt");
            let archive_path = dir.path().join(name);
            if name.ends_with(".zip") {
                fs::write(&mine, b"mine")?;
                let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path)?);
                let options = zip::write::SimpleFileOptions::default();
                archive.add_symlink("link", outside.to_string_lossy(), options)?;
                archive.add_symlink("link/f.txt", "anything", options)?;
                archive.finish()?;
            } else {
                let mut archive = tar::Builder::new(Vec::new());
                let mut link = tar::Header::new_gnu();
                link.set_entry_type(tar::EntryType::Symlink);
                link.set_size(0);
                archive.append_link(&mut link, "link", &outside)?;
                let mut file = tar::Header::new_gnu();
                file.set_size(3);
                file.set_mode(0o644);
                file.set_cksum();
                archive.append_data(&mut file, "link/f.txt", &b"new"[..])?;
                fs::write(&archive_path, archive.into_inner()?)?;
            }
            let to = dir.path().join("out");
            fs::create_dir(&to)?;
            let saved = mine.clone();
            let (result, asked) = perform_asking(
                Operation::Extract {
                    paths: Box::new([archive_path]),
                    to,
                    password: None,
                },
                Controller::default(),
                move |_| {
                    if !saved.exists() {
                        fs::write(&saved, b"mine").expect("a file saved meanwhile");
                    }
                    ErrorResolution::Skip(false)
                },
            )
            .await;

            assert!(result.is_err(), "{name}: the entry is listed");
            assert_eq!(asked, 1, "{name}");
            assert_eq!(fs::read_to_string(&mine)?, "mine", "{name}");
        }
        Ok(())
    }

    // A compressed tar cut inside an entry asks one question, about the archive, and leaves no
    // folder, as a plain tar does.
    #[test(compio::test)]
    async fn a_compressed_tar_cut_inside_an_entry_asks_about_the_archive_only() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("cut.tar.gz");
        tar_of(
            &archive_path,
            &[("one.txt", &noise(200_000)), ("two.txt", "y")],
        )?;
        gzip_in_place(&archive_path)?;
        let bytes = fs::read(&archive_path)?;
        fs::write(&archive_path, &bytes[..bytes.len() / 2])?;

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path.clone()]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the archive is skipped"));
        assert_eq!(asked, [archive_path]);
        assert_eq!(skipped.len(), 1);
        assert!(!skipped[0].1.starts_with("one.txt: "), "{}", skipped[0].1);
        assert!(!dir.path().join("cut").exists(), "a folder was left");
        Ok(())
    }

    // A hard link to an entry that was skipped fails on its own and is asked about as an entry;
    // it does not fail its archive.
    #[test(compio::test)]
    async fn a_hard_link_to_a_skipped_entry_is_asked_about_as_an_entry() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("linked.tar");
        {
            let mut archive = tar::Builder::new(Vec::new());
            for (name, content) in BLOCKED {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                archive.append_data(&mut header, name, content.as_bytes())?;
            }
            let mut link = tar::Header::new_gnu();
            link.set_entry_type(tar::EntryType::Link);
            link.set_size(0);
            archive.append_link(&mut link, "h", "b")?;
            fs::write(&archive_path, archive.into_inner()?)?;
        }

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        let skipped = skipped_entries(&result.expect_err("the entries are listed"));
        assert_eq!(asked.len(), 2, "{skipped:?}");
        assert!(
            skipped[0].1.starts_with("b: ") && skipped[1].1.starts_with("h: "),
            "{skipped:?}"
        );
        assert_eq!(fs::read_to_string(dir.path().join("linked/c.txt"))?, "c");
        Ok(())
    }

    // A zip that skipped an entry still gives its folders their modes.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_zip_that_skipped_an_entry_keeps_its_folder_modes() -> io::Result<()> {
        let dir = empty_fs()?;
        let archive_path = dir.path().join("modes.zip");
        {
            let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path)?);
            let options = zip::write::SimpleFileOptions::default();
            archive.add_directory("kept/", options.unix_permissions(0o750))?;
            for (name, content) in BLOCKED {
                archive.start_file(*name, options)?;
                archive.write_all(content.as_bytes())?;
            }
            archive.finish()?;
        }

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(asked.len(), 1);
        let mode = fs::metadata(dir.path().join("modes/kept"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o750);
        Ok(())
    }

    // A tar is extracted as `tar::Archive::unpack` extracts it: the same entries, kinds, modes,
    // link targets and file times.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_tar_is_extracted_as_tar_itself_unpacks_it() -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = empty_fs()?;
        let archive_path = dir.path().join("same.tar");
        {
            let mut archive = tar::Builder::new(Vec::new());
            let entries: [(&str, tar::EntryType, u32, &[u8], Option<&str>); 6] = [
                ("ro/", tar::EntryType::Directory, 0o555, b"", None),
                ("ro/sub/", tar::EntryType::Directory, 0o700, b"", None),
                ("ro/sub/f.txt", tar::EntryType::Regular, 0o640, b"f", None),
                ("x.sh", tar::EntryType::Regular, 0o755, b"#!", None),
                ("s", tar::EntryType::Symlink, 0o777, b"", Some("x.sh")),
                ("h", tar::EntryType::Link, 0o644, b"", Some("x.sh")),
            ];
            for (name, kind, mode, data, target) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_mode(mode);
                header.set_mtime(1_000_000_000);
                header.set_size(data.len() as u64);
                match target {
                    Some(target) => archive.append_link(&mut header, name, target)?,
                    None => {
                        header.set_cksum();
                        archive.append_data(&mut header, name, data)?;
                    }
                }
            }
            fs::write(&archive_path, archive.into_inner()?)?;
        }
        let expected = dir.path().join("expected");
        tar::Archive::new(fs::File::open(&archive_path)?).unpack(&expected)?;

        let (result, asked) = perform_asking_items(
            Operation::Extract {
                paths: Box::new([archive_path]),
                to: dir.path().to_path_buf(),
                password: None,
            },
            ErrorResolution::Skip(false),
        )
        .await;
        result.expect("extracted");
        assert!(asked.is_empty(), "{asked:?}");

        let actual = dir.path().join("same");
        let describe =
            |root: &Path| -> io::Result<Vec<(PathBuf, u32, Option<i64>, Option<PathBuf>)>> {
                let mut found = Vec::new();
                for entry in walkdir::WalkDir::new(root).min_depth(1).sort_by_file_name() {
                    let path = entry?.into_path();
                    let metadata = fs::symlink_metadata(&path)?;
                    let link = if metadata.file_type().is_symlink() {
                        Some(fs::read_link(&path)?)
                    } else {
                        None
                    };
                    // A folder's time is when its last entry was made, in either extract.
                    let time = metadata.is_file().then(|| metadata.mtime());
                    let name = path
                        .strip_prefix(root)
                        .expect("under its root")
                        .to_path_buf();
                    found.push((name, metadata.mode(), time, link));
                }
                Ok(found)
            };
        let (want, got) = (describe(&expected)?, describe(&actual)?);
        for root in [&expected, &actual] {
            fs::set_permissions(root.join("ro"), fs::Permissions::from_mode(0o755))?;
        }
        assert_eq!(got, want);
        Ok(())
    }
}
