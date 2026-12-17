// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use super::item_error::{self, Answer, ErrorPolicy, ErrorResolution, ItemFailure, OnError};
use super::walk::{Entry, EntryKind, SourceWalk};
use super::{
    Controller, OperationSelection, ReplaceResult, copy_unique_path_avoiding, planned_key,
};
use crate::operation::{OperationError, SYNC_BATCH, sync_to_disk};
use anyhow::Context as AnyhowContext;
use compio::BufResult;
use compio::buf::{IntoInner, IoBuf};
use compio::driver::ToSharedFd;
use compio::driver::op::AsyncifyFd;
use compio::io::{AsyncReadAt, AsyncWriteAtExt};
use cosmic::iced::futures;
use futures::{FutureExt, StreamExt};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::future::Future;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[cfg(feature = "gvfs")]
use gio::prelude::FileExtManual;

/// How long a file copy runs between its progress reports, and the checks of its controller
/// that follow them.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

#[derive(thiserror::Error, Debug)]
pub enum GioCopyError {
    #[error("controller state")]
    Controller(OperationError),
    #[cfg(feature = "gvfs")]
    #[error("gio copy failed")]
    GLib(#[from] glib::Error),
}

#[cfg(feature = "gvfs")]
fn is_gvfs_fuse_path(path: &std::path::Path) -> bool {
    dirs::runtime_dir().is_some_and(|dir| path.starts_with(dir.join("gvfs")))
}

/// Quits a glib main loop when dropped, so that the thread running it returns however the future
/// it ran ended.
#[cfg(feature = "gvfs")]
struct QuitOnDrop(glib::MainLoop);

#[cfg(feature = "gvfs")]
impl Drop for QuitOnDrop {
    fn drop(&mut self) {
        self.0.quit();
    }
}

/// Runs `future` on a new glib main loop on this thread, and returns when the future ends, a
/// panic in it included.
#[cfg(feature = "gvfs")]
fn run_on_new_glib_loop(future: impl Future<Output = ()> + 'static) -> Result<(), glib::BoolError> {
    let glib_context = glib::MainContext::new();
    let glib_loop = glib::MainLoop::new(Some(&glib_context), false);
    glib_context.with_thread_default(move || {
        let quit_loop = QuitOnDrop(glib_loop.clone());
        glib::MainContext::ref_thread_default().spawn_local(async move {
            // Quits the loop however this future ends, a panic included.
            let _quit_loop = quit_loop;
            future.await;
        });
        glib_loop.run();
    })
}

#[derive(Clone, Copy)]
pub enum Method {
    Copy,
    Move { cross_device_copy: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpFlow {
    Continue,
    Skip,
    Cancelled,
}

struct OpResult {
    flow: OpFlow,
    sync_file: Option<compio::fs::File>,
}

impl OpResult {
    const fn continue_with(file: Option<compio::fs::File>) -> Self {
        Self {
            flow: OpFlow::Continue,
            sync_file: file,
        }
    }

    const fn skip() -> Self {
        Self {
            flow: OpFlow::Skip,
            sync_file: None,
        }
    }

    const fn cancelled() -> Self {
        Self {
            flow: OpFlow::Cancelled,
            sync_file: None,
        }
    }
}

pub struct Context {
    buf: Vec<u8>,
    controller: Controller,
    on_progress: Box<dyn OnProgress>,
    on_replace: Pin<Box<dyn OnReplace>>,
    on_error: Box<dyn OnError>,
    op_sel: OperationSelection,
    replace_result_opt: Option<ReplaceResult>,
    /// The name that Keep both gave each source it put under another name.
    kept_both: HashMap<PathBuf, PathBuf>,
    /// The destination of every item of the operation, by its `planned_key`, which a Keep both
    /// name avoids so that no item finds its name taken by an item placed for another.
    planned: HashSet<String>,
    /// What the operation itself has placed. A later item that meets one keeps both instead of
    /// replacing what this operation put there.
    placed: Placed,
    remaining_conflicts: usize,
    policy: ErrorPolicy,
    progress_interval: Duration,
}

pub trait OnProgress: Fn(&Op, &Progress) + 'static {}
impl<F> OnProgress for F where F: Fn(&Op, &Progress) + 'static {}

pub trait OnReplace:
    for<'a> Fn(&'a Op, usize) -> Pin<Box<dyn Future<Output = ReplaceResult> + 'a>> + 'static
{
}
impl<F> OnReplace for F where
    F: for<'a> Fn(&'a Op, usize) -> Pin<Box<dyn Future<Output = ReplaceResult> + 'a>> + 'static
{
}

impl Context {
    pub fn new(controller: Controller) -> Self {
        Self {
            // 128K is the optimal upper size of a buffer.
            buf: vec![0u8; 128 * 1024],
            controller,
            on_progress: Box::new(|_op, _progress| {}),
            on_replace: Box::pin(|_op, _count| Box::pin(async { ReplaceResult::Cancel })),
            on_error: Box::new(|_failure| Box::pin(async { ErrorResolution::Cancel })),
            op_sel: OperationSelection::default(),
            replace_result_opt: None,
            kept_both: HashMap::new(),
            planned: HashSet::new(),
            placed: Placed::default(),
            remaining_conflicts: 0,
            policy: ErrorPolicy::default(),
            progress_interval: PROGRESS_INTERVAL,
        }
    }

    /// Marks `paths` as placed by this operation already, whole items, folders included.
    pub fn placed(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        for path in paths {
            self.placed.insert(path);
        }
        self
    }

    pub async fn recursive_copy_or_move(
        &mut self,
        from_to_pairs: impl IntoIterator<Item = (PathBuf, PathBuf)>,
        method: Method,
    ) -> Result<OpFlow, OperationError> {
        let mut ops = Vec::new();
        let mut cleanup_ops = Vec::new();
        let mut dirty_fds = Vec::new();
        let mut dirty_dirs = HashSet::new();
        for (from_parent, to_parent) in from_to_pairs {
            self.controller
                .check()
                .await
                .map_err(|s| OperationError::from_state(s, &self.controller))?;

            if from_parent == to_parent || same_entry(&from_parent, &to_parent) {
                // Skip matching source and destination, also when the destination is the source
                // itself reached by another path
                continue;
            }

            // A drag onto another device copies: nothing of its source is removed afterwards, links
            // and empty folders included, so it is walked as a copy.
            let method = if matches!(
                method,
                Method::Move {
                    cross_device_copy: true
                }
            ) && crosses_devices(&from_parent, &to_parent)
            {
                Method::Copy
            } else {
                method
            };
            let mut walk = SourceWalk::new(from_parent.clone(), to_parent);
            while let Some(found) = walk.next() {
                self.controller
                    .check()
                    .await
                    .map_err(|s| OperationError::from_state(s, &self.controller))?;

                let Entry { from, to, kind } = match found {
                    Ok(entry) => entry,
                    Err(failure) => {
                        match self.answer(&failure).await? {
                            Answer::Retry | Answer::DeletePermanently => walk.retry(&failure),
                            Answer::Skip => self.policy.skip_tree(failure),
                        }
                        continue;
                    }
                };
                let kind = match kind {
                    EntryKind::Dir => OpKind::Mkdir,
                    EntryKind::File => match method {
                        Method::Copy => OpKind::Copy,
                        Method::Move { cross_device_copy } => OpKind::Move { cross_device_copy },
                    },
                    EntryKind::Symlink { target } => OpKind::Symlink { target },
                };
                let op = Op {
                    kind,
                    from,
                    to,
                    skipped: Rc::new(Skip {
                        normal: Cell::new(false),
                        cleanup: Cell::new(false),
                    }),
                    is_cleanup: false,
                    to_created: false,
                };
                if matches!(method, Method::Move { .. })
                    && let Some(cleanup_op) = op.move_cleanup_op()
                {
                    cleanup_ops.push(cleanup_op);
                }
                ops.push(op);
            }

            self.op_sel.ignored.push(from_parent);
        }

        // Add cleanup ops after standard ops, in reverse
        cleanup_ops.reverse();
        ops.append(&mut cleanup_ops);

        self.remaining_conflicts = count_conflicts(&ops, &self.placed);
        self.planned = ops
            .iter()
            .filter(|op| !op.is_cleanup)
            .map(|op| planned_key(&op.to))
            .collect();

        let total_ops = ops.len();
        'ops: for (current_ops, mut op) in ops.into_iter().enumerate() {
            self.controller
                .check()
                .await
                .map_err(|s| OperationError::from_state(s, &self.controller))?;

            let progress = || Progress {
                current_ops,
                total_ops,
                current_bytes: 0,
                total_bytes: None,
            };
            (self.on_progress)(&op, &progress());
            if self.policy.in_skipped_tree(&op.from) {
                continue;
            }
            if op.is_cleanup && !(dirty_fds.is_empty() && dirty_dirs.is_empty()) {
                self.sync(&mut dirty_fds, &mut dirty_dirs).await?;
            }
            let OpResult { flow, sync_file } = loop {
                let err = match op.run(self, progress()).await {
                    Ok(result) => break result,
                    Err(err) => err,
                };
                let failure = ItemFailure {
                    removal: op.is_cleanup,
                    ..item_error::classify(err, &op.from, &op.to)?
                };
                match self.answer(&failure).await? {
                    // A copy or move never offers Delete permanently.
                    Answer::Retry | Answer::DeletePermanently => {}
                    Answer::Skip => {
                        op.skipped.cleanup.set(true);
                        if matches!(op.kind, OpKind::Mkdir) {
                            self.policy.skip_tree(failure);
                        } else {
                            self.policy.skip(failure);
                        }
                        continue 'ops;
                    }
                }
            };

            // Only a folder an op wrote into is synced: a skipped folder's destination may be a
            // file, or missing.
            if !op.is_cleanup
                && flow == OpFlow::Continue
                && let Some(parent) = op.to.parent()
            {
                dirty_dirs.insert(parent.to_path_buf());
            }
            if !op.is_cleanup && flow == OpFlow::Continue && !matches!(op.kind, OpKind::Mkdir) {
                self.placed.insert(op.to.clone());
            }
            if let Some(file) = sync_file {
                dirty_fds.push((file, op.to.clone()));
                if dirty_fds.len() >= SYNC_BATCH {
                    self.flush(std::mem::take(&mut dirty_fds)).await?;
                }
            }

            match flow {
                OpFlow::Continue | OpFlow::Skip => {
                    // A move's cleanup that ran has removed the source from where it was. One that
                    // Keep both put under another name is reported with that name, at any depth:
                    // its planned name, or that of a moved folder around it, holds another item.
                    let kept_both = if op.is_cleanup && flow == OpFlow::Continue {
                        self.kept_both.remove(&op.from)
                    } else {
                        None
                    };
                    // The from path is ignored in the operation selection if it is a top level item
                    let top_level = self.op_sel.ignored.contains(&op.from);
                    if let Some(to) = kept_both {
                        self.op_sel.kept_both.push((op.from, to));
                    } else if top_level && !op.is_cleanup {
                        // So add the to path to the selection
                        self.op_sel.selected.push(op.to);
                    } else if top_level && flow == OpFlow::Continue {
                        // It selects nothing: its `to` is the name planned before a Keep both
                        // could change it, and the op that wrote the item has selected it.
                        self.op_sel.moved.push(op.from);
                    }
                }
                OpFlow::Cancelled => return Ok(OpFlow::Cancelled),
            }
        }

        self.sync(&mut dirty_fds, &mut dirty_dirs).await?;

        Ok(OpFlow::Continue)
    }

    async fn sync(
        &self,
        dirty_fds: &mut Vec<(compio::fs::File, PathBuf)>,
        dirty_dirs: &mut HashSet<PathBuf>,
    ) -> Result<(), OperationError> {
        self.flush(std::mem::take(dirty_fds)).await?;
        let dirs: Vec<_> = dirty_dirs.drain().collect();
        for chunk in dirs.chunks(SYNC_BATCH) {
            let mut fds = Vec::with_capacity(chunk.len());
            for path in chunk {
                let dir = compio::fs::OpenOptions::new()
                    .read(true)
                    .open(path)
                    .await
                    .map_err(|err| {
                        OperationError::from_err(
                            format!(
                                "failed to open parent directory to sync {}: {}",
                                path.display(),
                                err
                            ),
                            &self.controller,
                        )
                    })?;
                fds.push((dir, path.clone()));
            }
            self.flush(fds).await?;
        }
        Ok(())
    }

    async fn flush(&self, fds: Vec<(compio::fs::File, PathBuf)>) -> Result<(), OperationError> {
        sync_to_disk(fds)
            .await
            .map_err(|e| OperationError::from_err(e, &self.controller))
    }

    pub fn on_progress<F: OnProgress>(mut self, f: F) -> Self {
        self.on_progress = Box::new(f);
        self
    }

    pub fn on_replace(mut self, f: impl OnReplace + 'static) -> Self {
        self.on_replace = Box::pin(f);
        self
    }

    pub fn on_error(mut self, f: impl OnError) -> Self {
        self.on_error = Box::new(f);
        self
    }

    #[cfg(test)]
    pub(crate) fn progress_interval(mut self, interval: Duration) -> Self {
        self.progress_interval = interval;
        self
    }

    /// Asks what to do with `failure`, unless Skip with Apply to all was chosen before. A cancel
    /// or pause made while the user was asked takes effect before the answer.
    async fn answer(&mut self, failure: &ItemFailure) -> Result<Answer, OperationError> {
        item_error::answer_item_error(
            &self.controller,
            &mut self.policy,
            self.on_error.as_ref(),
            failure,
        )
        .await
    }

    /// What the operation selected, and the items it skipped after a failure.
    pub fn into_outcome(self) -> (OperationSelection, Vec<ItemFailure>) {
        (self.op_sel, self.policy.into_skipped())
    }

    async fn replace(&mut self, op: &Op) -> Result<ControlFlow<OpResult, PathBuf>, Box<dyn Error>> {
        // An item that this operation placed is never replaced by another of its own items: a
        // later file or symlink is kept beside it, unasked, so that neither is lost. A folder
        // cannot go beside it, since what it holds is planned under its name, so it fails as an
        // item, which the user can retry or skip.
        let own = self.placed.holds_at_or_above(&op.to);
        if own && matches!(op.kind, OpKind::Mkdir) {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                .context("failed to create folder")?;
        }
        let replace_result = match self.replace_result_opt {
            _ if own => ReplaceResult::KeepBoth,
            Some(result) => result,
            None => (self.on_replace)(op, self.remaining_conflicts).await,
        };

        match replace_result {
            ReplaceResult::Replace(apply_to_all) => {
                if apply_to_all {
                    self.replace_result_opt = Some(replace_result);
                }
                compio::fs::remove_file(&op.to)
                    .await
                    .context("failed to replace")?;
                Ok(ControlFlow::Continue(op.to.clone()))
            }
            ReplaceResult::KeepBoth => match op.to.parent() {
                Some(to_parent) => {
                    let to = copy_unique_path_avoiding(&op.from, to_parent, &self.planned);
                    self.kept_both.insert(op.from.clone(), to.clone());
                    Ok(ControlFlow::Continue(to))
                }
                None => Err(format!("failed to get parent of {}", op.to.display()).into()),
            },
            ReplaceResult::Skip(apply_to_all) => {
                if apply_to_all {
                    self.replace_result_opt = Some(replace_result);
                }
                op.skipped.normal.set(true);
                if matches!(op.kind, OpKind::Mkdir) {
                    self.policy.leave_tree(&op.from);
                } else {
                    self.policy.keep_source(&op.from);
                }
                Ok(ControlFlow::Break(OpResult::skip()))
            }
            ReplaceResult::Cancel => Ok(ControlFlow::Break(OpResult::cancelled())),
        }
    }
}

#[derive(Debug)]
pub struct Progress {
    pub current_ops: usize,
    pub total_ops: usize,
    pub current_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug)]
pub enum OpKind {
    Copy,
    Move { cross_device_copy: bool },
    Mkdir,
    Remove,
    Rmdir,
    Symlink { target: PathBuf },
}

#[derive(Debug)]
pub struct Skip {
    /// Normal operation should be skipped
    pub normal: Cell<bool>,
    /// Cleanup operation should be skipped
    pub cleanup: Cell<bool>,
}

#[derive(Debug)]
pub struct Op {
    pub kind: OpKind,
    pub from: PathBuf,
    pub to: PathBuf,
    pub skipped: Rc<Skip>,
    pub is_cleanup: bool,
    /// Whether the running copy created `to`, so that only a copy that made it removes it.
    to_created: bool,
}

impl Op {
    /// Whether a conflict at `to` can be answered by Keep both. A folder cannot: the ops under it
    /// are planned with destinations under its name before any op runs, so a folder put under
    /// another name would be filled through the link that holds its name.
    pub fn offers_keep_both(&self) -> bool {
        !matches!(self.kind, OpKind::Mkdir)
    }
}

/// Whether `to` is on another device or mount than `from`, so that a hard link or rename between
/// them fails. Each is judged by the folder that stores it: itself when it is a folder, else the
/// folder holding it, which for `to` is the nearest one that exists. A file or symlink is not
/// judged by itself: a copy replaces one at `to`, and overlayfs reports for a file the device of
/// the layer it is stored in but for a folder its own.
#[cfg(unix)]
fn crosses_devices(from: &Path, to: &Path) -> bool {
    let Some(from_place) = stored_in(from).and_then(storage_place) else {
        return false;
    };
    stored_in(to)
        .into_iter()
        .flat_map(Path::ancestors)
        .find_map(storage_place)
        .is_some_and(|to_place| to_place != from_place)
}

#[cfg(not(unix))]
fn crosses_devices(_from: &Path, _to: &Path) -> bool {
    false
}

/// `path` when it is a folder, not a symlink to one; else the folder that holds it.
#[cfg(unix)]
fn stored_in(path: &Path) -> Option<&Path> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        Some(path)
    } else {
        path.parent()
    }
}

/// The device of the folder `path`, and its mount where the kernel reports one: two mounts of one
/// filesystem share a device.
#[cfg(unix)]
fn storage_place(path: &Path) -> Option<(u64, Option<u64>)> {
    use std::os::unix::fs::MetadataExt;
    Some((fs::metadata(path).ok()?.dev(), mount_id(path)))
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn mount_id(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut statx = std::mem::MaybeUninit::<libc::statx>::zeroed();
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            0,
            libc::STATX_MNT_ID,
            statx.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return None;
    }
    // The call succeeded, so it filled the struct.
    let statx = unsafe { statx.assume_init() };
    (statx.stx_mask & libc::STATX_MNT_ID != 0).then_some(statx.stx_mnt_id)
}

#[cfg(all(
    unix,
    not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))
))]
fn mount_id(_path: &Path) -> Option<u64> {
    None
}

/// What a hard link between two devices fails with.
#[cfg(unix)]
const EXDEV: i32 = libc::EXDEV;
/// What a hard link between two devices fails with.
// https://docs.rs/windows-sys/latest/windows_sys/Win32/Foundation/constant.ERROR_NOT_SAME_DEVICE.html
#[cfg(windows)]
const EXDEV: i32 = 17;

/// Whether a failed hard link means that none can be made between these two places, as across
/// devices or on a filesystem without hard links (some FUSE mounts answer EPERM), so that the
/// item is copied instead.
fn link_unavailable(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    const UNAVAILABLE: &[i32] = &[EXDEV];
    #[cfg(unix)]
    const UNAVAILABLE: &[i32] = &[EXDEV, libc::EPERM, libc::EOPNOTSUPP, libc::ENOSYS];
    err.raw_os_error()
        .is_some_and(|code| UNAVAILABLE.contains(&code))
}

/// Whether `from` and `to` are two entries of one file, each in a folder of its own and on one
/// mount, so that removing `from` leaves the file at `to`. Two spellings of one entry, through a
/// linked folder, a second mount of its folder or a drive that ignores letter case, share their
/// folder; a file mounted over another name is on a mount of its own, which only a kernel that
/// reports mount ids tells, so without them no two entries are known to be one file; and a file
/// that a network drive numbers like another, without being a link of it, has no second entry.
#[cfg(unix)]
fn other_link_of(from: &Path, to: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let folder = |path: &Path| -> Option<super::Identity> {
        super::identity_of(&fs::metadata(path.parent()?).ok()?)
    };
    let (Ok(entry), Ok(other)) = (fs::symlink_metadata(from), fs::symlink_metadata(to)) else {
        return false;
    };
    entry.nlink() > 1
        && super::identity_of(&entry) == super::identity_of(&other)
        && one_mount(mount_id(from), mount_id(to))
        && folder(from)
            .is_some_and(|from_folder| folder(to).is_some_and(|to_folder| to_folder != from_folder))
}

/// Whether two mount ids name one mount: a mount the kernel did not report matches none, so a
/// file mounted over a name is never taken for another link of it.
#[cfg(unix)]
fn one_mount(from: Option<u64>, to: Option<u64>) -> bool {
    from.is_some_and(|mount| to == Some(mount))
}

/// Without inode numbers, no two entries are known to be one file.
#[cfg(not(unix))]
fn other_link_of(_from: &Path, _to: &Path) -> bool {
    false
}

/// Whether `from` and `to` are one entry reached by two paths, through a linked folder, a second
/// mount of its folder or a drive that ignores letter case: the same item in the same folder, not
/// a hard link of it in another, so that replacing or removing one removes the other.
#[cfg(unix)]
fn same_entry(from: &Path, to: &Path) -> bool {
    super::identity(from).is_some_and(|entry| super::identity(to) == Some(entry))
        && matches!(
            (from.parent(), to.parent()),
            (Some(from_folder), Some(to_folder)) if super::is_same_folder(from_folder, to_folder)
        )
}

#[cfg(not(unix))]
fn same_entry(_from: &Path, _to: &Path) -> bool {
    false
}

/// Whether `path` holds what a copy offers to replace: a file, or a symlink, which `is_file`
/// does not report when it dangles or points at a folder.
fn is_conflict(path: &Path) -> bool {
    path.is_file() || path.is_symlink()
}

/// How many items the Replace dialog may ask about. Nothing under a folder whose destination is
/// a symlink is asked about: Replace makes that folder anew, and Skip leaves it whole. Nor is an
/// item at or under one that the operation placed, which is never replaced, or a moved file whose
/// destination is already another name of it, which is only removed from where it was.
fn count_conflicts(ops: &[Op], placed: &Placed) -> usize {
    let mut linked_folders: Vec<&Path> = Vec::new();
    let mut conflicts = 0;
    for op in ops {
        if linked_folders
            .iter()
            .any(|folder| op.to.starts_with(folder))
        {
            continue;
        }
        let asks = match op.kind {
            OpKind::Mkdir if op.to.is_symlink() => {
                linked_folders.push(&op.to);
                true
            }
            OpKind::Copy | OpKind::Symlink { .. } => is_conflict(&op.to),
            OpKind::Move { .. } => is_conflict(&op.to) && !other_link_of(&op.from, &op.to),
            _ => false,
        };
        if asks && !placed.holds_at_or_above(&op.to) {
            conflicts += 1;
        }
    }
    conflicts
}

/// What an operation itself has placed: sources renamed whole, and each item it has written.
#[derive(Default)]
struct Placed {
    /// Each placed path, by its `planned_key`.
    by_key: HashMap<String, Vec<PathBuf>>,
}

impl Placed {
    fn insert(&mut self, path: PathBuf) {
        self.by_key
            .entry(planned_key(&path))
            .or_default()
            .push(path);
    }

    /// Whether `path`, or a folder above it, is an item that the operation placed: a placed path
    /// itself, or another spelling of one that its drive can hold as the same item, as a drive
    /// that ignores letter case does, since no folder lists both spellings as entries of their own.
    fn holds_at_or_above(&self, path: &Path) -> bool {
        !self.by_key.is_empty()
            && path.ancestors().any(|path| {
                self.by_key.get(&planned_key(path)).is_some_and(|placed| {
                    placed
                        .iter()
                        .any(|placed| !lists_both_spellings(placed, path))
                })
            })
    }
}

/// Whether the folder in which `a` and `b` first differ lists the name of each of them as an
/// entry, as only a drive that tells the two spellings apart can. A folder that tells letter case
/// apart inside one that ignores it is not told apart from the first.
fn lists_both_spellings(a: &Path, b: &Path) -> bool {
    let mut folder = PathBuf::new();
    for (a_part, b_part) in a.components().zip(b.components()) {
        if a_part != b_part {
            return fs::read_dir(&folder).is_ok_and(|entries| {
                let (mut lists_a, mut lists_b) = (false, false);
                for name in entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name())
                {
                    lists_a |= name == a_part.as_os_str();
                    lists_b |= name == b_part.as_os_str();
                }
                lists_a && lists_b
            });
        }
        folder.push(a_part);
    }
    false
}

impl Op {
    fn move_cleanup_op(&self) -> Option<Self> {
        let kind = match self.kind {
            OpKind::Copy | OpKind::Move { .. } | OpKind::Symlink { .. } => OpKind::Remove,
            OpKind::Mkdir => OpKind::Rmdir,
            OpKind::Remove | OpKind::Rmdir => return None,
        };
        Some(Self {
            kind,
            from: self.from.clone(),
            //TODO: it is strange to have `to` here
            to: self.to.clone(),
            skipped: self.skipped.clone(),
            is_cleanup: true,
            to_created: false,
        })
    }

    async fn run(
        &mut self,
        ctx: &mut Context,
        progress: Progress,
    ) -> Result<OpResult, Box<dyn Error>> {
        if self.skipped.normal.get()
            || (self.is_cleanup && (self.skipped.cleanup.get() || ctx.policy.keeps(&self.from)))
        {
            return Ok(OpResult::skip());
        }

        self.run_inner(ctx, progress).await
    }

    async fn run_inner(
        &mut self,
        ctx: &mut Context,
        progress: Progress,
    ) -> Result<OpResult, Box<dyn Error>> {
        match self.kind {
            OpKind::Copy => return self.run_inner_copy(ctx, progress).await,
            // A destination that is already another name of the source, in another folder, is
            // what an earlier try brought there before its source could not be removed, or a link
            // the user made: either way it holds the source, so only the removal is left.
            OpKind::Move { .. } if other_link_of(&self.from, &self.to) => {}
            OpKind::Move { cross_device_copy } => {
                // Remove `to` if overwriting and it is an existing file or symlink
                if is_conflict(&self.to) {
                    match ctx.replace(self).await? {
                        ControlFlow::Continue(to) => {
                            self.to = to;
                        }
                        ControlFlow::Break(flow) => return Ok(flow),
                    }
                }
                // This is atomic and ensures `to` is not created by any other process
                match compio::fs::hard_link(&self.from, &self.to).await {
                    Ok(()) => {}
                    Err(err) => {
                        if link_unavailable(&err) {
                            // A drag keeps the source that it copies onto another device; one
                            // that copies on its own device, which makes no hard links, moves.
                            if cross_device_copy && err.raw_os_error() == Some(EXDEV) {
                                self.skipped.cleanup.set(true);
                            }

                            // Try standard copy if a hard link cannot be made here
                            return self.run_inner_copy(ctx, progress).await;
                        }
                        return Err(err).context("failed to link")?;
                    }
                }
            }
            OpKind::Mkdir => {
                // A folder made through a symlink would fill whatever the link points at, so
                // a symlink here is a name to replace, as it is for a file.
                if self.to.is_symlink() {
                    match ctx.replace(self).await? {
                        ControlFlow::Continue(to) => {
                            self.to = to;
                        }
                        ControlFlow::Break(flow) => return Ok(flow),
                    }
                }
                compio::fs::create_dir_all(&self.to)
                    .await
                    .context("failed to create folder")?;
            }
            OpKind::Remove => {
                compio::fs::remove_file(&self.from)
                    .await
                    .context("failed to remove")?;
            }
            OpKind::Rmdir => {
                compio::fs::remove_dir(&self.from)
                    .await
                    .context("failed to remove folder")?;
            }
            OpKind::Symlink { ref target } => {
                // Remove `to` if overwriting and it is an existing file or symlink
                if is_conflict(&self.to) {
                    match ctx.replace(self).await? {
                        ControlFlow::Continue(to) => {
                            self.to = to;
                        }
                        ControlFlow::Break(flow) => return Ok(flow),
                    }
                }
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(target, &self.to)
                        .context("failed to create symbolic link")?;
                }
                #[cfg(windows)]
                {
                    if target.is_dir() {
                        std::os::windows::fs::symlink_dir(target, &self.to)
                            .context("failed to create symbolic link")?;
                    } else {
                        std::os::windows::fs::symlink_file(target, &self.to)
                            .context("failed to create symbolic link")?;
                    }
                }
            }
        }
        Ok(OpResult::continue_with(None))
    }

    async fn run_inner_copy(
        &mut self,
        ctx: &mut Context,
        progress: Progress,
    ) -> Result<OpResult, Box<dyn Error>> {
        crate::operation::actively_writing_add(self.to.clone());
        self.to_created = false;
        let result = self.copy(ctx, progress).await;

        if result.is_err() && self.to_created {
            _ = compio::fs::remove_file(&self.to).await;
        }

        crate::operation::actively_writing_remove(&self.to);
        result
    }

    async fn copy(
        &mut self,
        ctx: &mut Context,
        mut progress: Progress,
    ) -> Result<OpResult, Box<dyn Error>> {
        // Remove `to` if overwriting and it is an existing file or symlink
        if is_conflict(&self.to) {
            match ctx.replace(self).await? {
                ControlFlow::Continue(to) => {
                    self.to = to;
                }
                ControlFlow::Break(flow) => return Ok(flow),
            }
        }

        let (from_file_open_result, metadata, to_file_open_result) = cosmic::iced::futures::join!(
            async {
                compio::fs::OpenOptions::new()
                    .read(true)
                    .open(&self.from)
                    .await
                    .with_context(|| format!("failed to open {} for reading", self.from.display(),))
            },
            async { compio::fs::metadata(&self.from).await.ok() },
            // This is atomic and ensures `to` is not created by any other process
            async {
                compio::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&self.to)
                    .await
            }
        );

        if to_file_open_result.is_ok() {
            self.to_created = true;
        }
        let from_file = from_file_open_result?;

        let mut to_file = match to_file_open_result {
            Ok(file) => file,
            // gio replaces `to`, so it is a fallback only where nothing stands there: a `to` that
            // is neither a file nor a symlink, or that appeared after the conflict check, is not
            // this copy's to replace.
            #[cfg(feature = "gvfs")]
            Err(why) if why.kind() != std::io::ErrorKind::AlreadyExists => {
                _ = from_file.close().await;
                self.to_created = true;
                return self
                    .gio_file_copy(ctx, progress)
                    .await
                    .map(|()| OpResult::continue_with(None))
                    .map_err(Into::into);
            }
            Err(why) => {
                _ = from_file.close().await;
                return Err(why)
                    .with_context(|| format!("failed to open {} for writing", self.to.display()))
                    .map_err(Into::into);
            }
        };
        progress.total_bytes = metadata.as_ref().map(|m| m.len());
        (ctx.on_progress)(self, &progress);

        if let Some(metadata) = metadata.as_ref()
            && let Err(why) = to_file.set_permissions(metadata.permissions()).await
        {
            // This error is not propagated upwards as some filesystems do not support setting permissions
            if !matches!(why.kind(), std::io::ErrorKind::Unsupported) {
                tracing::warn!(?why, "failed to set permissions for {}", self.to.display(),);
            }
        }

        // Prevent spamming the progress callbacks.
        let mut last_progress_update = Instant::now();
        // io_uring/IOCP requires transferring ownership of the buffer to the kernel.
        let mut buf_in = std::mem::take(&mut ctx.buf);
        // Track where the current read/write position is at.
        let mut pos = 0;

        loop {
            let BufResult(result, buf_out) = from_file.read_at(buf_in, pos).await;

            let count = match result {
                Ok(0) => {
                    buf_in = buf_out;
                    break;
                }
                Ok(count) => count,
                Err(why) => {
                    ctx.buf = buf_out;
                    _ = futures::future::join(from_file.close(), to_file.close()).await;

                    #[cfg(feature = "gvfs")]
                    if is_gvfs_fuse_path(&self.from) {
                        tracing::warn!(
                            ?why,
                            "read failed on gvfs FUSE path {}, falling back to gio copy",
                            self.from.display()
                        );
                        return self
                            .gio_file_copy(ctx, progress)
                            .await
                            .map(|()| OpResult::continue_with(None))
                            .map_err(Into::into);
                    }

                    tracing::error!("failed to read: {:?}", why);
                    return Err(why).context("failed to read")?;
                }
            };

            let BufResult(result, buf_out_slice) =
                to_file.write_all_at(buf_out.slice(..count), pos).await;
            let buf_out = buf_out_slice.into_inner();

            if let Err(why) = result {
                #[cfg(feature = "gvfs")]
                if let std::io::ErrorKind::Unsupported = why.kind() {
                    ctx.buf = buf_out;
                    _ = futures::future::join(from_file.close(), to_file.close()).await;
                    // XXX: Needs updating for flushing data to disk.
                    return self
                        .gio_file_copy(ctx, progress)
                        .await
                        .map(|_| OpResult::continue_with(None))
                        .map_err(Into::into);
                }

                tracing::error!("failed to write: {:?}", why);
                ctx.buf = buf_out;
                _ = futures::future::join(from_file.close(), to_file.close()).await;
                return Err(why).context("failed to write")?;
            }

            progress.current_bytes += count as u64;
            pos += count as u64;

            // Avoid spamming progress messages too early.
            let current = Instant::now();
            if current.duration_since(last_progress_update) >= ctx.progress_interval {
                last_progress_update = current;
                (ctx.on_progress)(self, &progress);

                // Also check if the progress was cancelled.
                if let Err(state) = ctx.controller.check().await {
                    ctx.buf = buf_out;
                    tracing::warn!(
                        "operation to copy from {:?} to {:?} cancelled",
                        self.from,
                        self.to
                    );
                    _ = futures::future::join(from_file.close(), to_file.close()).await;
                    return Err(OperationError::from_state(state, &ctx.controller).into());
                }
            }

            buf_in = buf_out;
        }

        ctx.buf = buf_in;

        if let Some(metadata) = metadata.as_ref() {
            let mut times = fs::FileTimes::new();
            if let Ok(time) = metadata.modified() {
                times = times.set_modified(time);
            }
            if let Ok(time) = metadata.accessed() {
                times = times.set_accessed(time);
            }
            //TODO: upstream set_times implementation to compio?
            let op = AsyncifyFd::new(to_file.to_shared_fd(), move |file: &std::fs::File| {
                BufResult(file.set_times(times).map(|_| 0), ())
            });
            match compio::runtime::submit(op).await.0.map(|_| ()) {
                Ok(()) => {
                    tracing::info!("set times for {} to {:?}", self.to.display(), times);
                }
                Err(why) => {
                    if !matches!(why.kind(), std::io::ErrorKind::Unsupported) {
                        tracing::error!(?why, "failed to set times for {}", self.to.display());
                    }
                }
            }
        }

        Ok(OpResult::continue_with(Some(to_file)))
    }

    /// Fallback mechanism in the event that unsupported I/O error errors occur.
    /// Fixes unsupported errors when copying large files over MTP.
    /// TODO: Find what Gio.File does to work around this.
    #[cfg(feature = "gvfs")]
    async fn gio_file_copy(
        &self,
        ctx: &mut Context,
        mut progress: Progress,
    ) -> Result<(), GioCopyError> {
        // gio carries the transfer out in its own worker, which cannot be held, so a pause
        // is refused while it runs and one that arrived first is waited out before it starts.
        let _unpausable = Unpausable::new(&ctx.controller);
        ctx.controller.check().await.map_err(|state| {
            GioCopyError::Controller(OperationError::from_state(state, &ctx.controller))
        })?;

        _ = compio::fs::remove_file(&self.to).await;

        let from = gio::File::for_path(&self.from);
        let to = gio::File::for_path(&self.to);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (pause_tx, pause_rx) = tokio::sync::watch::channel(false);

        let task = compio::runtime::spawn_blocking(move || {
            run_on_new_glib_loop(async move {
                // Create a future for copying the file with `gio::File`. This also creates a progress stream.
                let (gio_copy_fut, mut progress_stream) = from.copy_future(
                    &to,
                    gio::FileCopyFlags::OVERWRITE | gio::FileCopyFlags::ALL_METADATA,
                    glib::Priority::LOW,
                );

                let copy_fut = gio_copy_fut.map(|result| result.map_err(GioCopyError::GLib));

                let progress_fut = async {
                    while let Some((current_bytes, _)) = progress_stream.next().await {
                        _ = progress_tx.send(current_bytes);
                    }

                    drop(progress_tx);
                    futures::future::pending::<()>().await;
                };

                if let Some(result) = run_pausable(copy_fut, progress_fut, pause_rx).await {
                    _ = tx.send(result.map(|_| ()));
                }
            })
        });

        let mut last_progress_update = Instant::now();
        let mut task = task.fuse();
        let mut rx = rx.fuse();

        loop {
            let until_paused = std::pin::pin!(ctx.controller.until_paused());
            futures::select! {
                value = progress_rx.recv().fuse() => {
                    if let Some(current_bytes) = value {
                        progress.current_bytes = current_bytes as u64;
                        let current = Instant::now();
                        if current.duration_since(last_progress_update) >= ctx.progress_interval {
                            last_progress_update = current;
                            (ctx.on_progress)(self, &progress);
                            // Also check if the progress was cancelled.
                            if let Err(state) = ctx.controller.check().await {
                                tracing::warn!(
                                    "operation to copy from {:?} to {:?} cancelled",
                                    self.from,
                                    self.to
                                );
                                return Err::<(), GioCopyError>(GioCopyError::Controller(
                                    OperationError::from_state(state, &ctx.controller),
                                ));
                            }
                        }
                    }
                }

                result = rx => return copy_outcome(result),

                _ = task => (),

                _ = until_paused.fuse() => {
                    // Holds gio's result, not its transfer, while paused, for a pause that
                    // bypassed the pausable flag; a cancel or failure during the pause ends
                    // the copy.
                    _ = pause_tx.send(true);
                    let resumed = ctx.controller.check().await;
                    _ = pause_tx.send(false);
                    if let Err(state) = resumed {
                        return Err(GioCopyError::Controller(OperationError::from_state(
                            state,
                            &ctx.controller,
                        )));
                    }
                }
            }
        }
    }
}

/// Refuses pauses on a controller while it lives.
#[cfg(feature = "gvfs")]
struct Unpausable<'a>(&'a Controller);

#[cfg(feature = "gvfs")]
impl<'a> Unpausable<'a> {
    fn new(controller: &'a Controller) -> Self {
        controller.set_pausable(false);
        Self(controller)
    }
}

#[cfg(feature = "gvfs")]
impl Drop for Unpausable<'_> {
    fn drop(&mut self) {
        self.0.set_pausable(true);
    }
}

/// The end of a gio copy: what the glib thread sent, or an error when that thread ended without
/// sending anything, as it does when it panics.
#[cfg(feature = "gvfs")]
fn copy_outcome(
    received: Result<Result<(), GioCopyError>, tokio::sync::oneshot::error::RecvError>,
) -> Result<(), GioCopyError> {
    received.unwrap_or_else(|_| {
        Err(GioCopyError::GLib(glib::Error::new(
            gio::IOErrorEnum::Failed,
            "the copy thread ended without a result",
        )))
    })
}

/// Drives `copy` (and `progress` beside it) until the copy finishes, holding it off while `pause`
/// reads true. Returns `None` once the sending side of `pause` is gone, which ends the copy.
#[cfg(feature = "gvfs")]
async fn run_pausable<T>(
    copy: impl Future<Output = T>,
    progress: impl Future<Output = ()>,
    pause: tokio::sync::watch::Receiver<bool>,
) -> Option<T> {
    let mut copy = std::pin::pin!(copy.fuse());
    let mut progress = std::pin::pin!(progress.fuse());
    let mut until_paused_rx = pause.clone();
    let mut until_resumed_rx = pause;
    loop {
        // `wait_for` returns a read guard on the channel; it is dropped here, before the arm
        // waits for the resume, because the sender's `send` needs the write lock.
        let until_paused = std::pin::pin!(
            until_paused_rx
                .wait_for(|paused| *paused)
                .map(|seen| seen.is_ok())
        );
        futures::select! {
            () = &mut progress => {},

            result = &mut copy => return Some(result),

            open = until_paused.fuse() => {
                if !open || until_resumed_rx.wait_for(|paused| !*paused).await.is_err() {
                    return None;
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod destination_symlink_tests;

#[cfg(test)]
mod item_error_tests;

#[cfg(all(test, feature = "gvfs"))]
mod tests {
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::task::{Context, Poll};

    use cosmic::iced::futures::executor::block_on;
    use cosmic::iced::futures::future::pending;
    use cosmic::iced::futures::task::noop_waker;

    use std::cell::Cell;
    use std::fs;
    use std::path::Path;
    use std::rc::Rc;

    use test_log::test;

    use super::{
        Context as CopyContext, Controller, GioCopyError, Op, OpKind, Progress, Skip, copy_outcome,
        run_pausable,
    };

    // A failed hard link means the item is copied when no link can be made there (across
    // devices, or on a filesystem without hard links), and never for another failure.
    #[cfg(unix)]
    #[test]
    fn a_link_that_cannot_be_made_on_a_filesystem_falls_back_to_a_copy() {
        for code in [libc::EXDEV, libc::EPERM, libc::EOPNOTSUPP, libc::ENOSYS] {
            assert!(
                super::link_unavailable(&std::io::Error::from_raw_os_error(code)),
                "errno {code}"
            );
        }
        for code in [libc::EEXIST, libc::ENOENT, libc::EACCES, libc::ENOSPC] {
            assert!(
                !super::link_unavailable(&std::io::Error::from_raw_os_error(code)),
                "errno {code}"
            );
        }
        assert!(!super::link_unavailable(&std::io::Error::other("no code")));
    }

    // The thread running a gio copy's glib loop returns when the copy future panics.
    #[test]
    fn a_glib_loop_thread_returns_when_its_future_panics() {
        let runner = std::thread::spawn(|| {
            super::run_on_new_glib_loop(async {
                yield_once().await;
                panic!("the copy future panicked")
            })
        });

        runner
            .join()
            .expect("the panic stays in the future")
            .expect("the context is free for this thread");
    }

    /// The only op of a copy of `from` to `to`, with nothing skipped, and its progress.
    fn single_copy(from: &Path, to: &Path) -> (Op, Progress) {
        let op = Op {
            kind: OpKind::Copy,
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            skipped: Rc::new(Skip {
                normal: Cell::new(false),
                cleanup: Cell::new(false),
            }),
            is_cleanup: false,
            to_created: false,
        };
        let progress = Progress {
            current_ops: 0,
            total_ops: 1,
            current_bytes: 0,
            total_bytes: None,
        };
        (op, progress)
    }

    /// Lets the other tasks of the runtime run once.
    async fn yield_once() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }

    fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        let waker = noop_waker();
        future.poll(&mut Context::from_waker(&waker))
    }

    // Pausing holds the copy off and resuming lets it finish. The sender's resume runs on the
    // runtime thread; a pause that kept the channel's read guard across the wait would block
    // that send, and with it this test, for ever.
    #[test]
    fn a_paused_copy_finishes_after_a_resume() {
        let (pause_tx, pause_rx) = tokio::sync::watch::channel(false);
        let (copy_tx, copy_rx) = tokio::sync::oneshot::channel::<()>();
        let mut run = pin!(run_pausable(copy_rx, pending(), pause_rx));
        assert!(poll_once(run.as_mut()).is_pending());

        pause_tx.send(true).expect("the copy side is listening");
        assert!(poll_once(run.as_mut()).is_pending());
        copy_tx.send(()).expect("the copy future is alive");
        assert!(
            poll_once(run.as_mut()).is_pending(),
            "a paused copy must not finish"
        );

        pause_tx.send(false).expect("the copy side is listening");
        assert_eq!(poll_once(run.as_mut()), Poll::Ready(Some(Ok(()))));
    }

    // A cancelled paused copy resumes the channel and then drops it; the copy then ends
    // instead of spinning on the closed channel.
    #[test]
    fn a_cancelled_paused_copy_ends() {
        let (pause_tx, pause_rx) = tokio::sync::watch::channel(false);
        let mut run = pin!(run_pausable(pending::<()>(), pending(), pause_rx));
        pause_tx.send(true).expect("the copy side is listening");
        assert!(poll_once(run.as_mut()).is_pending());

        pause_tx.send(false).expect("the copy side is listening");
        drop(pause_tx);

        assert_eq!(poll_once(run.as_mut()), Poll::Ready(None));
    }

    // When the controlling side's future is dropped mid-pause, the copy ends instead of
    // spinning on the closed channel.
    #[test]
    fn a_copy_ends_when_its_controller_goes_away() {
        let (pause_tx, pause_rx) = tokio::sync::watch::channel(false);
        let mut run = pin!(run_pausable(pending::<()>(), pending(), pause_rx));
        pause_tx.send(true).expect("the copy side is listening");
        assert!(poll_once(run.as_mut()).is_pending());

        drop(pause_tx);

        assert_eq!(poll_once(run.as_mut()), Poll::Ready(None));
    }

    // A thread that ends without sending a result, as a panic does, fails that copy.
    #[test]
    fn a_glib_thread_that_sends_nothing_fails_the_copy() {
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), GioCopyError>>();
        drop(tx);

        let outcome = copy_outcome(block_on(rx));

        assert!(matches!(outcome, Err(GioCopyError::GLib(_))));
    }

    #[test]
    fn a_result_the_thread_sent_is_passed_on() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Ok(())).expect("the receiver is waiting");

        assert!(copy_outcome(block_on(rx)).is_ok());
    }

    // gio carries the transfer out where a pause cannot reach it, so a pause during it is refused
    // instead of shown while the transfer runs on.
    #[test(compio::test)]
    async fn a_pause_is_refused_while_gio_copies() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::write(&from, vec![7u8; 16 << 20])?;
        let controller = Controller::default();
        let mut ctx = CopyContext::new(controller.clone());
        let (op, progress) = single_copy(&from, &to);
        let copying = Cell::new(true);
        let refused = Cell::new(0);
        let accepted = Cell::new(false);

        let copy = async {
            let result = op.gio_file_copy(&mut ctx, progress).await;
            copying.set(false);
            result
        };
        let pauser = async {
            while copying.get() {
                // The join polls the copy first, and the copy refuses pauses until it returns,
                // so every attempt lands while it runs.
                controller.pause();
                if controller.is_paused() {
                    accepted.set(true);
                    controller.unpause();
                } else {
                    refused.set(refused.get() + 1);
                }
                yield_once().await;
            }
        };
        let (result, ()) = cosmic::iced::futures::future::join(copy, pauser).await;

        result.expect("the copy succeeds");
        assert!(refused.get() > 0, "no pause was tried during the copy");
        assert!(!accepted.get(), "a pause was accepted during the copy");
        assert!(controller.is_pausable(), "the copy left the pause refused");
        assert!(
            fs::read(&to)? == fs::read(&from)?,
            "the copy differs from its source"
        );
        Ok(())
    }

    // A pause made before a gio copy starts holds it before it touches the destination, so a
    // cancel made during that pause leaves the destination as it was.
    #[test(compio::test)]
    async fn a_pause_before_a_gio_copy_holds_it_before_it_starts() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::write(&from, b"new")?;
        fs::write(&to, b"kept")?;
        let controller = Controller::default();
        controller.pause();
        let mut ctx = CopyContext::new(controller.clone());
        let (op, progress) = single_copy(&from, &to);
        let mut copy = pin!(op.gio_file_copy(&mut ctx, progress));
        assert!(poll_once(copy.as_mut()).is_pending());
        // It refuses new pauses before it reads the state, so a pause that lands as it starts
        // is either refused or found by that read.
        assert!(
            !controller.is_pausable(),
            "the copy read the state before refusing pauses"
        );

        controller.cancel();

        assert!(matches!(copy.await, Err(GioCopyError::Controller(_))));
        assert_eq!(fs::read(&to)?, b"kept");
        Ok(())
    }
}
