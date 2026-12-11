use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::item_error::ItemFailure;

/// What a source item is, as the walk found it.
pub enum EntryKind {
    Dir,
    File,
    Symlink { target: PathBuf },
}

/// A source item and the path it goes to.
pub struct Entry {
    pub from: PathBuf,
    pub to: PathBuf,
    pub kind: EntryKind,
}

/// Walks one source root, and walks again any path under it that failed and is retried.
pub struct SourceWalk {
    from_root: PathBuf,
    to_root: PathBuf,
    /// The walk of the root, under the walks of the paths retried during it; the last one runs.
    walks: Vec<Walk>,
    /// Every entry already yielded: a retried walk yields only what the failed one did not.
    listed: HashSet<PathBuf>,
}

/// One walk, and the folder it reads at each depth.
struct Walk {
    entries: walkdir::IntoIter,
    /// `folders[d]` holds the entries at depth `d + 1`; a failure to read the next of them names
    /// no path, so it is that folder's.
    folders: Vec<PathBuf>,
}

impl Walk {
    fn new(root: &Path) -> Self {
        Self {
            entries: WalkDir::new(root).follow_root_links(false).into_iter(),
            folders: vec![root.to_path_buf()],
        }
    }

    /// Notes that the walk reads `folder`, found at `depth`, next.
    fn enter(&mut self, folder: &Path, depth: usize) {
        if depth > 0 {
            self.folders.truncate(depth);
            self.folders.push(folder.to_path_buf());
        }
    }

    /// The folder that holds the entries at `depth`.
    fn folder_at(&self, depth: usize) -> Option<&Path> {
        self.folders
            .get(depth.checked_sub(1)?)
            .map(PathBuf::as_path)
    }
}

impl SourceWalk {
    pub fn new(from_root: PathBuf, to_root: PathBuf) -> Self {
        let walk = Walk::new(&from_root);
        Self {
            from_root,
            to_root,
            walks: vec![walk],
            listed: HashSet::new(),
        }
    }

    /// Walks `failure`'s path again, before the rest of the walk.
    pub fn retry(&mut self, failure: &ItemFailure) {
        self.walks.push(Walk::new(&failure.path));
    }

    /// The entry `found`, or the failure to read it; `None` for an entry already yielded.
    fn entry(
        &mut self,
        found: walkdir::Result<walkdir::DirEntry>,
    ) -> Option<Result<Entry, ItemFailure>> {
        let found = match found {
            Ok(found) => found,
            Err(err) => {
                let path = match err.path() {
                    Some(path) => path.to_path_buf(),
                    None => self
                        .walks
                        .last()
                        .and_then(|walk| walk.folder_at(err.depth()))
                        .unwrap_or(self.from_root.as_path())
                        .to_path_buf(),
                };
                let message = match err.io_error() {
                    Some(io) => format!("failed to read: {io}"),
                    None => err.to_string(),
                };
                return Some(Err(self.failure(&path, message)));
            }
        };
        let file_type = found.file_type();
        if file_type.is_dir()
            && let Some(walk) = self.walks.last_mut()
        {
            walk.enter(found.path(), found.depth());
        }
        if self.listed.contains(found.path()) {
            return None;
        }
        let from = found.into_path();
        let kind = if file_type.is_dir() {
            EntryKind::Dir
        } else if file_type.is_file() {
            EntryKind::File
        } else if file_type.is_symlink() {
            match fs::read_link(&from) {
                Ok(target) => EntryKind::Symlink { target },
                Err(err) => {
                    return Some(Err(
                        self.failure(&from, format!("failed to read link: {err}"))
                    ));
                }
            }
        } else {
            return Some(Err(
                self.failure(&from, "not a file, folder or symbolic link".to_string())
            ));
        };
        let to = match self.to_path(&from) {
            Ok(to) => to,
            Err(message) => return Some(Err(self.failure(&from, message))),
        };
        self.listed.insert(from.clone());
        Some(Ok(Entry { from, to, kind }))
    }

    fn failure(&self, path: &Path, message: String) -> ItemFailure {
        let to = self.to_path(path).unwrap_or_else(|_| self.to_root.clone());
        ItemFailure::new(path, &to, message)
    }

    fn to_path(&self, from: &Path) -> Result<PathBuf, String> {
        if from == self.from_root {
            // A walk of a single file yields the root itself.
            return Ok(self.to_root.clone());
        }
        let relative = from.strip_prefix(&self.from_root).map_err(|err| {
            format!(
                "failed to remove prefix {} from {}: {}",
                self.from_root.display(),
                from.display(),
                err
            )
        })?;
        //TODO: ensure to is inside of to_parent?
        Ok(self.to_root.join(relative))
    }
}

impl Iterator for SourceWalk {
    type Item = Result<Entry, ItemFailure>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let found = self.walks.last_mut()?.entries.next();
            match found {
                Some(found) => {
                    if let Some(item) = self.entry(found) {
                        return Some(item);
                    }
                }
                None => {
                    self.walks.pop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::PathBuf;

    use super::SourceWalk;
    use crate::operation::item_error::ItemFailure;

    // A retried walk of a folder whose entries were partly listed yields only the entries not
    // listed yet, so no source item becomes two ops.
    #[test]
    fn a_retry_yields_only_what_was_not_listed() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir_all(src.join("sub"))?;
        fs::write(src.join("sub/a.txt"), b"a")?;
        fs::write(src.join("sub/b.txt"), b"b")?;
        let mut walk = SourceWalk::new(src.clone(), dst.clone());
        // The root, its folder and the first file in it, as a walk that then failed would have.
        let mut yielded: Vec<PathBuf> = (0..3)
            .map(|_| {
                walk.next()
                    .expect("an entry")
                    .expect("a readable entry")
                    .from
            })
            .collect();

        walk.retry(&ItemFailure::new(
            &src.join("sub"),
            &dst.join("sub"),
            String::new(),
        ));
        yielded.extend(walk.map(|entry| entry.expect("a readable entry").from));

        yielded.sort();
        assert_eq!(
            yielded,
            [
                src.clone(),
                src.join("sub"),
                src.join("sub/a.txt"),
                src.join("sub/b.txt")
            ]
        );
        Ok(())
    }

    // An error that names no path, as reading a folder's entries part-way gives, is blamed on
    // the folder that holds the entries at its depth: the folder entered last at the depth
    // above, whatever deeper folders the walk read before it.
    #[test]
    fn a_pathless_error_names_the_folder_being_read() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("a/x/deep"))?;
        fs::create_dir_all(src.join("a/y"))?;
        fs::create_dir_all(src.join("b"))?;
        let mut walk = SourceWalk::new(src.clone(), dir.path().join("dst"));
        let root = walk
            .next()
            .expect("the root")
            .expect("a readable root")
            .from;
        assert_eq!(root, src);

        let mut folders = 0;
        while let Some(entry) = walk.next() {
            let folder = entry.expect("a readable folder").from;
            let depth = folder
                .strip_prefix(&src)
                .expect("under the root")
                .components()
                .count();
            let reading = walk.walks.last().expect("the walk of the root");
            assert_eq!(reading.folder_at(depth + 1), Some(folder.as_path()));
            assert_eq!(reading.folder_at(depth), folder.parent());
            folders += 1;
        }
        assert_eq!(folders, 5, "the walk missed a folder");
        Ok(())
    }
}
