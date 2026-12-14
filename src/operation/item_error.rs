use std::collections::HashSet;
use std::error::Error;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use super::recursive::GioCopyError;
use super::{Operation, OperationError};

/// The user's answer to an item a copy or move could not process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorResolution {
    Retry,
    /// Leaves the item where it is; `true` also leaves every later failing item of the
    /// operation without asking.
    Skip(bool),
    Cancel,
}

/// An item a copy or move could not process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ItemFailure {
    pub path: PathBuf,
    pub to: PathBuf,
    /// The error with each of its causes.
    pub message: String,
    /// The item had reached its destination; only removing its source failed.
    pub removal: bool,
}

impl ItemFailure {
    pub fn new(path: &Path, to: &Path, message: String) -> Self {
        Self {
            path: path.to_path_buf(),
            to: to.to_path_buf(),
            message,
            removal: false,
        }
    }
}

/// Tells a stop of the whole operation, which a cancel inside a copy raises and which is
/// returned as it is, from a failure of the item copied from `path` to `to`.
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

fn error_chain(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let _ = write!(text, ": {cause}");
        source = cause.source();
    }
    text
}

/// What a copy or move has decided about the items it left behind.
#[derive(Debug, Default)]
pub struct ErrorPolicy {
    skip_all: bool,
    skipped: Vec<ItemFailure>,
    /// Skipped folders, whose contents are skipped without asking.
    skipped_trees: HashSet<PathBuf>,
    /// Every source left in place, and each folder above one, so a move's cleanup keeps them.
    kept: HashSet<PathBuf>,
}

impl ErrorPolicy {
    /// Whether Skip with Apply to all was chosen.
    pub fn skips_all(&self) -> bool {
        self.skip_all
    }

    pub fn choose_skip_all(&mut self) {
        self.skip_all = true;
    }

    /// Leaves the failed item in place and lists it.
    pub fn skip(&mut self, failure: ItemFailure) {
        self.keep_source(&failure.path);
        self.skipped.push(failure);
    }

    /// Leaves the failed folder in place with everything under it, and lists the folder alone.
    pub fn skip_tree(&mut self, failure: ItemFailure) {
        self.skipped_trees.insert(failure.path.clone());
        self.skip(failure);
    }

    /// Leaves a folder in place with everything under it, without listing it: the user chose
    /// not to replace its destination.
    pub fn leave_tree(&mut self, path: &Path) {
        self.skipped_trees.insert(path.to_path_buf());
        self.keep_source(path);
    }

    /// Whether `path` is a skipped folder or lies under one.
    pub fn in_skipped_tree(&self, path: &Path) -> bool {
        !self.skipped_trees.is_empty()
            && path
                .ancestors()
                .any(|path| self.skipped_trees.contains(path))
    }

    /// Leaves `source` in place, and with it every folder that holds it.
    pub fn keep_source(&mut self, source: &Path) {
        for path in source.ancestors() {
            // A kept path's folders are already kept.
            if !self.kept.insert(path.to_path_buf()) {
                break;
            }
        }
    }

    /// Whether `path` is a source left in place or a folder holding one.
    pub fn keeps(&self, path: &Path) -> bool {
        self.kept.contains(path)
    }

    /// The items skipped after a failure, in the order they failed.
    pub fn into_skipped(self) -> Vec<ItemFailure> {
        self.skipped
    }
}

/// The operations that copy or move again the items `operation` skipped after `failures`.
pub fn retry_operations(operation: &Operation, failures: &[ItemFailure]) -> Vec<Operation> {
    match operation {
        Operation::Copy { .. } => by_destination_folder(failures)
            .into_iter()
            .map(|(to, paths)| Operation::Copy { paths, to })
            .collect(),
        // A drag-and-drop move may have copied onto another device and kept every source, so
        // only the skipped items go again; one whose source alone failed to go was copied
        // already, and moving it again would only copy it again.
        Operation::Move {
            cross_device_copy: true,
            ..
        } => by_destination_folder(failures.iter().filter(|failure| !failure.removal))
            .into_iter()
            .map(|(to, paths)| Operation::Move {
                paths,
                to,
                cross_device_copy: true,
            })
            .collect(),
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
        _ => Vec::new(),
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
