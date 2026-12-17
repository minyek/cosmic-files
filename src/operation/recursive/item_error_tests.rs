use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use test_log::test;

use super::{Context, Method, OpFlow};
use crate::operation::item_error::{ErrorResolution, ItemFailure};
#[cfg(unix)]
use crate::operation::test_faults::mkfifo;
use crate::operation::{Controller, OperationError, ReplaceResult};

/// Every failure the user was asked about, in order.
type Asked = Rc<RefCell<Vec<ItemFailure>>>;

/// Questions after which the user gives up and cancels, so that a fault which keeps asking
/// fails its test instead of hanging it.
const PATIENCE: usize = 10;

/// A user who answers each failed item with `answer`, after recording that it was asked.
fn answering(
    ctx: Context,
    asked: &Asked,
    answer: impl Fn(&ItemFailure) -> ErrorResolution + 'static,
) -> Context {
    let asked = asked.clone();
    ctx.on_error(move |failure| {
        asked.borrow_mut().push(failure.clone());
        let resolution = if asked.borrow().len() > PATIENCE {
            ErrorResolution::Cancel
        } else {
            answer(failure)
        };
        Box::pin(async move { resolution })
    })
}

/// Removes each of `paths` the first time the operation reaches it, after the walk listed it,
/// so that reading it fails as it would for any user.
fn removing_when_reached(ctx: Context, paths: Vec<PathBuf>) -> Context {
    let unreached = RefCell::new(paths);
    ctx.on_progress(move |op, _progress| {
        let mut unreached = unreached.borrow_mut();
        if let Some(i) = unreached.iter().position(|path| *path == op.from) {
            unreached.swap_remove(i);
            let _ = fs::remove_file(&op.from);
        }
    })
}

/// A user who answers every Replace question with Replace for all, after counting it in `asked`.
#[cfg(target_os = "linux")]
fn replacing_all(ctx: Context, asked: &Rc<Cell<usize>>) -> Context {
    let asked = asked.clone();
    ctx.on_replace(move |_op, _count| {
        asked.set(asked.get() + 1);
        Box::pin(async { ReplaceResult::Replace(true) })
    })
}

fn write_files(dir: &Path, names: &[&str]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for name in names {
        fs::write(dir.join(name), name)?;
    }
    Ok(())
}

fn paths(failures: &[ItemFailure]) -> Vec<PathBuf> {
    failures
        .iter()
        .map(|failure| failure.path.clone())
        .collect()
}

/// Copies or moves `from` to `to`, returning the result and the items it skipped.
async fn run(
    mut ctx: Context,
    from: &Path,
    to: &Path,
    method: Method,
) -> (Result<OpFlow, OperationError>, Vec<ItemFailure>) {
    let result = ctx
        .recursive_copy_or_move([(from.to_path_buf(), to.to_path_buf())], method)
        .await;
    (result, ctx.into_outcome().1)
}

/// Moves each `(from, to)` pair, returning the result, the sources the move reports as moved and
/// the items it skipped.
async fn run_moving(
    mut ctx: Context,
    pairs: impl IntoIterator<Item = (PathBuf, PathBuf)>,
    method: Method,
) -> (
    Result<OpFlow, OperationError>,
    Vec<PathBuf>,
    Vec<ItemFailure>,
) {
    let result = ctx.recursive_copy_or_move(pairs, method).await;
    let (selection, skipped) = ctx.into_outcome();
    (result, selection.moved, skipped)
}

const MOVE: Method = Method::Move {
    cross_device_copy: false,
};

// A copy that cannot read one item still copies every other item, asks about the failed one,
// and leaves no partial file of it in the destination.
#[test(compio::test)]
async fn copy_continues_after_a_failed_item_and_leaves_no_partial_file() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt", "b.txt", "c.txt"])?;
    let asked = Asked::default();
    let ctx = Context::new(Controller::default());
    let ctx = removing_when_reached(ctx, vec![src.join("b.txt")]);
    let ctx = answering(ctx, &asked, |_| ErrorResolution::Skip(false));

    let (result, skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("the copy carries on past a skipped item");
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    assert_eq!(fs::read(dst.join("c.txt"))?, b"c.txt");
    assert!(
        !dst.join("b.txt").exists(),
        "a failed copy left a partial file"
    );
    assert_eq!(paths(&asked.borrow()), [src.join("b.txt")]);
    assert_eq!(paths(&skipped), [src.join("b.txt")]);
    Ok(())
}

// Retry runs the failed item again, and it is copied once its cause is gone.
#[test(compio::test)]
async fn retry_runs_the_failed_item_again() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt", "b.txt"])?;
    let asked = Asked::default();
    let ctx = Context::new(Controller::default());
    let ctx = removing_when_reached(ctx, vec![src.join("b.txt")]);
    let ctx = answering(ctx, &asked, |failure| {
        fs::write(&failure.path, b"restored").expect("the source folder is writable");
        ErrorResolution::Retry
    });

    let (result, skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("a retried item that succeeds ends the copy as a success");
    assert_eq!(fs::read(dst.join("b.txt"))?, b"restored");
    assert_eq!(asked.borrow().len(), 1);
    assert!(skipped.is_empty());
    Ok(())
}

// In a move, an item that succeeds on Retry has its source removed like any other.
#[test(compio::test)]
async fn move_retry_removes_the_source() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt", "b.txt"])?;
    let asked = Asked::default();
    let ctx = Context::new(Controller::default());
    let ctx = removing_when_reached(ctx, vec![src.join("b.txt")]);
    let ctx = answering(ctx, &asked, |failure| {
        fs::write(&failure.path, b"restored").expect("the source folder is writable");
        ErrorResolution::Retry
    });

    let (result, _) = run(ctx, &src, &dst, MOVE).await;

    result.expect("a retried item that succeeds ends the move as a success");
    assert_eq!(fs::read(dst.join("b.txt"))?, b"restored");
    assert!(!src.exists(), "the retried item's source was left behind");
    Ok(())
}

// A file the move skipped stays in its source, and so does every folder holding it. The file
// never reached its destination, so its failure is not a failed source removal.
#[test(compio::test)]
async fn move_with_a_skipped_item_keeps_its_source_and_folder() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    let inner = src.join("inner");
    write_files(&inner, &["a.txt", "b.txt"])?;
    let asked = Asked::default();
    let ctx = Context::new(Controller::default());
    let ctx = removing_when_reached(ctx, vec![inner.join("b.txt")]);
    // The skipped source is gone by the time it is reached, so put it back while the user is
    // asked: what the move does with it then is what is under test.
    let ctx = answering(ctx, &asked, |failure| {
        fs::write(&failure.path, b"kept").expect("the source folder is writable");
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(ctx, &src, &dst, MOVE).await;

    result.expect("the move carries on past a skipped item");
    // Removing a folder that still holds the skipped file would fail and ask again.
    assert_eq!(paths(&asked.borrow()), [inner.join("b.txt")]);
    assert!(!skipped[0].removal);
    assert_eq!(fs::read(inner.join("b.txt"))?, b"kept");
    assert_eq!(fs::read(dst.join("inner/a.txt"))?, b"a.txt");
    assert!(!inner.join("a.txt").exists());
    Ok(())
}

// Skip with Apply to all skips every later failure of the operation without asking again.
#[test(compio::test)]
async fn skip_all_asks_once_for_several_failures() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt", "b.txt", "c.txt"])?;
    let asked = Asked::default();
    let ctx = Context::new(Controller::default());
    let ctx = removing_when_reached(ctx, vec![src.join("a.txt"), src.join("c.txt")]);
    let ctx = answering(ctx, &asked, |_| ErrorResolution::Skip(true));

    let (result, mut skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("the copy carries on past skipped items");
    assert_eq!(asked.borrow().len(), 1);
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(paths(&skipped), [src.join("a.txt"), src.join("c.txt")]);
    assert_eq!(fs::read(dst.join("b.txt"))?, b"b.txt");
    Ok(())
}

// A file copied onto an existing folder asks, and leaves the folder as it was.
#[test(compio::test)]
async fn file_onto_directory_offers_the_choice() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    write_files(&dst.join("a.txt"), &["kept.txt"])?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, _) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("the copy carries on past a skipped item");
    assert_eq!(paths(&asked.borrow()), [src.join("a.txt")]);
    assert_eq!(fs::read(dst.join("a.txt/kept.txt"))?, b"kept.txt");
    Ok(())
}

// A folder copied onto an existing file asks, and Retry copies it once the file is gone.
#[test(compio::test)]
async fn directory_onto_file_offers_the_choice() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src.join("d"), &["x.txt"])?;
    write_files(&dst, &["d"])?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |failure| {
        fs::remove_file(&failure.to).expect("the file in the way can be removed");
        ErrorResolution::Retry
    });

    let (result, _) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("a retried folder that succeeds ends the copy as a success");
    assert_eq!(paths(&asked.borrow()), [src.join("d")]);
    assert_eq!(fs::read(dst.join("d/x.txt"))?, b"x.txt");
    Ok(())
}

// Skipping a folder skips everything under it without asking again, and lists the folder alone.
#[test(compio::test)]
async fn directory_onto_file_asks_once_for_its_subtree() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src.join("d"), &["x.txt", "y.txt"])?;
    write_files(&src.join("d/sub"), &["z.txt"])?;
    write_files(&dst, &["d"])?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("the copy carries on past a skipped folder");
    assert_eq!(paths(&asked.borrow()), [src.join("d")]);
    assert_eq!(paths(&skipped), [src.join("d")]);
    assert_eq!(fs::read(dst.join("d"))?, b"d");
    Ok(())
}

/// Copies one unreadable file while the user, asked about it, cancels the operation and then
/// answers `answer`. Returns the result, what was skipped, the controller and the destination.
async fn cancel_while_asked(
    answer: ErrorResolution,
) -> io::Result<(
    Result<OpFlow, OperationError>,
    Vec<ItemFailure>,
    Controller,
    PathBuf,
    tempfile::TempDir,
)> {
    let dir = tempfile::tempdir()?;
    let from = dir.path().join("b.txt");
    let to = dir.path().join("copy.txt");
    fs::write(&from, b"b.txt")?;
    let controller = Controller::default();
    let ctx = Context::new(controller.clone());
    let ctx = removing_when_reached(ctx, vec![from.clone()]);
    let canceller = controller.clone();
    let ctx = answering(ctx, &Asked::default(), move |failure| {
        fs::write(&failure.path, b"restored").expect("the source folder is writable");
        canceller.cancel();
        answer
    });
    let (result, skipped) = run(ctx, &from, &to, Method::Copy).await;
    Ok((result, skipped, controller, to, dir))
}

// A cancel made while the user is asked about the last item wins over the Skip that follows it.
#[test(compio::test)]
async fn cancel_while_the_last_item_error_dialog_is_open_ends_cancelled() -> io::Result<()> {
    let (result, skipped, controller, _, _dir) =
        cancel_while_asked(ErrorResolution::Skip(false)).await?;
    assert!(result.is_err());
    assert!(controller.is_cancelled());
    assert!(skipped.is_empty(), "a cancelled operation listed a skip");
    Ok(())
}

// A cancel made while the user is asked about the last item wins over the Retry that follows
// it: the item is not run again.
#[test(compio::test)]
async fn cancel_while_the_last_item_error_dialog_is_open_ends_cancelled_on_retry() -> io::Result<()>
{
    let (result, _, controller, to, _dir) = cancel_while_asked(ErrorResolution::Retry).await?;
    assert!(result.is_err());
    assert!(controller.is_cancelled());
    assert!(!to.exists(), "a cancelled retry ran the item");
    Ok(())
}

// A cancel that a file's copy sees ends the operation as cancelled, without asking the user
// about the file as if its copy had failed, and copies nothing after it.
#[test(compio::test)]
async fn cancel_inside_a_file_copy_ends_cancelled_without_asking() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    fs::write(&first, b"first")?;
    fs::write(&second, b"second")?;
    let dst = dir.path().join("dst");
    fs::create_dir(&dst)?;
    let controller = Controller::default();
    let canceller = controller.clone();
    let cancelled_in_the_copy = Rc::new(Cell::new(false));
    let seen = cancelled_in_the_copy.clone();
    // With no interval the copy reports after each chunk it writes and then checks its
    // controller, so a cancel made in that report is the copy's own check's to see.
    let ctx = Context::new(controller.clone())
        .progress_interval(Duration::ZERO)
        .on_progress(move |op, progress| {
            if op.from.ends_with("first") && progress.current_bytes > 0 {
                canceller.cancel();
                seen.set(true);
            }
        });
    let asked = Asked::default();
    let mut ctx = answering(ctx, &asked, |_| ErrorResolution::Skip(false));

    let result = ctx
        .recursive_copy_or_move(
            [(first, dst.join("first")), (second, dst.join("second"))],
            Method::Copy,
        )
        .await;

    assert!(
        cancelled_in_the_copy.get(),
        "the cancel was not made inside the copy"
    );
    assert!(result.is_err());
    assert!(
        controller.is_cancelled(),
        "a cancel in a copy was reported as failed"
    );
    assert!(
        asked.borrow().is_empty(),
        "a cancel in a copy was offered as a failed item"
    );
    assert!(
        !dst.join("second").exists(),
        "an item after the cancel was copied"
    );
    assert!(
        !dst.join("first").exists(),
        "the cancelled file's copy was kept, or the cancel was seen only after it"
    );
    Ok(())
}

/// Sets `path`'s mode, and gives it back its owner's full access when dropped, so the test's
/// folder can be removed whatever the test asserted.
#[cfg(unix)]
struct Mode(PathBuf);

#[cfg(unix)]
impl Mode {
    fn set(path: &Path, mode: u32) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(Self(path.to_path_buf()))
    }
}

#[cfg(unix)]
impl Drop for Mode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

/// A folder no one but root can read, holding one file. Fails the test when permissions do not
/// apply to the user running it, since the walk would then read the folder.
#[cfg(unix)]
fn locked_folder(path: &Path) -> io::Result<Mode> {
    write_files(path, &["x.txt"])?;
    let mode = Mode::set(path, 0o000)?;
    assert!(
        fs::read_dir(path).is_err(),
        "the test needs a user whose access file permissions limit"
    );
    Ok(mode)
}

// A folder the walk cannot read asks before anything is copied, and a skip leaves it out of the
// destination while the rest is copied.
#[cfg(unix)]
#[test(compio::test)]
async fn unreadable_directory_offers_the_choice_before_any_copy() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    let _mode = locked_folder(&src.join("locked"))?;
    let asked = Asked::default();
    let copied_before_asking = Rc::new(RefCell::new(None));
    let seen = copied_before_asking.clone();
    let probe = dst.join("a.txt");
    let ctx = answering(Context::new(Controller::default()), &asked, move |_| {
        *seen.borrow_mut() = Some(probe.exists());
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("the copy carries on past a skipped folder");
    assert_eq!(paths(&asked.borrow()), [src.join("locked")]);
    assert_eq!(*copied_before_asking.borrow(), Some(false));
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    assert!(!dst.join("locked").exists(), "a skipped folder was created");
    assert_eq!(paths(&skipped), [src.join("locked")]);
    Ok(())
}

// A FIFO in the source asks; Retry reads its type again and copies the file now in its place.
#[cfg(unix)]
#[test(compio::test)]
async fn fifo_in_the_source_offers_the_choice_and_retry_reads_its_type_again() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    mkfifo(&src.join("pipe"))?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |failure| {
        fs::remove_file(&failure.path).expect("the pipe can be removed");
        fs::write(&failure.path, b"now a file").expect("the source folder is writable");
        ErrorResolution::Retry
    });

    let (result, skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("a retried item that succeeds ends the copy as a success");
    assert_eq!(paths(&asked.borrow()), [src.join("pipe")]);
    assert_eq!(fs::read(dst.join("pipe"))?, b"now a file");
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    assert!(skipped.is_empty());
    Ok(())
}

/// A folder holding a symlink the walk can list but not read.
#[cfg(unix)]
fn unreadable_symlink(links: &Path) -> io::Result<Mode> {
    fs::create_dir_all(links)?;
    std::os::unix::fs::symlink("target", links.join("link"))?;
    // Listing a folder needs only its read bit; reading a link in it also needs its search bit.
    let mode = Mode::set(links, 0o444)?;
    assert!(
        fs::read_link(links.join("link")).is_err(),
        "the test needs a user whose access file permissions limit"
    );
    Ok(mode)
}

// A symlink the walk cannot read asks, and Retry copies it once it can be read.
#[cfg(unix)]
#[test(compio::test)]
async fn unreadable_symlink_retry_copies_it_once_readable() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    let links = src.join("links");
    let _mode = unreadable_symlink(&links)?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |failure| {
        use std::os::unix::fs::PermissionsExt;
        let links = failure.path.parent().expect("the link has a folder");
        fs::set_permissions(links, fs::Permissions::from_mode(0o755))
            .expect("the folder's mode can be set");
        ErrorResolution::Retry
    });

    let (result, _) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("a retried item that succeeds ends the copy as a success");
    assert_eq!(paths(&asked.borrow()), [links.join("link")]);
    assert_eq!(fs::read_link(dst.join("links/link"))?, Path::new("target"));
    Ok(())
}

// A symlink the walk cannot read asks, and Skip leaves it out of the destination, lists it, and
// copies the rest.
#[cfg(unix)]
#[test(compio::test)]
async fn unreadable_symlink_skip_leaves_it_out() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    let links = src.join("links");
    let _mode = unreadable_symlink(&links)?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(ctx, &src, &dst, Method::Copy).await;

    result.expect("the copy carries on past a skipped item");
    assert_eq!(paths(&asked.borrow()), [links.join("link")]);
    assert_eq!(paths(&skipped), [links.join("link")]);
    assert!(
        fs::symlink_metadata(dst.join("links/link")).is_err(),
        "a skipped symlink was copied"
    );
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    Ok(())
}

// A move that skips a FIFO keeps it in its source, with the folder holding it.
#[cfg(unix)]
#[test(compio::test)]
async fn move_with_a_fifo_keeps_its_folder() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    mkfifo(&src.join("pipe"))?;
    let ctx = answering(
        Context::new(Controller::default()),
        &Asked::default(),
        |_| ErrorResolution::Skip(false),
    );

    let (result, skipped) = run(ctx, &src, &dst, MOVE).await;

    result.expect("the move carries on past a skipped item");
    assert!(
        src.join("pipe").exists(),
        "the skipped pipe left its source"
    );
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    assert!(!src.join("a.txt").exists());
    assert_eq!(paths(&skipped), [src.join("pipe")]);
    Ok(())
}

// Retry walks a folder the walk could not read again, and a move then moves what it holds and
// removes it from the source like any other folder.
#[cfg(unix)]
#[test(compio::test)]
async fn move_retry_of_an_unreadable_directory_moves_it() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    let _mode = locked_folder(&src.join("locked"))?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |failure| {
        fs::set_permissions(&failure.path, fs::Permissions::from_mode(0o755))
            .expect("the folder's mode can be set");
        ErrorResolution::Retry
    });

    let (result, _) = run(ctx, &src, &dst, MOVE).await;

    result.expect("a retried folder that succeeds ends the move as a success");
    assert_eq!(paths(&asked.borrow()), [src.join("locked")]);
    assert_eq!(fs::read(dst.join("locked/x.txt"))?, b"x.txt");
    assert!(!src.exists(), "the retried folder was left in the source");
    Ok(())
}

// A move that skips a folder it cannot read keeps it, with what it holds, in its source.
#[cfg(unix)]
#[test(compio::test)]
async fn move_with_an_unreadable_directory_keeps_it() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    let mode = locked_folder(&src.join("locked"))?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(ctx, &src, &dst, MOVE).await;
    drop(mode);

    result.expect("the move carries on past a skipped folder");
    // Removing the source folder that still holds the skipped one would fail and ask again.
    assert_eq!(paths(&asked.borrow()), [src.join("locked")]);
    assert_eq!(paths(&skipped), [src.join("locked")]);
    assert_eq!(fs::read(src.join("locked/x.txt"))?, b"x.txt");
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    assert!(!dst.join("locked").exists(), "a skipped folder was created");
    Ok(())
}

/// A folder on another filesystem than `near`, so that a move into it crosses devices: beside the
/// test binary, which a test job keeps on disk while its temp folder is in memory, or else in
/// `/dev/shm`, in memory, for a run whose temp folder shares the binary's disk. Fails the test
/// when neither is on another filesystem, since the move would then link instead of copy.
#[cfg(unix)]
fn on_another_device(near: &Path) -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::MetadataExt;
    let near_device = fs::metadata(near)?.dev();
    let binary = std::env::current_exe()?;
    let beside_binary = binary.parent().expect("the test binary is in a folder");
    let folder = [beside_binary, Path::new("/dev/shm")]
        .into_iter()
        .find(|folder| fs::metadata(folder).is_ok_and(|meta| meta.dev() != near_device))
        .expect("the test needs a folder on another filesystem than its temp folder");
    tempfile::tempdir_in(folder)
}

// A drag-and-drop move onto another device copies, so nothing of its source goes: not its files,
// the folders holding them, its symbolic links or its empty folders, and nothing is asked or
// listed about them.
#[cfg(unix)]
#[test(compio::test)]
async fn cross_device_copy_keeps_its_source_whole() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("src");
    write_files(&src.join("inner"), &["a.txt"])?;
    fs::create_dir(src.join("empty"))?;
    std::os::unix::fs::symlink("inner/a.txt", src.join("link"))?;
    let other = on_another_device(dir.path())?;
    let dst = other.path().join("src");
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(
        ctx,
        &src,
        &dst,
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    result.expect("a copy onto another device keeps its source and succeeds");
    assert_eq!(fs::read(src.join("inner/a.txt"))?, b"a.txt");
    assert!(src.join("empty").is_dir(), "the empty source folder went");
    assert!(src.join("link").is_symlink(), "the source link went");
    assert_eq!(fs::read(dst.join("inner/a.txt"))?, b"a.txt");
    assert!(dst.join("empty").is_dir());
    assert!(dst.join("link").is_symlink());
    assert!(asked.borrow().is_empty());
    assert!(skipped.is_empty());
    Ok(())
}

// A drag onto another device copies: a file it copies stays in its source, and so does a folder
// kept for a file the user chose not to replace, so the drag ends as a success that asked
// nothing, yet reports no source as moved.
#[cfg(unix)]
#[test(compio::test)]
async fn cross_device_copy_with_a_replace_skip_reports_no_source_as_moved() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let photos = dir.path().join("photos");
    write_files(&photos, &["a.jpg", "b.jpg"])?;
    let notes = dir.path().join("notes.txt");
    fs::write(&notes, b"notes")?;
    let other = on_another_device(dir.path())?;
    write_files(&other.path().join("photos"), &["b.jpg"])?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Cancel
    })
    .on_replace(|_op, _count| Box::pin(async { ReplaceResult::Skip(false) }));

    let (result, moved, skipped) = run_moving(
        ctx,
        [
            (photos.clone(), other.path().join("photos")),
            (notes.clone(), other.path().join("notes.txt")),
        ],
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    result.expect("a drag whose only skip is a replace skip ends as a success");
    assert!(asked.borrow().is_empty());
    assert!(skipped.is_empty());
    assert_eq!(fs::read(photos.join("a.jpg"))?, b"a.jpg");
    assert_eq!(fs::read(other.path().join("photos/a.jpg"))?, b"a.jpg");
    assert_eq!(fs::read(&notes)?, b"notes");
    assert!(
        moved.is_empty(),
        "sources the drag kept were reported as moved: {moved:?}"
    );
    Ok(())
}

// A move cancelled while it removes its sources reports as moved each source whose removal
// finished, and not a folder it had moved only in part, so that only the favorites of what left
// follow it.
#[cfg(unix)]
#[test(compio::test)]
async fn a_move_cancelled_while_it_removes_reports_only_the_sources_it_removed() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    write_files(&src.join("half"), &["x.txt"])?;
    // Its file can be linked into the destination but not removed from the source.
    let _mode = Mode::set(&src.join("half"), 0o555)?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Cancel
    });

    // The removals run in the reverse order of the sources, so that of a.txt runs first.
    let (result, moved, _) = run_moving(
        ctx,
        [
            (src.join("half"), dst.join("half")),
            (src.join("a.txt"), dst.join("a.txt")),
        ],
        MOVE,
    )
    .await;

    assert!(result.is_err(), "a cancelled move is not a success");
    assert_eq!(paths(&asked.borrow()), [src.join("half/x.txt")]);
    assert_eq!(moved, [src.join("a.txt")]);
    Ok(())
}

// A drag onto a folder on the source's own device moves, also when the name it lands on is a
// symbolic link to a folder on another device: Replace replaces the link, so the move writes into
// the source's device.
#[cfg(unix)]
#[test(compio::test)]
async fn a_drag_onto_a_link_to_another_device_on_its_own_device_moves() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("src/photos");
    write_files(&src, &["a.jpg"])?;
    let dst = dir.path().join("dst");
    fs::create_dir(&dst)?;
    let other = on_another_device(dir.path())?;
    fs::create_dir(other.path().join("elsewhere"))?;
    std::os::unix::fs::symlink(other.path().join("elsewhere"), dst.join("photos"))?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    })
    .on_replace(|_op, _count| Box::pin(async { ReplaceResult::Replace(true) }));

    let (result, moved, skipped) = run_moving(
        ctx,
        [(src.clone(), dst.join("photos"))],
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    result.expect("the drag succeeds");
    assert!(
        !dst.join("photos").is_symlink(),
        "the link was not replaced"
    );
    assert_eq!(fs::read(dst.join("photos/a.jpg"))?, b"a.jpg");
    assert!(
        !src.exists(),
        "a drag on one device kept its source; moved: {moved:?}"
    );
    assert_eq!(moved, [src]);
    assert!(skipped.is_empty() && asked.borrow().is_empty());
    Ok(())
}

/// Set in a child that `rerun_with_mounts` starts, to the folder of the test it runs again.
#[cfg(target_os = "linux")]
const MOUNTED: &str = "COSMIC_OPERATION_MOUNT_TEST_DIRECTORY";

/// Runs the test named `test` again in a child that is root only in its own user and mount
/// namespace, once `mounts`, a shell command given `dir` as `$1`, made there the mounts the test
/// cannot make in its own, and fails unless the child ran that test and it passed. `unshare` stands
/// in for the privilege a mount needs.
#[cfg(target_os = "linux")]
fn rerun_with_mounts(dir: &Path, mounts: &str, test: &str) -> io::Result<()> {
    let output = std::process::Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
        .arg(format!(
            r#"{mounts} && exec "$2" --exact "$3" --nocapture --test-threads=1"#
        ))
        .arg("sh")
        .arg(dir)
        .arg(std::env::current_exe()?)
        .arg(format!("operation::recursive::item_error_tests::{test}"))
        .env(MOUNTED, dir)
        .output()
        .map_err(|err| io::Error::new(err.kind(), format!("failed to run unshare: {err}")))?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        log.contains("running 1 test"),
        "the child did not run the test: `{mounts}` failed, or unprivileged user namespaces \
         or util-linux's unshare are missing: {log}"
    );
    assert!(output.status.success(), "{log}");
    Ok(())
}

// A drag between two mounts of one filesystem copies, as one onto another device does: a hard
// link or rename between the mounts fails although both report one device, so the source stays
// whole and nothing is asked.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_drag_onto_a_bind_mount_keeps_its_source_whole() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        let (src, dst) = (dir.join("fs/src"), dir.join("bind"));
        let asked = Asked::default();
        let ctx = answering(Context::new(Controller::default()), &asked, |_| {
            ErrorResolution::Skip(false)
        });
        let (result, moved, skipped) = run_moving(
            ctx,
            [(src.clone(), dst.clone())],
            Method::Move {
                cross_device_copy: true,
            },
        )
        .await;
        result.expect("a drag across mounts keeps its source and succeeds");
        assert_eq!(fs::read(src.join("inner/a.txt"))?, b"a.txt");
        assert!(src.join("empty").is_dir(), "the empty source folder went");
        assert!(src.join("link").is_symlink(), "the source link went");
        assert_eq!(fs::read(dst.join("inner/a.txt"))?, b"a.txt");
        assert!(moved.is_empty() && skipped.is_empty() && asked.borrow().is_empty());
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    write_files(&dir.path().join("fs/src/inner"), &["a.txt"])?;
    fs::create_dir(dir.path().join("fs/src/empty"))?;
    std::os::unix::fs::symlink("inner/a.txt", dir.path().join("fs/src/link"))?;
    fs::create_dir(dir.path().join("fs/other"))?;
    fs::create_dir(dir.path().join("bind"))?;
    rerun_with_mounts(
        dir.path(),
        r#"mount --bind "$1/fs/other" "$1/bind""#,
        "a_drag_onto_a_bind_mount_keeps_its_source_whole",
    )
}

// A drag of a file within one overlay moves it, although overlayfs reports for the file the device
// of the layer that stores it and for every folder the overlay's own: a hard link or rename within
// the overlay works. A child makes the overlay, its layers on two filesystems that end with it.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_drag_within_an_overlay_moves() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        let merged = dir.join("merged");
        let (src, dst) = (merged.join("a.txt"), merged.join("dst/a.txt"));
        fs::write(&src, b"a.txt")?;
        let asked = Asked::default();
        let ctx = answering(Context::new(Controller::default()), &asked, |_| {
            ErrorResolution::Skip(false)
        });
        let (result, moved, skipped) = run_moving(
            ctx,
            [(src.clone(), dst.clone())],
            Method::Move {
                cross_device_copy: true,
            },
        )
        .await;
        result.expect("the drag succeeds");
        assert!(!src.exists(), "a drag within one overlay kept its source");
        assert_eq!(fs::read(&dst)?, b"a.txt");
        assert_eq!(moved, [src]);
        assert!(skipped.is_empty() && asked.borrow().is_empty());
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    for folder in ["lower", "rw", "merged"] {
        fs::create_dir(dir.path().join(folder))?;
    }
    rerun_with_mounts(
        dir.path(),
        r#"mount -t tmpfs none "$1/lower" && mount -t tmpfs none "$1/rw" && mkdir "$1/rw/upper" "$1/rw/work" "$1/lower/dst" && mount -t overlay overlay -o "lowerdir=$1/lower,upperdir=$1/rw/upper,workdir=$1/rw/work" "$1/merged""#,
        "a_drag_within_an_overlay_moves",
    )
}

// A move whose item reached its destination but whose source could not be removed asks about
// that removal and, once skipped, lists it as a failed source removal, keeping the source.
#[cfg(unix)]
#[test(compio::test)]
async fn a_source_that_cannot_be_removed_is_listed_as_a_failed_removal() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    let mode = Mode::set(&src, 0o555)?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, skipped) = run(ctx, &src, &dst, MOVE).await;
    drop(mode);

    result.expect("the move carries on past a source it could not remove");
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a.txt");
    assert_eq!(fs::read(src.join("a.txt"))?, b"a.txt");
    assert_eq!(paths(&asked.borrow()), [src.join("a.txt")]);
    assert_eq!(paths(&skipped), [src.join("a.txt")]);
    assert!(skipped[0].removal);
    Ok(())
}

/// Moves each source in `folder` into `other_path`, another path of that folder, by a keyboard
/// move and by a drag, answering Replace for all to any question, and checks that each is a move
/// onto itself: nothing is asked or reported, and the file and the folder's file stay whole.
#[cfg(target_os = "linux")]
async fn assert_moves_onto_themselves(folder: &Path, other_path: &Path) -> io::Result<()> {
    for cross_device_copy in [false, true] {
        let asked = Rc::new(Cell::new(0));
        let (result, moved, skipped) = run_moving(
            replacing_all(Context::new(Controller::default()), &asked),
            [
                (folder.join("a.txt"), other_path.join("a.txt")),
                (folder.join("sub"), other_path.join("sub")),
            ],
            Method::Move { cross_device_copy },
        )
        .await;
        result.expect("a move onto itself succeeds");
        assert_eq!(asked.get(), 0, "asked to replace the item with itself");
        assert!(moved.is_empty() && skipped.is_empty());
        assert_eq!(fs::read(folder.join("a.txt"))?, b"a.txt");
        assert_eq!(fs::read(folder.join("sub/b.txt"))?, b"b.txt");
    }
    Ok(())
}

// A move into a second mount of the source's own folder is a move onto itself: the destination is
// the source, seen through the other mount, so nothing is asked and no answer can remove it.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_move_into_a_bind_mount_of_its_own_folder_keeps_the_item() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        return assert_moves_onto_themselves(&dir.join("fs/src"), &dir.join("bind")).await;
    }
    let dir = tempfile::tempdir()?;
    write_files(&dir.path().join("fs/src"), &["a.txt"])?;
    write_files(&dir.path().join("fs/src/sub"), &["b.txt"])?;
    fs::create_dir(dir.path().join("bind"))?;
    rerun_with_mounts(
        dir.path(),
        r#"mount --bind "$1/fs/src" "$1/bind""#,
        "a_move_into_a_bind_mount_of_its_own_folder_keeps_the_item",
    )
}

// A move into its own folder spelled in other letter case, on a drive that ignores case, is a move
// onto itself too. A child mounts a case-folding tmpfs, which needs Linux 6.13 or later.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_move_into_its_own_folder_spelled_in_other_case_keeps_the_item() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        let folder = dir.join("ci/top/Folder");
        write_files(&folder, &["a.txt"])?;
        write_files(&folder.join("sub"), &["b.txt"])?;
        return assert_moves_onto_themselves(&folder, &dir.join("ci/top/FOLDER")).await;
    }
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("ci"))?;
    rerun_with_mounts(
        dir.path(),
        r#"mount -t tmpfs -o casefold none "$1/ci" && mkdir "$1/ci/top" && chattr +F "$1/ci/top""#,
        "a_move_into_its_own_folder_spelled_in_other_case_keeps_the_item",
    )
}

// A dragged symbolic link onto another device stays in its source, even when its target is on
// that device: the link, not its target, is what moves.
#[cfg(unix)]
#[test(compio::test)]
async fn a_dragged_link_onto_another_device_stays_even_when_its_target_is_there() -> io::Result<()>
{
    let dir = tempfile::tempdir()?;
    let other = on_another_device(dir.path())?;
    let target = other.path().join("target.txt");
    fs::write(&target, b"t")?;
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link)?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, moved, skipped) = run_moving(
        ctx,
        [(link.clone(), other.path().join("link"))],
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    result.expect("the drag succeeds");
    assert!(link.is_symlink(), "the dragged link went from its source");
    assert!(other.path().join("link").is_symlink());
    assert!(moved.is_empty(), "moved: {moved:?}");
    assert!(skipped.is_empty() && asked.borrow().is_empty());
    Ok(())
}

// A keyboard move onto another device removes its source whole: only a drag copies.
#[cfg(unix)]
#[test(compio::test)]
async fn a_move_onto_another_device_removes_its_source_whole() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("src");
    write_files(&src.join("inner"), &["a.txt"])?;
    fs::create_dir(src.join("empty"))?;
    std::os::unix::fs::symlink("inner/a.txt", src.join("link"))?;
    let other = on_another_device(dir.path())?;
    let dst = other.path().join("src");
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, moved, skipped) = run_moving(ctx, [(src.clone(), dst.clone())], MOVE).await;

    result.expect("the move succeeds");
    assert!(!src.exists(), "a move onto another device kept its source");
    assert_eq!(fs::read(dst.join("inner/a.txt"))?, b"a.txt");
    assert!(dst.join("empty").is_dir());
    assert!(dst.join("link").is_symlink());
    assert_eq!(moved, [src]);
    assert!(skipped.is_empty() && asked.borrow().is_empty());
    Ok(())
}

// A drag within one overlay onto a file of the same name moves once Replace is chosen: the file it
// replaces is judged by the folder holding it, since overlayfs reports for a file the device of
// the layer that stores it.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_drag_within_an_overlay_onto_a_file_it_replaces_moves() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        let merged = dir.join("merged");
        let (src, dst) = (merged.join("a.txt"), merged.join("dst/a.txt"));
        fs::write(&src, b"new")?;
        let asked = Asked::default();
        let ctx = answering(Context::new(Controller::default()), &asked, |_| {
            ErrorResolution::Skip(false)
        })
        .on_replace(|_op, _count| Box::pin(async { ReplaceResult::Replace(false) }));
        let (result, moved, skipped) = run_moving(
            ctx,
            [(src.clone(), dst.clone())],
            Method::Move {
                cross_device_copy: true,
            },
        )
        .await;
        result.expect("the drag succeeds");
        assert!(!src.exists(), "a drag within one overlay kept its source");
        assert_eq!(fs::read(&dst)?, b"new");
        assert_eq!(moved, [src]);
        assert!(skipped.is_empty() && asked.borrow().is_empty());
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    for folder in ["lower", "rw", "merged"] {
        fs::create_dir(dir.path().join(folder))?;
    }
    rerun_with_mounts(
        dir.path(),
        r#"mount -t tmpfs none "$1/lower" && mount -t tmpfs none "$1/rw" && mkdir "$1/rw/upper" "$1/rw/work" "$1/lower/dst" && echo old > "$1/lower/dst/a.txt" && mount -t overlay overlay -o "lowerdir=$1/lower,upperdir=$1/rw/upper,workdir=$1/rw/work" "$1/merged""#,
        "a_drag_within_an_overlay_onto_a_file_it_replaces_moves",
    )
}

// A dragged symbolic link to a folder stays in its source when dropped on the device of that
// folder: the link is stored in the folder holding it, and the link is what moves.
#[cfg(unix)]
#[test(compio::test)]
async fn a_dragged_link_to_a_folder_onto_the_device_of_that_folder_stays() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let other = on_another_device(dir.path())?;
    let target = other.path().join("target");
    fs::create_dir(&target)?;
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link)?;
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, moved, skipped) = run_moving(
        ctx,
        [(link.clone(), other.path().join("link"))],
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    result.expect("the drag succeeds");
    assert!(link.is_symlink(), "the dragged link went from its source");
    assert!(other.path().join("link").is_symlink());
    assert!(moved.is_empty(), "moved: {moved:?}");
    assert!(skipped.is_empty() && asked.borrow().is_empty());
    Ok(())
}

// A drag out of a folder reached through a symbolic link moves when it lands on the device that
// folder is on: the folder is judged where the link leads.
#[cfg(unix)]
#[test(compio::test)]
async fn a_drag_out_of_a_linked_folder_onto_its_own_device_moves() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let other = on_another_device(dir.path())?;
    write_files(&other.path().join("photos"), &["a.jpg"])?;
    fs::create_dir(other.path().join("dst"))?;
    let linked = dir.path().join("photos");
    std::os::unix::fs::symlink(other.path().join("photos"), &linked)?;
    let src = linked.join("a.jpg");
    let asked = Asked::default();
    let ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    });

    let (result, moved, skipped) = run_moving(
        ctx,
        [(src.clone(), other.path().join("dst/a.jpg"))],
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    result.expect("the drag succeeds");
    assert!(!src.exists(), "a drag on one device kept its source");
    assert_eq!(fs::read(other.path().join("dst/a.jpg"))?, b"a.jpg");
    assert_eq!(moved, [src]);
    assert!(skipped.is_empty() && asked.borrow().is_empty());
    Ok(())
}

// A move whose item Keep both put under another name, and that then fails and is skipped, reports
// it neither as moved nor with that name: it is still in its source, and so is its favorite.
#[cfg(unix)]
#[test(compio::test)]
async fn a_move_kept_both_then_skipped_reports_nothing_moved() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
    write_files(&src, &["a.txt"])?;
    write_files(&dst, &["a.txt"])?;
    // The name Keep both picks cannot be made in the destination.
    let _mode = Mode::set(&dst, 0o555)?;
    let asked = Asked::default();
    let mut ctx = answering(Context::new(Controller::default()), &asked, |_| {
        ErrorResolution::Skip(false)
    })
    .on_replace(|_op, _count| Box::pin(async { ReplaceResult::KeepBoth }));

    let result = ctx
        .recursive_copy_or_move([(src.join("a.txt"), dst.join("a.txt"))], MOVE)
        .await;
    let (selection, skipped) = ctx.into_outcome();

    result.expect("a move whose failure was skipped ends");
    assert_eq!(
        skipped.len(),
        1,
        "the failed link was not skipped: {skipped:?}"
    );
    assert_eq!(fs::read(src.join("a.txt"))?, b"a.txt");
    assert!(
        selection.moved.is_empty() && selection.kept_both.is_empty(),
        "an item left in its source was reported as moved: {selection:?}"
    );
    Ok(())
}

// A move onto a name over which its own source file is mounted keeps the source: the name is the
// source itself, seen through the mount, not another link of it that keeps the file once the source
// goes.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_move_onto_its_own_file_mounted_over_the_name_keeps_it() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        let src = dir.join("fs/src/a.txt");
        let (_result, _moved, _skipped) = run_moving(
            Context::new(Controller::default()),
            [(src.clone(), dir.join("fs/dst/a.txt"))],
            MOVE,
        )
        .await;
        assert_eq!(fs::read(&src)?, b"a.txt");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    write_files(&dir.path().join("fs/src"), &["a.txt"])?;
    fs::create_dir(dir.path().join("fs/dst"))?;
    fs::write(dir.path().join("fs/dst/a.txt"), b"")?;
    rerun_with_mounts(
        dir.path(),
        r#"mount --bind "$1/fs/src/a.txt" "$1/fs/dst/a.txt""#,
        "a_move_onto_its_own_file_mounted_over_the_name_keeps_it",
    )
}

// The same holds for a source that has another link elsewhere: the mounted name is still not one.
#[cfg(target_os = "linux")]
#[test(compio::test)]
async fn a_move_onto_its_own_linked_file_mounted_over_the_name_keeps_it() -> io::Result<()> {
    if let Some(dir) = std::env::var_os(MOUNTED).map(PathBuf::from) {
        let src = dir.join("fs/src/a.txt");
        let (_result, _moved, _skipped) = run_moving(
            Context::new(Controller::default()),
            [(src.clone(), dir.join("fs/dst/a.txt"))],
            MOVE,
        )
        .await;
        assert_eq!(fs::read(&src)?, b"a.txt");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    write_files(&dir.path().join("fs/src"), &["a.txt"])?;
    fs::create_dir(dir.path().join("fs/other"))?;
    fs::hard_link(dir.path().join("fs/src/a.txt"), dir.path().join("fs/other/a.txt"))?;
    fs::create_dir(dir.path().join("fs/dst"))?;
    fs::write(dir.path().join("fs/dst/a.txt"), b"")?;
    rerun_with_mounts(
        dir.path(),
        r#"mount --bind "$1/fs/src/a.txt" "$1/fs/dst/a.txt""#,
        "a_move_onto_its_own_linked_file_mounted_over_the_name_keeps_it",
    )
}
