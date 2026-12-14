use compio::runtime::JoinError;
use cosmic::iced::futures::channel::mpsc::Sender;
use cosmic::iced::futures::{self, SinkExt, StreamExt, stream};
use std::borrow::Cow;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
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
    let total = items.len();
    let mut policy = ErrorPolicy::default();
    let mut done = Vec::with_capacity(total);
    for (i, item) in items.into_iter().enumerate() {
        controller.set_progress(i as f32 / total as f32);
        let (action, path) = describe(&item);
        if item_error::run_item(controller, &mut policy, &on_error, &action, &path, |mode| {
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

/// The selection after a restore: the original paths of the items it restored. An item the user
/// skipped is not in it.
fn restored_selection(restored: Vec<TrashItem>) -> OperationSelection {
    OperationSelection {
        deleted: Vec::new(),
        ignored: Vec::new(),
        selected: restored
            .into_iter()
            .map(|item| item.original_path)
            .collect(),
        moved: Vec::new(),
    }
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
    compio::runtime::spawn(async move {
        let run = run_items(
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
                if matches!(from.parent(), Some(parent) if parent == to)
                    && matches!(method, Method::Copy)
                {
                    // `from`'s parent is equal to `to` which means we're copying to the same
                    // directory (duplicating files)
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
        let (renamed, from_to_pairs): (Vec<PathBuf>, Vec<(PathBuf, PathBuf)>) =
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
                                ControlFlow::Break(from)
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
                                ControlFlow::Break(from) => renamed.push(from),
                                ControlFlow::Continue(from_to) => pairs.push(from_to),
                            }
                            (renamed, pairs)
                        },
                    )
                    .await
            } else {
                (Vec::new(), from_to_pairs_iter.collect())
            };

        let mut context = Context::new(controller.clone());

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

pub fn copy_unique_path(from: &Path, to: &Path) -> PathBuf {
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

    let mut to = to.to_owned();
    if let Some(file_name) = from.file_name().and_then(|name| name.to_str()) {
        let (stem, ext) = if from.is_dir() {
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
                    from.file_stem()
                        .and_then(|s| s.to_str())
                        .map_or((file_name, None), |stem| {
                            (
                                stem.to_string(),
                                from.extension()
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

            if !name_is_taken(&to) {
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
    // removed. One it kept, or copied onto another device, is not here.
    pub moved: Vec<PathBuf>,
    // Paths a delete to the Trash deleted for good instead, at the user's Delete permanently.
    pub deleted: Vec<PathBuf>,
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
    PasswordRequired,
    /// An operation left these items behind and finished the rest, selecting what it did.
    Skipped {
        failures: Vec<item_error::ItemFailure>,
        selection: OperationSelection,
    },
    /// An operation cancelled, with what it did before the cancel.
    Cancelled {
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
            controller.set_state(ControllerState::Failed);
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
        controller.set_state(ControllerState::Failed);

        Self {
            kind: OperationErrorType::Generic(err.to_string()),
        }
    }

    pub fn from_kind(kind: OperationErrorType, controller: &Controller) -> Self {
        controller.set_state(ControllerState::Failed);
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
            OperationErrorType::Generic(s) => s.fmt(f),
            OperationErrorType::PasswordRequired => f.write_str("Password required"),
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
                compio::runtime::spawn_blocking(
                    move || -> Result<OperationSelection, OperationError> {
                        let controller = controller_c;
                        let Some(relative_root) = to.parent() else {
                            return Err(OperationError::from_err(
                                format!("path {} has no parent directory", to.display()),
                                &controller,
                            ));
                        };

                        let op_sel = OperationSelection {
                            deleted: Vec::new(),
                            ignored: paths.clone(),
                            selected: vec![to.clone()],
                            moved: Vec::new(),
                        };

                        let mut paths = paths;
                        for path in &paths.clone() {
                            if path.is_dir() {
                                let new_paths_it = WalkDir::new(path).into_iter();
                                for entry in new_paths_it.skip(1) {
                                    let entry = entry
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
                                    paths.push(entry.into_path());
                                }
                            }
                        }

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
                                        controller
                                            .check()
                                            .await
                                            .map_err(|e| OperationError::from_state(e, &controller))
                                    })?;

                                    controller.set_progress((i as f32) / total_paths as f32);

                                    let relative_path = path
                                        .strip_prefix(relative_root)
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
                                    archive
                                        .append_path_with_name(path, relative_path)
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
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
                                        controller
                                            .check()
                                            .await
                                            .map_err(|s| OperationError::from_state(s, &controller))
                                    })?;

                                    controller.set_progress((i as f32) / total_paths as f32);

                                    let mut zip_options = zip::write::SimpleFileOptions::default();
                                    if password.is_some() {
                                        zip_options = zip_options.with_aes_encryption(
                                            Aes256,
                                            password.as_deref().unwrap(),
                                        );
                                    }
                                    let relative_path = path
                                        .strip_prefix(relative_root)
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
                                    let relative_path =
                                        relative_path.to_str().ok_or_else(|| {
                                            let message = format!(
                                                "path {} cannot be represented in a ZIP archive",
                                                path.display()
                                            );
                                            OperationError::from_err(message, &controller)
                                        })?;
                                    let mut file = fs::File::open(path)
                                        .map_err(|e| OperationError::from_err(e, &controller))?;
                                    let metadata = file
                                        .metadata()
                                        .map_err(|e| OperationError::from_err(e, &controller))?;

                                    if let Ok(modified) = metadata.modified()
                                        && let Some(last_modified) =
                                            archive::system_time_to_zip_date_time(modified)
                                    {
                                        zip_options = zip_options.last_modified_time(last_modified);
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
                                        archive.start_file(relative_path, zip_options).map_err(
                                            |e| OperationError::from_err(e, &controller),
                                        )?;
                                        let mut current = 0;
                                        loop {
                                            futures::executor::block_on(async {
                                                controller.check().await.map_err(|s| {
                                                    OperationError::from_state(s, &controller)
                                                })
                                            })?;

                                            let count = file.read(&mut buffer).map_err(|e| {
                                                OperationError::from_err(e, &controller)
                                            })?;
                                            if count == 0 {
                                                break;
                                            }
                                            archive.write_all(&buffer[..count]).map_err(|e| {
                                                OperationError::from_err(e, &controller)
                                            })?;
                                            current += count;

                                            let file_progress = current as f32 / total as f32;
                                            let total_progress =
                                                (i as f32 + file_progress) / total_paths as f32;
                                            controller.set_progress(total_progress);
                                        }
                                    } else {
                                        archive.add_directory(relative_path, zip_options).map_err(
                                            |e| OperationError::from_err(e, &controller),
                                        )?;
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
                .map_err(operation_error_from_join)?
            }
            Self::Copy { paths, to } => {
                copy_or_move(paths, to, Method::Copy, msg_tx, controller).await
            }
            Self::Delete { paths } => {
                let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
                let removed = Arc::clone(&deleted);
                perform_items(
                    paths,
                    msg_tx.clone(),
                    controller.clone(),
                    |path| (ItemAction::Delete, path.clone()),
                    move |path: PathBuf, mode| match mode {
                        AttemptMode::Normal => Trash::trash(path),
                        AttemptMode::Permanently => {
                            remove_path(path.clone()).map_err(|err| err.to_string())?;
                            removed
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(path);
                            Ok(())
                        }
                    },
                    move |_| OperationSelection {
                        deleted: std::mem::take(
                            &mut *deleted
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        ),
                        ..OperationSelection::default()
                    },
                )
                .await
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
                let controller_clone = controller.clone();
                compio::runtime::spawn(async move {
                    let op_sel = compio::runtime::spawn_blocking(move || {
                        let controller = controller_clone;
                        let total_paths = paths.len();
                        let mut op_sel = OperationSelection::default();
                        for (i, path) in paths.iter().enumerate() {
                            futures::executor::block_on(async {
                                controller
                                    .check()
                                    .await
                                    .map_err(|s| OperationError::from_state(s, &controller))
                            })?;

                            controller.set_progress((i as f32) / total_paths as f32);

                            if let Some(file_name) = path.file_name().and_then(|f| f.to_str()) {
                                let dir_name = get_directory_name(file_name);
                                let mut new_dir = to.join(dir_name);

                                if name_is_taken(&new_dir)
                                    && let Some(new_dir_parent) = new_dir.parent()
                                {
                                    new_dir = copy_unique_path(&new_dir, new_dir_parent);
                                }

                                op_sel.ignored.push(path.clone());
                                op_sel.selected.push(new_dir.clone());

                                crate::archive::extract(path, &new_dir, &password, &controller)?;
                            }
                        }

                        Ok::<_, OperationError>(op_sel)
                    })
                    .await
                    .map_err(operation_error_from_join)??;

                    Ok::<_, OperationError>(op_sel)
                })
                .await
                .map_err(operation_error_from_join)?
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
                    })
                })
            }
            .await
            .map_err(operation_error_from_join)?,
            Self::Restore { items } => {
                perform_items(
                    items,
                    msg_tx.clone(),
                    controller.clone(),
                    |item| {
                        (
                            ItemAction::Restore(item.clone()),
                            item.original_path.clone(),
                        )
                    },
                    |item, _| Trash::restore(item),
                    restored_selection,
                )
                .await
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
    // replace: the first takes the name after the second's check found it free, and the second
    // asks before replacing it.
    #[cfg(target_os = "linux")]
    #[test(compio::test)]
    async fn a_move_of_two_items_with_one_name_asks_before_replacing_the_first() -> io::Result<()> {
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
            .expect("skipping the replace ends the move without an error");
            assert_eq!(prompts.get(), 1);
            return Ok(());
        }

        let root = empty_fs()?;
        for name in ["a", "b", "dst"] {
            fs::create_dir(root.path().join(name))?;
        }
        fs::write(root.path().join("a/notes.txt"), b"a")?;
        fs::write(root.path().join("b/notes.txt"), b"b")?;
        super::test_faults::run_child(
            "a_move_of_two_items_with_one_name_asks_before_replacing_the_first",
            root.path(),
            super::test_faults::Fault::RenameError(libc::EINVAL),
        )?;
        assert_eq!(fs::read(root.path().join("dst/notes.txt"))?, b"a");
        assert_eq!(fs::read(root.path().join("b/notes.txt"))?, b"b");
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

        assert!(
            matches!(err.kind, OperationErrorType::Generic(_)),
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

    // A restore selects the original paths of the items it restored, in order.
    #[test]
    fn a_restore_selects_only_what_it_restored() {
        let restored = |trashed: &str, original: &str| {
            TrashItem::for_test(
                PathBuf::from(trashed),
                PathBuf::from(original),
                TrashItemSize::Entries(0),
            )
        };

        let selection = restored_selection(vec![
            restored("/trash/files/a", "/home/a"),
            restored("/trash/files/b", "/home/b"),
        ]);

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

        fn restore(_item: TrashItem) -> Result<(), String> {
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

        let (tx, _rx) = mpsc::channel(1);
        Operation::Extract {
            paths: Box::new([archive_path]),
            to: fs.path().to_path_buf(),
            password: None,
        }
        .perform(&sync::Mutex::new(tx).into(), Controller::default())
        .await?;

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

        let (tx, _rx) = mpsc::channel(1);
        Operation::Extract {
            paths: Box::new([archive_path]),
            to: fs.path().to_path_buf(),
            password: None,
        }
        .perform(&sync::Mutex::new(tx).into(), Controller::default())
        .await?;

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
}
