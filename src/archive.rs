use crate::mime_icon::mime_for_path;
use crate::operation::{Controller, OpReader, OperationError, OperationErrorType, SYNC_BATCH};
use cosmic::iced::futures;
use jiff::Zoned;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use zip::result::ZipError;

pub const SUPPORTED_ARCHIVE_TYPES: &[&str] = &[
    "application/gzip",
    "application/x-compressed-tar",
    "application/x-tar",
    "application/zip",
    #[cfg(feature = "bzip2")]
    "application/x-bzip",
    #[cfg(feature = "bzip2")]
    "application/x-bzip-compressed-tar",
    #[cfg(feature = "bzip2")]
    "application/x-bzip2",
    #[cfg(feature = "bzip2")]
    "application/x-bzip2-compressed-tar",
    #[cfg(feature = "lzma-rust2")]
    "application/x-xz",
    #[cfg(feature = "lzma-rust2")]
    "application/x-xz-compressed-tar",
];

pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    ".tar.bz2",
    ".tar.gz",
    ".tar.lzma",
    ".tar.xz",
    ".tgz",
    ".tar",
    ".zip",
];

/// An entry of an archive that could not be extracted.
pub struct EntryFailure {
    /// The entry's path inside the archive.
    pub entry: String,
    /// The error with its causes.
    pub message: String,
}

/// What to do with an entry that could not be extracted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryAnswer {
    Retry,
    Skip,
}

/// Asks what to do with a failing entry; a cancel, or any other stop of the whole operation, is
/// the error.
pub type OnEntryError<'a> = &'a mut dyn FnMut(&EntryFailure) -> Result<EntryAnswer, OperationError>;

/// Extracts the archive `path` into `new_dir`. An entry that fails is asked about through
/// `on_entry_error` and, when skipped, is left out with no partial file; the rest is extracted.
/// A failure of the archive itself, a missing password or a cancel ends the extract.
pub fn extract(
    path: &Path,
    new_dir: &Path,
    password: &Option<String>,
    controller: &Controller,
    on_entry_error: OnEntryError,
) -> Result<(), OperationError> {
    let mime = mime_for_path(path, None, false);
    let password = password.as_deref();
    let mut tar = |open: &dyn Fn() -> io::Result<Box<dyn Read>>| {
        unpack_tar(open, new_dir, controller, on_entry_error)
    };
    match mime.essence_str() {
        "application/gzip" | "application/x-compressed-tar" => tar(&|| {
            let reader = OpReader::new(path, controller.clone())?;
            Ok(Box::new(flate2::read::GzDecoder::new(io::BufReader::new(
                reader,
            ))))
        }),
        "application/x-tar" => tar(&|| {
            let reader = OpReader::new(path, controller.clone())?;
            Ok(Box::new(io::BufReader::new(reader)))
        }),
        "application/zip" => {
            let file = fs::File::open(path)
                .map(io::BufReader::new)
                .map_err(|e| OperationError::from_msg(e.to_string()))?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|e| OperationError::from_msg(e.to_string()))?;
            zip_extract(
                &mut archive,
                new_dir,
                password,
                controller.clone(),
                on_entry_error,
            )
            .map_err(|e| match e {
                ZipExtractError::Zip(ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED))
                | ZipExtractError::Zip(ZipError::InvalidPassword) => OperationError::from_kind(
                    OperationErrorType::PasswordRequired {
                        archive: path.to_path_buf(),
                        skipped: Vec::new(),
                    },
                    controller,
                ),
                ZipExtractError::Stop(stop) => stop,
                ZipExtractError::Zip(e) => OperationError::from_msg(e.to_string()),
            })
        }
        #[cfg(feature = "bzip2")]
        "application/x-bzip"
        | "application/x-bzip-compressed-tar"
        | "application/x-bzip2"
        | "application/x-bzip2-compressed-tar" => tar(&|| {
            let reader = OpReader::new(path, controller.clone())?;
            Ok(Box::new(bzip2::read::BzDecoder::new(io::BufReader::new(
                reader,
            ))))
        }),
        #[cfg(feature = "lzma-rust2")]
        "application/x-xz" | "application/x-xz-compressed-tar" => tar(&|| {
            let reader = OpReader::new(path, controller.clone())?;
            Ok(Box::new(lzma_rust2::XzReader::new(
                io::BufReader::new(reader),
                true,
            )))
        }),
        _ => Err(OperationError::from_msg(format!(
            "unsupported mime type {mime:?}"
        ))),
    }
}

/// A reader that notes that a read failed or the stream ended, so that an entry that failed
/// because the archive is cut or corrupt can be told from one that failed on its own.
struct Tracked<R> {
    inner: R,
    broken: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl<R: Read> Read for Tracked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        if !matches!(result, Ok(count) if count > 0 || buf.is_empty()) {
            self.broken
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        result
    }
}

/// The error of an entry, as its failure with every cause.
fn entry_failure(entry: &str, err: &dyn std::error::Error) -> EntryFailure {
    EntryFailure {
        entry: entry.to_string(),
        message: crate::operation::item_error::error_chain(err),
    }
}

/// Asks what to do with a failing entry, unless the operation was stopped meanwhile.
fn ask_entry(
    controller: &Controller,
    on_entry_error: OnEntryError,
    failure: &EntryFailure,
) -> Result<EntryAnswer, OperationError> {
    futures::executor::block_on(controller.check())
        .map_err(|state| OperationError::from_state(state, controller))?;
    on_entry_error(failure)
}

/// The path that `entry` is unpacked to under `dst`: its normal components only, as tar builds it.
fn entry_destination(dst: &Path, entry: &Path) -> PathBuf {
    entry
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name),
            _ => None,
        })
        .fold(dst.to_path_buf(), |path, name| path.join(name))
}

/// What a path was before an entry was unpacked to it, so that a failed entry removes only what
/// it made.
fn path_identity(path: &Path) -> Option<(u64, u64)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Some((0, 0))
    }
}

/// Removes the file or link that a failed entry left at `path`, never a folder, never what stood
/// there before the entry, and never anything outside `root`, where a link among the entries can
/// lead `path`.
fn remove_partial_entry(root: &Path, path: &Path, before: Option<(u64, u64)>) {
    let inside = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(root.canonicalize().ok())
        .is_some_and(|(parent, root)| parent.starts_with(root));
    if inside
        && path_identity(path) != before
        && fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_dir())
    {
        let _ = fs::remove_file(path);
    }
}

/// Unpacks a tar stream as `tar::Archive::unpack` does (directory entries last, in reverse path
/// order, so that their permissions never block their children), asking about each entry that
/// fails. `open` gives the archive's stream anew for each retry of an entry.
fn unpack_tar(
    open: &dyn Fn() -> io::Result<Box<dyn Read>>,
    new_dir: &Path,
    controller: &Controller,
    on_entry_error: OnEntryError,
) -> Result<(), OperationError> {
    let fail = |e: io::Error| OperationError::from_msg(e.to_string());
    let broken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tracked = |reader: Box<dyn Read>| Tracked {
        inner: reader,
        broken: broken.clone(),
    };
    let mut archive = tar::Archive::new(tracked(open().map_err(fail)?));
    if new_dir.symlink_metadata().is_err() {
        fs::create_dir_all(new_dir).map_err(fail)?;
    }
    let dst = new_dir.canonicalize().unwrap_or(new_dir.to_path_buf());
    let mut directories = Vec::new();
    for (index, entry) in archive.entries().map_err(fail)?.enumerate() {
        let mut entry = entry.map_err(fail)?;
        if entry.header().entry_type() == tar::EntryType::Directory {
            directories.push((index, entry));
            continue;
        }
        let name = entry.path().map_err(fail)?.into_owned();
        let before = path_identity(&entry_destination(&dst, &name));
        broken.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut result = entry.unpack_in(&dst).map(drop);
        while let Err(err) = result {
            if broken.load(std::sync::atomic::Ordering::Relaxed) || controller.is_cancelled() {
                return Err(fail(err));
            }
            let failure = entry_failure(&name.to_string_lossy(), &err);
            match ask_entry(controller, on_entry_error, &failure)? {
                EntryAnswer::Skip => {
                    remove_partial_entry(&dst, &entry_destination(&dst, &name), before);
                    result = Ok(());
                }
                EntryAnswer::Retry => {
                    result = unpack_entry_again(open, &tracked, index, &name, &dst, &broken);
                }
            }
        }
    }
    // Apply the directories, deepest first.
    directories.sort_by(|a, b| b.1.path_bytes().cmp(&a.1.path_bytes()));
    for (_, mut dir) in directories {
        let name = dir.path().map_err(fail)?.into_owned();
        loop {
            match dir.unpack_in(&dst) {
                Ok(_) => break,
                Err(err) => {
                    if controller.is_cancelled() {
                        return Err(fail(err));
                    }
                    let failure = entry_failure(&name.to_string_lossy(), &err);
                    if ask_entry(controller, on_entry_error, &failure)? == EntryAnswer::Skip {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Unpacks the entry `index` of the archive again, from a stream opened anew.
fn unpack_entry_again(
    open: &dyn Fn() -> io::Result<Box<dyn Read>>,
    tracked: &dyn Fn(Box<dyn Read>) -> Tracked<Box<dyn Read>>,
    index: usize,
    name: &Path,
    dst: &Path,
    broken: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    let mut archive = tar::Archive::new(tracked(open()?));
    broken.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut entry = archive.entries()?.nth(index).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the entry is no longer in the archive",
        )
    })??;
    if entry.path()? != name {
        return Err(io::Error::other(
            "the archive changed while it was extracted",
        ));
    }
    entry.unpack_in(dst).map(drop)
}

/// How a zip extract ended other than well: an error of the zip, or a stop of the operation.
enum ZipExtractError {
    Zip(ZipError),
    Stop(OperationError),
}

impl From<ZipError> for ZipExtractError {
    fn from(err: ZipError) -> Self {
        Self::Zip(err)
    }
}

impl From<io::Error> for ZipExtractError {
    fn from(err: io::Error) -> Self {
        Self::Zip(err.into())
    }
}

/// What an entry that was extracted asks the end of the extract to do for it.
#[derive(Default)]
struct ZipDeferred {
    /// Folders and links, whose times are set last.
    last_modified: Vec<(PathBuf, zip::DateTime)>,
    #[cfg(unix)]
    unix_mode: Vec<(PathBuf, u32)>,
    /// A file that is written, to be synced in a batch.
    file: Option<fs::File>,
}

fn make_writable_dir_all<T: AsRef<Path>>(
    outpath: T,
    target_dirs: &mut HashSet<PathBuf>,
) -> Result<(), ZipError> {
    let path = outpath.as_ref();
    if !path.exists() {
        fs::create_dir_all(path)?;
    }
    if !target_dirs.contains(path) {
        target_dirs.insert(path.to_path_buf());
    }

    #[cfg(unix)]
    {
        // Dirs must be writable until all normal files are extracted
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(0o700 | fs::metadata(path)?.permissions().mode()),
        )?;
    }
    Ok(())
}

/// Fails when the entry `relative` in `directory`, or a folder above it, is a link, which can lead
/// its path outside `directory`.
fn refuse_through_link(directory: &Path, relative: &Path) -> Result<(), ZipError> {
    let mut path = directory.to_path_buf();
    for component in relative.components() {
        path.push(component);
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(ZipError::InvalidArchive(
                format!("{} goes through a link", relative.display()).into(),
            ));
        }
    }
    Ok(())
}

/// Extracts the entry `i` of `archive` into `directory`. The entry's records for the end of the extract
/// are returned only when it succeeds. `outpath_out` names the file the entry writes once it has
/// created it, so that a skipped entry removes only a file it wrote.
fn zip_entry<R: io::Read + io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    i: usize,
    directory: &Path,
    password: Option<&str>,
    controller: &Controller,
    buffer: &mut [u8],
    target_dirs: &mut HashSet<PathBuf>,
    outpath_out: &mut Option<PathBuf>,
) -> Result<ZipDeferred, ZipExtractError> {
    use std::ffi::OsString;

    let total_files = archive.len();
    let mut deferred = ZipDeferred::default();
    let stop = |state| ZipExtractError::Stop(OperationError::from_state(state, controller));

    futures::executor::block_on(controller.check()).map_err(stop)?;
    controller.set_progress(i as f32 / total_files as f32);

    let mut file = match password {
        None => archive.by_index(i),
        Some(pwd) => archive.by_index_decrypt(i, pwd.as_bytes()),
    }?;

    let filepath = file
        .enclosed_name()
        .ok_or(ZipError::InvalidArchive("Invalid file path".into()))?;

    let outpath = directory.join(&filepath);
    // A link among the entries can lead an entry out of the folder, so none is written through one;
    // a link entry whose name is already a link fails here, as making the link would.
    refuse_through_link(directory, &filepath)?;

    if file.is_dir() {
        make_writable_dir_all(&outpath, target_dirs)?;
        if let Some(last_modified) = file.last_modified() {
            deferred
                .last_modified
                .push((outpath.clone(), last_modified));
        }
        #[cfg(unix)]
        if let Some(mode) = file.unix_mode() {
            deferred.unix_mode.push((outpath, mode));
        }
        return Ok(deferred);
    }

    if let Some(parent) = outpath.parent() {
        make_writable_dir_all(parent, target_dirs)?;
    }

    if file.is_symlink() && (cfg!(unix) || cfg!(windows)) {
        let last_modified = file.last_modified();
        let mut target = Vec::with_capacity(file.size() as usize);
        file.read_to_end(&mut target)?;
        // File no longer needed, drop to allow reading target on windows
        drop(file);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let target = OsString::from_vec(target);
            std::os::unix::fs::symlink(&target, outpath.as_path())?;
        }
        #[cfg(windows)]
        {
            let Ok(target) = String::from_utf8(target) else {
                return Err(
                    ZipError::InvalidArchive("Invalid UTF-8 as symlink target".into()).into(),
                );
            };
            let target_is_dir_from_archive = match password {
                None => archive.by_name(&target),
                Some(pwd) => archive.by_name_decrypt(&target, pwd.as_bytes()),
            }
            .map_or(false, |x| x.is_dir());
            let target_path = directory.join(OsString::from(target.to_string()));
            let target_is_dir = if target_is_dir_from_archive {
                true
            } else if let Ok(meta) = std::fs::metadata(&target_path) {
                meta.is_dir()
            } else {
                false
            };
            if target_is_dir {
                std::os::windows::fs::symlink_dir(target_path, outpath.as_path())?;
            } else {
                std::os::windows::fs::symlink_file(target_path, outpath.as_path())?;
            }
        }

        if let Some(last_modified) = last_modified {
            deferred.last_modified.push((outpath, last_modified));
        }
        return Ok(deferred);
    }

    let total = file.size();
    let mut outfile = fs::File::create(&outpath)?;
    *outpath_out = Some(outpath);
    let mut current = 0;
    loop {
        futures::executor::block_on(controller.check()).map_err(stop)?;

        let count = file.read(buffer)?;
        if count == 0 {
            break;
        }
        outfile.write_all(&buffer[..count])?;
        current += count as u64;

        if current < total {
            let file_progress = current as f32 / total as f32;
            let total_progress = (i as f32 + file_progress) / total_files as f32;
            controller.set_progress(total_progress);
        }
    }

    #[cfg(unix)]
    if let Some(mode) = file.unix_mode() {
        use std::os::unix::fs::PermissionsExt;
        outfile.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    if let Some(modified) = file.last_modified().and_then(zip_date_time_to_system_time) {
        outfile.set_modified(modified)?;
    }
    deferred.file = Some(outfile);
    Ok(deferred)
}

/// Whether a failing zip entry ends the extract instead of being asked about: a missing or wrong
/// password, or a cancel. The question waits out a pause.
fn zip_error_ends_extract(err: &ZipError, controller: &Controller) -> bool {
    matches!(
        err,
        ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED) | ZipError::InvalidPassword
    ) || controller.is_cancelled()
}

// From https://docs.rs/zip/latest/zip/read/struct.ZipArchive.html#method.extract, with cancellation and progress added
fn zip_extract<R: io::Read + io::Seek, P: AsRef<Path>>(
    archive: &mut zip::ZipArchive<R>,
    directory: P,
    password: Option<&str>,
    controller: Controller,
    on_entry_error: OnEntryError,
) -> Result<(), ZipExtractError> {
    let directory = directory.as_ref();
    let mut buffer = vec![0; 4 * 1024 * 1024];
    let total_files = archive.len();
    let mut dirty_fds = Vec::with_capacity(SYNC_BATCH);
    let mut target_dirs = HashSet::new();
    #[cfg(unix)]
    let mut files_by_unix_mode = Vec::with_capacity(total_files);
    let mut files_by_last_modified = Vec::with_capacity(total_files);

    for i in 0..total_files {
        let deferred = loop {
            let mut outpath = None;
            let result = zip_entry(
                archive,
                i,
                directory,
                password,
                &controller,
                &mut buffer,
                &mut target_dirs,
                &mut outpath,
            );
            let err = match result {
                Ok(deferred) => break deferred,
                Err(err) => err,
            };
            // A stop, a missing password and a cancel end the extract.
            let ZipExtractError::Zip(zip_err) = err else {
                return Err(err);
            };
            if zip_error_ends_extract(&zip_err, &controller) {
                return Err(ZipExtractError::Zip(zip_err));
            }
            let name = archive
                .name_for_index(i)
                .and_then(Result::ok)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_else(|| format!("entry {i}"));
            let failure = entry_failure(&name, &zip_err);
            match ask_entry(&controller, on_entry_error, &failure).map_err(ZipExtractError::Stop)? {
                EntryAnswer::Retry => {}
                EntryAnswer::Skip => {
                    if let Some(outpath) = outpath {
                        remove_partial_entry(directory, &outpath, None);
                    }
                    break ZipDeferred::default();
                }
            }
        };
        files_by_last_modified.extend(deferred.last_modified);
        #[cfg(unix)]
        files_by_unix_mode.extend(deferred.unix_mode);
        if let Some(outfile) = deferred.file {
            dirty_fds.push(outfile);
            if dirty_fds.len() >= SYNC_BATCH {
                for fd in dirty_fds.drain(..) {
                    fd.sync_all()?;
                }
            }
        }
    }
    #[cfg(unix)]
    {
        use std::cmp::Reverse;
        use std::os::unix::fs::PermissionsExt;

        if files_by_unix_mode.len() > 1 {
            // Ensure we update children's permissions before making a parent unwritable
            files_by_unix_mode.sort_by_key(|(path, _)| Reverse(path.components().count()));
        }
        for (path, mode) in files_by_unix_mode {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
    }

    for (path, last_modified) in files_by_last_modified {
        if let Some(modified) = zip_date_time_to_system_time(last_modified) {
            let file_time = filetime::FileTime::from_system_time(modified);
            // Set the time on the link itself: following it fails on a link whose target is
            // missing, and changes the time of a target outside the extracted folder.
            let accessed = filetime::FileTime::from_last_access_time(&fs::symlink_metadata(&path)?);
            filetime::set_symlink_file_times(&path, accessed, file_time)?;
        }
    }

    for fd in dirty_fds {
        fd.sync_all()?;
    }
    for dir in target_dirs {
        fs::File::open(dir)?.sync_all()?;
    }

    Ok(())
}

fn zip_date_time_to_system_time(date_time: zip::DateTime) -> Option<SystemTime> {
    let dt = DateTime::new(
        date_time.year() as i16,
        date_time.month() as i8,
        date_time.day() as i8,
        date_time.hour() as i8,
        date_time.minute() as i8,
        date_time.second() as i8,
        0,
    )
    .ok()?;
    TimeZone::system()
        .to_ambiguous_zoned(dt)
        .later()
        .ok()
        .map(SystemTime::from)
}

pub fn system_time_to_zip_date_time(system_time: SystemTime) -> Option<zip::DateTime> {
    let date_time = Zoned::try_from(system_time).ok()?;

    zip::DateTime::from_date_and_time(
        date_time.year() as u16,
        date_time.month() as u8,
        date_time.day() as u8,
        date_time.hour() as u8,
        date_time.minute() as u8,
        date_time.second() as u8,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;

    use super::{
        Controller, ZipError, path_identity, remove_partial_entry, zip_error_ends_extract,
    };

    // A failing zip entry is asked about while the operation runs or is paused, since the
    // question waits out the pause; a cancel and a missing or wrong password end the extract.
    #[test]
    fn a_zip_entry_error_ends_the_extract_only_on_a_cancel_or_a_password() {
        let unreadable = || ZipError::Io(io::Error::other("unreadable"));
        let running = Controller::default();
        assert!(!zip_error_ends_extract(&unreadable(), &running));
        let paused = Controller::default();
        paused.pause();
        assert!(!zip_error_ends_extract(&unreadable(), &paused));
        let cancelled = Controller::default();
        cancelled.cancel();
        assert!(zip_error_ends_extract(&unreadable(), &cancelled));
        for password in [
            ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED),
            ZipError::InvalidPassword,
        ] {
            assert!(zip_error_ends_extract(&password, &running));
        }
    }

    // A failed entry's file or link is removed; a folder, what stood there before the entry and
    // anything outside the extracted folder are kept.
    #[cfg(unix)]
    #[test]
    fn a_partial_entry_is_removed_only_when_its_entry_made_it_inside_the_folder() -> io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (root, outside) = (dir.path().join("root"), dir.path().join("outside"));
        fs::create_dir_all(root.join("folder"))?;
        fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, root.join("link"))?;

        let made = root.join("made.txt");
        fs::write(&made, b"partial")?;
        remove_partial_entry(&root, &made, None);
        assert!(!made.exists(), "a partial file was left");

        let stood = root.join("stood.txt");
        fs::write(&stood, b"earlier")?;
        remove_partial_entry(&root, &stood, path_identity(&stood));
        assert!(stood.exists(), "what stood there was removed");

        remove_partial_entry(&root, &root.join("folder"), None);
        assert!(root.join("folder").is_dir(), "a folder was removed");

        let mine = outside.join("f.txt");
        fs::write(&mine, b"mine")?;
        remove_partial_entry(&root, &root.join("link/f.txt"), None);
        assert!(mine.exists(), "a file outside the folder was removed");
        Ok(())
    }
}
