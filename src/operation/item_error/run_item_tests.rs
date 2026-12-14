use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cosmic::iced::futures::future;
use test_log::test;

use super::{
    AttemptMode, ErrorPolicy, ErrorResolution, ItemAction, ItemFailure, OnError, retry_operations,
    run_item,
};
use crate::operation::{Controller, Operation};
use crate::trash::{TrashItem, TrashItemSize};

/// An `OnError` that answers each failure with what `answer` returns.
fn answering(answer: impl Fn(&ItemFailure) -> ErrorResolution + 'static) -> impl OnError {
    move |failure| {
        let resolution = answer(failure);
        Box::pin(async move { resolution })
    }
}

/// Answers each failure with the next of `answers` (Cancel once they run out) and counts how
/// often it was asked.
fn scripted(answers: Vec<ErrorResolution>) -> (impl OnError, Rc<Cell<usize>>) {
    let asked = Rc::new(Cell::new(0));
    let answers = RefCell::new(VecDeque::from(answers));
    let counter = asked.clone();
    let on_error = answering(move |_| {
        counter.set(counter.get() + 1);
        answers
            .borrow_mut()
            .pop_front()
            .unwrap_or(ErrorResolution::Cancel)
    });
    (on_error, asked)
}

async fn always_failing() -> Result<(), Box<dyn Error>> {
    Err("it failed".into())
}

fn item() -> PathBuf {
    PathBuf::from("/some/item")
}

// A failure the user skips is recorded under the item's path and action, and the item is not
// reported as done.
#[test(compio::test)]
async fn a_skipped_item_is_recorded_with_its_action() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(vec![ErrorResolution::Skip(false)]);

    let done = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::PermanentlyDelete,
        &item(),
        |_| always_failing(),
    )
    .await
    .expect("a skipped item does not end the operation");

    assert!(!done);
    assert_eq!(asked.get(), 1);
    let failures = policy.into_skipped();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].path, item());
    assert_eq!(failures[0].action, ItemAction::PermanentlyDelete);
    assert_eq!(failures[0].message, "it failed");
}

// Skip with Apply to all skips every later failure without asking again.
#[test(compio::test)]
async fn skip_with_apply_to_all_asks_once() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(vec![ErrorResolution::Skip(true)]);

    for name in ["a", "b", "c"] {
        let done = run_item(
            &controller,
            &mut policy,
            &on_error,
            &ItemAction::Delete,
            Path::new(name),
            |_| always_failing(),
        )
        .await
        .expect("a skipped item does not end the operation");
        assert!(!done);
    }

    assert_eq!(asked.get(), 1);
    assert_eq!(policy.into_skipped().len(), 3);
}

// Retry runs the item again, and it is done once its cause is gone.
#[test(compio::test)]
async fn retry_runs_the_item_again_until_it_succeeds() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(vec![ErrorResolution::Retry]);
    let attempts = Cell::new(0);

    let done = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Delete,
        &item(),
        |_| {
            attempts.set(attempts.get() + 1);
            let attempt = attempts.get();
            async move {
                if attempt == 1 {
                    Err("not yet".into())
                } else {
                    Ok(())
                }
            }
        },
    )
    .await
    .expect("a retried item that succeeds ends no operation");

    assert!(done);
    assert_eq!((attempts.get(), asked.get()), (2, 1));
    assert!(policy.into_skipped().is_empty());
}

// Cancel in the dialog ends the operation as cancelled, not failed.
#[test(compio::test)]
async fn a_cancel_answer_ends_the_operation_cancelled() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, _) = scripted(vec![ErrorResolution::Cancel]);

    let result = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Delete,
        &item(),
        |_| always_failing(),
    )
    .await;

    assert!(result.is_err());
    assert!(controller.is_cancelled());
    assert!(!controller.is_failed());
}

// A cancel made while the dialog was open wins over the answer, whichever it is.
#[test(compio::test)]
async fn a_cancel_made_while_asked_beats_the_answer() {
    for answer in [
        ErrorResolution::Skip(false),
        ErrorResolution::Retry,
        ErrorResolution::DeletePermanently,
    ] {
        let controller = Controller::default();
        let mut policy = ErrorPolicy::default();
        let cancelling = controller.clone();
        let on_error = answering(move |_| {
            cancelling.cancel();
            answer
        });
        let attempts = Cell::new(0);

        let result = run_item(
            &controller,
            &mut policy,
            &on_error,
            &ItemAction::Delete,
            &item(),
            |_| {
                attempts.set(attempts.get() + 1);
                always_failing()
            },
        )
        .await;

        assert!(result.is_err(), "answer {answer:?} ended the operation");
        assert_eq!(attempts.get(), 1, "answer {answer:?} ran the item again");
        assert!(policy.into_skipped().is_empty());
        assert!(controller.is_cancelled());
    }
}

// A cancel made during an attempt that then fails ends the operation without a question.
#[test(compio::test)]
async fn a_cancel_made_during_a_failing_attempt_asks_nothing() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(vec![ErrorResolution::Skip(false)]);
    let cancelling = controller.clone();

    let result = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Delete,
        &item(),
        |_| {
            cancelling.cancel();
            always_failing()
        },
    )
    .await;

    assert!(result.is_err());
    assert_eq!(asked.get(), 0);
    assert!(controller.is_cancelled());
}

// A pause made while the dialog was open holds the answer until the operation resumes.
#[test(compio::test)]
async fn a_pause_made_while_asked_holds_the_answer_until_resume() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let pausing = controller.clone();
    let on_error = answering(move |_| {
        pausing.pause();
        ErrorResolution::Skip(false)
    });
    let resumed = Cell::new(false);

    let run = async {
        let done = run_item(
            &controller,
            &mut policy,
            &on_error,
            &ItemAction::Delete,
            &item(),
            |_| always_failing(),
        )
        .await;
        (done, resumed.get())
    };
    let resume = async {
        controller.until_paused().await;
        resumed.set(true);
        controller.unpause();
    };
    let ((done, resumed_when_done), ()) = future::join(run, resume).await;

    assert_eq!(done.expect("the skip applies after the resume"), false);
    assert!(
        resumed_when_done,
        "the answer was applied before the resume"
    );
}

// A cancel made before an attempt, as during the item before it, runs no attempt.
#[test(compio::test)]
async fn a_cancel_made_before_an_attempt_runs_nothing() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(Vec::new());
    let attempts = Cell::new(0);
    controller.cancel();

    let result = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::PermanentlyDelete,
        &item(),
        |_| {
            attempts.set(attempts.get() + 1);
            future::ready(Ok::<(), Box<dyn Error>>(()))
        },
    )
    .await;

    assert!(result.is_err());
    assert_eq!((attempts.get(), asked.get()), (0, 0));
    assert!(controller.is_cancelled());
}

// A pause holds the next attempt until the operation resumes.
#[test(compio::test)]
async fn a_pause_holds_the_next_attempt_until_resume() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, _) = scripted(Vec::new());
    let attempts = Cell::new(0);
    controller.pause();
    let path = item();

    let run = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Delete,
        &path,
        |_| {
            attempts.set(attempts.get() + 1);
            future::ready(Ok::<(), Box<dyn Error>>(()))
        },
    );
    let resume = async {
        controller.until_paused().await;
        let attempts_while_paused = attempts.get();
        controller.unpause();
        attempts_while_paused
    };
    let (done, attempts_while_paused) = future::join(run, resume).await;

    assert!(done.expect("the resumed item runs"));
    assert_eq!((attempts_while_paused, attempts.get()), (0, 1));
}

fn trash_item(trashed: &str, original: &str) -> TrashItem {
    TrashItem::for_test(
        PathBuf::from(trashed),
        PathBuf::from(original),
        TrashItemSize::Entries(0),
    )
}

fn failure(action: ItemAction, path: &str) -> ItemFailure {
    ItemFailure {
        action,
        path: PathBuf::from(path),
        to: PathBuf::from(path),
        message: String::new(),
        removal: false,
    }
}

// Delete and permanently delete go again over the paths that were skipped, in the order they
// failed.
#[test]
fn retry_of_a_delete_lists_the_skipped_paths() {
    let skipped = [
        failure(ItemAction::Delete, "/b"),
        failure(ItemAction::Delete, "/a"),
    ];

    assert_eq!(
        retry_operations(
            &Operation::Delete {
                paths: vec!["/a".into(), "/b".into(), "/c".into()]
            },
            &skipped
        ),
        [Operation::Delete {
            paths: vec!["/b".into(), "/a".into()]
        }]
    );
    assert_eq!(
        retry_operations(
            &Operation::PermanentlyDelete {
                paths: vec!["/a".into(), "/b".into(), "/c".into()].into()
            },
            &skipped
        ),
        [Operation::PermanentlyDelete {
            paths: vec!["/b".into(), "/a".into()].into()
        }]
    );
}

// Two trashed items of one path are told apart: only the skipped one goes again.
#[test]
fn retry_of_trash_operations_runs_only_the_skipped_item() {
    let older = trash_item("/trash/files/doc", "/home/doc");
    let newer = trash_item("/trash/files/doc.2", "/home/doc");
    let skipped = [failure(
        ItemAction::DeleteFromTrash(newer.clone()),
        "/home/doc",
    )];
    let restore_skipped = [failure(ItemAction::Restore(newer.clone()), "/home/doc")];

    assert_eq!(
        retry_operations(
            &Operation::DeleteTrash {
                items: vec![older.clone(), newer.clone()]
            },
            &skipped
        ),
        [Operation::DeleteTrash {
            items: vec![newer.clone()]
        }]
    );
    assert_eq!(
        retry_operations(
            &Operation::Restore {
                items: vec![older, newer.clone()]
            },
            &restore_skipped
        ),
        [Operation::Restore { items: vec![newer] }]
    );
}

// Delete permanently runs the item again for good.
#[test(compio::test)]
async fn delete_permanently_runs_the_item_again_for_good() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(vec![ErrorResolution::DeletePermanently]);
    let modes = RefCell::new(Vec::new());

    let done = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Delete,
        &item(),
        |mode| {
            modes.borrow_mut().push(mode);
            async move {
                if mode == AttemptMode::Normal {
                    Err("the trash cannot take it".into())
                } else {
                    Ok(())
                }
            }
        },
    )
    .await
    .expect("the permanent delete does not end the operation");

    assert!(done);
    assert_eq!(asked.get(), 1);
    assert_eq!(
        *modes.borrow(),
        [AttemptMode::Normal, AttemptMode::Permanently]
    );
    assert!(policy.into_skipped().is_empty());
}

// A failure of the permanent delete that Delete permanently started is asked about and skipped
// as a permanent delete, not as the delete to the Trash it began as.
#[test(compio::test)]
async fn a_failed_permanent_delete_is_skipped_as_a_permanent_delete() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, asked) = scripted(vec![
        ErrorResolution::DeletePermanently,
        ErrorResolution::Skip(false),
    ]);

    let done = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Delete,
        &item(),
        |_| always_failing(),
    )
    .await
    .expect("a skipped item does not end the operation");

    assert!(!done);
    assert_eq!(asked.get(), 2);
    let failures = policy.into_skipped();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].action, ItemAction::PermanentlyDelete);
}

// Only a delete to the Trash can turn into a permanent delete; elsewhere the answer is a retry.
#[test(compio::test)]
async fn delete_permanently_is_a_retry_for_any_other_action() {
    let controller = Controller::default();
    let mut policy = ErrorPolicy::default();
    let (on_error, _) = scripted(vec![ErrorResolution::DeletePermanently]);
    let modes = RefCell::new(Vec::new());

    let done = run_item(
        &controller,
        &mut policy,
        &on_error,
        &ItemAction::Restore(trash_item("/trash/files/a", "/home/a")),
        &item(),
        |mode| {
            modes.borrow_mut().push(mode);
            let first = modes.borrow().len() == 1;
            async move { if first { Err("not yet".into()) } else { Ok(()) } }
        },
    )
    .await
    .expect("the retry succeeds");

    assert!(done);
    assert_eq!(*modes.borrow(), [AttemptMode::Normal, AttemptMode::Normal]);
}

// Retry skipped never deletes for good on its own: a delete retries every skipped item as a
// delete to the Trash, also one whose permanent delete failed.
#[test]
fn retry_of_a_delete_never_deletes_permanently() {
    let skipped = [
        failure(ItemAction::Delete, "/a"),
        failure(ItemAction::PermanentlyDelete, "/b"),
    ];

    assert_eq!(
        retry_operations(
            &Operation::Delete {
                paths: vec!["/a".into(), "/b".into()]
            },
            &skipped
        ),
        [Operation::Delete {
            paths: vec!["/a".into(), "/b".into()]
        }]
    );
}

// Empty trash retries the items it skipped as a delete from the Trash, since it holds no list of
// its own.
#[test]
fn retry_of_an_empty_trash_deletes_the_skipped_items_from_the_trash() {
    let first = trash_item("/trash/files/a", "/home/a");
    let second = trash_item("/trash/files/b", "/home/b");
    let skipped = [
        failure(ItemAction::DeleteFromTrash(second.clone()), "/home/b"),
        failure(ItemAction::DeleteFromTrash(first.clone()), "/home/a"),
    ];

    assert_eq!(
        retry_operations(&Operation::EmptyTrash, &skipped),
        [Operation::DeleteTrash {
            items: vec![second, first]
        }]
    );
    assert!(retry_operations(&Operation::EmptyTrash, &[]).is_empty());
}
