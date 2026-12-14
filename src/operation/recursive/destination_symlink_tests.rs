use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use test_log::test;

use super::{Context, Method, OpFlow};
use crate::operation::item_error::{ErrorResolution, ItemFailure};
use crate::operation::test_faults::mkfifo;
use crate::operation::{Controller, OperationError, ReplaceResult};

/// A user who answers every Replace dialog with `answer` after counting it in `asked`.
fn answering_replace(ctx: Context, asked: &Rc<Cell<usize>>, answer: ReplaceResult) -> Context {
    let asked = asked.clone();
    ctx.on_replace(move |_op, _count| {
        asked.set(asked.get() + 1);
        Box::pin(async move { answer })
    })
}

/// A source folder and an empty destination folder, both inside `dir`.
fn folders(dir: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let (from, dst) = (dir.join("src"), dir.join("dst"));
    fs::create_dir(&from)?;
    fs::create_dir(&dst)?;
    Ok((from, dst))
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

#[test(compio::test)]
async fn copy_onto_a_dangling_symlink_asks_and_keeps_it_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    let to = dst.join("a.txt");
    symlink(dir.path().join("missing"), &to)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(asked.get(), 1);
    assert!(skipped.is_empty());
    assert_eq!(fs::read_link(&to)?, dir.path().join("missing"));
    assert!(!dir.path().join("missing").exists());
    Ok(())
}

#[test(compio::test)]
async fn copy_onto_a_symlink_to_a_folder_asks_and_keeps_it_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    let folder = dir.path().join("folder");
    fs::create_dir(&folder)?;
    let to = dst.join("a.txt");
    symlink(&folder, &to)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, _skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(asked.get(), 1);
    assert_eq!(fs::read_link(&to)?, folder);
    assert_eq!(fs::read_dir(&folder)?.count(), 0);
    Ok(())
}

#[test(compio::test)]
async fn replace_removes_the_destination_link_and_not_its_target() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    let folder = dir.path().join("folder");
    fs::create_dir(&folder)?;
    let to = dst.join("a.txt");
    symlink(&folder, &to)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Replace(false),
    );

    let (result, _skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("the copy replaces the link");
    assert_eq!(asked.get(), 1);
    assert!(!fs::symlink_metadata(&to)?.file_type().is_symlink());
    assert_eq!(fs::read(&to)?, b"a");
    assert!(folder.is_dir());
    Ok(())
}

#[test(compio::test)]
async fn move_onto_a_dangling_symlink_asks_and_keeps_it_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    let to = dst.join("a.txt");
    symlink(dir.path().join("missing"), &to)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, _skipped) = run(
        ctx,
        &from,
        &dst,
        Method::Move {
            cross_device_copy: false,
        },
    )
    .await;

    result.expect("skipping the replace ends the move without an error");
    assert_eq!(asked.get(), 1);
    assert_eq!(fs::read_link(&to)?, dir.path().join("missing"));
    assert_eq!(fs::read(from.join("a.txt"))?, b"a");
    Ok(())
}

#[test(compio::test)]
async fn copying_a_symlink_onto_a_dangling_symlink_asks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    symlink("target", from.join("a.txt"))?;
    let to = dst.join("a.txt");
    symlink(dir.path().join("missing"), &to)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, _skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(asked.get(), 1);
    assert_eq!(fs::read_link(&to)?, dir.path().join("missing"));
    Ok(())
}

// A named pipe is neither a file nor a link, so no Replace dialog covers it: the copy fails to
// create its destination and the user is asked about that failure. The pipe was not created by
// the copy, so the failure must not remove it.
#[test(compio::test)]
async fn a_failed_copy_keeps_a_destination_it_did_not_create() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    let to = dst.join("a.txt");
    mkfifo(&to)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = Context::new(Controller::default()).on_error({
        let asked = asked.clone();
        move |_failure| {
            asked.set(asked.get() + 1);
            Box::pin(async { ErrorResolution::Skip(false) })
        }
    });

    let (result, skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the failed item lets the copy end");
    assert_eq!(asked.get(), 1);
    assert_eq!(skipped.len(), 1);
    assert!(fs::symlink_metadata(&to)?.file_type().is_fifo());
    Ok(())
}

// The count beside Apply to all counts destinations that are symlinks, as it counts files.
#[test(compio::test)]
async fn the_conflict_count_includes_destination_symlinks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    fs::write(from.join("b.txt"), b"b")?;
    fs::write(dst.join("a.txt"), b"old")?;
    symlink(dir.path().join("missing"), dst.join("b.txt"))?;
    let counts = Rc::new(RefCell::new(Vec::new()));
    let ctx = Context::new(Controller::default()).on_replace({
        let counts = counts.clone();
        move |_op, count| {
            counts.borrow_mut().push(count);
            Box::pin(async { ReplaceResult::Skip(false) })
        }
    });

    let (result, _skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping each replace ends the copy without an error");
    assert_eq!(counts.borrow().first(), Some(&2));
    Ok(())
}

// Retry runs the copy again from the start, so something that appeared at the destination after
// the first attempt removed its own partial file is not removed when the retry fails.
#[test(compio::test)]
async fn a_retried_copy_keeps_a_destination_that_appeared_after_its_failure() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    let source = from.join("a.txt");
    fs::write(&source, b"a")?;
    let to = dst.join("a.txt");
    let asked = Rc::new(Cell::new(0));
    let ctx = Context::new(Controller::default())
        .on_progress({
            let source = source.clone();
            move |_op, _progress| {
                _ = fs::remove_file(&source);
            }
        })
        .on_error({
            let (asked, to) = (asked.clone(), to.clone());
            move |_failure| {
                asked.set(asked.get() + 1);
                let resolution = if asked.get() == 1 {
                    mkfifo(&to).expect("the destination folder is writable");
                    ErrorResolution::Retry
                } else {
                    ErrorResolution::Skip(false)
                };
                Box::pin(async move { resolution })
            }
        });

    let (result, _skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the failed item lets the copy end");
    assert_eq!(asked.get(), 2);
    assert!(fs::symlink_metadata(&to)?.file_type().is_fifo());
    Ok(())
}

/// A source folder holding `a.txt`, and a folder that a destination link can point at.
fn folder_with_a_file_and_a_target(dir: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let from = dir.join("src");
    fs::create_dir(&from)?;
    fs::write(from.join("a.txt"), b"a")?;
    let target = dir.join("target");
    fs::create_dir(&target)?;
    Ok((from, target))
}

#[test(compio::test)]
async fn a_folder_onto_a_symlink_to_a_folder_asks_and_keeps_it_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, target) = folder_with_a_file_and_a_target(dir.path())?;
    let link = dir.path().join("link");
    symlink(&target, &link)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, _skipped) = run(ctx, &from, &link, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(asked.get(), 1);
    assert_eq!(fs::read_link(&link)?, target);
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

#[test(compio::test)]
async fn replacing_a_symlink_to_a_folder_makes_a_folder_and_leaves_the_target() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, target) = folder_with_a_file_and_a_target(dir.path())?;
    let link = dir.path().join("link");
    symlink(&target, &link)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Replace(false),
    );

    let (result, _skipped) = run(ctx, &from, &link, Method::Copy).await;

    result.expect("the copy replaces the link");
    assert_eq!(asked.get(), 1);
    assert!(!fs::symlink_metadata(&link)?.file_type().is_symlink());
    assert_eq!(fs::read(link.join("a.txt"))?, b"a");
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

#[test(compio::test)]
async fn a_folder_move_onto_a_symlink_to_a_folder_keeps_its_source_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, target) = folder_with_a_file_and_a_target(dir.path())?;
    let link = dir.path().join("link");
    symlink(&target, &link)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, _skipped) = run(
        ctx,
        &from,
        &link,
        Method::Move {
            cross_device_copy: false,
        },
    )
    .await;

    result.expect("skipping the replace ends the move without an error");
    assert_eq!(asked.get(), 1);
    assert_eq!(fs::read_link(&link)?, target);
    assert_eq!(fs::read(from.join("a.txt"))?, b"a");
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

#[test(compio::test)]
async fn a_folder_onto_a_dangling_symlink_asks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, _target) = folder_with_a_file_and_a_target(dir.path())?;
    let link = dir.path().join("link");
    let missing = dir.path().join("missing");
    symlink(&missing, &link)?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, skipped) = run(ctx, &from, &link, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(asked.get(), 1);
    assert!(skipped.is_empty());
    assert_eq!(fs::read_link(&link)?, missing);
    Ok(())
}

// A symlink to a folder deeper in the tree asks as well, and Skip leaves everything under it.
#[test(compio::test)]
async fn a_nested_folder_onto_a_symlink_to_a_folder_asks_once_and_skips_its_contents()
-> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, target) = folder_with_a_file_and_a_target(dir.path())?;
    fs::create_dir_all(from.join("sub/deeper"))?;
    fs::write(from.join("sub/b.txt"), b"b")?;
    fs::write(from.join("sub/deeper/c.txt"), b"c")?;
    let dst = dir.path().join("dst");
    fs::create_dir(&dst)?;
    symlink(&target, dst.join("sub"))?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(asked.get(), 1);
    assert!(skipped.is_empty());
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a");
    assert_eq!(fs::read_link(dst.join("sub"))?, target);
    assert_eq!(fs::read_dir(&target)?.count(), 0);
    Ok(())
}

/// Copies or moves `from` to `to`, answering Skip to each Replace dialog, and returns the
/// count each dialog was given.
async fn conflict_counts(from: &Path, to: &Path, method: Method) -> Vec<usize> {
    let counts = Rc::new(RefCell::new(Vec::new()));
    let ctx = Context::new(Controller::default()).on_replace({
        let counts = counts.clone();
        move |_op, count| {
            counts.borrow_mut().push(count);
            Box::pin(async { ReplaceResult::Skip(false) })
        }
    });
    let (result, _skipped) = run(ctx, from, to, method).await;
    result.expect("skipping each replace ends the operation without an error");
    counts.take()
}

// The count beside Apply to all counts a folder whose destination is a symlink, as it counts a
// file, and not a folder that merges into a real one.
#[test(compio::test)]
async fn the_conflict_count_includes_a_folder_onto_a_symlink() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::create_dir(from.join("sub"))?;
    fs::write(from.join("a.txt"), b"a")?;
    fs::write(dst.join("a.txt"), b"old")?;
    symlink(dir.path().join("missing"), dst.join("sub"))?;

    let counts = conflict_counts(&from, &dst, Method::Copy).await;

    assert_eq!(counts.first(), Some(&2));
    Ok(())
}

// Skipping a nested folder in a move keeps it in the source, with the folder that holds it, and
// moves the rest.
#[test(compio::test)]
async fn a_move_that_skips_a_nested_folder_onto_a_symlink_keeps_the_folder_above_it()
-> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, target) = folder_with_a_file_and_a_target(dir.path())?;
    fs::create_dir(from.join("sub"))?;
    fs::write(from.join("sub/b.txt"), b"b")?;
    let dst = dir.path().join("dst");
    fs::create_dir(&dst)?;
    symlink(&target, dst.join("sub"))?;
    let asked = Rc::new(Cell::new(0));
    let ctx = answering_replace(
        Context::new(Controller::default()),
        &asked,
        ReplaceResult::Skip(false),
    );

    let (result, skipped) = run(
        ctx,
        &from,
        &dst,
        Method::Move {
            cross_device_copy: false,
        },
    )
    .await;

    result.expect("skipping the replace ends the move without an error");
    assert_eq!(asked.get(), 1);
    assert!(skipped.is_empty());
    assert_eq!(fs::read(from.join("sub/b.txt"))?, b"b");
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a");
    assert_eq!(fs::read_link(dst.join("sub"))?, target);
    Ok(())
}

// Nothing under a folder whose destination is a symlink is asked about, so the count beside
// Apply to all leaves it out.
#[test(compio::test)]
async fn the_conflict_count_leaves_out_what_lies_under_a_folder_onto_a_symlink() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, target) = folder_with_a_file_and_a_target(dir.path())?;
    fs::write(target.join("a.txt"), b"t")?;
    let link = dir.path().join("link");
    symlink(&target, &link)?;

    let counts = conflict_counts(&from, &link, Method::Copy).await;

    assert_eq!(counts, [1]);
    Ok(())
}

// A move counts a file and a symlink whose destinations are taken, and not its cleanup of the
// sources.
#[test(compio::test)]
async fn the_conflict_count_of_a_move_counts_its_files_and_symlinks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    symlink("anywhere", from.join("l"))?;
    fs::write(dst.join("a.txt"), b"old")?;
    fs::write(dst.join("l"), b"old")?;

    let counts = conflict_counts(
        &from,
        &dst,
        Method::Move {
            cross_device_copy: false,
        },
    )
    .await;

    assert_eq!(counts.first(), Some(&2));
    Ok(())
}
