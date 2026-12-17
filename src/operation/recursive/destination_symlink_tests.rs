use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{self, Write};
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

// A moved file whose destination is already another name of it, in another folder, is only
// removed from where it was, unasked, so the count beside Apply to all leaves it out.
#[test(compio::test)]
async fn the_conflict_count_leaves_out_a_destination_that_is_a_link_of_its_source() -> io::Result<()>
{
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    fs::write(from.join("b.txt"), b"b")?;
    fs::hard_link(from.join("a.txt"), dst.join("a.txt"))?;
    fs::write(dst.join("b.txt"), b"old")?;

    let counts = conflict_counts(
        &from,
        &dst,
        Method::Move {
            cross_device_copy: true,
        },
    )
    .await;

    assert_eq!(counts, [1]);
    assert!(!from.join("a.txt").exists());
    assert_eq!(fs::read(dst.join("a.txt"))?, b"a");
    Ok(())
}

// A move onto a symbolic link to its own source asks about it, as about any symbolic link there:
// the link holds no name of the file, so nothing would keep it once the source went.
#[test(compio::test)]
async fn a_move_onto_a_symlink_to_its_own_source_asks_and_keeps_it_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    symlink(from.join("a.txt"), dst.join("a.txt"))?;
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
    assert_eq!(fs::read(from.join("a.txt"))?, b"a");
    Ok(())
}

// A move onto a file of its name asks about it also when the source has another link elsewhere:
// only a link at the destination itself keeps the file once the source goes.
#[test(compio::test)]
async fn a_move_of_a_linked_file_onto_another_file_asks_and_keeps_it_on_skip() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    fs::create_dir(dir.path().join("other"))?;
    fs::hard_link(from.join("a.txt"), dir.path().join("other/a.txt"))?;
    fs::write(dst.join("a.txt"), b"old")?;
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
    assert_eq!(fs::read(from.join("a.txt"))?, b"a");
    assert_eq!(fs::read(dst.join("a.txt"))?, b"old");
    Ok(())
}

// An item at the name of one that the operation placed is kept beside it unasked, so the count
// beside Apply to all leaves it out.
#[test(compio::test)]
async fn the_conflict_count_leaves_out_what_meets_a_placed_item() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (from, dst) = folders(dir.path())?;
    fs::write(from.join("a.txt"), b"a")?;
    fs::write(from.join("b.txt"), b"b")?;
    fs::write(dst.join("a.txt"), b"placed")?;
    fs::write(dst.join("b.txt"), b"old")?;
    let counts = Rc::new(RefCell::new(Vec::new()));
    let ctx = Context::new(Controller::default())
        .placed([dst.join("a.txt")])
        .on_replace({
            let counts = counts.clone();
            move |_op, count| {
                counts.borrow_mut().push(count);
                Box::pin(async { ReplaceResult::Skip(false) })
            }
        });

    let (result, _skipped) = run(ctx, &from, &dst, Method::Copy).await;

    result.expect("skipping the replace ends the copy without an error");
    assert_eq!(counts.take(), [1]);
    assert_eq!(fs::read(dst.join("a.txt"))?, b"placed");
    Ok(())
}

// An item is the operation's own when it, or a folder above it, is one that the operation placed,
// also under a name that differs only in letter case, which a drive that ignores case holds as the
// same item; a folder that holds a placed item, or an item beside one, is not.
#[test]
fn placed_holds_a_placed_item_or_a_folder_above_it_in_any_case() {
    let mut placed = super::Placed::default();
    for path in ["/d/Report.txt", "/d/Sub"] {
        placed.insert(PathBuf::from(path));
    }
    for (path, own) in [
        ("/d/Report.txt", true),
        ("/d/report.txt", true),
        ("/d/Sub", true),
        ("/d/sub/deeper/a.txt", true),
        ("/d", false),
        ("/d/Report.txt.bak", false),
        ("/d/other.txt", false),
    ] {
        assert_eq!(placed.holds_at_or_above(Path::new(path)), own, "{path}");
    }
}

// A name that differs only in letter case from a placed item is that item where its folder lists
// one entry of the two spellings, as a drive that ignores case does, and another item where the
// folder lists both.
#[test]
fn placed_tells_a_second_spelling_apart_only_where_its_folder_lists_both() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (placed_path, other_spelling) =
        (dir.path().join("Report.txt"), dir.path().join("report.txt"));
    fs::write(&placed_path, b"placed")?;
    let mut placed = super::Placed::default();
    placed.insert(placed_path);
    assert!(placed.holds_at_or_above(&other_spelling));

    fs::write(&other_spelling, b"there before")?;
    if fs::read_dir(dir.path())?.count() < 2 {
        writeln!(
            io::stderr(),
            "skipped: the temporary drive ignores letter case"
        )?;
        return Ok(());
    }
    assert!(!placed.holds_at_or_above(&other_spelling));
    Ok(())
}

// A second spelling of a placed item that its folder does not list is that item, even beside an
// entry that differs from the placed name only by an invisible character, which a drive that ignores
// letter case but not such characters lists as another item.
#[test]
fn placed_holds_a_second_spelling_its_folder_does_not_list() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("a.txt"), b"placed")?;
    fs::write(dir.path().join("a\u{200B}.txt"), b"there before")?;
    let mut placed = super::Placed::default();
    placed.insert(dir.path().join("a.txt"));
    assert!(placed.holds_at_or_above(&dir.path().join("A.txt")));
    Ok(())
}

// An item under a folder whose name differs only in letter case from the folder of a placed item
// is another item where the folder above lists both folder names, as a drive that tells case apart
// does.
#[test]
fn placed_tells_apart_an_item_under_a_second_spelling_of_its_folder() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (upper, lower) = (dir.path().join("Sub"), dir.path().join("sub"));
    fs::create_dir(&upper)?;
    if lower.exists() {
        writeln!(
            io::stderr(),
            "skipped: the temporary drive ignores letter case"
        )?;
        return Ok(());
    }
    fs::create_dir(&lower)?;
    fs::write(upper.join("x.txt"), b"placed")?;
    fs::write(lower.join("x.txt"), b"there before")?;
    let mut placed = super::Placed::default();
    placed.insert(upper.join("x.txt"));
    assert!(!placed.holds_at_or_above(&lower.join("x.txt")));
    Ok(())
}

// A folder that lists another spelling of a placed folder's name than the one the operation wrote
// under, as a drive that ignores letter case lists the folder that was there before, holds the
// two spellings as one folder.
#[test]
fn placed_holds_an_item_under_the_spelling_that_its_folder_lists() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("SUB"))?;
    fs::write(dir.path().join("SUB").join("x.txt"), b"placed")?;
    let mut placed = super::Placed::default();
    placed.insert(dir.path().join("Sub").join("x.txt"));
    assert!(placed.holds_at_or_above(&dir.path().join("SUB").join("x.txt")));
    Ok(())
}

// Each spelling of one name that the operation placed is its own, whichever it placed first, as on
// a drive that tells letter case apart, where the two are items of their own.
#[test]
fn placed_holds_each_placed_spelling_of_one_name() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let (upper, lower) = (dir.path().join("A.txt"), dir.path().join("a.txt"));
    fs::write(&upper, b"first")?;
    fs::write(&lower, b"second")?;
    if fs::read_dir(dir.path())?.count() < 2 {
        writeln!(
            io::stderr(),
            "skipped: the temporary drive ignores letter case"
        )?;
        return Ok(());
    }
    let mut placed = super::Placed::default();
    placed.insert(upper.clone());
    placed.insert(lower.clone());
    for path in [&upper, &lower] {
        assert!(placed.holds_at_or_above(path), "{}", path.display());
    }
    Ok(())
}

// Where the kernel reports no mount ids, two entries are not known to share a mount, so a file
// mounted over a name is not taken for another link of it, whose removal would lose the file.
#[test]
fn missing_mount_ids_are_not_one_mount() {
    assert!(!super::one_mount(None, None));
}
