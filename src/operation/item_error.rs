use std::collections::HashSet;
use std::error::Error;
use std::fmt::Write;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use rustc_hash::FxHashMap;

use super::recursive::GioCopyError;
use super::{Controller, ControllerState, Operation, OperationError};
use crate::trash::TrashItem;

/// The user's answer to an item an operation could not process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorResolution {
    Retry,
    /// Leaves the item where it is; `true` also leaves every later failing item of the
    /// operation without asking.
    Skip(bool),
    /// Deletes the item for good instead of moving it to the Trash; only a Delete offers it, and
    /// any other action takes it as Retry.
    DeletePermanently,
    Cancel,
}

/// What an operation was doing to the item it could not process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ItemAction {
    CopyMove,
    Delete,
    PermanentlyDelete,
    /// Deleting a trashed item for good; the item itself tells two trashed copies of one path apart.
    DeleteFromTrash(TrashItem),
    Restore(TrashItem),
    Extract,
    Compress,
}

impl ItemAction {
    /// Whether a failure of this action may be answered Delete permanently: only a delete to the
    /// Trash, the one action the Trash itself can fail.
    pub(crate) fn offers_delete_permanently(&self) -> bool {
        matches!(self, Self::Delete)
    }
}

/// An item an operation could not process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ItemFailure {
    pub action: ItemAction,
    /// The item's path, a trashed item's original path.
    pub path: PathBuf,
    /// Where a copy or move was taking it; the item's own path for every other action.
    pub to: PathBuf,
    /// The error with each of its causes.
    pub message: String,
    /// The item had reached its destination; only removing its source failed.
    pub removal: bool,
}

impl ItemFailure {
    pub fn new(path: &Path, to: &Path, message: String) -> Self {
        Self {
            action: ItemAction::CopyMove,
            path: path.to_path_buf(),
            to: to.to_path_buf(),
            message,
            removal: false,
        }
    }
}

/// What happens to an item after the user answered for its failure; a cancel ends the operation.
pub enum Answer {
    Retry,
    Skip,
    DeletePermanently,
}

/// How an attempt treats its item: as the operation does, or, after the user chose it for a
/// delete the Trash could not take, by deleting it for good.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptMode {
    Normal,
    Permanently,
}

pub trait OnError:
    for<'a> Fn(&'a ItemFailure) -> Pin<Box<dyn Future<Output = ErrorResolution> + 'a>> + 'static
{
}
impl<F> OnError for F where
    F: for<'a> Fn(&'a ItemFailure) -> Pin<Box<dyn Future<Output = ErrorResolution> + 'a>> + 'static
{
}

/// Asks what to do with `failure`, unless Skip with Apply to all was chosen before. A cancel or
/// pause made while the user was asked takes effect before the answer.
pub async fn answer_item_error(
    controller: &Controller,
    policy: &ErrorPolicy,
    on_error: &dyn OnError,
    failure: &ItemFailure,
) -> Result<Answer, OperationError> {
    let resolution = if policy.skips_all() {
        ErrorResolution::Skip(true)
    } else {
        on_error(failure).await
    };
    controller
        .check()
        .await
        .map_err(|s| OperationError::from_state(s, controller))?;
    match resolution {
        ErrorResolution::Retry => Ok(Answer::Retry),
        ErrorResolution::DeletePermanently => Ok(Answer::DeletePermanently),
        ErrorResolution::Skip(apply_to_all) => {
            if apply_to_all {
                policy.choose_skip_all();
            }
            Ok(Answer::Skip)
        }
        ErrorResolution::Cancel => Err(OperationError::from_state(
            ControllerState::Cancelled,
            controller,
        )),
    }
}

/// Runs `attempt` on the item at `path` until it succeeds, which returns `true`, or the user skips
/// it, which returns `false`. Delete permanently, which only a delete to the Trash takes, runs
/// the later attempts in `AttemptMode::Permanently` and asks about their failures as a permanent
/// delete. A cancel ends the operation: one made before an attempt, during a
/// failing one, or in the dialog. A pause holds the next attempt and the next question.
pub async fn run_item<F, Fut>(
    controller: &Controller,
    policy: &ErrorPolicy,
    on_error: &dyn OnError,
    action: &ItemAction,
    path: &Path,
    mut attempt: F,
) -> Result<bool, OperationError>
where
    F: FnMut(AttemptMode) -> Fut,
    Fut: Future<Output = Result<(), Box<dyn Error>>>,
{
    let mut action = action.clone();
    let mut mode = AttemptMode::Normal;
    loop {
        controller
            .check()
            .await
            .map_err(|s| OperationError::from_state(s, controller))?;
        let err = match attempt(mode).await {
            Ok(()) => return Ok(true),
            Err(err) => err,
        };
        let failure = ItemFailure {
            action: action.clone(),
            ..classify(err, path, path)?
        };
        controller
            .check()
            .await
            .map_err(|s| OperationError::from_state(s, controller))?;
        match answer_item_error(controller, policy, on_error, &failure).await? {
            Answer::Retry => {}
            // A failure of the permanent delete that follows is its own, and offers no more.
            Answer::DeletePermanently if action.offers_delete_permanently() => {
                action = ItemAction::PermanentlyDelete;
                mode = AttemptMode::Permanently;
            }
            Answer::DeletePermanently => {}
            Answer::Skip => {
                policy.skip(failure);
                return Ok(false);
            }
        }
    }
}

/// Tells a stop of the whole operation, which a cancel inside a copy raises and which is
/// returned as it is, from a failure of the item at `path`, which a copy or move was taking
/// to `to`.
pub fn classify(
    err: Box<dyn Error>,
    path: &Path,
    to: &Path,
) -> Result<ItemFailure, OperationError> {
    let err = match err.downcast::<OperationError>() {
        Ok(stop) => return Err(*stop),
        Err(err) => err,
    };
    let err: Box<dyn Error> = match err.downcast::<GioCopyError>() {
        Ok(gio) => match *gio {
            GioCopyError::Controller(stop) => return Err(stop),
            #[cfg(feature = "gvfs")]
            failed @ GioCopyError::GLib(_) => Box::new(failed),
        },
        Err(err) => err,
    };
    Ok(ItemFailure::new(path, to, error_chain(&*err)))
}

/// The error with each of its causes, leaving out a cause whose text the error already ends with,
/// as an error that shows its source in its own text does.
pub(crate) fn error_chain(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.ends_with(&cause_text) {
            let _ = write!(text, ": {cause_text}");
        }
        source = cause.source();
    }
    text
}

/// What an operation has decided about the items it left behind. A clone shares the decisions,
/// so that a step run on another thread asks and records as the operation's own loop does; the
/// lock is held for one call, never across an await.
#[derive(Clone, Debug, Default)]
pub struct ErrorPolicy {
    state: std::sync::Arc<std::sync::Mutex<PolicyState>>,
}

#[derive(Debug, Default)]
struct PolicyState {
    skip_all: bool,
    skipped: Vec<ItemFailure>,
    /// Skipped folders, whose contents are skipped without asking.
    skipped_trees: HashSet<PathBuf>,
    /// Every source left in place, and each folder above one, so a move's cleanup keeps them.
    kept: HashSet<PathBuf>,
}

impl PolicyState {
    fn keep_source(&mut self, source: &Path) {
        for path in source.ancestors() {
            // A kept path's folders are already kept.
            if !self.kept.insert(path.to_path_buf()) {
                break;
            }
        }
    }
}

impl ErrorPolicy {
    fn state(&self) -> std::sync::MutexGuard<'_, PolicyState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether Skip with Apply to all was chosen.
    pub fn skips_all(&self) -> bool {
        self.state().skip_all
    }

    pub fn choose_skip_all(&self) {
        self.state().skip_all = true;
    }

    /// Leaves the failed item in place and lists it.
    pub fn skip(&self, failure: ItemFailure) {
        let mut state = self.state();
        state.keep_source(&failure.path);
        state.skipped.push(failure);
    }

    /// Leaves the failed folder in place with everything under it, and lists the folder alone.
    pub fn skip_tree(&self, failure: ItemFailure) {
        self.state().skipped_trees.insert(failure.path.clone());
        self.skip(failure);
    }

    /// Leaves a folder in place with everything under it, without listing it: the user chose
    /// not to replace its destination.
    pub fn leave_tree(&self, path: &Path) {
        let mut state = self.state();
        state.skipped_trees.insert(path.to_path_buf());
        state.keep_source(path);
    }

    /// Whether `path` is a skipped folder or lies under one.
    pub fn in_skipped_tree(&self, path: &Path) -> bool {
        let state = self.state();
        !state.skipped_trees.is_empty()
            && path
                .ancestors()
                .any(|path| state.skipped_trees.contains(path))
    }

    /// Leaves `source` in place, and with it every folder that holds it.
    pub fn keep_source(&self, source: &Path) {
        self.state().keep_source(source);
    }

    /// Whether `path` is a source left in place or a folder holding one.
    pub fn keeps(&self, path: &Path) -> bool {
        self.state().kept.contains(path)
    }

    /// The items skipped after a failure, in the order they failed.
    pub fn into_skipped(self) -> Vec<ItemFailure> {
        std::mem::take(&mut self.state().skipped)
    }
}

/// The operations that run again the items `operation` skipped after `failures`; none for an
/// operation that does not retry its items.
pub fn retry_operations(operation: &Operation, failures: &[ItemFailure]) -> Vec<Operation> {
    match operation {
        Operation::Copy { .. } => by_destination_folder(failures)
            .into_iter()
            .map(|(to, paths)| Operation::Copy { paths, to })
            .collect(),
        // A drag-and-drop move may have copied onto another device and kept every source, so
        // only the skipped items go again. A source that holds an item whose removal alone failed
        // was moved on its destination's device, so it goes again whole, as a keyboard move's
        // does: what reached the destination is only removed, and so are the folders kept for it.
        Operation::Move {
            paths,
            to,
            cross_device_copy: true,
        } => {
            let whole: Vec<PathBuf> = paths
                .iter()
                .filter(|source| {
                    failures
                        .iter()
                        .any(|failure| failure.removal && failure.path.starts_with(source))
                })
                .cloned()
                .collect();
            let mut retries: Vec<Operation> =
                by_destination_folder(failures.iter().filter(|failure| {
                    !whole.iter().any(|source| failure.path.starts_with(source))
                }))
                .into_iter()
                .map(|(to, paths)| Operation::Move {
                    paths,
                    to,
                    cross_device_copy: true,
                })
                .collect();
            if !whole.is_empty() {
                retries.push(Operation::Move {
                    paths: whole,
                    to: to.clone(),
                    cross_device_copy: true,
                });
            }
            retries
        }
        // Everything else has already left these sources, so moving them again moves only what
        // was skipped, asks again about any file or folder the user chose not to replace, and
        // removes the folders that were kept for them.
        Operation::Move {
            paths,
            to,
            cross_device_copy: false,
        } => {
            let paths: Vec<PathBuf> = paths
                .iter()
                .filter(|source| holds_skipped_item(failures, source))
                .cloned()
                .collect();
            if paths.is_empty() {
                Vec::new()
            } else {
                vec![Operation::Move {
                    paths,
                    to: to.clone(),
                    cross_device_copy: false,
                }]
            }
        }
        // A delete retries every item it skipped as a delete to the Trash, also one whose permanent
        // delete failed: only the dialog's Delete permanently ever deletes for good.
        Operation::Delete { .. } => retry_paths(failures, |paths| Operation::Delete { paths }),
        Operation::PermanentlyDelete { .. } => {
            retry_paths(failures, |paths| Operation::PermanentlyDelete {
                paths: paths.into(),
            })
        }
        // Empty trash holds no items; what it skipped is deleted from the Trash again.
        Operation::DeleteTrash { .. } | Operation::EmptyTrash => {
            retry_trash_items(failures, |items| Operation::DeleteTrash { items })
        }
        Operation::Restore { .. } => {
            retry_trash_items(failures, |items| Operation::Restore { items })
        }
        // An archive that was skipped is extracted again; a skipped source of a compress is not
        // added to the archive that was made without it.
        Operation::Extract { to, password, .. } => {
            // An archive is listed once, however many of its entries were skipped.
            let mut paths: Vec<PathBuf> = Vec::new();
            for failure in failures {
                if !paths.contains(&failure.path) {
                    paths.push(failure.path.clone());
                }
            }
            if paths.is_empty() {
                Vec::new()
            } else {
                vec![Operation::Extract {
                    paths: paths.into(),
                    to: to.clone(),
                    password: password.clone(),
                }]
            }
        }
        _ => Vec::new(),
    }
}

/// One operation over the skipped paths, in the order they failed, or none.
fn retry_paths(
    failures: &[ItemFailure],
    operation: impl FnOnce(Vec<PathBuf>) -> Operation,
) -> Vec<Operation> {
    let paths: Vec<PathBuf> = failures
        .iter()
        .map(|failure| failure.path.clone())
        .collect();
    if paths.is_empty() {
        Vec::new()
    } else {
        vec![operation(paths)]
    }
}

/// One operation over the trashed items the failures carry, in the order they failed, or none.
fn retry_trash_items(
    failures: &[ItemFailure],
    operation: impl FnOnce(Vec<TrashItem>) -> Operation,
) -> Vec<Operation> {
    let items: Vec<TrashItem> = failures
        .iter()
        .filter_map(|failure| match &failure.action {
            ItemAction::DeleteFromTrash(item) | ItemAction::Restore(item) => Some(item.clone()),
            _ => None,
        })
        .collect();
    if items.is_empty() {
        Vec::new()
    } else {
        vec![operation(items)]
    }
}

/// The skipped items by the folder each was to land in, in the order the folders first come;
/// one operation per folder keeps the queue as short as the folders are few.
fn by_destination_folder<'a>(
    failures: impl IntoIterator<Item = &'a ItemFailure>,
) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut by_folder: FxHashMap<&Path, usize> = FxHashMap::default();
    for failure in failures {
        let Some(folder) = failure.to.parent() else {
            continue;
        };
        let i = *by_folder.entry(folder).or_insert_with(|| {
            groups.push((folder.to_path_buf(), Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push(failure.path.clone());
    }
    groups
}

/// Whether `source` is a skipped item or a folder holding one.
fn holds_skipped_item(failures: &[ItemFailure], source: &Path) -> bool {
    failures
        .iter()
        .any(|failure| failure.path.starts_with(source))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;
    use std::path::Path;

    use super::classify;
    use crate::operation::recursive::GioCopyError;
    use crate::operation::{Controller, ControllerState, OperationError};

    fn cancelled() -> OperationError {
        OperationError::from_state(ControllerState::Cancelled, &Controller::default())
    }

    // A cancel caught inside a copy, on the compio path or the gio path, ends the operation as
    // the cancel it is; any other error is a failure of the item, offered to the user with its
    // whole cause.
    #[test]
    fn cancelled_errors_pass_through_on_both_copy_paths() {
        let (from, to) = (Path::new("/from/a.txt"), Path::new("/to/a.txt"));

        let compio: Box<dyn Error> = cancelled().into();
        let stop = classify(compio, from, to).expect_err("a compio cancel passes through");
        assert_eq!(stop.to_string(), cancelled().to_string());

        let gio: Box<dyn Error> = GioCopyError::Controller(cancelled()).into();
        let stop = classify(gio, from, to).expect_err("a gio cancel passes through");
        assert_eq!(stop.to_string(), cancelled().to_string());

        let cause = io::Error::from(io::ErrorKind::NotFound);
        let failed: Box<dyn Error> = anyhow::Error::new(io::Error::from(io::ErrorKind::NotFound))
            .context("failed to open")
            .into();
        let failure = classify(failed, from, to).expect("an io error is an item failure");
        assert_eq!(failure.path, from);
        assert_eq!(failure.to, to);
        assert!(
            failure.message.starts_with("failed to open")
                && failure.message.ends_with(&cause.to_string()),
            "the item's failure lost its context or its cause: {}",
            failure.message
        );
    }
}

#[cfg(test)]
mod run_item_tests;
