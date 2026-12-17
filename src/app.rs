// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use crate::trash::TrashItem;
use cosmic::app::{self, Core, Task, context_drawer};
use cosmic::core::Auto;
use cosmic::cosmic_config::{self, ConfigSet};
use cosmic::iced::clipboard::dnd::DndAction;
use cosmic::iced::core::SmolStr;
use cosmic::iced::core::widget::operation::focusable::unfocus;
use cosmic::iced::futures::{self, SinkExt};
use cosmic::iced::keyboard::key::Physical;
use cosmic::iced::keyboard::{Event as KeyEvent, Key, Modifiers};
#[cfg(all(feature = "wayland", feature = "desktop-applet"))]
use cosmic::iced::platform_specific::shell::wayland::commands::overlap_notify::overlap_notify;
use cosmic::iced::runtime::{clipboard, task};
use cosmic::iced::widget::button::focus;
use cosmic::iced::widget::scrollable;
use cosmic::iced::widget::scrollable::AbsoluteOffset;
use cosmic::iced::window::{self, Event as WindowEvent, Id as WindowId};
use cosmic::iced::{self, Alignment, Event, Length, Size, Subscription, event, mouse, stream};
#[cfg(all(feature = "wayland", feature = "desktop-applet"))]
use cosmic::iced::{
    Limits, Point, Rectangle,
    event::wayland::{Event as WaylandEvent, OutputEvent, OverlapNotifyEvent},
    platform_specific::runtime::wayland::layer_surface::{
        IcedMargin, IcedOutput, SctkLayerSurfaceSettings,
    },
    platform_specific::shell::wayland::commands::layer_surface::{
        Anchor, KeyboardInteractivity, Layer, destroy_layer_surface,
    },
};
use cosmic::widget::about::About;
use cosmic::widget::dnd_destination::DragId;
use cosmic::widget::menu::action::MenuAction;
use cosmic::widget::menu::key_bind::KeyBind;
use cosmic::widget::segmented_button::{self, Entity, ReorderEvent};
use cosmic::widget::{self, icon, settings, space};
use cosmic::{Application, ApplicationExt, Element, cosmic_theme, executor, surface, theme};
#[cfg(feature = "desktop")]
use i18n_embed::LanguageLoader;
use mime_guess::Mime;
use notify_debouncer_full::notify::event::{EventKind, ModifyKind};
use notify_debouncer_full::notify::{self, RecommendedWatcher};
use notify_debouncer_full::{DebouncedEvent, Debouncer, RecommendedCache, new_debouncer};
use rustc_hash::{FxHashMap, FxHashSet};
use slotmap::Key as SlotMapKey;
use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::{self, Duration, Instant};
use std::{env, fmt, fs, io, process};
use tokio::sync::mpsc;
#[cfg(all(feature = "wayland", feature = "desktop-applet"))]
use wayland_client::{Proxy, protocol::wl_output::WlOutput};

use crate::clipboard::{
    ClipboardCache, ClipboardCopy, ClipboardKind, ClipboardPaste, ClipboardPasteImage,
    ClipboardPasteText, ClipboardPasteVideo,
};
use crate::config::{
    AppTheme, Config, DesktopConfig, Favorite, IconSizes, State, TIME_CONFIG_ID, TabConfig,
    TimeConfig, TypeToSearch,
};
use crate::dialog::{Dialog, DialogKind, DialogMessage, DialogResult, DialogSettings};
use crate::item::{Item, ItemMetadata};
use crate::key_bind::key_binds;
use crate::localize::LANGUAGE_SORTER;
use crate::location::{Location, SearchLocation};
use crate::mime_app::{self, MimeApp, MimeAppCache, MimeAppMatch};
use crate::mounter::{
    MOUNTERS, MounterAuth, MounterItem, MounterItems, MounterKey, MounterMessage,
};
use crate::operation::item_error::{self, ErrorResolution, ItemAction, ItemFailure};
use crate::operation::{
    Controller, Identity, Operation, OperationError, OperationErrorType, OperationSelection,
    ReplaceResult, identity,
};
use crate::spawn_detached::spawn_detached;
use crate::tab::{self, HOVER_DURATION, HeadingOptions, SORT_OPTION_FALLBACK, Tab};
use crate::trash::{Trash, TrashExt};
use crate::zoom::{zoom_in_view, zoom_out_view, zoom_to_default};
use crate::{FxOrderMap, context_action, fl, home_dir, menu, mime_icon};

static PERMANENT_DELETE_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("permanent-delete-button"));

static DELETE_TRASH_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("delete-trash-button"));

static CONFIRM_OPEN_WITH_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("confirm-open-with-button"));

static CONFIRM_CONTEXT_ACTION_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("confirm-context-action-button"));

static EMPTY_TRASH_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("empty-trash-button"));

static SET_EXECUTABLE_AND_LAUNCH_CONFIRM_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("set-executable-and-launch-confirm-button"));

static FAVORITE_PATH_ERROR_REMOVE_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("favorite-path-error-remove-button"));

static MOUNT_ERROR_TRY_AGAIN_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("mount-error-try-again-button"));

pub(crate) static REPLACE_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("replace-button"));

pub(crate) static ITEM_ERROR_RETRY_BUTTON_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("item-error-retry-button"));

/// Most recent completed/failed operations to retain for the history view.
const MAX_OPERATION_HISTORY: usize = 256;

/// Drop the oldest entries once an operation-history map exceeds [`MAX_OPERATION_HISTORY`]. The
/// maps are keyed by an ascending operation id, so the smallest keys are the oldest.
fn cap_operation_history<V>(history: &mut BTreeMap<u64, V>) {
    while history.len() > MAX_OPERATION_HISTORY {
        history.pop_first();
    }
}

/// Closes the in-progress notification off the UI thread.
#[cfg(feature = "notify")]
async fn close_notification(notification: Arc<std::sync::Mutex<notify_rust::NotificationHandle>>) {
    tokio::task::spawn_blocking(move || {
        //TODO: this is nasty
        let notification_mutex = Arc::try_unwrap(notification).unwrap();
        let notification = notification_mutex.into_inner().unwrap();
        notification.close();
    })
    .await
    .unwrap();
}

/// Shows a notification that operations failed, for a user who closed the window and so cannot see
/// the dialog that says it.
#[cfg(feature = "notify")]
async fn notify_failure(summary: String, body: String) {
    // A test must not show a notification on the desktop that runs it.
    if cfg!(test) {
        return;
    }
    let shown = tokio::task::spawn_blocking(move || {
        notify_rust::Notification::new()
            .summary(&summary)
            .body(&body)
            .show()
            .map(drop)
            .map_err(|err| err.to_string())
    })
    .await;
    match shown {
        Ok(Ok(())) => {}
        Ok(Err(err)) => log::warn!("failed to show the failure notification: {err}"),
        Err(err) => log::warn!("failed to run the failure notification task: {err}"),
    }
}

/// `relative` below `base`, which is `base` itself when it is empty (an exact path, with no
/// trailing separator).
fn join_relative(base: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(relative)
    }
}

/// Ends the process once the app may exit. Under test it panics instead, so that a test can tell
/// that the app exited, and an exit that a test does not expect fails it instead of ending the
/// whole test run with success.
fn exit_process() -> ! {
    if cfg!(test) {
        panic!("the app exited");
    }
    process::exit(0)
}

/// The retry an ExtractPassword dialog resolves to, or `None` when the failed operation
/// cannot be retried: evicted from the capped history, or not an extract.
fn retry_extract_with_password<C>(
    failed_operations: &BTreeMap<u64, (Operation, C, OperationError)>,
    id: u64,
    password: String,
) -> Option<Operation> {
    let (Operation::Extract { to, paths, .. }, _, err) = failed_operations.get(&id)? else {
        return None;
    };
    // The extract ran its archives in order and stopped at the one that needs the password, so the
    // ones before it were extracted or skipped; those skips are retried from the failed
    // operations' list instead. Without that archive among the paths, every archive is retried.
    let from = match &err.kind {
        OperationErrorType::PasswordRequired { archive, .. } => {
            paths.iter().position(|path| path == archive).unwrap_or(0)
        }
        _ => 0,
    };
    Some(Operation::Extract {
        to: to.clone(),
        paths: paths[from..].into(),
        password: Some(password),
    })
}

/// The text a failed operation shows and copies, or `None` when it has left the
/// failed-operations history.
fn failed_operation_text<C, E: fmt::Display>(
    failed_operations: &BTreeMap<u64, (Operation, C, E)>,
    id: u64,
) -> Option<String> {
    let (operation, _, err) = failed_operations.get(&id)?;
    Some(format!("{}\n{err}", operation.failed_text()))
}

/// The same text for several failed operations, skipping any that have left the history.
fn failed_operations_text<C, E: fmt::Display>(
    failed_operations: &BTreeMap<u64, (Operation, C, E)>,
    ids: &[u64],
) -> String {
    ids.iter()
        .filter_map(|id| failed_operation_text(failed_operations, *id))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn skipped_items(err: &OperationError) -> Option<&[ItemFailure]> {
    match &err.kind {
        OperationErrorType::Skipped { failures, .. } => Some(failures),
        OperationErrorType::PasswordRequired { skipped, .. } if !skipped.is_empty() => {
            Some(skipped)
        }
        OperationErrorType::Generic(_)
        | OperationErrorType::Failed { .. }
        | OperationErrorType::PasswordRequired { .. }
        | OperationErrorType::Cancelled { .. } => None,
    }
}

/// The failed-operations dialog's title, which says items were skipped only when every listed
/// operation still in the history skipped items rather than failing outright.
fn failed_operations_title<C>(
    failed_operations: &BTreeMap<u64, (Operation, C, OperationError)>,
    ids: &[u64],
) -> String {
    if failed_operations_all_skipped(failed_operations, ids) {
        fl!("items-skipped-title")
    } else {
        let operations = ids
            .iter()
            .filter(|id| failed_operations.contains_key(id))
            .count();
        fl!("failed-operations-title", operations = operations)
    }
}

/// Whether every listed operation still in the history skipped items rather than failing outright,
/// and at least one is.
fn failed_operations_all_skipped<C>(
    failed_operations: &BTreeMap<u64, (Operation, C, OperationError)>,
    ids: &[u64],
) -> bool {
    let mut listed = ids
        .iter()
        .filter_map(|id| failed_operations.get(id))
        .peekable();
    listed.peek().is_some() && listed.all(|(_, _, err)| skipped_items(err).is_some())
}

/// The operations that run again what the listed failed operations did not finish: an operation
/// that failed outright runs as it was, except a move that had moved some sources, which runs only
/// the others; one that skipped items runs those items again, also the items an extract skipped
/// before it stopped for a password; and one that was cancelled or has left the history adds none.
pub(crate) fn retry_failed<C>(
    failed_operations: &BTreeMap<u64, (Operation, C, OperationError)>,
    ids: &[u64],
) -> Vec<Operation> {
    ids.iter()
        .filter_map(|id| failed_operations.get(id))
        .flat_map(|(operation, _, err)| match &err.kind {
            OperationErrorType::Generic(_) => vec![operation.clone()],
            // The sources it moved are no longer where they were, so only the rest is retried.
            OperationErrorType::Failed { selection, .. } => match operation {
                Operation::Move {
                    paths,
                    to,
                    cross_device_copy,
                } => {
                    let rest: Vec<PathBuf> = paths
                        .iter()
                        .filter(|path| !selection.moved.contains(path))
                        .cloned()
                        .collect();
                    if rest.is_empty() {
                        Vec::new()
                    } else {
                        vec![Operation::Move {
                            paths: rest,
                            to: to.clone(),
                            cross_device_copy: *cross_device_copy,
                        }]
                    }
                }
                other => vec![other.clone()],
            },
            OperationErrorType::Skipped { failures, .. } => {
                item_error::retry_operations(operation, failures)
            }
            OperationErrorType::PasswordRequired { skipped, .. } => {
                item_error::retry_operations(operation, skipped)
            }
            OperationErrorType::Cancelled { .. } => Vec::new(),
        })
        .collect()
}

/// A delete to the Trash as its history entry keeps it: only what went to the Trash, or a
/// permanent delete when the user deleted every item for good instead.
fn without_permanent_deletes(operation: Operation, deleted: &[PathBuf]) -> Operation {
    match operation {
        Operation::Delete { paths } if !deleted.is_empty() => {
            let trashed: Vec<PathBuf> = paths
                .iter()
                .filter(|path| !deleted.contains(path))
                .cloned()
                .collect();
            if trashed.is_empty() {
                Operation::PermanentlyDelete {
                    paths: paths.into(),
                }
            } else {
                Operation::Delete { paths: trashed }
            }
        }
        other => other,
    }
}

/// The trash items that a delete trashed, from the candidates the Trash holds, each with the
/// identity of its stored copy: for a path reported with an identity, only the item of that path
/// whose copy has it, none when the item has left the Trash; for a path with no identity, the
/// newest item of the path, not an older one from the same place.
fn trash_items_of_delete(
    candidates: &[(TrashItem, Option<Identity>)],
    trashed: &[(PathBuf, Option<Identity>)],
) -> Vec<TrashItem> {
    trashed
        .iter()
        .filter_map(|(path, identity)| {
            let of_path = candidates
                .iter()
                .filter(|(item, _)| &item.original_path == path);
            match identity {
                Some(identity) => {
                    let found = of_path
                        .filter(|(_, stored)| stored.as_ref() == Some(identity))
                        .map(|(item, _)| item)
                        .next();
                    if found.is_none() {
                        log::warn!(
                            "the item trashed from {} is no longer in the Trash",
                            path.display()
                        );
                    }
                    found
                }
                None => of_path.fold(None::<&TrashItem>, |newest, (item, _)| match newest {
                    Some(kept) if item.time_deleted < kept.time_deleted => Some(kept),
                    _ => Some(item),
                }),
            }
            .cloned()
        })
        .collect()
}

/// The trash items of the paths a delete reported, each with the identity of its stored copy,
/// which the delete's rename kept.
fn trash_candidates(
    items: &[Item],
    trashed: &[(PathBuf, Option<Identity>)],
) -> Vec<(TrashItem, Option<Identity>)> {
    items
        .iter()
        .filter_map(|item| match &item.metadata {
            ItemMetadata::Trash { entry, .. }
                if trashed.iter().any(|(path, _)| path == &entry.original_path) =>
            {
                Some((
                    entry.clone(),
                    item.path_opt().and_then(|stored| identity(stored)),
                ))
            }
            _ => None,
        })
        .collect()
}

/// The dialog title for an item that an operation of the kind `action` could not process.
fn item_error_title(action: &ItemAction, filename: &str) -> String {
    match action {
        ItemAction::CopyMove => fl!("item-error-title", filename = filename),
        ItemAction::Delete => fl!("item-error-delete-title", filename = filename),
        ItemAction::PermanentlyDelete => {
            fl!("item-error-permanently-delete-title", filename = filename)
        }
        ItemAction::DeleteFromTrash(_) => {
            fl!("item-error-delete-from-trash-title", filename = filename)
        }
        ItemAction::Restore(_) => fl!("item-error-restore-title", filename = filename),
        ItemAction::Extract => fl!("item-error-extract-title", filename = filename),
        ItemAction::Compress => fl!("item-error-compress-title", filename = filename),
    }
}

/// What a batch of watcher events did to a tab's listing.
enum ListingChange {
    /// Entries were added, removed or renamed: the listing has to be read again.
    Structural,
    /// Listed entries were written to: only their own metadata is out of date.
    Entries(Vec<PathBuf>),
    /// Nothing the tab displays changed.
    None,
}

/// Work out what a debounced batch of watcher events means for the tab listing `dir`.
fn classify_events(events: &[DebouncedEvent], dir: &Path) -> ListingChange {
    let mut written = Vec::new();
    for event in events {
        let touches_dir = event.paths.iter().any(|path| path.starts_with(dir));
        if !touches_dir {
            continue;
        }
        match event.kind {
            // Opening or reading a file leaves the listing alone.
            EventKind::Access(_) => {}
            EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_)) => {
                if event.paths.iter().any(|path| {
                    path.parent() == Some(dir)
                        && path.file_name().is_some_and(|name| name == ".hidden")
                }) {
                    return ListingChange::Structural;
                }
                written.extend(
                    event
                        .paths
                        .iter()
                        .filter(|path| path.parent() == Some(dir))
                        .cloned(),
                );
            }
            _ => return ListingChange::Structural,
        }
    }
    if written.is_empty() {
        ListingChange::None
    } else {
        ListingChange::Entries(written)
    }
}

/// What the footer's pause button offers for the pending operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PauseAllAction {
    /// Some running operation can pause.
    Pause,
    /// Only operations that cannot pause are running, and none is paused.
    Unavailable,
    /// No running operation can pause and one is paused, or none is pending.
    Resume,
}

fn pause_all_action<'a>(controllers: impl IntoIterator<Item = &'a Controller>) -> PauseAllAction {
    let (mut pending, mut paused, mut pausable) = (false, false, false);
    for controller in controllers {
        pending = true;
        if controller.is_paused() {
            paused = true;
        } else if controller.is_pausable() {
            pausable = true;
        }
    }
    if pausable {
        PauseAllAction::Pause
    } else if paused || !pending {
        PauseAllAction::Resume
    } else {
        PauseAllAction::Unavailable
    }
}

#[derive(Clone, Debug)]
pub enum Mode {
    App,
    Desktop,
}

#[derive(Clone, Debug)]
pub struct Flags {
    pub config_handler: Option<cosmic_config::Config>,
    pub config: Config,
    pub state_handler: Option<cosmic_config::Config>,
    pub state: State,
    pub mode: Mode,
    pub locations: Vec<Location>,
    pub uris: Vec<url::Url>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    About,
    AddToSidebar,
    Compress,
    Copy,
    CopyPath,
    CopyTo,
    Cut,
    CosmicSettingsDesktop,
    CosmicSettingsDisplays,
    CosmicSettingsWallpaper,
    DesktopViewOptions,
    Delete,
    EditHistory,
    EditLocation,
    Eject,
    EmptyTrash,
    #[cfg(feature = "desktop")]
    ExecEntryAction(u64, usize),
    ExtractHere,
    ExtractTo,
    Gallery,
    HistoryNext,
    HistoryPrevious,
    ItemDown,
    ItemLeft,
    ItemPageDown,
    ItemPageUp,
    ItemRight,
    ItemUp,
    LocationUp,
    MoveTo,
    NewFile,
    NewFolder,
    Open,
    OpenInNewTab,
    OpenInNewWindow,
    OpenItemLocation,
    OpenTerminal,
    OpenWith,
    RunContextAction(usize),
    Paste,
    PermanentlyDelete,
    Preview,
    Reload,
    RemoveFromRecents,
    Rename,
    RestoreFromTrash,
    SearchActivate,
    SelectFirst,
    SelectLast,
    SelectAll,
    SetSort(HeadingOptions, bool),
    Settings,
    TabClose,
    TabNew,
    TabNext,
    TabPrev,
    TabViewGrid,
    TabViewList,
    ToggleFoldersFirst,
    ToggleShowHidden,
    ToggleSort(HeadingOptions),
    WindowClose,
    WindowNew,
    ZoomDefault,
    ZoomIn,
    ZoomOut,
    Recents,
}

impl Action {
    const fn message(&self, entity_opt: Option<Entity>) -> Message {
        match self {
            Self::About => Message::ToggleContextPage(ContextPage::About),
            Self::AddToSidebar => Message::AddToSidebar(entity_opt),
            Self::Compress => Message::Compress(entity_opt),
            Self::Copy => Message::Copy(entity_opt),
            Self::CopyPath => Message::CopyPath(entity_opt),
            Self::CopyTo => Message::CopyTo(entity_opt),
            Self::Cut => Message::Cut(entity_opt),
            Self::CosmicSettingsDesktop => Message::CosmicSettings("desktop"),
            Self::CosmicSettingsDisplays => Message::CosmicSettings("displays"),
            Self::CosmicSettingsWallpaper => Message::CosmicSettings("wallpaper"),
            Self::Delete => Message::Delete(entity_opt),
            Self::DesktopViewOptions => Message::DesktopViewOptions,
            Self::EditHistory => Message::ToggleContextPage(ContextPage::EditHistory),
            Self::EditLocation => Message::TabMessage(entity_opt, tab::Message::EditLocationEnable),
            Self::Eject => Message::Eject,
            Self::EmptyTrash => Message::TabMessage(None, tab::Message::EmptyTrash),
            Self::ExtractHere => Message::ExtractHere(entity_opt),
            Self::ExtractTo => Message::ExtractTo(entity_opt),
            #[cfg(feature = "desktop")]
            Self::ExecEntryAction(snapshot, action) => Message::TabMessage(
                entity_opt,
                tab::Message::ExecEntryAction(*snapshot, *action),
            ),
            Self::Gallery => Message::TabMessage(entity_opt, tab::Message::GalleryToggle),
            Self::HistoryNext => Message::TabMessage(entity_opt, tab::Message::GoNext),
            Self::HistoryPrevious => Message::TabMessage(entity_opt, tab::Message::GoPrevious),
            Self::ItemDown => Message::TabMessage(entity_opt, tab::Message::ItemDown),
            Self::ItemLeft => Message::TabMessage(entity_opt, tab::Message::ItemLeft),
            Self::ItemPageDown => Message::TabMessage(entity_opt, tab::Message::ItemPageDown),
            Self::ItemPageUp => Message::TabMessage(entity_opt, tab::Message::ItemPageUp),
            Self::ItemRight => Message::TabMessage(entity_opt, tab::Message::ItemRight),
            Self::ItemUp => Message::TabMessage(entity_opt, tab::Message::ItemUp),
            Self::LocationUp => Message::TabMessage(entity_opt, tab::Message::LocationUp),
            Self::MoveTo => Message::MoveTo(entity_opt),
            Self::NewFile => Message::NewItem(entity_opt, false),
            Self::NewFolder => Message::NewItem(entity_opt, true),
            Self::Open => Message::TabMessage(entity_opt, tab::Message::Open(None)),
            Self::OpenInNewTab => Message::OpenInNewTab(entity_opt),
            Self::OpenInNewWindow => Message::OpenInNewWindow(entity_opt),
            Self::OpenItemLocation => Message::OpenItemLocation(entity_opt),
            Self::OpenTerminal => Message::OpenTerminal(entity_opt),
            Self::OpenWith => Message::OpenWithDialog(entity_opt),
            Self::RunContextAction(action) => {
                Message::TabMessage(entity_opt, tab::Message::RunContextAction(*action))
            }
            Self::Paste => Message::Paste(entity_opt),
            Self::PermanentlyDelete => Message::PermanentlyDelete(entity_opt),
            Self::Preview => Message::Preview(entity_opt),
            Self::Reload => Message::TabMessage(entity_opt, tab::Message::Reload),
            Self::RemoveFromRecents => Message::RemoveFromRecents(entity_opt),
            Self::Rename => Message::Rename(entity_opt),
            Self::RestoreFromTrash => Message::RestoreFromTrash(entity_opt),
            Self::SearchActivate => Message::SearchActivate,
            Self::SelectAll => Message::TabMessage(entity_opt, tab::Message::SelectAll),
            Self::SelectFirst => Message::TabMessage(entity_opt, tab::Message::SelectFirst),
            Self::SelectLast => Message::TabMessage(entity_opt, tab::Message::SelectLast),
            Self::SetSort(sort, dir) => {
                Message::TabMessage(entity_opt, tab::Message::SetSort(*sort, *dir))
            }
            Self::Settings => Message::ToggleContextPage(ContextPage::Settings),
            Self::TabClose => Message::TabClose(entity_opt),
            Self::TabNew => Message::TabNew,
            Self::TabNext => Message::TabNext,
            Self::TabPrev => Message::TabPrev,
            Self::TabViewGrid => Message::TabView(entity_opt, tab::View::Grid),
            Self::TabViewList => Message::TabView(entity_opt, tab::View::List),
            Self::ToggleFoldersFirst => Message::ToggleFoldersFirst,
            Self::ToggleShowHidden => Message::ToggleShowHidden,
            Self::ToggleSort(sort) => {
                Message::TabMessage(entity_opt, tab::Message::ToggleSort(*sort))
            }
            Self::WindowClose => Message::WindowClose,
            Self::WindowNew => Message::WindowNew,
            Self::ZoomDefault => Message::ZoomDefault(entity_opt),
            Self::ZoomIn => Message::ZoomIn(entity_opt),
            Self::ZoomOut => Message::ZoomOut(entity_opt),
            Self::Recents => Message::Recents,
        }
    }
}

impl MenuAction for Action {
    type Message = Message;

    fn message(&self) -> Message {
        self.message(None)
    }
}

#[derive(Clone, Debug)]
pub struct PreviewItem(pub Box<Item>);

impl PartialEq for PreviewItem {
    fn eq(&self, other: &Self) -> bool {
        self.0.location_opt == other.0.location_opt
    }
}

impl Eq for PreviewItem {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreviewKind {
    Custom(PreviewItem),
    Location(Location),
    Selected,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NavMenuAction {
    ClearRecents,
    EmptyTrash,
    Open(segmented_button::Entity),
    OpenWith(segmented_button::Entity),
    OpenInNewTab(segmented_button::Entity),
    OpenInNewWindow(segmented_button::Entity),
    Preview(segmented_button::Entity),
    RunContextAction(segmented_button::Entity, usize),
    RemoveFromSidebar(segmented_button::Entity),
    ChangeSidebarLabel(segmented_button::Entity),
}

impl MenuAction for NavMenuAction {
    type Message = cosmic::Action<Message>;

    fn message(&self) -> Self::Message {
        cosmic::Action::App(Message::NavMenuAction(*self))
    }
}

/// How a set of paths is to be opened, decided by sniffing their MIME types.
#[derive(Clone, Debug)]
pub enum OpenTargets {
    /// Every path is a supported archive, in the order they were given, for the extract dialog.
    Archives(Vec<PathBuf>),
    /// Paths grouped by MIME type, so one app can be passed a whole group at once.
    ByMime(FxHashMap<Mime, Vec<PathBuf>>),
}

impl OpenTargets {
    /// Sorts `paths` into what can open them, given the `mimes` sniffed for them in the same
    /// order. Grouping loses the caller's order, so the all-archive case keeps `paths` whole:
    /// the extract dialog presents them in the order they were selected.
    fn classify(paths: Vec<PathBuf>, mimes: Vec<Mime>) -> Self {
        let supported_archive_types = crate::archive::SUPPORTED_ARCHIVE_TYPES;
        if mimes
            .iter()
            .all(|mime| supported_archive_types.iter().copied().any(|t| *mime == t))
        {
            return Self::Archives(paths);
        }
        let mut groups: FxHashMap<Mime, Vec<PathBuf>> = FxHashMap::default();
        for (mime, path) in mimes.into_iter().zip(paths) {
            groups.entry(mime).or_default().push(path);
        }
        Self::ByMime(groups)
    }
}

fn write_unique_file(to: &Path, name: &str, data: &[u8]) -> io::Result<PathBuf> {
    use std::io::Write;

    let name_path = Path::new(name);
    let stem = name_path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = name_path.extension().map(|value| value.to_string_lossy());
    for index in 0u64.. {
        let candidate = if index == 0 {
            name.to_string()
        } else {
            let copied = format!("{stem} ({} {index})", fl!("copy_noun"));
            extension.as_ref().map_or_else(
                || copied.clone(),
                |extension| format!("{copied}.{extension}"),
            )
        };
        let path = to.join(candidate);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(data)?;
                return Ok(path);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::other("failed to allocate a pasted file name"))
}

/// Messages that are used specifically by our [`App`].
#[derive(Clone, Debug)]
pub enum Message {
    AddToSidebar(Option<Entity>),
    AppTheme(AppTheme),
    CloseToast(widget::ToastId),
    Compress(Option<Entity>),
    Config(Config),
    Copy(Option<Entity>),
    CopyPath(Option<Entity>),
    CopyText(String),
    CopyTo(Option<Entity>),
    CopyToResult(DialogResult),
    CosmicSettings(&'static str),
    Cut(Option<Entity>),
    Delete(Option<Entity>),
    DeleteClassified {
        trash_paths: Vec<PathBuf>,
        dialog_paths: Vec<PathBuf>,
    },
    DesktopConfig(DesktopConfig),
    DesktopViewOptions,
    DesktopDialogs(bool),
    DialogCancel,
    DialogComplete,
    /// A message of the dialog with this serial number, which the app ignores once that dialog has
    /// closed.
    ForDialog(u64, Box<Message>),
    Eject,
    FileDialogMessage(DialogMessage),
    DialogPush(DialogPage, Option<widget::Id>),
    DialogUpdate(DialogPage),
    DialogUpdateComplete(DialogPage),
    ExtractHere(Option<Entity>),
    ExtractTo(Option<Entity>),
    ExtractToResult(DialogResult),
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    Focused(window::Id),
    Key(window::Id, Modifiers, Key, Physical, Option<SmolStr>),
    LaunchUrl(String),
    MaybeExit,
    /// A failure notification was sent, or could not be.
    #[cfg(feature = "notify")]
    FailureNotified,
    PersistenceFlushed,
    MimeAppCacheLoaded(widget::Id, MimeAppCache),
    ModifiersChanged(window::Id, Modifiers),
    MounterItems(MounterKey, MounterItems),
    MountResult(MounterKey, MounterItem, Result<bool, String>),
    Mouse(window::Id, mouse::Button),
    MoveTo(Option<Entity>),
    MoveToResult(DialogResult),
    NavBarClose(Entity),
    NavBarContext(Entity),
    NavContextInfoLoaded(Entity, widget::Id, NavContextInfo),
    NavMenuAction(NavMenuAction),
    NavMenuOpenWith(PathBuf, Box<crate::item::Item>),
    NavSelectChecked {
        entity: Entity,
        tab_entity: Entity,
        request: widget::Id,
        exists: bool,
        is_dir: bool,
    },
    NavigationResolved {
        entity: Entity,
        request: widget::Id,
        target: Option<(Location, Option<PathBuf>)>,
    },
    NetworkAuth(MounterKey, String, MounterAuth, mpsc::Sender<MounterAuth>),
    NetworkDriveInput(String),
    NetworkDriveOpenEntityAfterMount {
        entity: Entity,
    },
    NavigationMounted {
        entity: Entity,
        tab_entity: Entity,
        request: widget::Id,
    },
    NetworkDriveOpenTabAfterMount {
        location: Location,
    },
    NetworkDriveSubmit,
    NetworkResult(MounterKey, String, Result<bool, String>),
    NewItem(Option<Entity>, bool),
    #[cfg(feature = "notify")]
    Notification(Option<Arc<std::sync::Mutex<notify_rust::NotificationHandle>>>),
    NotifyEvents(Vec<DebouncedEvent>),
    NotifyWatcher(WatcherWrapper),
    OpenTerminal(Option<Entity>),
    OpenFileClassified(OpenTargets),
    OpenLaunchLocations(Vec<(Location, Option<Vec<PathBuf>>)>),
    OpenInNewTab(Option<Entity>),
    OpenInNewWindow(Option<Entity>),
    OpenItemLocation(Option<Entity>),
    OpenWithBrowse,
    OpenWithDialog(Option<Entity>),
    OpenWithSelection(usize),
    OpenWithSearchClear,
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    Overlap(window::Id, OverlapNotifyEvent),
    Paste(Option<Entity>),
    PasteContents(PathBuf, ClipboardPaste),
    PasteImage(PathBuf),
    PasteImageContents(PathBuf, ClipboardPasteImage),
    PasteText(PathBuf),
    PasteTextContents(PathBuf, ClipboardPasteText),
    PasteVideo(PathBuf),
    PasteVideoContents(PathBuf, ClipboardPasteVideo),
    CheckClipboard,
    CheckClipboardImage,
    CheckClipboardVideo,
    CheckClipboardText,
    RetryCheckClipboard(ClipboardCache),
    ClipboardCached(ClipboardCache),
    PendingCancel(u64),
    PendingCancelAll,
    PendingComplete(u64, OperationSelection),
    PendingDismiss,
    PendingError(u64, OperationError),
    PendingResults(Vec<(u64, OperationSelection)>, Vec<(u64, OperationError)>),
    PendingPause(u64, bool),
    PendingPauseAll(bool),
    PermanentlyDelete(Option<Entity>),
    Preview(Option<Entity>),
    PreviewReady(widget::Id, Option<Entity>, Box<crate::item::Item>),
    ReloadMimeAppCache,
    ReorderTab(ReorderEvent),
    RescanRecents,
    RescanTrash,
    RemoveFromRecents(Option<Entity>),
    Rename(Option<Entity>),
    ReplaceResult(ReplaceResult),
    ItemErrorResult(ErrorResolution),
    RestoreFromTrash(Option<Entity>),
    SaveSortNames,
    ScrollTab(i16),
    SearchActivate,
    SearchClear,
    SearchInput(String),
    SetShowDetails(bool),
    SetShowRecents(bool),
    SetTypeToSearch(TypeToSearch),
    SystemThemeModeChange,
    Size(window::Id, Size),
    TabActivate(Entity),
    TabNext,
    TabPrev,
    TabClose(Option<Entity>),
    TabConfig(TabConfig),
    TabMessage(Option<Entity>, tab::Message),
    TabNew,
    TabRefreshEntries(Entity, Location, Vec<tab::EntryRefresh>),
    TabRescan(
        Entity,
        u64,
        Location,
        Option<Box<Item>>,
        Vec<Item>,
        Option<Vec<PathBuf>>,
    ),
    TabRescanFailed(Entity, u64),
    TabView(Option<Entity>, tab::View),
    TimeConfigChange(TimeConfig),
    ToggleContextPage(ContextPage),
    ToggleFoldersFirst,
    ToggleShowHidden,
    TrashStateRefreshed(widget::Id, bool),
    Undo(usize),
    /// Undo of a delete: the toast's generation and sequence number, its id, and what it trashed.
    UndoTrash(
        u64,
        u64,
        widget::ToastId,
        Arc<[(PathBuf, Option<Identity>)]>,
    ),
    /// A toast's time ran out, in the generation of `Toasts` it was pushed to.
    ToastTimedOut(u64, widget::ToastId),
    UndoTrashStart(Vec<TrashItem>),
    WatcherUpdated(WatcherWrapper, FxHashSet<PathBuf>, FxHashSet<PathBuf>),
    WindowClose,
    WindowCloseRequested(window::Id),
    WindowMaximize(window::Id, bool),
    WindowNew,
    ZoomDefault(Option<Entity>),
    ZoomIn(Option<Entity>),
    ZoomOut(Option<Entity>),
    DndHoverLocTimeout(Location),
    DndHoverTabTimeout(Entity),
    DndEnterNav(Entity),
    DndExitNav,
    DndEnterTab(Entity, Vec<String>),
    DndExitTab,
    DndDropTab(Entity, Option<ClipboardPaste>, DndAction),
    DndDropNav(Entity, Option<ClipboardPaste>, DndAction),
    Recents,
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    OutputEvent(OutputEvent, WlOutput),
    Cosmic(app::Action),
    None,
    Surface(surface::Action<Message>),
    CutPaths(Vec<PathBuf>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContextPage {
    About,
    EditHistory,
    NetworkDrive,
    Preview(Option<Entity>, PreviewKind),
    Settings,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ArchiveType {
    Tgz,
    #[default]
    Zip,
}

impl ArchiveType {
    pub const fn all() -> &'static [Self] {
        &[Self::Tgz, Self::Zip]
    }

    pub const fn extension(&self) -> &str {
        match self {
            Self::Tgz => ".tgz",
            Self::Zip => ".zip",
        }
    }
}

impl AsRef<str> for ArchiveType {
    fn as_ref(&self) -> &str {
        self.extension()
    }
}

#[derive(Clone, Debug)]
pub enum DialogPage {
    Compress {
        paths: Box<[PathBuf]>,
        to: PathBuf,
        name: String,
        archive_type: ArchiveType,
        password: Option<String>,
    },
    EmptyTrash,
    FailedOperations(Vec<u64>),
    ExtractPassword {
        id: u64,
        password: String,
    },
    MountError {
        mounter_key: MounterKey,
        item: MounterItem,
        error: String,
    },
    NetworkAuth {
        mounter_key: MounterKey,
        uri: String,
        auth: MounterAuth,
        auth_tx: mpsc::Sender<MounterAuth>,
    },
    NetworkError {
        mounter_key: MounterKey,
        uri: String,
        error: String,
    },
    NewItem {
        parent: PathBuf,
        name: String,
        dir: bool,
    },
    RunContextAction {
        action: usize,
        paths: Box<[PathBuf]>,
    },
    OpenWith {
        path: PathBuf,
        mime: mime_guess::Mime,
        selected: usize,
        store_opt: Option<Arc<MimeApp>>,
        search_app_name: String,
    },
    PermanentlyDelete {
        paths: Box<[PathBuf]>,
    },
    DeleteTrash {
        items: Vec<TrashItem>,
    },
    ChangeSidebarLabel {
        entity: Entity,
        label: String,
    },
    RenameItem {
        from: PathBuf,
        parent: PathBuf,
        name: String,
        dir: bool,
    },
    Replace {
        from: Box<Item>,
        to: Box<Item>,
        multiple: bool,
        /// Whether Keep both is offered with several conflicts.
        keep_both: bool,
        apply_to_all: bool,
        conflict_count: usize,
        tx: mpsc::Sender<ReplaceResult>,
    },
    ItemError {
        failure: ItemFailure,
        apply_to_all: bool,
        tx: mpsc::Sender<ErrorResolution>,
    },
    SetExecutableAndLaunch {
        path: PathBuf,
    },
    FavoritePathError {
        path: PathBuf,
        entity: Entity,
    },
}

/// How long a toast lasts: libcosmic's own timer and the time a hidden toast is shown again.
const TOAST_TIME: Duration = Duration::from_secs(5);

/// A toast of a finished operation.
#[derive(Clone, Debug)]
enum HeldToast {
    /// The text of an operation's toast.
    Text(String),
    /// A delete to the Trash, with an Undo for what it trashed.
    Undo(Vec<(PathBuf, Option<Identity>)>),
}

#[derive(Clone, Debug)]
struct ToastRecord {
    seq: u64,
    toast: HeldToast,
}

impl DialogPage {
    /// Whether `update` is an update of this dialog: the same kind, and where several dialogs of a
    /// kind can be queued at once, the same one (the fields an update leaves as they were).
    fn is_updated_by(&self, update: &Self) -> bool {
        match (self, update) {
            (
                Self::Compress { paths, to, .. },
                Self::Compress {
                    paths: other_paths,
                    to: other_to,
                    ..
                },
            ) => paths == other_paths && to == other_to,
            (Self::ExtractPassword { id, .. }, Self::ExtractPassword { id: other, .. }) => {
                id == other
            }
            (
                Self::NetworkAuth {
                    mounter_key,
                    uri,
                    auth_tx,
                    ..
                },
                Self::NetworkAuth {
                    mounter_key: other_key,
                    uri: other_uri,
                    auth_tx: other_tx,
                    ..
                },
            ) => mounter_key == other_key && uri == other_uri && auth_tx.same_channel(other_tx),
            (
                Self::NewItem { parent, dir, .. },
                Self::NewItem {
                    parent: other_parent,
                    dir: other_dir,
                    ..
                },
            ) => parent == other_parent && dir == other_dir,
            (Self::OpenWith { path, .. }, Self::OpenWith { path: other, .. }) => path == other,
            (
                Self::ChangeSidebarLabel { entity, .. },
                Self::ChangeSidebarLabel { entity: other, .. },
            ) => entity == other,
            (Self::RenameItem { from, .. }, Self::RenameItem { from: other, .. }) => from == other,
            (Self::Replace { tx, .. }, Self::Replace { tx: other, .. }) => tx.same_channel(other),
            (Self::ItemError { tx, .. }, Self::ItemError { tx: other, .. }) => {
                tx.same_channel(other)
            }
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        }
    }
}

/// The queued dialogs, each with a serial number that its view stamps its messages with, so that
/// an answer from a dialog that has closed is told from one from the dialog now in front.
pub struct DialogPages {
    pages: VecDeque<(u64, DialogPage)>,
    last_serial: u64,
}

impl Default for DialogPages {
    fn default() -> Self {
        Self::new()
    }
}

impl DialogPages {
    pub const fn new() -> Self {
        Self {
            pages: VecDeque::new(),
            last_serial: 0,
        }
    }

    pub fn front(&self) -> Option<&DialogPage> {
        self.pages.front().map(|(_, page)| page)
    }

    pub fn front_mut(&mut self) -> Option<&mut DialogPage> {
        self.pages.front_mut().map(|(_, page)| page)
    }

    /// The serial number of the dialog in front.
    pub fn front_serial(&self) -> Option<u64> {
        self.pages.front().map(|(serial, _)| *serial)
    }

    fn next_serial(&mut self) -> u64 {
        self.last_serial += 1;
        self.last_serial
    }

    pub fn push_back(&mut self, page: DialogPage) -> Task<Message> {
        let task = if self.pages.is_empty() {
            Task::done(cosmic::Action::App(Message::DesktopDialogs(true)))
        } else {
            Task::none()
        };
        let serial = self.next_serial();
        self.pages.push_back((serial, page));
        task
    }

    pub fn push_front(&mut self, page: DialogPage) -> Task<Message> {
        let task = if self.pages.is_empty() {
            Task::done(cosmic::Action::App(Message::DesktopDialogs(true)))
        } else {
            Task::none()
        };
        let serial = self.next_serial();
        self.pages.push_front((serial, page));
        task
    }

    #[must_use]
    pub fn pop_front(&mut self) -> Option<(DialogPage, Task<Message>)> {
        let (_, page) = self.pages.pop_front()?;
        let task = if self.pages.is_empty() {
            Task::done(cosmic::Action::App(Message::DesktopDialogs(false)))
        } else {
            Task::none()
        };
        Some((page, task))
    }

    /// Replaces the front page by `page` only when `page` is an update of it: a dialog that has
    /// just closed can still send one, which must not replace the dialog behind it. Whether it did.
    pub fn update_front(&mut self, page: DialogPage) -> bool {
        match self.pages.front_mut() {
            Some((_, front)) if front.is_updated_by(&page) => {
                *front = page;
                true
            }
            _ => false,
        }
    }

    /// Takes out each page that `take` turns into a value, keeping the others in their order,
    /// with the task that hides the dialogs when none is left.
    #[must_use]
    pub fn take_with<T>(
        &mut self,
        mut take: impl FnMut(DialogPage) -> Result<T, DialogPage>,
    ) -> (Vec<T>, Task<Message>) {
        let had_pages = !self.pages.is_empty();
        let mut taken = Vec::new();
        for (serial, page) in std::mem::take(&mut self.pages) {
            match take(page) {
                Ok(value) => taken.push(value),
                Err(page) => self.pages.push_back((serial, page)),
            }
        }
        let task = if had_pages && self.pages.is_empty() {
            Task::done(cosmic::Action::App(Message::DesktopDialogs(false)))
        } else {
            Task::none()
        };
        (taken, task)
    }
}

pub struct FavoriteIndex(usize);

pub struct MounterData(MounterKey, MounterItem);

#[derive(Clone, Debug)]
pub enum WindowKind {
    Desktop(Entity),
    DesktopViewOptions,
    Dialogs(widget::Id),
    FileDialog(Option<Box<[PathBuf]>>),
    Preview(Option<Entity>, PreviewKind),
}

pub struct WatcherWrapper {
    watcher_opt: Option<Debouncer<RecommendedWatcher, RecommendedCache>>,
}

impl Clone for WatcherWrapper {
    fn clone(&self) -> Self {
        Self { watcher_opt: None }
    }
}

impl fmt::Debug for WatcherWrapper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatcherWrapper").finish()
    }
}

impl PartialEq for WatcherWrapper {
    fn eq(&self, _other: &Self) -> bool {
        false
    }
}

struct Window {
    kind: WindowKind,
    modifiers: Modifiers,
}

/// Filesystem facts about the sidebar entry whose context menu is open, computed off-thread
/// when the menu opens: `nav_context_menu` is rebuilt every frame and must never stat the
/// entry's path on the GUI thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct NavContextInfo {
    is_file: bool,
    is_dir: bool,
    has_recents: bool,
}

impl Window {
    fn new(kind: WindowKind) -> Self {
        Self {
            kind,
            modifiers: Modifiers::empty(),
        }
    }
}

// The [`App`] stores application-specific state.
pub struct App {
    core: Core,
    about: About,
    nav_bar_context_id: segmented_button::Entity,
    nav_context_info: Option<(segmented_button::Entity, NavContextInfo)>,
    nav_context_request: crate::navigation::PendingRequest,
    navigation: crate::navigation::PendingRequest,
    preview_request: crate::navigation::PendingRequest,
    mime_cache_request: crate::navigation::PendingRequest,
    nav_model: segmented_button::SingleSelectModel,
    tab_model: segmented_button::Model<segmented_button::SingleSelect>,
    config_handler: Option<cosmic_config::Config>,
    state_handler: Option<cosmic_config::Config>,
    config: Config,
    state: State,
    mode: Mode,
    app_themes: Vec<String>,
    compio_tx: mpsc::Sender<Pin<Box<dyn Future<Output = ()> + Send>>>,
    context_page: ContextPage,
    dialog_pages: DialogPages,
    dialog_text_input: widget::Id,
    exit_started: Option<u64>,
    key_binds: HashMap<KeyBind, Action>,
    margin: FxHashMap<window::Id, (f32, f32, f32, f32)>,
    mime_app_cache: MimeAppCache,
    modifiers: Modifiers,
    mounter_items: FxHashMap<MounterKey, MounterItems>,
    must_save_sort_names: bool,
    network_drive_connecting: Option<(MounterKey, String)>,
    network_drive_input: String,
    #[cfg(feature = "notify")]
    notification_asked: bool,
    #[cfg(feature = "notify")]
    notification_opt: Option<Arc<std::sync::Mutex<notify_rust::NotificationHandle>>>,
    #[cfg(feature = "notify")]
    notification_requested: bool,
    /// Failure notifications shown while the window is closed that have not been sent yet, which
    /// the exit waits for.
    #[cfg(feature = "notify")]
    failure_notices_pending: usize,
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    overlap: FxHashMap<String, (window::Id, Rectangle)>,
    pending_operation_id: u64,
    pending_operations: BTreeMap<u64, (Operation, Controller)>,
    progress_operations: BTreeSet<u64>,
    complete_operations: BTreeMap<u64, Operation>,
    failed_operations: BTreeMap<u64, (Operation, Controller, OperationError)>,
    /// Toasts waiting until nothing hides them.
    held_toasts: Vec<ToastRecord>,
    /// The toasts pushed within the last `TOAST_TIME`, at most the last 5, with their time.
    shown_toasts: Vec<(Instant, ToastRecord)>,
    /// Raised whenever `toasts` is rebuilt: the keys of a rebuilt `Toasts` repeat, so a timer of an
    /// earlier generation must not close a toast of this one.
    toast_generation: u64,
    toast_seq: u64,
    scrollable_id: widget::Id,
    search_id: widget::Id,
    size: Option<Size>,
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    layer_sizes: FxHashMap<window::Id, Size>,
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    surface_ids: FxHashMap<WlOutput, WindowId>,
    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    surface_names: FxHashMap<WindowId, String>,
    toasts: widget::toaster::Toasts<Message>,
    watcher_opt: Option<(
        Debouncer<RecommendedWatcher, RecommendedCache>,
        FxHashSet<PathBuf>,
    )>,
    // Set when update_watcher is called while a watch update is already running off-thread, so
    // the watched-path set is reconciled once the in-flight update finishes.
    watcher_update_pending: bool,
    windows: FxHashMap<window::Id, Window>,
    nav_dnd_hover: Option<(Location, Instant)>,
    tab_dnd_hover: Option<(Entity, Instant)>,
    type_select_prefix: String,
    type_select_last_key: Option<Instant>,
    nav_drag_id: DragId,
    tab_drag_id: DragId,
    auto_scroll_speed: Option<i16>,
    file_dialog_opt: Option<Dialog<Message>>,
    clipboard_cache: ClipboardCache,
}

impl App {
    fn nav_context_items(&self, entity: Entity) -> Vec<widget::menu::Item<NavMenuAction, String>> {
        let favorite_index_opt = self.nav_model.data::<FavoriteIndex>(entity);
        let location_opt = self.nav_model.data::<Location>(entity);

        let info = self
            .nav_context_info
            .filter(|(cached_entity, _)| *cached_entity == entity)
            .map(|(_, info)| info);

        let mut items = Vec::with_capacity(7);

        if info.is_some_and(|info| info.is_file) {
            items.push(cosmic::widget::menu::Item::Button(
                fl!("open"),
                None,
                NavMenuAction::Open(entity),
            ));
            items.push(cosmic::widget::menu::Item::Button(
                fl!("menu-open-with"),
                None,
                NavMenuAction::OpenWith(entity),
            ));
        } else if info.is_some_and(|info| info.is_dir)
            || location_opt.is_some_and(|location| location.path_opt().is_none())
        {
            items.push(cosmic::widget::menu::Item::Button(
                fl!("open-in-new-tab"),
                None,
                NavMenuAction::OpenInNewTab(entity),
            ));
            items.push(cosmic::widget::menu::Item::Button(
                fl!("open-in-new-window"),
                None,
                NavMenuAction::OpenInNewWindow(entity),
            ));
        }
        if location_opt.and_then(Location::path_opt).is_some() {
            let action_items: Vec<_> = self
                .config
                .context_actions
                .iter()
                .enumerate()
                .filter(|(_, action)| {
                    action.selection == crate::context_action::ContextActionSelection::Any
                        || info.is_some_and(|info| {
                            (info.is_file || info.is_dir)
                                && action.matches_selection(1, usize::from(info.is_dir))
                        })
                })
                .map(|(i, action)| {
                    cosmic::widget::menu::Item::Button(
                        action.name.clone(),
                        None,
                        NavMenuAction::RunContextAction(entity, i),
                    )
                })
                .collect();

            if !action_items.is_empty() {
                items.push(cosmic::widget::menu::Item::Divider);
                items.extend(action_items);
            }
        }
        items.push(cosmic::widget::menu::Item::Divider);
        if matches!(location_opt, Some(Location::Path(..))) {
            items.push(cosmic::widget::menu::Item::Button(
                fl!("show-details"),
                None,
                NavMenuAction::Preview(entity),
            ));
        }
        items.push(cosmic::widget::menu::Item::Divider);
        if favorite_index_opt.is_some() {
            items.push(cosmic::widget::menu::Item::Button(
                fl!("change-sidebar-label"),
                None,
                NavMenuAction::ChangeSidebarLabel(entity),
            ));
            items.push(cosmic::widget::menu::Item::Button(
                fl!("remove-from-sidebar"),
                None,
                NavMenuAction::RemoveFromSidebar(entity),
            ));
        }

        if matches!(location_opt, Some(Location::Recents))
            && info.is_some_and(|info| info.has_recents)
        {
            items.push(cosmic::widget::menu::Item::Button(
                fl!("clear-recents-history"),
                None,
                NavMenuAction::ClearRecents,
            ));
        }

        if matches!(location_opt, Some(Location::Trash)) && !Trash::is_empty_cached() {
            items.push(cosmic::widget::menu::Item::Button(
                fl!("empty-trash"),
                None,
                NavMenuAction::EmptyTrash,
            ));
        }
        items
    }

    /// Returns true if the clipboard cache contains pasteable content
    fn clipboard_has_content(&self) -> bool {
        !matches!(self.clipboard_cache, ClipboardCache::Empty)
    }

    fn push_dialog(&mut self, page: DialogPage, focus_id: Option<widget::Id>) -> Task<Message> {
        let t = self.dialog_pages.push_back(page);
        if let Some(focus_id) = focus_id {
            Task::batch([t, focus(focus_id)])
        } else {
            t
        }
    }

    fn open_file(paths: &[impl AsRef<Path>]) -> Task<Message> {
        // Associate all paths to its MIME type. This allows handling paths as groups if
        // possible, such as launching a single video player that is passed every path.
        //
        // mime_for_path stats and reads each file's header to sniff its type, which blocks on
        // slow/network mounts; classify off-thread and launch in Message::OpenFileClassified.
        let paths: Vec<PathBuf> = paths.iter().map(|path| path.as_ref().to_owned()).collect();
        Task::future(async move {
            let targets = tokio::task::spawn_blocking(move || {
                let mimes: Vec<Mime> = paths
                    .iter()
                    .map(|path| mime_icon::mime_for_path(path, None, false))
                    .collect();
                OpenTargets::classify(paths, mimes)
            })
            .await
            .unwrap_or_else(|err| {
                log::warn!("failed to classify paths for opening: {err}");
                OpenTargets::ByMime(FxHashMap::default())
            });
            cosmic::action::app(Message::OpenFileClassified(targets))
        })
    }

    fn open_classified(&mut self, targets: OpenTargets) -> Task<Message> {
        let groups = match targets {
            // Use extract to dialog if all selected paths are supported archives
            OpenTargets::Archives(paths) => return self.extract_to(&paths),
            OpenTargets::ByMime(groups) => groups,
        };
        let mut tasks = Vec::new();

        'outer: for (mime, paths) in groups {
            log::debug!("Attempting to launch app\n\tfor: {mime}\n\twith: {paths:?}");

            // First launch apps that can be launched directly
            if mime == "application/x-desktop" {
                #[cfg(feature = "desktop")]
                {
                    // DesktopEntry::from_path reads the .desktop file, which blocks on a slow/removable
                    // mount; parse off-thread (the spawn_detached launch is already non-blocking).
                    tasks.push(Task::future(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            Self::launch_desktop_entries(&paths);
                        })
                        .await;
                        cosmic::action::none()
                    }));
                    continue;
                }
            } else if mime == "application/x-executable" || mime == "application/vnd.appimage" {
                // Try opening executable
                for path in paths {
                    let mut command = std::process::Command::new(&path);
                    match spawn_detached(&mut command) {
                        Ok(()) => {}
                        Err(err) => match err.kind() {
                            io::ErrorKind::PermissionDenied => {
                                // If permission is denied, try marking as executable, then running
                                tasks.push(self.push_dialog(
                                    DialogPage::SetExecutableAndLaunch { path },
                                    Some(SET_EXECUTABLE_AND_LAUNCH_CONFIRM_BUTTON_ID.clone()),
                                ));
                            }
                            _ => {
                                log::warn!("failed to execute {}: {}", path.display(), err);
                            }
                        },
                    }
                }
                continue;
            }

            // Try mime apps, which should be faster than xdg-open
            if self.launch_from_mime_cache(&mime, &paths) {
                continue;
            }

            // loop through subclasses if available
            if let Some(mime_sub_classes) = mime_icon::parent_mime_types(&mime) {
                for sub_class in mime_sub_classes {
                    if self.launch_from_mime_cache(&sub_class, &paths) {
                        continue 'outer;
                    }
                }
            }

            // Fall back to using open crate
            let mut opened = Vec::with_capacity(paths.len());
            for path in paths {
                match open::that_detached(&path) {
                    Ok(()) => opened.push(path),
                    Err(err) => {
                        log::warn!("failed to open {}: {}", path.display(), err);
                    }
                }
            }
            self.record_recently_used(opened);
        }

        Task::batch(tasks)
    }

    #[cfg(feature = "desktop")]
    fn launch_desktop_entries(paths: &[impl AsRef<Path>]) {
        use cosmic::desktop::fde::DesktopEntry;
        let locales = cosmic::desktop::fde::get_languages_from_env();

        for path in paths.iter().map(AsRef::as_ref) {
            match DesktopEntry::from_path::<&str>(path, None) {
                Ok(entry) => match entry.exec() {
                    Some(exec) => {
                        match mime_app::exec_to_command(
                            exec,
                            entry.name(&locales).as_deref().unwrap_or_default(),
                            Some(path),
                            &[] as &[&str; 0],
                        ) {
                            Some(commands) => {
                                let cwd_opt = entry.desktop_entry("Path");

                                for mut command in commands {
                                    if let Some(cwd) = cwd_opt {
                                        command.current_dir(cwd);
                                    }

                                    if let Err(err) = spawn_detached(&mut command) {
                                        log::warn!("failed to execute {}: {}", path.display(), err);
                                    }
                                }
                            }
                            None => {
                                log::warn!(
                                    "failed to parse {}: invalid Desktop Entry/Exec",
                                    path.display()
                                );
                            }
                        }
                    }
                    None => {
                        log::warn!(
                            "failed to parse {}: missing Desktop Entry/Exec",
                            path.display()
                        );
                    }
                },
                Err(err) => {
                    log::warn!("failed to parse {}: {}", path.display(), err);
                }
            }
        }
    }

    fn record_recently_used(&self, paths: Vec<PathBuf>) {
        if self.config.show_recents {
            crate::recents::record_recently_used(paths, Self::APP_ID);
        }
    }

    fn clear_recently_used() {
        crate::recents::clear_recently_used();
    }

    fn launch_from_mime_cache<P>(&self, mime: &Mime, paths: &[P]) -> bool
    where
        P: std::fmt::Debug + AsRef<Path> + AsRef<std::ffi::OsStr>,
    {
        for app in self.mime_app_cache.get(mime) {
            let Some(commands) = app.command(paths) else {
                continue;
            };
            let len = commands.len();

            for (i, mut command) in commands.into_iter().enumerate() {
                match spawn_detached(&mut command) {
                    Ok(()) => {
                        self.record_recently_used(
                            paths
                                .iter()
                                .map(|path| <P as AsRef<Path>>::as_ref(path).to_path_buf())
                                .collect(),
                        );

                        return true;
                    }
                    Err(err) => {
                        // More than one command: The app doesn't support lists of paths so each command
                        // is associated with one instance
                        //
                        // One command: Attempted to launch one app with multiple paths
                        let path = if len > 1 {
                            format!("{:?}", paths.get(i))
                        } else {
                            format!("{paths:?}")
                        };
                        log::warn!("failed to open {:?} with {:?}: {}", path, app.id, err);
                    }
                }
            }
        }

        // No app matched for mimes and paths
        false
    }

    #[cfg(feature = "desktop")]
    fn exec_entry_action(command: &str) {
        let mut exec = shlex::Shlex::new(command);
        if let Some(cmd) = exec.next().filter(|cmd| !cmd.contains('=')) {
            let mut proc = tokio::process::Command::new(cmd);
            proc.args(exec.filter(|arg| !arg.starts_with('%')));
            let _ = proc.spawn();
        }
    }

    fn destination_selection_dialog(
        &mut self,
        paths: &[impl AsRef<Path>],
        on_result: impl Fn(DialogResult) -> Message + 'static,
        title: impl Into<String>,
        accept_label: impl AsRef<str>,
    ) -> Task<Message> {
        if let Some(destination) = paths
            .first()
            .and_then(|first| first.as_ref().parent())
            .map(Path::to_path_buf)
        {
            let mut tasks = Vec::new();
            if let Some(old_dialog) = self.file_dialog_opt.take() {
                let old_id = old_dialog.window_id();
                self.windows.remove(&old_id);
                tasks.push(window::close(old_id));
            }
            let (mut dialog, dialog_task) = Dialog::new(
                DialogSettings::new()
                    .kind(DialogKind::OpenFolder)
                    .path(destination),
                Message::FileDialogMessage,
                on_result,
            );
            let set_title_task = dialog.set_title(title);
            dialog.set_accept_label(accept_label);
            self.windows.insert(
                dialog.window_id(),
                Window::new(WindowKind::FileDialog(Some(
                    paths.iter().map(|x| x.as_ref().to_path_buf()).collect(),
                ))),
            );
            self.file_dialog_opt = Some(dialog);
            tasks.push(set_title_task);
            tasks.push(dialog_task);
            Task::batch(tasks)
        } else {
            Task::none()
        }
    }

    fn extract_to(&mut self, paths: &[impl AsRef<Path>]) -> Task<Message> {
        self.destination_selection_dialog(
            paths,
            Message::ExtractToResult,
            fl!("extract-to-title"),
            fl!("extract-here"),
        )
    }

    fn move_to(&mut self, paths: &[impl AsRef<Path>]) -> Task<Message> {
        self.destination_selection_dialog(
            paths,
            Message::MoveToResult,
            fl!("move-to-title"),
            fl!("move-to-button-label"),
        )
    }

    fn copy_to(&mut self, paths: &[impl AsRef<Path>]) -> Task<Message> {
        self.destination_selection_dialog(
            paths,
            Message::CopyToResult,
            fl!("copy-to-title"),
            fl!("copy-to-button-label"),
        )
    }

    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
    fn handle_overlap(&mut self) {
        let mut overlaps: FxHashMap<_, _> = self
            .windows
            .keys()
            .map(|k| (*k, (0., 0., 0., 0.)))
            .collect();
        let mut sorted_overlaps: Box<[_]> = self.overlap.values().collect();
        sorted_overlaps
            .sort_by(|a, b| (b.1.width * b.1.height).total_cmp(&(a.1.width * b.1.height)));

        for (w_id, overlap) in sorted_overlaps {
            let Some((bl, br, tl, tr, size)) = self.layer_sizes.get(w_id).map(|s| {
                (
                    Rectangle::new(
                        Point::new(0., s.height / 2.),
                        Size::new(s.width / 2., s.height / 2.),
                    ),
                    Rectangle::new(
                        Point::new(s.width / 2., s.height / 2.),
                        Size::new(s.width / 2., s.height / 2.),
                    ),
                    Rectangle::new(Point::new(0., 0.), Size::new(s.width / 2., s.height / 2.)),
                    Rectangle::new(
                        Point::new(s.width / 2., 0.),
                        Size::new(s.width / 2., s.height / 2.),
                    ),
                    *s,
                )
            }) else {
                continue;
            };
            let tl = tl.intersects(overlap);
            let tr = tr.intersects(overlap);
            let bl = bl.intersects(overlap);
            let br = br.intersects(overlap);
            let Some((top, left, bottom, right)) = overlaps.get_mut(w_id) else {
                continue;
            };
            if tl && tr {
                *top += overlap.height;
            }
            if tl && bl {
                *left += overlap.width;
            }
            if bl && br {
                *bottom += overlap.height;
            }
            if tr && br {
                *right += overlap.width;
            }

            let min_dim =
                if overlap.width / size.width.max(1.) > overlap.height / size.height.max(1.) {
                    (0., overlap.height)
                } else {
                    (overlap.width, 0.)
                };
            // just one quadrant with overlap
            if tl && !(tr || bl) {
                *top += min_dim.1;
                *left += min_dim.0;
            }
            if tr && !(tl || br) {
                *top += min_dim.1;
                *right += min_dim.0;
            }
            if bl && !(br || tl) {
                *bottom += min_dim.1;
                *left += min_dim.0;
            }
            if br && !(bl || tr) {
                *bottom += min_dim.1;
                *right += min_dim.0;
            }
        }
        self.margin = overlaps;
    }

    fn open_tab_entity(
        &mut self,
        location: Location,
        activate: bool,
        selection_paths: Option<Vec<PathBuf>>,
        scrollable_id: widget::Id,
        window_id: Option<window::Id>,
    ) -> (Entity, Task<Message>) {
        if activate {
            self.navigation.invalidate();
            self.preview_request.invalidate();
        }
        let mut tab = Tab::new(
            location.clone(),
            self.config.tab,
            self.config.thumb_cfg,
            Some(&self.state.sort_names),
            scrollable_id,
            window_id,
        );
        tab.mode = match self.mode {
            Mode::App => tab::Mode::App,
            Mode::Desktop => {
                tab.config.view = tab::View::Grid;
                tab::Mode::Desktop
            }
        };

        let entity = self
            .tab_model
            .insert()
            .text(tab.title())
            .data(tab)
            .closable();

        let entity = if activate {
            entity.activate().id()
        } else {
            entity.id()
        };

        let mut tasks = Vec::with_capacity(4);
        if activate {
            tasks.push(task::widget(unfocus()));
        }
        tasks.push(self.update_title());
        tasks.push(self.update_watcher());
        tasks.push(self.update_tab(entity, location, selection_paths));
        (entity, Task::batch(tasks))
    }

    /// Open the tab shown when no location was asked for: the working directory, or home.
    fn open_default_tab(&mut self) -> Task<Message> {
        let path = env::current_dir().unwrap_or_else(|_| home_dir());
        self.open_tab(Location::Path(path), true, None)
    }

    fn open_tab(
        &mut self,
        location: Location,
        activate: bool,
        selection_paths: Option<Vec<PathBuf>>,
    ) -> Task<Message> {
        self.open_tab_entity(
            location,
            activate,
            selection_paths,
            self.scrollable_id.clone(),
            None,
        )
        .1
    }

    // This wrapper ensures that local folders use trash and remote folders permanently delete with a dialog
    fn delete(paths: impl IntoIterator<Item = PathBuf>) -> Task<Message> {
        Self::delete_confirming(paths, Vec::new())
    }

    /// Deletes `paths`, trashing those the Trash can take, and asks before deleting the rest and
    /// every path in `dialog_paths` permanently.
    fn delete_confirming(
        paths: impl IntoIterator<Item = PathBuf>,
        dialog_paths: Vec<PathBuf>,
    ) -> Task<Message> {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        // Classifying trash vs permanent-delete stats each path, which blocks on slow mounts;
        // do it off-thread and finish in Message::DeleteClassified.
        Task::future(async move {
            let (trash_paths, dialog_paths) = tokio::task::spawn_blocking(move || {
                let mut trash_paths = Vec::new();
                let mut dialog_paths = dialog_paths;
                for path in paths {
                    let can_trash = match path.symlink_metadata() {
                        Ok(metadata) => crate::item::can_trash(&metadata),
                        Err(err) => {
                            log::warn!("failed to get metadata for {}: {}", path.display(), err);
                            false
                        }
                    };
                    if can_trash {
                        trash_paths.push(path);
                    } else {
                        dialog_paths.push(path);
                    }
                }
                (trash_paths, dialog_paths)
            })
            .await
            .unwrap_or_else(|err| {
                log::warn!("failed to classify paths for deletion: {err}");
                (Vec::new(), Vec::new())
            });
            cosmic::action::app(Message::DeleteClassified {
                trash_paths,
                dialog_paths,
            })
        })
    }

    fn delete_classified(
        &mut self,
        trash_paths: Vec<PathBuf>,
        dialog_paths: Vec<PathBuf>,
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        if !dialog_paths.is_empty() {
            tasks.push(self.update(Message::DialogPush(
                DialogPage::PermanentlyDelete {
                    paths: dialog_paths.into_boxed_slice(),
                },
                Some(PERMANENT_DELETE_BUTTON_ID.clone()),
            )));
        }
        if !trash_paths.is_empty() {
            tasks.push(self.operation(Operation::Delete { paths: trash_paths }));
        }
        Task::batch(tasks)
    }

    fn operation(&mut self, operation: Operation) -> Task<Message> {
        let id = self.pending_operation_id;
        let controller = Controller::default();
        let compio_tx = self.compio_tx.clone();

        self.pending_operation_id += 1;
        if operation.show_progress_notification() {
            self.progress_operations.insert(id);
        }
        // An operation that starts after the window closed is shown by the in-progress
        // notification too.
        #[cfg(feature = "notify")]
        if matches!(self.mode, Mode::App) && self.core.main_window_id().is_none() {
            self.ask_for_notification();
        }
        self.pending_operations
            .insert(id, (operation.clone(), controller.clone()));

        // Use a task to send operations to the compio runtime thread.
        cosmic::Task::stream(cosmic::iced::stream::channel(4, move |msg_tx| async move {
            let (tx, rx) = tokio::sync::oneshot::channel();

            let msg_tx = Arc::new(tokio::sync::Mutex::new(msg_tx));

            let msg_tx_clone = msg_tx.clone();

            _ = compio_tx
                .send(Box::pin(async move {
                    let msg = match operation.perform(&msg_tx_clone, controller).await {
                        Ok(result_paths) => Message::PendingComplete(id, result_paths),
                        Err(err) => Message::PendingError(id, err),
                    };

                    _ = tx.send(msg);
                }))
                .await;

            if let Ok(msg) = rx.await {
                let _ = msg_tx.lock().await.send(msg).await;
            }
        }))
        .map(cosmic::Action::App)
    }

    /// Will join operations together into a single task that will return a single
    /// Message::PendingResults message when all operations are complete.
    fn join_operations(&mut self, operations: Vec<Operation>) -> Task<Message> {
        Task::batch(
            operations
                .into_iter()
                .map(|operation| self.operation(operation)),
        )
        .collect()
        .map(|messages| {
            let results = messages.into_iter().fold(
                Message::PendingResults(Vec::new(), Vec::new()),
                |mut acc, message| {
                    if let Message::PendingResults(completed, errors) = &mut acc {
                        match message {
                            cosmic::Action::App(Message::PendingComplete(id, selection)) => {
                                completed.push((id, selection));
                            }
                            cosmic::Action::App(Message::PendingError(id, err)) => {
                                errors.push((id, err));
                            }
                            _ => {}
                        }
                    }
                    acc
                },
            );
            cosmic::Action::App(results)
        })
    }

    /// Whether the toast overlay is hidden: in the app, a dialog or the gallery replaces the view
    /// that carries it. In desktop mode a dialog has its own window.
    fn toasts_hidden(&self) -> bool {
        matches!(self.mode, Mode::App)
            && (self.dialog_pages.front().is_some()
                || self
                    .tab_model
                    .data::<Tab>(self.tab_model.active())
                    .is_some_and(|tab| tab.gallery))
    }

    /// Holds the toast for a finished operation until `toast_step` finds nothing hiding it.
    fn show_toast(&mut self, toast: HeldToast) {
        self.toast_seq += 1;
        self.held_toasts.push(ToastRecord {
            seq: self.toast_seq,
            toast,
        });
    }

    /// Pushes `record` to the toasts, noting when, and returns the task that ends it.
    fn push_toast(&mut self, record: ToastRecord, now: Instant) -> Option<Task<Message>> {
        let generation = self.toast_generation;
        let seq = record.seq;
        let toast = match &record.toast {
            HeldToast::Text(text) => widget::toaster::Toast::new(text.clone()),
            HeldToast::Undo(trashed) => {
                let paths = trashed.iter().map(|(path, _)| path.clone()).collect();
                let description = Operation::Delete { paths }.toast()?;
                let trashed: Arc<[(PathBuf, Option<Identity>)]> = Arc::from(trashed.as_slice());
                widget::toaster::Toast::new(description).action(fl!("undo"), move |tid| {
                    Message::UndoTrash(generation, seq, tid, trashed.clone())
                })
            }
        };
        let task = self
            .toasts
            .push(toast.duration(TOAST_TIME))
            .map(move |message| match message {
                Message::CloseToast(id) => Message::ToastTimedOut(generation, id),
                other => other,
            })
            .map(cosmic::Action::App);
        self.shown_toasts.push((now, record));
        // libcosmic keeps its last 5 toasts.
        if self.shown_toasts.len() > 5 {
            self.shown_toasts.remove(0);
        }
        Some(task)
    }

    /// Ends the toast whose time ran out, unless it belongs to an earlier generation of the
    /// toasts, whose keys the rebuilt toasts hand out again. Whether it was this generation's.
    fn toast_timed_out(&mut self, generation: u64, id: widget::ToastId) -> bool {
        if generation != self.toast_generation {
            return false;
        }
        self.toasts.remove(id);
        true
    }

    /// Shows the held toasts once nothing hides toasts, and takes back the shown ones that
    /// something hides within their time, to show them in full later. It reads only state, so it
    /// runs at the end of every message, and of an Escape.
    fn toast_step(&mut self, now: Instant) -> Vec<Task<Message>> {
        self.shown_toasts
            .retain(|(at, _)| now.saturating_duration_since(*at) < TOAST_TIME);
        if self.toasts_hidden() {
            if !self.shown_toasts.is_empty() {
                self.toast_generation += 1;
                self.toasts = widget::toaster::Toasts::new(Message::CloseToast);
                let shown = std::mem::take(&mut self.shown_toasts);
                self.held_toasts
                    .splice(0..0, shown.into_iter().map(|(_, record)| record));
            }
            return Vec::new();
        }
        let held = std::mem::take(&mut self.held_toasts);
        held.into_iter()
            .filter_map(|record| self.push_toast(record, now))
            .collect()
    }

    /// Follows `task` with the toast step's pushes, each a task that ends its toast.
    fn with_toast_step(&mut self, task: Task<Message>) -> Task<Message> {
        let toasts = self.toast_step(Instant::now());
        if toasts.is_empty() {
            return task;
        }
        Task::batch(std::iter::once(task).chain(toasts))
    }

    /// Handles one message; `update` follows it with the toast step.
    fn handle_message(&mut self, message: Message) -> Task<Message> {
        // Helper for updating config values efficiently
        macro_rules! config_set {
            ($name: ident, $value: expr) => {
                match &self.config_handler {
                    Some(config_handler) => {
                        match paste::paste! { self.config.[<set_ $name>](config_handler, $value) } {
                            Ok(_) => {}
                            Err(err) => {
                                log::warn!(
                                    "failed to save config {:?}: {}",
                                    stringify!($name),
                                    err
                                );
                            }
                        }
                    }
                    None => {
                        self.config.$name = $value;
                        log::warn!(
                            "failed to save config {:?}: no config handler",
                            stringify!($name)
                        );
                    }
                }
            };
        }

        match message {
            Message::AddToSidebar(entity_opt) => {
                let mut favorites = self.config.favorites.clone();
                // check if the selected entity is in the current tab
                // else just use the selected entity and check its location
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());

                for path in self.selected_paths(entity_opt) {
                    let is_network = self.tab_model.data::<Tab>(entity).and_then(|tab| {
                        let in_current_tab = tab
                            .location
                            .path_opt()
                            .zip(path.parent())
                            .is_some_and(|(t_path, parent)| parent == t_path);
                        let tab = if in_current_tab {
                            self.tab_model
                                .data::<Tab>(self.tab_model.active())
                                .unwrap_or(tab)
                        } else {
                            tab
                        };

                        let name = Location::Path(path.clone()).title();
                        if let Location::Network(uri, _, _) = tab
                            .items_opt
                            .as_ref()
                            .and_then(|items| items.iter().find(|&i| i.path_opt() == Some(&path)))
                            .unwrap()
                            .location_opt
                            .as_ref()
                            .unwrap()
                        {
                            Some((uri.clone(), name, path.clone()))
                        } else {
                            None
                        }
                    });
                    let name = Location::Path(path.clone()).title();
                    let favorite = if let Some((uri, _, _)) = is_network.clone() {
                        Favorite::Network { uri, name, path }
                    } else {
                        Favorite::from_path(path)
                    };
                    let favorite_path = favorite.path_opt();
                    if !favorites.iter().any(|f| f.path_opt() == favorite_path) {
                        favorites.push(favorite);
                    }
                }
                config_set!(favorites, favorites);
                return self.update_config();
            }
            Message::AppTheme(app_theme) => {
                config_set!(app_theme, app_theme);
                return self.update_config();
            }
            Message::Compress(entity_opt) => {
                let paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                if let Some(current_path) = paths.first()
                    && let Some(destination) = current_path.parent().zip(current_path.file_stem())
                {
                    let to = destination.0.to_path_buf();
                    let name = destination.1.to_str().unwrap_or_default().to_string();
                    let archive_type = ArchiveType::default();
                    return self.push_dialog(
                        DialogPage::Compress {
                            paths,
                            to,
                            name,
                            archive_type,
                            password: None,
                        },
                        Some(self.dialog_text_input.clone()),
                    );
                }
            }
            Message::Config(config) => {
                if config != self.config {
                    log::info!("update config");
                    // Show details and military time are preserved for existing instances
                    let show_details = self.config.show_details;
                    let military_time = self.config.tab.military_time;
                    self.config = config;
                    self.config.show_details = show_details;
                    self.config.tab.military_time = military_time;
                    return self.update_config();
                }
            }
            Message::Copy(entity_opt) => {
                if let Some(entity) = entity_opt
                    && let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
                {
                    tab.refresh_cut(&[]);
                }
                let paths = self.selected_paths(entity_opt);
                self.clipboard_cache = ClipboardCache::Files(ClipboardPaste {
                    paths: paths.map(|p| p.to_path_buf()).collect(),
                    kind: ClipboardKind::Copy,
                });
                let contents =
                    ClipboardCopy::new(ClipboardKind::Copy, self.selected_paths(entity_opt));
                return clipboard::write_data(contents);
            }
            Message::CopyPath(entity_opt) => {
                let paths = self.selected_paths(entity_opt);
                let path_strings: Vec<String> =
                    paths.into_iter().map(|p| p.display().to_string()).collect();
                let text = path_strings.join("\n");
                return clipboard::write(text);
            }
            Message::CopyText(text) => {
                return clipboard::write(text);
            }
            Message::CopyTo(entity_opt) => {
                let selected_paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                return self.copy_to(&selected_paths);
            }
            Message::CopyToResult(result) => {
                match result {
                    DialogResult::Cancel => {}
                    DialogResult::Open(selected_paths) => {
                        let mut file_paths = None;
                        if let Some(file_dialog) = &self.file_dialog_opt
                            && let Some(window) = self.windows.remove(&file_dialog.window_id())
                            && let WindowKind::FileDialog(paths) = window.kind
                        {
                            file_paths = paths;
                        }
                        if let Some(file_paths) = file_paths
                            && !selected_paths.is_empty()
                        {
                            self.file_dialog_opt = None;
                            return self.operation(Operation::Copy {
                                paths: file_paths.to_vec(),
                                to: selected_paths[0].clone(),
                            });
                        }
                    }
                }
                self.file_dialog_opt = None;
            }
            Message::Cut(entity_opt) => {
                self.set_cut(entity_opt);
                let paths = self.selected_paths(entity_opt);
                self.clipboard_cache = ClipboardCache::Files(ClipboardPaste {
                    paths: paths.map(|p| p.to_path_buf()).collect(),
                    kind: ClipboardKind::Cut { is_dnd: false },
                });
                let contents = ClipboardCopy::new(
                    ClipboardKind::Cut { is_dnd: false },
                    self.selected_paths(entity_opt),
                );

                return clipboard::write_data(contents);
            }
            Message::CloseToast(id) => {
                self.toasts.remove(id);
            }
            Message::ToastTimedOut(generation, id) => {
                self.toast_timed_out(generation, id);
            }
            Message::CosmicSettings(arg) => {
                //TODO: use special settings URL scheme instead?
                let mut command = process::Command::new("cosmic-settings");
                command.arg(arg);
                match spawn_detached(&mut command) {
                    Ok(()) => {}
                    Err(err) => {
                        log::warn!("failed to run cosmic-settings {arg}: {err}");
                    }
                }
            }
            Message::Delete(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data::<Tab>(entity) {
                    if tab.location.is_trash() {
                        if let Some(items) = tab.items_opt() {
                            let mut trash_items = Vec::new();
                            for item in items {
                                if item.state.selected {
                                    if let ItemMetadata::Trash { entry, .. } = &item.metadata {
                                        trash_items.push(entry.clone());
                                    } else {
                                        //TODO: error on trying to permanently delete non-trash file?
                                    }
                                }
                            }
                            if !trash_items.is_empty() {
                                return self.update(Message::DialogPush(
                                    DialogPage::DeleteTrash { items: trash_items },
                                    Some(DELETE_TRASH_BUTTON_ID.clone()),
                                ));
                            }
                        }
                    } else {
                        let mut paths = Vec::new();
                        let mut dialog_paths = Vec::new();
                        let selected = tab
                            .items_opt()
                            .into_iter()
                            .flatten()
                            .filter(|item| item.state.selected);
                        for item in selected {
                            let Some(path) =
                                item.location_opt.clone().and_then(Location::into_path_opt)
                            else {
                                continue;
                            };
                            if item.metadata.can_trash() {
                                paths.push(path);
                            } else {
                                dialog_paths.push(path);
                            }
                        }
                        if !paths.is_empty() || !dialog_paths.is_empty() {
                            return Self::delete_confirming(paths, dialog_paths);
                        }
                    }
                }
            }
            Message::DeleteClassified {
                trash_paths,
                dialog_paths,
            } => {
                return self.delete_classified(trash_paths, dialog_paths);
            }
            Message::DesktopConfig(config) => {
                if config != self.config.desktop {
                    config_set!(desktop, config);
                    return self.update_desktop();
                }
            }
            Message::DesktopViewOptions => {
                let mut settings = window::Settings {
                    decorations: true,
                    min_size: Some(Size::new(360.0, 180.0)),
                    resizable: true,
                    size: Size::new(480.0, 444.0),
                    transparent: true,
                    ..Default::default()
                };

                #[cfg(target_os = "linux")]
                {
                    // Use the dialog ID to make it float
                    settings.platform_specific.application_id =
                        "com.system76.CosmicFilesDialog".to_string();
                }

                let (id, command) = window::open(settings);
                self.windows
                    .insert(id, Window::new(WindowKind::DesktopViewOptions));
                return command.map(|_id| cosmic::action::none());
            }
            Message::DesktopDialogs(show) => {
                if matches!(self.mode, Mode::Desktop) {
                    if show {
                        // A dialog window still listed is open or opening, or is closing and
                        // opens again when its close arrives with dialogs still queued.
                        if self
                            .windows
                            .values()
                            .any(|window| matches!(window.kind, WindowKind::Dialogs(_)))
                        {
                            return Task::none();
                        }
                        //TODO: would it be better to make this a layer surface?
                        let mut settings = window::Settings {
                            decorations: false,
                            level: window::Level::AlwaysOnTop,
                            max_size: Some(Size::new(1280.0, 640.0)),
                            min_size: Some(Size::new(320.0, 180.0)),
                            position: window::Position::Centered,
                            resizable: false,
                            size: Size::new(640.0, 320.0),
                            transparent: true,
                            ..Default::default()
                        };

                        #[cfg(target_os = "linux")]
                        {
                            // Use the dialog ID to make it float
                            settings.platform_specific.application_id =
                                "com.system76.CosmicFilesDialog".to_string();
                        }

                        let (id, command) = window::open(settings);
                        self.windows
                            .insert(id, Window::new(WindowKind::Dialogs(widget::Id::unique())));
                        return command.map(|_id| cosmic::Action::None);
                    }

                    let tasks = self
                        .windows
                        .iter()
                        .filter(|(_, window)| matches!(window.kind, WindowKind::Dialogs(_)))
                        .map(|(id, _)| window::close(*id));
                    return Task::batch(tasks);
                }
            }
            Message::ForDialog(serial, message) => {
                if self.dialog_pages.front_serial() == Some(serial) {
                    return self.update(*message);
                }
                log::debug!("ignored a message of dialog {serial}, which has closed");
            }
            Message::DialogCancel => {
                if let Some((_, task)) = self.dialog_pages.pop_front() {
                    return task;
                }
            }
            Message::DialogComplete => {
                if let Some((dialog_page, task)) = self.dialog_pages.pop_front() {
                    let mut tasks = vec![task];
                    match dialog_page {
                        DialogPage::Compress {
                            paths,
                            to,
                            name,
                            archive_type,
                            password,
                        } => {
                            let extension = archive_type.extension();
                            let name = format!("{name}{extension}");
                            let to = to.join(name);
                            tasks.push(self.operation(Operation::Compress {
                                paths: paths.into_vec(),
                                to,
                                archive_type,
                                password,
                            }));
                        }
                        DialogPage::EmptyTrash => {
                            tasks.push(self.operation(Operation::EmptyTrash));
                        }
                        DialogPage::FailedOperations(ids) => {
                            for operation in retry_failed(&self.failed_operations, &ids) {
                                tasks.push(self.operation(operation));
                            }
                        }
                        DialogPage::ExtractPassword { id, password } => {
                            // The failed operation may have been evicted from the capped history.
                            match retry_extract_with_password(&self.failed_operations, id, password)
                            {
                                Some(new_op) => tasks.push(self.operation(new_op)),
                                None => log::warn!("failed operation {id} not available to retry"),
                            }
                        }
                        DialogPage::MountError {
                            mounter_key,
                            item,
                            error: _,
                        } => {
                            if let Some(mounter) = MOUNTERS.get(&mounter_key) {
                                tasks.push(mounter.mount(item).map(|()| cosmic::action::none()));
                            }
                        }
                        DialogPage::NetworkAuth {
                            mounter_key: _,
                            uri: _,
                            auth,
                            auth_tx,
                        } => {
                            tasks.push(Task::future(async move {
                                auth_tx.send(auth).await.unwrap();
                                cosmic::action::none()
                            }));
                        }
                        DialogPage::NetworkError {
                            mounter_key: _,
                            uri,
                            error: _,
                        } => {
                            //TODO: re-use mounter_key?
                            tasks.push(self.update(Message::NetworkDriveInput(uri)));
                            tasks.push(self.update(Message::NetworkDriveSubmit));
                        }
                        DialogPage::NewItem { parent, name, dir } => {
                            let path = parent.join(name);
                            tasks.push(self.operation(if dir {
                                Operation::NewFolder { path }
                            } else {
                                Operation::NewFile { path }
                            }));
                        }
                        DialogPage::RunContextAction { action, paths } => {
                            context_action::run(&self.config.context_actions, action, &paths);
                        }
                        DialogPage::OpenWith {
                            path,
                            mime,
                            selected,
                            search_app_name,
                            ..
                        } => {
                            let mut available_apps =
                                self.mime_app_cache.get_apps_for_mime(&mime, true);
                            available_apps.retain(|(app, _)| {
                                app.name
                                    .to_lowercase()
                                    .trim()
                                    .contains(search_app_name.to_lowercase().as_str().trim())
                            });

                            if let Some((app, _)) = available_apps.get(selected) {
                                if let Some(mut command) =
                                    app.command(&[&path]).and_then(|v| v.into_iter().next())
                                {
                                    match spawn_detached(&mut command) {
                                        Ok(()) => {
                                            self.record_recently_used(vec![path.clone()]);
                                        }
                                        Err(err) => {
                                            log::warn!(
                                                "failed to open {} with {:?}: {}",
                                                path.display(),
                                                app.id,
                                                err
                                            );
                                        }
                                    }
                                } else {
                                    log::warn!(
                                        "failed to open {} with {:?}: failed to get command",
                                        path.display(),
                                        app.id
                                    );
                                }
                            }
                        }
                        DialogPage::PermanentlyDelete { paths } => {
                            tasks.push(self.operation(Operation::PermanentlyDelete { paths }));
                        }
                        DialogPage::DeleteTrash { items } => {
                            tasks.push(self.operation(Operation::DeleteTrash { items }));
                        }
                        DialogPage::ChangeSidebarLabel { entity, label } => {
                            if let Some(FavoriteIndex(favorite_i)) =
                                self.nav_model.data::<FavoriteIndex>(entity)
                            {
                                let mut favorites = self.config.favorites.clone();
                                if let Some(favorite) = favorites.get_mut(*favorite_i) {
                                    *favorite = favorite.with_label(label.trim());
                                    config_set!(favorites, favorites);
                                    tasks.push(self.update_config());
                                }
                            }
                        }
                        DialogPage::RenameItem {
                            from, parent, name, ..
                        } => {
                            let to = parent.join(name);
                            tasks.push(self.operation(Operation::Rename { from, to }));
                        }
                        DialogPage::Replace { .. } => {
                            log::warn!("replace dialog should be completed with replace result");
                        }
                        DialogPage::ItemError { .. } => {
                            log::warn!("item error dialog should be completed with its answer");
                        }
                        DialogPage::SetExecutableAndLaunch { path } => {
                            tasks.push(self.operation(Operation::SetExecutableAndLaunch { path }));
                        }
                        DialogPage::FavoritePathError { entity, .. } => {
                            if let Some(FavoriteIndex(favorite_i)) =
                                self.nav_model.data::<FavoriteIndex>(entity)
                            {
                                let mut favorites = self.config.favorites.clone();
                                favorites.remove(*favorite_i);
                                config_set!(favorites, favorites);
                                tasks.push(self.update_config());
                            }
                        }
                    }
                    return Task::batch(tasks);
                }
            }
            Message::DialogPush(dialog_page, focused_id) => {
                // With the window closed nobody can answer a question, so the operation that asks
                // is told to cancel.
                if matches!(self.mode, Mode::App) && self.core.main_window_id().is_none() {
                    return match Self::cancel_question(dialog_page) {
                        Ok(answer) => self.cancel_unseen(vec![answer]),
                        Err(dialog_page) => self.push_dialog(dialog_page, focused_id),
                    };
                }
                return self.push_dialog(dialog_page, focused_id);
            }
            Message::DialogUpdate(dialog_page) => {
                self.dialog_pages.update_front(dialog_page);
            }
            Message::DialogUpdateComplete(dialog_page) => {
                // An update that the front dialog does not take is not its answer either.
                if self.dialog_pages.update_front(dialog_page) {
                    return self.update(Message::DialogComplete);
                }
            }
            Message::ExtractHere(entity_opt) => {
                let paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                if let Some(destination) = paths
                    .first()
                    .and_then(|first| first.parent())
                    .map(Path::to_path_buf)
                {
                    return self.operation(Operation::Extract {
                        paths,
                        to: destination,
                        password: None,
                    });
                }
            }
            Message::ExtractTo(entity_opt) => {
                let selected_paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                return self.extract_to(&selected_paths);
            }
            Message::ExtractToResult(result) => {
                match result {
                    DialogResult::Cancel => {}
                    DialogResult::Open(selected_paths) => {
                        let mut archive_paths = None;
                        if let Some(file_dialog) = &self.file_dialog_opt
                            && let Some(window) = self.windows.remove(&file_dialog.window_id())
                            && let WindowKind::FileDialog(paths) = window.kind
                        {
                            archive_paths = paths;
                        }
                        if let Some(archive_paths) = archive_paths
                            && !selected_paths.is_empty()
                        {
                            self.file_dialog_opt = None;
                            return self.operation(Operation::Extract {
                                paths: archive_paths,
                                to: selected_paths[0].clone(),
                                password: None,
                            });
                        }
                    }
                }
                self.file_dialog_opt = None;
            }
            Message::FileDialogMessage(dialog_message) => {
                if let Some(dialog) = &mut self.file_dialog_opt {
                    return dialog.update(dialog_message);
                }
            }
            Message::Key(window_id, modifiers, key, physical_key, text) => {
                #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
                let in_surface_ids = self.surface_ids.values().any(|id| *id == window_id);
                #[cfg(not(all(feature = "wayland", feature = "desktop-applet")))]
                let in_surface_ids = false;
                if self.core.main_window_id() == Some(window_id) || in_surface_ids {
                    let entity = self.tab_model.active();
                    for (key_bind, action) in &self.key_binds {
                        if key_bind.matches(modifiers, &key, Some(&physical_key)) {
                            return self.update(action.message(Some(entity)));
                        }
                    }

                    // Uncaptured keys with only shift modifiers go to the search or location box
                    if matches!(self.mode, Mode::App)
                        && !modifiers.logo()
                        && !modifiers.control()
                        && !modifiers.alt()
                        && matches!(key, Key::Character(_))
                        && let Some(text) = text
                    {
                        match self.config.type_to_search {
                            TypeToSearch::Recursive => {
                                let mut term = self.search_get().unwrap_or_default().to_string();
                                term.push_str(&text);
                                return self.search_set_active(Some(term));
                            }
                            TypeToSearch::EnterPath => {
                                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
                                    let location = tab
                                        .edit_location
                                        .as_ref()
                                        .map_or_else(|| &tab.location, |x| &x.location);
                                    // Try to add text to end of location
                                    if let Location::Network(uri, ..) = location {
                                        let mut uri_string = uri.clone();
                                        uri_string.push_str(&text);
                                        tab.edit_location =
                                            Some(location.with_uri(uri_string).into());
                                    } else if let Some(path) = location.path_opt() {
                                        let mut path_string = path.to_string_lossy().into_owned();
                                        path_string.push_str(&text);
                                        tab.edit_location =
                                            Some(location.with_path(path_string.into()).into());
                                    }
                                }
                            }
                            TypeToSearch::SelectByPrefix => {
                                // Reset buffer if timeout elapsed
                                if let Some(last_key) = self.type_select_last_key
                                    && last_key.elapsed() >= tab::TYPE_SELECT_TIMEOUT
                                {
                                    self.type_select_prefix.clear();
                                }

                                // Accumulate character and select
                                self.type_select_prefix.push_str(&text.to_lowercase());
                                self.type_select_last_key = Some(Instant::now());

                                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
                                    tab.select_by_prefix(&self.type_select_prefix);
                                    if let Some(offset) = tab.select_focus_scroll() {
                                        return scrollable::scroll_to(
                                            tab.scrollable_id.clone(),
                                            AbsoluteOffset {
                                                x: Some(offset.x),
                                                y: Some(offset.y),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Message::MaybeExit => {
                // A second request would end the app before the first has closed the notification.
                if self.exit_started.is_none() && self.exit_ready() {
                    // Remembers how many operations had started, to tell when one starts meanwhile.
                    self.exit_started = Some(self.pending_operation_id);
                    #[cfg(feature = "notify")]
                    let notification_opt = self.notification_opt.take();
                    return Task::future(async move {
                        #[cfg(feature = "notify")]
                        if let Some(notification) = notification_opt {
                            close_notification(notification).await;
                        }
                        crate::persistence::flush().await;
                        cosmic::action::app(Message::PersistenceFlushed)
                    });
                }
            }
            #[cfg(feature = "notify")]
            Message::FailureNotified => {
                self.failure_notices_pending = self.failure_notices_pending.saturating_sub(1);
                return self.update(Message::MaybeExit);
            }
            Message::PersistenceFlushed => {
                // An operation that started while the exit ran keeps the app, and its end asks to
                // exit again.
                let started_at = self.exit_started.take();
                if self.exit_ready() {
                    // An operation that started while the exit ran may have shown a notification
                    // that this exit did not close, so the exit runs again to close it.
                    if started_at != Some(self.pending_operation_id) {
                        return self.update(Message::MaybeExit);
                    }
                    exit_process();
                }
            }
            Message::LaunchUrl(url) => match open::that_detached(&url) {
                Ok(()) => {}
                Err(err) => {
                    log::warn!("failed to open {url:?}: {err}");
                }
            },
            Message::ModifiersChanged(window_id, modifiers) => {
                #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
                let in_surface_ids = self.surface_ids.values().any(|id| *id == window_id);
                #[cfg(not(all(feature = "wayland", feature = "desktop-applet")))]
                let in_surface_ids = false;
                if self.core.main_window_id() == Some(window_id) || in_surface_ids {
                    self.modifiers = modifiers;
                }
                if let Some(window) = self.windows.get_mut(&window_id) {
                    window.modifiers = modifiers;
                }
            }
            Message::MounterItems(mounter_key, mounter_items) => {
                // Check for unmounted folders
                let mut unmounted = Vec::new();
                if let Some(old_items) = self.mounter_items.get(&mounter_key) {
                    for old_item in old_items {
                        if let Some(old_path) = old_item.path()
                            && old_item.is_mounted()
                        {
                            let mut still_mounted = false;
                            for item in &mounter_items {
                                if let Some(path) = item.path()
                                    && path == old_path
                                    && item.is_mounted()
                                {
                                    still_mounted = true;
                                    break;
                                }
                            }
                            if !still_mounted {
                                unmounted.push(old_path);
                            }
                        }
                    }
                }

                let mut commands = vec![self.leave_unmounted_paths(&unmounted)];

                // Insert new items
                self.mounter_items.insert(mounter_key, mounter_items);

                // Update nav bar
                //TODO: this could change favorites IDs while they are in use
                self.update_nav_model();

                // Update desktop tabs
                commands.push(self.update_desktop());

                return Task::batch(commands);
            }
            Message::MountResult(mounter_key, item, res) => match res {
                Ok(true) => {
                    log::info!("connected to {item:?}");
                    // Automatically navigate to the mounted location
                    if let Some(path) = item.path() {
                        let location = if item.is_remote() {
                            Location::Network(item.uri(), item.name(), Some(path))
                        } else {
                            Location::Path(path)
                        };
                        let message = Message::TabMessage(None, tab::Message::Location(location));
                        return self.update(message);
                    }
                }
                Ok(false) => {
                    log::info!("cancelled connection to {item:?}");
                }
                Err(error) => {
                    log::warn!("failed to connect to {item:?}: {error}");
                    return self.push_dialog(
                        DialogPage::MountError {
                            mounter_key,
                            item,
                            error,
                        },
                        Some(MOUNT_ERROR_TRY_AGAIN_BUTTON_ID.clone()),
                    );
                }
            },
            Message::Mouse(window_id, _button) => {
                // Close context menu when clicking outside.
                if self.core.main_window_id() == Some(window_id) {
                    return Task::none();
                }
            }
            Message::MoveTo(entity_opt) => {
                let selected_paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                return self.move_to(&selected_paths);
            }
            Message::MoveToResult(result) => {
                match result {
                    DialogResult::Cancel => {}
                    DialogResult::Open(selected_paths) => {
                        let mut file_paths = None;
                        if let Some(file_dialog) = &self.file_dialog_opt
                            && let Some(window) = self.windows.remove(&file_dialog.window_id())
                            && let WindowKind::FileDialog(paths) = window.kind
                        {
                            file_paths = paths;
                        }
                        if let Some(file_paths) = file_paths
                            && !selected_paths.is_empty()
                        {
                            self.file_dialog_opt = None;
                            return self.operation(Operation::Move {
                                paths: file_paths.to_vec(),
                                to: selected_paths[0].clone(),
                                cross_device_copy: false,
                            });
                        }
                    }
                }
                self.file_dialog_opt = None;
            }
            Message::NetworkAuth(mounter_key, uri, auth, auth_tx) => {
                return self.push_dialog(
                    DialogPage::NetworkAuth {
                        mounter_key,
                        uri,
                        auth,
                        auth_tx,
                    },
                    Some(self.dialog_text_input.clone()),
                );
            }
            Message::NetworkDriveInput(input) => {
                self.network_drive_input = input;
            }
            Message::NetworkDriveSubmit => {
                //TODO: know which mounter to use for network drives
                if let Some((mounter_key, mounter)) = MOUNTERS.iter().next() {
                    self.network_drive_connecting =
                        Some((*mounter_key, self.network_drive_input.clone()));
                    return mounter
                        .network_drive(self.network_drive_input.clone())
                        .map(|_| cosmic::action::none());
                }
                log::warn!(
                    "no mounter found for connecting to {:?}",
                    self.network_drive_input
                );
            }
            Message::NetworkResult(mounter_key, uri, res) => {
                if self
                    .network_drive_connecting
                    .as_ref()
                    .is_some_and(|(m, u)| *m == mounter_key && *u == uri)
                {
                    self.network_drive_connecting = None;
                }
                match res {
                    Ok(true) => {
                        log::info!("connected to {uri:?}");
                        if matches!(self.context_page, ContextPage::NetworkDrive) {
                            self.set_show_context(false);
                        }
                    }
                    Ok(false) => {
                        log::info!("cancelled connection to {uri:?}");
                    }
                    Err(error) => {
                        log::warn!("failed to connect to {uri:?}: {error}");
                        return self.dialog_pages.push_back(DialogPage::NetworkError {
                            mounter_key,
                            uri,
                            error,
                        });
                    }
                }
            }
            Message::NewItem(entity_opt, dir) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
                    && let Some(path) = tab.location.path_opt()
                {
                    return Task::batch([
                        self.dialog_pages.push_back(DialogPage::NewItem {
                            parent: path.clone(),
                            name: String::new(),
                            dir,
                        }),
                        widget::text_input::focus(self.dialog_text_input.clone()),
                    ]);
                }
            }
            #[cfg(feature = "notify")]
            Message::Notification(notification_opt) => {
                self.notification_requested = false;
                self.notification_opt = notification_opt;
                // The last operation may have ended while the notification was being shown.
                return self.update_notification();
            }
            Message::NotifyEvents(events) => {
                log::debug!("{events:?}");

                let mut work = Vec::new();
                let entities: Box<[_]> = self.tab_model.iter().collect();
                for entity in entities {
                    if let Some(tab) = self.tab_model.data::<Tab>(entity)
                        && let Some(path) = tab.location.path_opt()
                    {
                        work.push((entity, tab.location.clone(), classify_events(&events, path)));
                    }
                }

                let commands =
                    work.into_iter()
                        .filter_map(|(entity, location, change)| match change {
                            ListingChange::Structural => self.rescan_tab_if_idle(entity, location),
                            ListingChange::Entries(paths) => {
                                self.refresh_tab_entries(entity, paths)
                            }
                            ListingChange::None => None,
                        });
                return Task::batch(commands);
            }
            Message::TabRefreshEntries(entity, location, refreshed) => {
                let Some(tab) = self.tab_model.data_mut::<Tab>(entity) else {
                    return Task::none();
                };
                if tab.location != location {
                    return Task::none();
                }
                if tab.refresh_entries(refreshed) {
                    return Task::none();
                }
                let location = tab.location.clone();
                return self
                    .rescan_tab_if_idle(entity, location)
                    .unwrap_or_else(Task::none);
            }
            Message::NotifyWatcher(mut watcher_wrapper) => match watcher_wrapper.watcher_opt.take()
            {
                Some(watcher) => {
                    self.watcher_opt = Some((watcher, FxHashSet::default()));
                    return self.update_watcher();
                }
                None => {
                    log::warn!("message did not contain notify watcher");
                }
            },
            Message::WatcherUpdated(mut watcher_wrapper, paths, requested) => {
                if let Some(watcher) = watcher_wrapper.watcher_opt.take() {
                    let stale = requested != self.open_directory_paths();
                    self.watcher_opt = Some((watcher, paths));
                    if self.watcher_update_pending || stale {
                        self.watcher_update_pending = false;
                        return self.update_watcher();
                    }
                }
            }
            Message::OpenTerminal(entity_opt) => {
                if let Some(terminal) = self.mime_app_cache.terminal() {
                    let mut paths = Box::from([]);
                    let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                    if let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
                        && let Some(path) = tab.location.path_opt()
                    {
                        if let Some(items) = tab.items_opt() {
                            paths = items
                                .iter()
                                .filter_map(|item| {
                                    if item.state.selected {
                                        item.path_opt()
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                        }
                        if paths.is_empty() {
                            paths = Box::from([path]);
                        }
                    }
                    for path in paths {
                        if let Some(mut command) = terminal
                            .command::<&str>(&[])
                            .and_then(|v| v.into_iter().next())
                        {
                            command.current_dir(path);
                            if let Err(err) = spawn_detached(&mut command) {
                                log::warn!(
                                    "failed to open {} with terminal {:?}: {}",
                                    path.display(),
                                    terminal.id,
                                    err
                                );
                            }
                        } else {
                            log::warn!("failed to get command for {:?}", terminal.id);
                        }
                    }
                }
            }
            Message::OpenFileClassified(targets) => {
                return self.open_classified(targets);
            }
            Message::OpenLaunchLocations(locations) => {
                if locations.is_empty() && self.tab_model.entity_at(0).is_none() {
                    // Resolving them failed; init left the default tab to this handler.
                    return self.open_default_tab();
                }
                return Task::batch(
                    locations
                        .into_iter()
                        .map(|(location, selection)| self.open_tab(location, true, selection)),
                );
            }
            Message::OpenInNewTab(entity_opt) => {
                let selected_paths: Box<[_]> = self
                    .selected_paths_with_dir(entity_opt)
                    .into_iter()
                    .filter_map(|(path, is_dir)| is_dir.then_some(path))
                    .collect();
                return Task::batch(
                    selected_paths
                        .into_iter()
                        .map(|path| self.open_tab(Location::Path(path), false, None)),
                );
            }
            Message::OpenInNewWindow(entity_opt) => match env::current_exe() {
                Ok(exe) => self
                    .selected_paths_with_dir(entity_opt)
                    .into_iter()
                    .filter_map(|(path, is_dir)| is_dir.then_some(path))
                    .for_each(|path| match process::Command::new(&exe).arg(path).spawn() {
                        Ok(_child) => {}
                        Err(err) => {
                            log::error!("failed to execute {}: {}", exe.display(), err);
                        }
                    }),
                Err(err) => {
                    log::error!("failed to get current executable path: {err}");
                }
            },
            Message::OpenItemLocation(entity_opt) => {
                let selected_paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                return Task::batch(selected_paths.into_iter().filter_map(|path| {
                    path.parent()
                        .map(Path::to_path_buf)
                        .map(|parent| self.open_tab(Location::Path(parent), true, Some(vec![path])))
                }));
            }
            Message::OpenWithBrowse => match self.dialog_pages.pop_front() {
                Some((
                    DialogPage::OpenWith {
                        mime,
                        store_opt: Some(app),
                        ..
                    },
                    task,
                )) => {
                    let url = format!("mime:///{mime}");
                    // TODO: Support multiple URLs
                    if let Some(mut command) =
                        app.command(&[&url]).and_then(|v| v.into_iter().next())
                    {
                        if let Err(err) = spawn_detached(&mut command) {
                            log::warn!("failed to open {:?} with {:?}: {}", url, app.id, err);
                        }
                    } else {
                        log::warn!(
                            "failed to open {:?} with {:?}: failed to get command",
                            url,
                            app.id
                        );
                    }
                    return task;
                }
                Some((dialog_page, task)) => {
                    log::warn!("tried to open with browse from the wrong dialog");
                    return Task::batch([task, self.dialog_pages.push_front(dialog_page)]);
                }
                None => {}
            },
            Message::OpenWithDialog(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data::<Tab>(entity)
                    && let Some(items) = tab.items_opt()
                {
                    for item in items {
                        if !item.state.selected {
                            continue;
                        }
                        let Some(path) = item.path_opt() else {
                            continue;
                        };
                        return Task::batch([
                            self.push_dialog(
                                DialogPage::OpenWith {
                                    path: path.clone(),
                                    mime: item.mime.clone(),
                                    selected: 0,
                                    store_opt: "x-scheme-handler/mime"
                                        .parse::<mime_guess::Mime>()
                                        .ok()
                                        .and_then(|mime| {
                                            self.mime_app_cache.get(&mime).first().cloned()
                                        }),
                                    search_app_name: String::new(),
                                },
                                Some(CONFIRM_OPEN_WITH_BUTTON_ID.clone()),
                            ),
                            widget::text_input::focus(self.dialog_text_input.clone()),
                        ]);
                    }
                }
            }
            Message::OpenWithSelection(index) => {
                if let Some(DialogPage::OpenWith { selected, .. }) = self.dialog_pages.front_mut() {
                    *selected = index;
                }
            }
            Message::OpenWithSearchClear => {
                if let Some(DialogPage::OpenWith {
                    search_app_name, ..
                }) = self.dialog_pages.front_mut()
                {
                    *search_app_name = String::new();
                }
            }
            Message::Paste(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
                    && let Some(path) = tab.location.path_opt()
                {
                    let to = path.clone();

                    // Use cached clipboard data if available (needed for Wayland popups)
                    match &self.clipboard_cache {
                        ClipboardCache::Files(contents) => {
                            if contents.paths.is_empty() {
                                return iced::Task::future(tokio::time::sleep(
                                    std::time::Duration::from_millis(300),
                                ))
                                .discard()
                                .chain(
                                    clipboard::read_data::<ClipboardPaste>().map(
                                        move |contents_opt| match contents_opt {
                                            Some(contents) => cosmic::action::app(
                                                Message::PasteContents(to.clone(), contents),
                                            ),
                                            None => {
                                                cosmic::action::app(Message::PasteImage(to.clone()))
                                            }
                                        },
                                    ),
                                );
                            }
                            return self
                                .update(Message::PasteContents(to.clone(), contents.clone()));
                        }
                        ClipboardCache::Image(contents) => {
                            return self
                                .update(Message::PasteImageContents(to.clone(), contents.clone()));
                        }
                        ClipboardCache::Video(contents) => {
                            return self
                                .update(Message::PasteVideoContents(to.clone(), contents.clone()));
                        }
                        ClipboardCache::Text(contents) => {
                            return self
                                .update(Message::PasteTextContents(to.clone(), contents.clone()));
                        }
                        ClipboardCache::Empty => {
                            // Cache is empty, try reading from clipboard directly
                            // (works when triggered from main window, e.g., Ctrl+V)
                            return clipboard::read_data::<ClipboardPaste>().map(
                                move |contents_opt| match contents_opt {
                                    Some(contents) => cosmic::action::app(Message::PasteContents(
                                        to.clone(),
                                        contents,
                                    )),
                                    None => cosmic::action::app(Message::PasteImage(to.clone())),
                                },
                            );
                        }
                    }
                }
            }
            Message::PasteContents(to, mut contents) => {
                contents.paths.retain(|p| *p != to);
                if !contents.paths.is_empty() {
                    return match contents.kind {
                        ClipboardKind::Copy => self.operation(Operation::Copy {
                            paths: contents.paths,
                            to,
                        }),
                        ClipboardKind::Cut { is_dnd } => self.operation(Operation::Move {
                            paths: contents.paths,
                            to,
                            cross_device_copy: is_dnd,
                        }),
                    };
                }
            }
            Message::PasteImage(to) => {
                return clipboard::read_data::<ClipboardPasteImage>().map(move |contents_opt| {
                    match contents_opt {
                        Some(contents) => {
                            cosmic::action::app(Message::PasteImageContents(to.clone(), contents))
                        }
                        // No image data in clipboard, try video data
                        None => cosmic::action::app(Message::PasteVideo(to.clone())),
                    }
                });
            }
            Message::PasteImageContents(to, contents) => {
                let Some(extension) = contents.extension() else {
                    log::warn!(
                        "Ignoring paste: unknown image MIME type {:?}",
                        contents.mime_type
                    );
                    return Task::none();
                };

                // Generate unique filename for the pasted image
                let base_name = format!("{}.{}", fl!("pasted-image"), extension);
                return Self::write_pasted_file(to, base_name, contents.data, "image");
            }
            Message::PasteVideo(to) => {
                return clipboard::read_data::<ClipboardPasteVideo>().map(move |contents_opt| {
                    match contents_opt {
                        Some(contents) => {
                            cosmic::action::app(Message::PasteVideoContents(to.clone(), contents))
                        }
                        // No video data in clipboard, try text data
                        None => cosmic::action::app(Message::PasteText(to.clone())),
                    }
                });
            }
            Message::PasteVideoContents(to, contents) => {
                let Some(extension) = contents.extension() else {
                    log::warn!(
                        "Ignoring paste: unknown video MIME type {:?}",
                        contents.mime_type
                    );
                    return Task::none();
                };

                // Generate unique filename for the pasted video
                let base_name = format!("{}.{}", fl!("pasted-video"), extension);
                return Self::write_pasted_file(to, base_name, contents.data, "video");
            }
            Message::PasteText(to) => {
                return clipboard::read_data::<ClipboardPasteText>().map(move |contents_opt| {
                    match contents_opt {
                        Some(contents) => {
                            cosmic::action::app(Message::PasteTextContents(to.clone(), contents))
                        }
                        None => cosmic::action::none(),
                    }
                });
            }
            Message::PasteTextContents(to, contents) => {
                // Generate unique filename for the pasted text
                let base_name = format!("{}.txt", fl!("pasted-text"));
                return Self::write_pasted_file(to, base_name, contents.data, "text");
            }
            Message::CheckClipboard => {
                // Check if clipboard has any paste-able content and cache it
                return clipboard::read_data::<ClipboardPaste>().map(|contents_opt| {
                    match contents_opt {
                        Some(contents) if contents.paths.is_empty() => cosmic::action::app(
                            Message::RetryCheckClipboard(ClipboardCache::Files(contents)),
                        ),
                        Some(contents) => cosmic::action::app(Message::ClipboardCached(
                            ClipboardCache::Files(contents),
                        )),
                        _ => cosmic::action::app(Message::CheckClipboardImage),
                    }
                });
            }
            Message::CheckClipboardImage => {
                return clipboard::read_data::<ClipboardPasteImage>().map(|contents_opt| {
                    match contents_opt {
                        Some(contents) => cosmic::action::app(Message::ClipboardCached(
                            ClipboardCache::Image(contents),
                        )),
                        None => cosmic::action::app(Message::CheckClipboardVideo),
                    }
                });
            }
            Message::CheckClipboardVideo => {
                return clipboard::read_data::<ClipboardPasteVideo>().map(|contents_opt| {
                    match contents_opt {
                        Some(contents) => cosmic::action::app(Message::ClipboardCached(
                            ClipboardCache::Video(contents),
                        )),
                        None => cosmic::action::app(Message::CheckClipboardText),
                    }
                });
            }
            Message::CheckClipboardText => {
                return clipboard::read_data::<ClipboardPasteText>().map(|contents_opt| {
                    cosmic::action::app(Message::ClipboardCached(match contents_opt {
                        Some(contents) => ClipboardCache::Text(contents),
                        None => ClipboardCache::Empty,
                    }))
                });
            }
            Message::RetryCheckClipboard(cache) => {
                let mut cmds = Vec::new();
                cmds.push(self.update(Message::ClipboardCached(cache)));

                cmds.push(
                    iced::Task::future(tokio::time::sleep(Duration::from_millis(300)))
                        .discard()
                        .chain(
                            clipboard::read_data::<ClipboardPaste>().map(|contents_opt| {
                                match contents_opt {
                                    Some(contents) if !contents.paths.is_empty() => {
                                        cosmic::action::app(Message::ClipboardCached(
                                            ClipboardCache::Files(contents),
                                        ))
                                    }
                                    _ => cosmic::action::app(Message::CheckClipboardImage),
                                }
                            }),
                        ),
                );
                return Task::batch(cmds);
            }
            Message::ClipboardCached(cache) => {
                self.clipboard_cache = cache;
            }
            Message::PendingCancel(id) => {
                if let Some((_, controller)) = self.pending_operations.get(&id) {
                    controller.cancel();
                    self.progress_operations.remove(&id);
                }
            }
            Message::PendingCancelAll => {
                for (id, (_, controller)) in &self.pending_operations {
                    controller.cancel();
                    self.progress_operations.remove(id);
                }
            }
            Message::PendingComplete(id, op_sel) => {
                return self.handle_completed_operations(vec![(id, op_sel)]);
            }
            Message::PendingDismiss => {
                self.progress_operations.clear();
            }
            Message::PendingError(id, err) => {
                return self.handle_operation_errors(vec![(id, err)]);
            }
            Message::PendingResults(completed, errors) => {
                return Task::batch(vec![
                    self.handle_completed_operations(completed),
                    self.handle_operation_errors(errors),
                ]);
            }
            Message::PendingPause(id, pause) => {
                if let Some((_, controller)) = self.pending_operations.get(&id) {
                    if pause {
                        controller.pause();
                    } else {
                        controller.unpause();
                    }
                }
            }
            Message::PendingPauseAll(pause) => {
                for (_, controller) in self.pending_operations.values() {
                    if pause {
                        controller.pause();
                    } else {
                        controller.unpause();
                    }
                }
            }
            Message::PermanentlyDelete(entity_opt) => {
                let paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                if !paths.is_empty() {
                    return self.push_dialog(
                        DialogPage::PermanentlyDelete { paths },
                        Some(PERMANENT_DELETE_BUTTON_ID.clone()),
                    );
                }
            }
            Message::Preview(entity_opt) => {
                self.preview_request.invalidate();
                match self.mode {
                    Mode::App => {
                        let show_details = !self.config.show_details;
                        self.context_page = ContextPage::Preview(None, PreviewKind::Selected);
                        self.core.window.show_context = show_details;
                        return cosmic::task::message(Message::SetShowDetails(show_details));
                    }
                    Mode::Desktop => {
                        let preview_kind = {
                            let mut selected_paths = self.selected_paths(entity_opt);
                            match (selected_paths.next(), selected_paths.next()) {
                                (Some(_), Some(_)) => Some(PreviewKind::Selected),
                                (Some(path), None) => {
                                    Some(PreviewKind::Location(Location::Path(path)))
                                }
                                _ => None,
                            }
                        };

                        if let Some(preview_kind) = preview_kind {
                            let mut settings = window::Settings {
                                decorations: true,
                                min_size: Some(Size::new(360.0, 180.0)),
                                resizable: true,
                                size: Size::new(480.0, 600.0),
                                transparent: true,
                                ..Default::default()
                            };

                            #[cfg(target_os = "linux")]
                            {
                                // Use the dialog ID to make it float
                                settings.platform_specific.application_id =
                                    "com.system76.CosmicFilesDialog".to_string();
                            }

                            let (id, command) = window::open(settings);
                            self.windows.insert(
                                id,
                                Window::new(WindowKind::Preview(entity_opt, preview_kind)),
                            );
                            return Task::batch([
                                self.update_desktop(), // Force re-calculating of directory sizes
                                command.map(|_id| cosmic::action::none()),
                            ]);
                        }
                    }
                }
            }
            Message::RemoveFromRecents(entity_opt) => {
                let paths: Box<[_]> = self.selected_paths(entity_opt).collect();
                return self.operation(Operation::RemoveFromRecents { paths });
            }
            Message::ReloadMimeAppCache => {
                return self.refresh_mime_app_cache();
            }
            Message::MimeAppCacheLoaded(request, cache) => {
                if !self.mime_cache_request.finish(&request) {
                    return Task::none();
                }
                self.mime_app_cache = cache;
            }
            Message::RescanRecents => {
                return self.rescan_recents();
            }
            Message::RescanTrash => {
                // Refresh the cached state off-thread (Message::TrashStateRefreshed repaints the icon)
                // and rescan tabs.
                return Task::batch([
                    Self::refresh_trash_state(),
                    self.rescan_trash(),
                    self.update_desktop(),
                ]);
            }
            Message::TrashStateRefreshed(request, is_empty) => {
                if !Trash::finish_refresh(&request, is_empty) {
                    return Task::none();
                }
                let maybe_entity = self.nav_model.iter().find(|&entity| {
                    self.nav_model
                        .data::<Location>(entity)
                        .is_some_and(|loc| matches!(loc, Location::Trash))
                });
                if let Some(entity) = maybe_entity {
                    self.nav_model
                        .icon_set(entity, icon::icon(Trash::icon_symbolic(16)));
                }
            }
            Message::Rename(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
                    && let Some(items) = tab.items_opt()
                {
                    // Pair each selected path with its cached is_dir; re-stating here would
                    // block the GUI thread on a slow mount.
                    let selected: Box<[_]> = items
                        .iter()
                        .filter_map(|item| {
                            if item.state.selected {
                                Some((item.path_opt()?.to_path_buf(), item.metadata.is_dir()))
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !selected.is_empty() {
                        //TODO: batch rename
                        let mut last_name = String::new();
                        let tasks: Vec<_> = selected
                            .into_iter()
                            .filter_map(|(path, dir)| {
                                let parent = path.parent()?.to_path_buf();
                                let name = path.file_name()?.to_str()?.to_string();
                                last_name = name.clone();
                                Some(self.dialog_pages.push_back(DialogPage::RenameItem {
                                    from: path,
                                    parent,
                                    name,
                                    dir,
                                }))
                            })
                            .collect();
                        let tasks = tasks.into_iter().chain([
                            widget::text_input::focus(self.dialog_text_input.clone()),
                            widget::text_input::select_until_last(
                                self.dialog_text_input.clone(),
                                &last_name,
                                '.',
                            ),
                        ]);
                        return Task::batch(tasks);
                    }
                }
            }
            Message::ReplaceResult(replace_result) => {
                if let Some((dialog_page, task)) = self.dialog_pages.pop_front() {
                    match dialog_page {
                        DialogPage::Replace { tx, .. } => {
                            // The task of the pop hides the desktop's dialog window with the
                            // last dialog.
                            let tasks = vec![
                                task,
                                Task::future(async move {
                                    let _ = tx.send(replace_result).await;
                                    cosmic::action::none()
                                }),
                            ];
                            return Task::batch(tasks);
                        }
                        other => {
                            log::warn!("tried to send replace result to the wrong dialog");
                            return Task::batch([task, self.dialog_pages.push_front(other)]);
                        }
                    }
                }
            }
            Message::ItemErrorResult(resolution) => {
                if let Some((dialog_page, task)) = self.dialog_pages.pop_front() {
                    match dialog_page {
                        DialogPage::ItemError { tx, .. } => {
                            let tasks = vec![
                                task,
                                Task::future(async move {
                                    let _ = tx.send(resolution).await;
                                    cosmic::action::none()
                                }),
                            ];
                            return Task::batch(tasks);
                        }
                        other => {
                            log::warn!("tried to send item error result to the wrong dialog");
                            return Task::batch([task, self.dialog_pages.push_front(other)]);
                        }
                    }
                }
            }
            Message::RestoreFromTrash(entity_opt) => {
                let mut trash_items = Vec::new();
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
                    && let Some(items) = tab.items_opt()
                {
                    for item in items {
                        if item.state.selected {
                            if let ItemMetadata::Trash { entry, .. } = &item.metadata {
                                trash_items.push(entry.clone());
                            } else {
                                //TODO: error on trying to restore non-trash file?
                            }
                        }
                    }
                }
                if !trash_items.is_empty() {
                    return self.operation(Operation::Restore { items: trash_items });
                }
            }
            Message::ScrollTab(scroll_speed) => {
                let entity = self.tab_model.active();
                return self.update(Message::TabMessage(
                    Some(entity),
                    tab::Message::ScrollTab(f32::from(scroll_speed) / 10.0),
                ));
            }
            Message::SearchActivate => {
                let mut tasks = vec![];

                if self.search_get().is_none() {
                    tasks.push(self.search_set_active(Some(String::new())));
                } else {
                    tasks.push(widget::text_input::focus(self.search_id.clone()));
                };

                return Task::batch(tasks);
            }
            Message::SearchClear => {
                return self.search_set_active(None);
            }
            Message::SearchInput(input) => {
                return self.search_set_active(Some(input));
            }
            Message::SetShowDetails(show_details) => {
                self.preview_request.invalidate();
                config_set!(show_details, show_details);
                return self.update_config();
            }
            Message::SetShowRecents(show_recents) => {
                config_set!(show_recents, show_recents);
                return self.update_config();
            }
            Message::SetTypeToSearch(type_to_search) => {
                config_set!(type_to_search, type_to_search);
                return self.update_config();
            }
            Message::SystemThemeModeChange => {
                return self.update_config();
            }
            Message::TabActivate(entity) => {
                self.preview_request.invalidate();
                self.navigation.invalidate();
                let mut tasks = vec![];

                // Activate new tab
                self.tab_model.activate(entity);
                if let Some(tab) = self.tab_model.data::<Tab>(entity) {
                    {
                        //Restore scroll
                        //TODO: why do scrollers with different IDs get the same scroll position?
                        let scroll = tab.scroll_opt.unwrap_or_default();
                        tasks.push(scrollable::scroll_to(
                            tab.scrollable_id.clone(),
                            AbsoluteOffset {
                                x: Some(scroll.x),
                                y: Some(scroll.y),
                            },
                        ));
                    }
                    self.activate_nav_model_location(&tab.location.clone());
                }
                tasks.push(self.update_title());
                return Task::batch(tasks);
            }
            Message::TabNext => {
                let len = self.tab_model.len();
                let pos = (self
                    .tab_model
                    .position(self.tab_model.active())
                    .expect("should always be at least one tab open")
                    + 1)
                    // Wraparound to 0 if i + 1 > num of tabs
                    % len as u16;

                let entity = self.tab_model.entity_at(pos);
                if let Some(entity) = entity {
                    return self.update(Message::TabActivate(entity));
                }
            }
            Message::TabPrev => {
                let pos = self
                    .tab_model
                    .position(self.tab_model.active())
                    .expect("should always be at least one tab open")
                    .checked_sub(1)
                    // Subtraction underflow => last tab; i.e. it wraps around
                    .unwrap_or_else(|| (self.tab_model.len() as u16).saturating_sub(1));

                let entity = self.tab_model.entity_at(pos);
                if let Some(entity) = entity {
                    return self.update(Message::TabActivate(entity));
                }
            }
            Message::TabClose(entity_opt) => {
                self.preview_request.invalidate();
                self.navigation.invalidate();
                let mut tasks = Vec::with_capacity(2);

                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());

                // If the last tab is closed, close the window
                // Otherwise, activate closest item
                if self.tab_model.len() == 1 {
                    tasks.push(Task::future(async move {
                        cosmic::action::app(Message::WindowClose)
                    }));
                } else if entity == self.tab_model.active()
                    && let Some(position) = self.tab_model.position(entity)
                {
                    let new_position = if position > 0 {
                        position - 1
                    } else {
                        position + 1
                    };

                    if let Some(new_entity) = self.tab_model.entity_at(new_position) {
                        tasks.push(self.update(Message::TabActivate(new_entity)));
                    }
                }

                // Remove item
                self.tab_model.remove(entity);

                tasks.push(self.update_watcher());

                return Task::batch(tasks);
            }
            Message::TabConfig(config) => {
                if config != self.config.tab {
                    config_set!(tab, config);
                    return self.update_config();
                }
            }
            Message::ToggleFoldersFirst => {
                let mut config = self.config.tab;
                config.folders_first = !config.folders_first;
                return self.update(Message::TabConfig(config));
            }
            Message::ToggleShowHidden => {
                let mut config = self.config.tab;
                config.show_hidden = !config.show_hidden;
                return self.update(Message::TabConfig(config));
            }
            Message::TabMessage(entity_opt, tab_message) => {
                if matches!(
                    &tab_message,
                    tab::Message::EditLocation(_) | tab::Message::EditLocationEnable
                ) {
                    self.navigation.invalidate();
                }
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                // The context menu opens on right-button release, so refresh paste availability now
                let right_click = matches!(tab_message, tab::Message::RightClick(..));

                let tab_commands = match self.tab_model.data_mut::<Tab>(entity) {
                    Some(tab) => tab.update(tab_message, self.modifiers),
                    _ => Vec::new(),
                };

                let mut commands = Vec::new();
                if right_click {
                    commands.push(self.update(Message::CheckClipboard));
                }
                for tab_command in tab_commands {
                    match tab_command {
                        tab::Command::Action(action) => {
                            commands.push(self.update(action.message(Some(entity))));
                        }
                        tab::Command::AddNetworkDrive => {
                            self.context_page = ContextPage::NetworkDrive;
                            self.set_show_context(true);
                        }
                        tab::Command::AddToSidebar(path) => {
                            let mut favorites = self.config.favorites.clone();
                            let favorite = Favorite::from_path(path);
                            let favorite_path = favorite.path_opt();
                            if !favorites.iter().any(|f| f.path_opt() == favorite_path) {
                                favorites.push(favorite);
                            }
                            config_set!(favorites, favorites);
                            commands.push(self.update_config());
                        }
                        tab::Command::AutoScroll(scroll_speed) => {
                            // converting an f32 to an i16 here by multiplying by 10 and casting to i16
                            // further resolution isn't necessary
                            if let Some(scroll_speed_float) = scroll_speed {
                                self.auto_scroll_speed = Some((scroll_speed_float * 10.0) as i16);
                            } else {
                                self.auto_scroll_speed = None;
                            }
                        }
                        tab::Command::ChangeLocation(tab_title, tab_path, selection_paths) => {
                            self.preview_request.invalidate();
                            self.navigation.invalidate();
                            self.activate_nav_model_location(&tab_path);

                            self.tab_model.text_set(entity, tab_title);
                            // clear the prefix selection buffer when changing location
                            self.type_select_prefix.clear();
                            commands.push(Task::batch([
                                self.update_title(),
                                self.update_watcher(),
                                self.update_tab(entity, tab_path, selection_paths),
                            ]));
                        }
                        tab::Command::EditLocationSubmit(edit_location, typed_uri) => {
                            let request = self.navigation.begin();
                            commands.push(Task::future(async move {
                                let target = tokio::task::spawn_blocking(move || {
                                    crate::navigation::resolve_edit_location(
                                        edit_location,
                                        typed_uri,
                                    )
                                })
                                .await
                                .ok()
                                .flatten();
                                cosmic::action::app(Message::NavigationResolved {
                                    entity,
                                    request,
                                    target,
                                })
                            }));
                        }
                        tab::Command::ParseDesktopEntry(path, work_id) => {
                            #[cfg(feature = "desktop")]
                            {
                                let lang_id = crate::localize::LANGUAGE_LOADER.current_language();
                                let language = lang_id.language.as_str().to_string();
                                commands.push(Task::future(async move {
                                    let parsed = tokio::task::spawn_blocking(move || {
                                        let actions = cosmic::desktop::load_desktop_file(
                                            &[language],
                                            path.clone(),
                                        )
                                        .map(menu::DesktopEntryActions::from_entry);
                                        (path, actions)
                                    })
                                    .await
                                    .ok();
                                    match parsed {
                                        Some((path, actions)) => {
                                            cosmic::action::app(Message::TabMessage(
                                                Some(entity),
                                                tab::Message::DesktopEntryParsed(
                                                    path, work_id, actions,
                                                ),
                                            ))
                                        }
                                        None => cosmic::action::none(),
                                    }
                                }));
                            }
                            #[cfg(not(feature = "desktop"))]
                            {
                                let _ = (path, work_id);
                            }
                        }
                        tab::Command::Surface(action) => {
                            // re-type the tab's surface action the way its messages are re-typed
                            let action = action
                                .map(move |message| Message::TabMessage(Some(entity), message));
                            commands.push(self.update(Message::Surface(action)));
                        }
                        tab::Command::Delete(paths) => commands.push(Self::delete(paths)),
                        tab::Command::DropFiles(to, from) => {
                            commands.push(self.update(Message::PasteContents(to, from)));
                        }
                        tab::Command::ClearRecents => {
                            Self::clear_recently_used();
                        }
                        tab::Command::EmptyTrash => {
                            return self.push_dialog(
                                DialogPage::EmptyTrash,
                                Some(EMPTY_TRASH_BUTTON_ID.clone()),
                            );
                        }
                        #[cfg(feature = "desktop")]
                        tab::Command::ExecEntryAction(command) => {
                            Self::exec_entry_action(&command);
                        }
                        tab::Command::RunContextAction(action) => {
                            let paths: Box<[_]> = self.selected_paths(Some(entity)).collect();
                            if let Some(preset) = self.config.context_actions.get(action) {
                                if preset.confirm {
                                    commands.push(self.push_dialog(
                                        DialogPage::RunContextAction { action, paths },
                                        Some(CONFIRM_CONTEXT_ACTION_BUTTON_ID.clone()),
                                    ));
                                } else {
                                    context_action::run(
                                        &self.config.context_actions,
                                        action,
                                        &paths,
                                    );
                                }
                            } else {
                                log::warn!("invalid context action index `{action}`");
                            }
                        }
                        tab::Command::Iced(iced_command) => {
                            commands.push(iced_command.0.map(move |x| {
                                cosmic::action::app(Message::TabMessage(Some(entity), x))
                            }));
                        }
                        tab::Command::OpenFile(paths) => commands.push(Self::open_file(&paths)),
                        tab::Command::OpenInNewTab(path) => {
                            commands.push(self.open_tab(Location::Path(path), false, None));
                        }
                        tab::Command::OpenInNewWindow(path) => match env::current_exe() {
                            Ok(exe) => match process::Command::new(&exe).arg(path).spawn() {
                                Ok(_child) => {}
                                Err(err) => {
                                    log::error!("failed to execute {}: {}", exe.display(), err);
                                }
                            },
                            Err(err) => {
                                log::error!("failed to get current executable path: {err}");
                            }
                        },
                        tab::Command::OpenTrash => {
                            //TODO: use handler for x-scheme-handler/trash and open trash:///
                            let mut command = process::Command::new("cosmic-files");
                            command.arg("--trash");
                            match spawn_detached(&mut command) {
                                Ok(()) => {}
                                Err(err) => {
                                    log::warn!("failed to run cosmic-files --trash: {err}");
                                }
                            }
                        }
                        tab::Command::Preview(kind) => {
                            self.preview_request.invalidate();
                            self.context_page = ContextPage::Preview(Some(entity), kind);
                            self.set_show_context(true);
                        }
                        tab::Command::PreviewPath(path) => {
                            let request = self.preview_request.begin();
                            // A breadcrumb ancestor can live on a slow mount, so build its item
                            // off-thread and show it in Message::PreviewReady.
                            commands.push(Self::item_from_path_task(path, move |_, item| {
                                Message::PreviewReady(request, Some(entity), item)
                            }));
                        }
                        tab::Command::SetOpenWith(mime, id) => {
                            self.mime_cache_request.invalidate();
                            let completion = crate::mime_app::queue_default(mime, id);
                            commands.push(Task::future(async move {
                                match completion.await {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => {
                                        log::warn!("failed to set default handler: {err}")
                                    }
                                    Err(err) => log::warn!("failed to set default handler: {err}"),
                                }
                                cosmic::action::app(Message::ReloadMimeAppCache)
                            }));
                        }

                        tab::Command::SetPermissions(path, mode) => {
                            commands.push(self.operation(Operation::SetPermissions { path, mode }));
                        }
                        tab::Command::SetMultiplePermissions(permissions) => {
                            commands.push(
                                self.join_operations(
                                    permissions
                                        .into_iter()
                                        .map(|(path, mode)| Operation::SetPermissions {
                                            path,
                                            mode,
                                        })
                                        .collect(),
                                ),
                            );
                        }
                        tab::Command::WindowDrag => {
                            if let Some(window_id) = self.core.main_window_id() {
                                commands.push(window::drag(window_id));
                            }
                        }
                        tab::Command::WindowToggleMaximize => {
                            if let Some(window_id) = self.core.main_window_id() {
                                commands.push(window::toggle_maximize(window_id));
                            }
                        }
                        tab::Command::SetSort(location, heading_options, direction) => {
                            let default_sort = tab::SORT_OPTION_FALLBACK
                                .get(&location)
                                .copied()
                                .unwrap_or((HeadingOptions::Name, true));
                            let changed = if default_sort == (heading_options, direction) {
                                self.state.sort_names.remove(&location).is_some()
                            } else {
                                // force reordering of inserted values so new settings are not dropped in the truncation step
                                _ = self.state.sort_names.remove(&location);
                                _ = self
                                    .state
                                    .sort_names
                                    .insert(location, (heading_options, direction))
                                    .is_none_or(|old| old != (heading_options, direction));

                                const MAX_SORT_NAMES: usize = 999;
                                // TODO potentially configurable limit on max size?
                                if self.state.sort_names.len() > MAX_SORT_NAMES {
                                    // truncate is not a good fit because it drops the items at the end, which are newest...
                                    self.state.sort_names = self
                                        .state
                                        .sort_names
                                        .split_off(self.state.sort_names.len() - MAX_SORT_NAMES);
                                }

                                true
                            };

                            if !self.must_save_sort_names & changed {
                                self.must_save_sort_names = true;
                                return cosmic::Task::future(async move {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                    cosmic::action::app(Message::SaveSortNames)
                                });
                            }
                        }
                    }
                }
                return Task::batch(commands);
            }
            Message::TabNew => {
                let active = self.tab_model.active();
                let location = match self.tab_model.data::<Tab>(active) {
                    Some(tab) => tab.location.clone(),
                    None => Location::Path(home_dir()),
                };
                return self.open_tab(location, true, None);
            }
            Message::TabRescanFailed(entity, request) => {
                let Some(tab) = self.tab_model.data_mut::<Tab>(entity) else {
                    return Task::none();
                };
                if tab.scans.finish(request) == Some(true) {
                    let location = tab.location.clone();
                    return self
                        .rescan_tab_if_idle(entity, location)
                        .unwrap_or_else(Task::none);
                }
            }
            Message::TabRescan(
                entity,
                request,
                mut location,
                parent_item_opt,
                items,
                selection_paths,
            ) => {
                location = location.normalize();
                let selection_paths_present = selection_paths.is_some();

                let mut matched = false;
                let mut rescan_pending = false;
                let mut current_location = None;

                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
                    let Some(pending) = tab.scans.finish(request) else {
                        return Task::none();
                    };
                    rescan_pending = pending;
                    tab.location = tab.location.normalize();
                    matched = location == tab.location;
                    current_location = Some(tab.location.clone());

                    if matched {
                        tab.parent_item_opt = parent_item_opt;
                        tab.set_items(items);
                        let location_str = location.to_string();
                        let sort = self
                            .state
                            .sort_names
                            .get(&location_str)
                            .or_else(|| SORT_OPTION_FALLBACK.get(&location_str))
                            .unwrap_or(&(HeadingOptions::Name, true));

                        tab.sort_name = sort.0;
                        tab.sort_direction = sort.1;

                        if let Some(selection_paths) = selection_paths {
                            tab.select_paths(selection_paths);
                        }
                    }
                }

                if !matched {
                    // Stale rescan superseded by a location change in the meantime; if a
                    // watcher event still wants a rescan, run it for wherever the tab is now.
                    return match current_location {
                        Some(location) if rescan_pending => self
                            .rescan_tab_if_idle(entity, location)
                            .unwrap_or_else(Task::none),
                        _ => Task::none(),
                    };
                }

                let mut tasks = Vec::with_capacity(3);

                if selection_paths_present {
                    // Ensure selected path is scrolled to after redraw
                    tasks.push(Task::done(cosmic::action::app(Message::TabMessage(
                        Some(entity),
                        tab::Message::ScrollToFocused,
                    ))));
                }

                tasks.push(clipboard::read_data::<ClipboardPaste>().map(|p| {
                    cosmic::action::app(Message::CutPaths(match p {
                        Some(s) => match s.kind {
                            ClipboardKind::Copy => Vec::new(),
                            ClipboardKind::Cut { .. } => s.paths,
                        },
                        None => Vec::new(),
                    }))
                }));

                if rescan_pending && let Some(location) = current_location {
                    tasks.extend(self.rescan_tab_if_idle(entity, location));
                }

                return Task::batch(tasks);
            }
            Message::TabView(entity_opt, view) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
                    if matches!(tab.mode, tab::Mode::Desktop) {
                        return Task::none();
                    }

                    tab.config.view = view;
                }
                let mut config = self.config.tab;
                config.view = view;
                return self.update(Message::TabConfig(config));
            }
            Message::CutPaths(paths) => {
                if let Some(tab) = self.tab_model.active_data_mut::<Tab>() {
                    tab.refresh_cut(&paths);
                }
            }
            Message::TimeConfigChange(time_config) => {
                self.config.tab.military_time = time_config.military_time;
                return self.update_config();
            }
            Message::ToggleContextPage(context_page) => {
                self.preview_request.invalidate();
                //TODO: ensure context menus are closed
                if self.context_page == context_page
                    || matches!(self.context_page, ContextPage::Preview(_, _))
                {
                    self.set_show_context(!self.core.window.show_context);
                } else {
                    self.set_show_context(true);
                }
                self.context_page = context_page;
                // Preview status is preserved across restarts
                if matches!(self.context_page, ContextPage::Preview(_, _)) {
                    return cosmic::task::message(cosmic::action::app(Message::SetShowDetails(
                        self.core.window.show_context,
                    )));
                }
            }
            Message::Undo(_id) => {
                // TODO: undo
            }
            Message::UndoTrash(generation, seq, id, recently_trashed) => {
                // The toast is gone, and is not shown again under a dialog that opens soon.
                if generation == self.toast_generation {
                    self.toasts.remove(id);
                }
                self.shown_toasts.retain(|(_, record)| record.seq != seq);
                self.held_toasts.retain(|record| record.seq != seq);

                let icon_sizes = self.config.tab.icon_sizes;

                return cosmic::task::future(async move {
                    // The scan and the reads of the stored copies' identities block.
                    let items = tokio::task::spawn_blocking(move || {
                        let (_parent_item_opt, items) = Location::Trash.scan(icon_sizes);
                        trash_items_of_delete(
                            &trash_candidates(&items, &recently_trashed),
                            &recently_trashed,
                        )
                    })
                    .await
                    .unwrap_or_else(|err| {
                        log::warn!("failed to rescan: {err}");
                        Vec::new()
                    });

                    Message::UndoTrashStart(items)
                });
            }
            Message::UndoTrashStart(items) => {
                return self.operation(Operation::Restore { items });
            }
            Message::WindowClose => {
                if let Some(window_id) = self.core.main_window_id() {
                    self.core.set_main_window_id(None);
                    #[cfg(feature = "notify")]
                    if !self.pending_operations.is_empty() {
                        self.ask_for_notification();
                    }
                    // An operation paused when the window closes has nobody left to resume it, and
                    // would keep the app open for ever, so it runs on as the others do.
                    for (_, controller) in self.pending_operations.values() {
                        controller.unpause();
                    }
                    // A question still waiting closes with the window, which nobody can answer.
                    let (answers, hide) = self.dialog_pages.take_with(Self::cancel_question);
                    let queued_failures = self.notify_queued_failures();
                    return Task::batch([
                        window::close(window_id),
                        hide,
                        self.cancel_unseen(answers),
                        Task::batch(queued_failures),
                        Task::future(async move { cosmic::action::app(Message::MaybeExit) }),
                    ]);
                }
            }
            Message::WindowCloseRequested(id) => {
                let was_dialog_window = self
                    .windows
                    .get(&id)
                    .is_some_and(|window| matches!(window.kind, WindowKind::Dialogs(_)));
                self.remove_window(&id);
                // A dialog window that the compositor closed leaves its dialogs unanswered: the
                // window opens again for them, unless another is still open.
                if was_dialog_window && self.dialog_pages.front().is_some() {
                    return self.update(Message::DesktopDialogs(true));
                }
            }
            Message::WindowMaximize(id, maximized) => {
                return window::maximize(id, maximized);
            }
            Message::WindowNew => match env::current_exe() {
                Ok(exe) => {
                    // initialize command to spawn another instance of this application
                    let mut command = process::Command::new(&exe);

                    // make the new window open at the same location as the currently active tab by
                    // passing respective command line arguments
                    let entity = self.tab_model.active();
                    let active_tab_location =
                        self.tab_model.data::<Tab>(entity).map(|tab| &tab.location);
                    match active_tab_location {
                        Some(
                            Location::Desktop(path, ..)
                            | Location::Path(path)
                            | Location::Search(SearchLocation::Path(path), ..),
                        ) => {
                            command.arg(path);
                        }
                        Some(Location::Network(uri, ..)) => {
                            command.arg(uri);
                        }
                        Some(Location::Recents | Location::Search(SearchLocation::Recents, ..)) => {
                            command.arg("--recents");
                        }
                        Some(Location::Trash | Location::Search(SearchLocation::Trash, ..)) => {
                            command.arg("--trash");
                        }
                        None => {}
                    };

                    // spawn the new window
                    match command.spawn() {
                        Ok(_child) => {}
                        Err(err) => {
                            log::error!("failed to execute {}: {}", exe.display(), err);
                        }
                    }
                }
                Err(err) => {
                    log::error!("failed to get current executable path: {err}");
                }
            },
            Message::ZoomDefault(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                let mut config = self.config.tab;
                if let Some(tab) = self.tab_model.data::<Tab>(entity) {
                    zoom_to_default(tab.config.view, &mut config.icon_sizes);
                }
                return self.update(Message::TabConfig(config));
            }
            Message::ZoomIn(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                let mut config = self.config.tab;
                if let Some(tab) = self.tab_model.data::<Tab>(entity) {
                    zoom_in_view(tab.config.view, &mut config.icon_sizes);
                }
                return self.update(Message::TabConfig(config));
            }
            Message::ZoomOut(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                let mut config = self.config.tab;
                if let Some(tab) = self.tab_model.data::<Tab>(entity) {
                    zoom_out_view(tab.config.view, &mut config.icon_sizes);
                }
                return self.update(Message::TabConfig(config));
            }
            Message::DndEnterNav(entity) => {
                if let Some(location) = self.nav_model.data::<Location>(entity) {
                    self.nav_dnd_hover = Some((location.clone(), Instant::now()));
                    let location = location.clone();
                    return Task::perform(tokio::time::sleep(HOVER_DURATION), move |()| {
                        cosmic::Action::App(Message::DndHoverLocTimeout(location.clone()))
                    });
                }
            }
            Message::DndExitNav => {
                self.nav_dnd_hover = None;
            }
            Message::DndDropNav(entity, data, action) => {
                self.nav_dnd_hover = None;
                if let Some((location, data)) = self.nav_model.data::<Location>(entity).zip(data) {
                    let kind = match action {
                        DndAction::Move => ClipboardKind::Cut { is_dnd: true },
                        _ => ClipboardKind::Copy,
                    };
                    let ret = match location {
                        Location::Path(p) => self.update(Message::PasteContents(
                            p.clone(),
                            ClipboardPaste {
                                kind,
                                paths: data.paths,
                            },
                        )),
                        Location::Trash if matches!(action, DndAction::Move) => {
                            Self::delete(data.paths)
                        }
                        _ => {
                            log::warn!("Copy to trash is not supported.");
                            Task::none()
                        }
                    };
                    return ret;
                }
            }
            Message::DndHoverLocTimeout(location) => {
                if self
                    .nav_dnd_hover
                    .as_ref()
                    .is_some_and(|(loc, i)| *loc == location && i.elapsed() >= HOVER_DURATION)
                {
                    self.nav_dnd_hover = None;
                    self.navigation.invalidate();
                    let entity = self.tab_model.active();
                    let title_opt = match self.tab_model.data_mut::<Tab>(entity) {
                        Some(tab) => {
                            tab.change_location(&location, None);
                            Some(tab.title())
                        }
                        None => None,
                    };
                    if let Some(title) = title_opt {
                        self.tab_model.text_set(entity, title);
                        return Task::batch([
                            self.update_title(),
                            self.update_watcher(),
                            self.update_tab(entity, location, None),
                        ]);
                    }
                }
            }
            Message::DndEnterTab(entity, mimes) => {
                if mimes.iter().all(|m| m.as_str() != "x-cosmic-files/tab-dnd") {
                    self.tab_dnd_hover = Some((entity, Instant::now()));
                    return Task::perform(tokio::time::sleep(HOVER_DURATION), move |()| {
                        cosmic::Action::App(Message::DndHoverTabTimeout(entity))
                    });
                }
            }
            Message::DndExitTab => {
                self.nav_dnd_hover = None;
            }
            Message::DndDropTab(entity, data, action) => {
                self.nav_dnd_hover = None;
                if let Some((tab, data)) = self.tab_model.data::<Tab>(entity).zip(data) {
                    let kind = match action {
                        DndAction::Move => ClipboardKind::Cut { is_dnd: true },
                        _ => ClipboardKind::Copy,
                    };
                    let ret = match &tab.location {
                        Location::Trash if matches!(action, DndAction::Move) => {
                            Self::delete(data.paths)
                        }
                        _ => {
                            if let Some(path) = tab.location.path_opt() {
                                self.update(Message::PasteContents(
                                    path.clone(),
                                    ClipboardPaste {
                                        kind,
                                        paths: data.paths,
                                    },
                                ))
                            } else {
                                log::warn!("{:?} to {:?} is not supported.", action, tab.location);
                                Task::none()
                            }
                        }
                    };
                    return ret;
                }
            }
            Message::DndHoverTabTimeout(entity) => {
                if self
                    .tab_dnd_hover
                    .as_ref()
                    .is_some_and(|(e, i)| *e == entity && i.elapsed() >= HOVER_DURATION)
                {
                    self.tab_dnd_hover = None;
                    return self.update(Message::TabActivate(entity));
                }
            }
            Message::NavBarClose(entity) => {
                if let Some(data) = self.nav_model.data::<MounterData>(entity)
                    && let Some(mounter) = MOUNTERS.get(&data.0)
                {
                    return mounter
                        .unmount(data.1.clone())
                        .map(|()| cosmic::action::none());
                }
            }
            Message::NavBarContext(entity) => {
                self.nav_bar_context_id = entity;

                self.nav_context_info = None;
                let request = self.nav_context_request.begin();
                let location_opt = self.nav_model.data::<Location>(entity).cloned();
                let path_opt = location_opt
                    .as_ref()
                    .and_then(|location| location.path_opt().cloned());
                let is_recents = matches!(location_opt, Some(Location::Recents));
                let info_task = Task::future(async move {
                    let info = tokio::task::spawn_blocking(move || {
                        let (is_file, is_dir) = path_opt
                            .as_ref()
                            .map_or((false, false), |path| (path.is_file(), path.is_dir()));
                        NavContextInfo {
                            is_file,
                            is_dir,
                            has_recents: is_recents && crate::scan::has_recents(),
                        }
                    })
                    .await
                    .unwrap_or_default();
                    cosmic::action::app(Message::NavContextInfoLoaded(entity, request, info))
                });

                let tab_entity = self.tab_model.active();
                if let Some(tab) = self.tab_model.data_mut::<Tab>(tab_entity) {
                    // Close location editing if enabled
                    tab.edit_location = None;
                }
                return info_task;
            }
            Message::NavContextInfoLoaded(entity, request, info) => {
                if self.nav_context_request.finish(&request) && entity == self.nav_bar_context_id {
                    self.nav_context_info = Some((entity, info));
                }
            }
            Message::NavigationResolved {
                entity,
                request,
                target,
            } => {
                if !self.navigation.finish(&request) {
                    return Task::none();
                }
                if let Some((location, selected)) = target {
                    let message = match selected {
                        Some(path) => tab::Message::LocationSelect(location, vec![path]),
                        None => tab::Message::Location(location),
                    };
                    return self.update(Message::TabMessage(Some(entity), message));
                }
            }
            Message::NavSelectChecked {
                entity,
                tab_entity,
                request,
                exists,
                is_dir,
            } => {
                if !self.navigation.is_current(&request)
                    || self.tab_model.data::<Tab>(tab_entity).is_none()
                {
                    return Task::none();
                }
                let Some(location) = self.nav_model.data::<Location>(entity).cloned() else {
                    return Task::none();
                };

                // A gvfs network favorite that isn't present: try to mount it, else report it.
                #[cfg(feature = "gvfs")]
                if let Location::Network(uri, name, Some(path)) = &location
                    && !exists
                {
                    let mut found = false;
                    if let Some(key) = self
                        .mounter_items
                        .iter()
                        .find_map(|(k, items)| {
                            items.iter().find_map(|item| {
                                found |= item.path().is_some_and(|p| path.starts_with(&p))
                                    || item.name() == *name
                                    || item.uri() == *uri;
                                (!item.is_mounted() && found).then_some(*k)
                            })
                        })
                        .or(if found {
                            None
                        } else {
                            // TODO do we need to choose the correct mounter?
                            self.mounter_items.keys().copied().next()
                        })
                        && let Some(mounter) = MOUNTERS.get(&key)
                    {
                        return mounter.network_drive(uri.clone()).map(move |mounted| {
                            if mounted {
                                cosmic::Action::App(Message::NavigationMounted {
                                    entity,
                                    tab_entity,
                                    request: request.clone(),
                                })
                            } else {
                                cosmic::action::none()
                            }
                        });
                    }

                    log::warn!(
                        "failed to open favorite, path does not exist: {}",
                        path.display()
                    );
                    return self.push_dialog(
                        DialogPage::FavoritePathError {
                            path: path.clone(),
                            entity,
                        },
                        Some(FAVORITE_PATH_ERROR_REMOVE_BUTTON_ID.clone()),
                    );
                }

                self.navigation.finish(&request);

                // Other path-bearing favorites: report if missing, otherwise open — a file
                // (local or on a mounted share) launches, a directory is navigated to.
                if let Some(path) = location.path_opt().cloned() {
                    if !exists {
                        log::warn!(
                            "failed to open favorite, path does not exist: {}",
                            path.display()
                        );
                        return self.push_dialog(
                            DialogPage::FavoritePathError { path, entity },
                            Some(FAVORITE_PATH_ERROR_REMOVE_BUTTON_ID.clone()),
                        );
                    }
                    if !is_dir {
                        return Self::open_file(&[path]);
                    }
                }

                return self.update(Message::TabMessage(
                    Some(tab_entity),
                    tab::Message::Location(location),
                ));
            }
            Message::NavMenuOpenWith(path, item) => {
                return self.push_dialog(
                    DialogPage::OpenWith {
                        path,
                        mime: item.mime,
                        selected: 0,
                        store_opt: "x-scheme-handler/mime"
                            .parse::<mime_guess::Mime>()
                            .ok()
                            .and_then(|mime| self.mime_app_cache.get(&mime).first().cloned()),
                        search_app_name: String::new(),
                    },
                    None,
                );
            }
            Message::PreviewReady(request, entity_opt, item) => {
                if !self.preview_request.finish(&request) {
                    return Task::none();
                }
                self.context_page =
                    ContextPage::Preview(entity_opt, PreviewKind::Custom(PreviewItem(item)));
                self.set_show_context(true);
            }
            Message::NavMenuAction(action) => match action {
                NavMenuAction::ClearRecents => Self::clear_recently_used(),
                NavMenuAction::EmptyTrash => {
                    return self
                        .push_dialog(DialogPage::EmptyTrash, Some(EMPTY_TRASH_BUTTON_ID.clone()));
                }
                NavMenuAction::Open(entity) => {
                    if let Some(path) = self
                        .nav_model
                        .data::<Location>(entity)
                        .and_then(Location::path_opt)
                        .cloned()
                    {
                        return Self::open_file(&[path]);
                    }
                }
                NavMenuAction::OpenWith(entity) => {
                    if let Some(path) = self
                        .nav_model
                        .data::<Location>(entity)
                        .and_then(Location::path_opt)
                        .cloned()
                    {
                        return Self::item_from_path_task(path, Message::NavMenuOpenWith);
                    }
                }
                NavMenuAction::RunContextAction(entity, action) => {
                    if let Some(path) = self
                        .nav_model
                        .data::<Location>(entity)
                        .and_then(Location::path_opt)
                        .cloned()
                    {
                        let paths = vec![path];
                        if let Some(preset) = self.config.context_actions.get(action) {
                            if preset.confirm {
                                return self.push_dialog(
                                    DialogPage::RunContextAction {
                                        action,
                                        paths: paths.into_boxed_slice(),
                                    },
                                    Some(CONFIRM_CONTEXT_ACTION_BUTTON_ID.clone()),
                                );
                            }
                            context_action::run(&self.config.context_actions, action, &paths);
                        } else {
                            log::warn!("invalid context action index `{action}`");
                        }
                    }
                }
                NavMenuAction::OpenInNewTab(entity) => {
                    let open_task = match self.nav_model.data::<Location>(entity) {
                        Some(Location::Network(uri, display_name, path)) => self.open_tab(
                            Location::Network(uri.clone(), display_name.clone(), path.clone()),
                            false,
                            None,
                        ),
                        Some(Location::Path(path)) => {
                            self.open_tab(Location::Path(path.clone()), false, None)
                        }
                        Some(Location::Recents) => self.open_tab(Location::Recents, false, None),
                        Some(Location::Trash) => self.open_tab(Location::Trash, false, None),
                        _ => Task::none(),
                    };

                    return open_task;
                }

                // Open the selected path in a new cosmic-files window.
                NavMenuAction::OpenInNewWindow(entity) => 'open_in_new_window: {
                    if let Some(location) = self.nav_model.data::<Location>(entity) {
                        match env::current_exe() {
                            Ok(exe) => {
                                let mut command = process::Command::new(&exe);
                                match location {
                                    Location::Path(path) => {
                                        command.arg(path);
                                    }
                                    Location::Trash => {
                                        command.arg("--trash");
                                    }
                                    Location::Network(uri, _, Some(_)) => {
                                        command.arg(uri);
                                    }
                                    Location::Network(..) => {
                                        command.arg("--network");
                                    }
                                    Location::Recents => {
                                        command.arg("--recents");
                                    }
                                    _ => {
                                        log::error!(
                                            "unsupported location for open in new window: {location:?}"
                                        );
                                        break 'open_in_new_window;
                                    }
                                }
                                match command.spawn() {
                                    Ok(_child) => {}
                                    Err(err) => {
                                        log::error!("failed to execute {}: {}", exe.display(), err);
                                    }
                                }
                            }
                            Err(err) => {
                                log::error!("failed to get current executable path: {err}");
                            }
                        }
                    }
                }

                NavMenuAction::Preview(entity) => {
                    if let Some(path) = self
                        .nav_model
                        .data::<Location>(entity)
                        .and_then(Location::path_opt)
                        .cloned()
                    {
                        // A dead or slow network favorite would freeze the GUI, so build its
                        // item off-thread and show it in Message::PreviewReady.
                        let request = self.preview_request.begin();
                        return Self::item_from_path_task(path, move |_, item| {
                            Message::PreviewReady(request, None, item)
                        });
                    }
                }

                NavMenuAction::RemoveFromSidebar(entity) => {
                    if let Some(FavoriteIndex(favorite_i)) =
                        self.nav_model.data::<FavoriteIndex>(entity)
                    {
                        let mut favorites = self.config.favorites.clone();
                        favorites.remove(*favorite_i);
                        config_set!(favorites, favorites);
                        return self.update_config();
                    }
                }

                NavMenuAction::ChangeSidebarLabel(entity) => {
                    if let Some(favorite) = self.nav_model.data::<FavoriteIndex>(entity).and_then(
                        |FavoriteIndex(favorite_i)| self.config.favorites.get(*favorite_i),
                    ) {
                        let label = favorite.display_name().unwrap_or_else(|| fl!("filesystem"));
                        return Task::batch([
                            self.dialog_pages
                                .push_back(DialogPage::ChangeSidebarLabel { entity, label }),
                            widget::text_input::focus(self.dialog_text_input.clone()),
                            widget::text_input::select_all(self.dialog_text_input.clone()),
                        ]);
                    }
                }
            },
            Message::Recents => {
                if self.config.show_recents {
                    return self.open_tab(Location::Recents, false, None);
                }
            }
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            Message::OutputEvent(output_event, output) => {
                match output_event {
                    OutputEvent::Created(output_info_opt) => {
                        let output_id = output.id();
                        log::info!("output {output_id}: created");

                        let surface_id = WindowId::unique();
                        if let Some(old_surface_id) =
                            self.surface_ids.insert(output.clone(), surface_id)
                        {
                            //TODO: remove old surface?
                            log::warn!(
                                "output {output_id}: already had surface ID {old_surface_id:?}"
                            );
                        }

                        let display = match output_info_opt {
                            Some(output_info) => match output_info.name {
                                Some(output_name) => {
                                    self.surface_names.insert(surface_id, output_name.clone());
                                    output_name
                                }
                                None => {
                                    log::warn!("output {output_id}: no output name");
                                    String::new()
                                }
                            },
                            None => {
                                log::warn!("output {output_id}: no output info");
                                String::new()
                            }
                        };

                        let (entity, command) = self.open_tab_entity(
                            Location::Desktop(crate::desktop_dir(), display, self.config.desktop),
                            false,
                            None,
                            widget::Id::unique(),
                            Some(surface_id),
                        );
                        self.windows
                            .insert(surface_id, Window::new(WindowKind::Desktop(entity)));
                        return Task::batch([
                            command,
                            cosmic::task::message(cosmic::Action::Surface(
                                cosmic::surface::action::app_layer_shell(
                                    |_| Default::default(),
                                    move |_: &mut App| SctkLayerSurfaceSettings {
                                        id: surface_id,
                                        layer: Layer::Bottom,
                                        keyboard_interactivity: KeyboardInteractivity::OnDemand,
                                        input_zone: None,
                                        anchor: Anchor::TOP
                                            | Anchor::BOTTOM
                                            | Anchor::LEFT
                                            | Anchor::RIGHT,
                                        output: IcedOutput::Output(output.clone()),
                                        namespace: "cosmic-files-applet".into(),
                                        size: Some((None, None)),
                                        margin: IcedMargin {
                                            top: 0,
                                            bottom: 0,
                                            left: 0,
                                            right: 0,
                                        },
                                        exclusive_zone: 0,
                                        size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
                                    },
                                    None,
                                ),
                            )),
                            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
                            overlap_notify(surface_id, true),
                        ]);
                    }
                    OutputEvent::Removed => {
                        log::info!("output {}: removed", output.id());
                        match self.surface_ids.remove(&output) {
                            Some(surface_id) => {
                                self.remove_window(&surface_id);
                                self.surface_names.remove(&surface_id);
                                return destroy_layer_surface(surface_id);
                            }
                            None => {
                                log::warn!("output {}: no surface found", output.id());
                            }
                        }
                    }
                    OutputEvent::InfoUpdate(_output_info) => {
                        log::info!("output {}: info update", output.id());
                    }
                }
            }
            Message::Cosmic(cosmic) => {
                // Forward cosmic messages
                return Task::perform(async move { cosmic }, cosmic::action::cosmic);
            }
            Message::None => {}
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            Message::Overlap(w_id, overlap_notify_event) => match overlap_notify_event {
                OverlapNotifyEvent::OverlapLayerAdd {
                    identifier,
                    namespace,
                    logical_rect,
                    exclusive,
                    ..
                } => {
                    if exclusive > 0 || namespace == "Dock" || namespace == "Panel" {
                        self.overlap.insert(identifier, (w_id, logical_rect));
                        self.handle_overlap();
                    }
                }
                OverlapNotifyEvent::OverlapLayerRemove { identifier } => {
                    self.overlap.remove(&identifier);
                    self.handle_overlap();
                }
                _ => {}
            },
            Message::Size(window_id, size) => {
                if self.core.main_window_id() == Some(window_id) {
                    self.size = Some(size);
                } else {
                    #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
                    self.layer_sizes.insert(window_id, size);
                }
            }
            Message::Eject => {
                #[cfg(feature = "gvfs")]
                {
                    let mut paths = self.selected_paths(None);
                    if let Some(p) = paths.next() {
                        {
                            for (k, mounter_items) in &self.mounter_items {
                                if let Some(mounter) = MOUNTERS.get(k)
                                    && let Some(item) = mounter_items
                                        .iter()
                                        .find(|&item| item.path().is_some_and(|path| path == p))
                                {
                                    return mounter
                                        .unmount(item.clone())
                                        .map(|()| cosmic::action::none());
                                }
                            }
                        }
                    }
                }
            }
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            Message::Focused(id) => {
                if let Some(w) = self.windows.get(&id) {
                    match &w.kind {
                        WindowKind::Desktop(entity) => self.tab_model.activate(*entity),
                        _ => {}
                    };
                }
                // Check clipboard when window gains focus
                // HACK: Wait a moment for the data to be available.
                return cosmic::task::future(async {
                    _ = tokio::time::sleep(Duration::from_millis(300)).await;
                    cosmic::action::app(Message::CheckClipboard)
                });
            }
            Message::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Surface(action));
            }
            Message::SaveSortNames => {
                self.must_save_sort_names = false;
                if let Some(state_handler) = self.state_handler.as_ref()
                    && let Err(err) = state_handler
                        .set::<&FxOrderMap<String, (HeadingOptions, bool)>>(
                            "sort_names",
                            &self.state.sort_names,
                        )
                {
                    log::warn!("Failed to save sort names: {err:?}");
                }
            }
            Message::NavigationMounted {
                entity,
                tab_entity,
                request,
            } => {
                if !self.navigation.finish(&request)
                    || self.tab_model.active() != tab_entity
                    || self.tab_model.data::<Tab>(tab_entity).is_none()
                {
                    return Task::none();
                }
                return self.on_nav_select(entity);
            }
            Message::NetworkDriveOpenEntityAfterMount { entity } => {
                return self.on_nav_select(entity);
            }
            Message::NetworkDriveOpenTabAfterMount { location } => {
                return self.open_tab(location, false, None);
            }
            Message::ReorderTab(ReorderEvent {
                dragged,
                target,
                position,
            }) => {
                _ = self.tab_model.reorder(dragged, target, position);
            }
        }

        Task::none()
    }

    /// Handles an Escape; `on_escape` follows it with the toast step.
    fn handle_escape(&mut self) -> Task<Message> {
        let entity = self.tab_model.active();

        // Close dialog if open
        if let Some((_, task)) = self.dialog_pages.pop_front() {
            return task;
        }

        // Close gallery mode if open
        if let Some(tab) = self.tab_model.data_mut::<Tab>(entity)
            && tab.gallery
        {
            tab.gallery = false;
            return Task::none();
        }

        // Close menus and context panes in order per message
        // Why: It'd be weird to close everything all at once
        // Usually, the Escape key (for example) closes menus and panes one by one instead
        // of closing everything on one press
        if self.core.window.show_context {
            self.preview_request.invalidate();
            self.set_show_context(false);
            return cosmic::task::message(cosmic::action::app(Message::SetShowDetails(false)));
        }
        if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
            if tab.edit_location.is_some() {
                tab.edit_location = None;
                return Task::none();
            }

            let had_focused_button = tab.select_focus_id().is_some();
            if tab.select_none() {
                if had_focused_button {
                    // Unfocus if there was a focused button
                    return widget::button::focus(widget::Id::unique());
                }
                return Task::none();
            }
        }

        if self.search_get().is_some() {
            // Close search if open
            return self.search_set_active(None);
        }

        Task::none()
    }

    fn handle_completed_operations(
        &mut self,
        completed: Vec<(u64, OperationSelection)>,
    ) -> Task<Message> {
        let mut commands = Vec::with_capacity(4 * completed.len());
        let mut op_sel = OperationSelection::default();
        for (id, op_sel_pending) in completed {
            op_sel.ignored.extend(op_sel_pending.ignored);
            op_sel.selected.extend(op_sel_pending.selected);
            if let Some((op, _)) = self.pending_operations.remove(&id) {
                let op = without_permanent_deletes(op, &op_sel_pending.deleted);
                // Show toast for some operations
                if matches!(op, Operation::Delete { .. }) {
                    if !op_sel_pending.trashed.is_empty() {
                        self.show_toast(HeldToast::Undo(op_sel_pending.trashed.clone()));
                    }
                } else if let Some(text) = op.toast() {
                    self.show_toast(HeldToast::Text(text));
                }

                // If a favorite for a path has been renamed or moved, update it.
                if let Operation::Rename { ref from, ref to } = op {
                    if self.update_favorites([(from, to)].as_slice()) {
                        commands.push(self.update_config());
                    }
                } else if let Operation::Move { ref to, .. } = op {
                    commands.push(self.follow_moved_favorites(
                        &op_sel_pending.moved,
                        &op_sel_pending.kept_both,
                        to,
                    ));
                }

                if matches!(op, Operation::RemoveFromRecents { .. }) {
                    commands.push(self.rescan_recents());
                }

                self.complete_operations.insert(id, op);
                cap_operation_history(&mut self.complete_operations);
            }
        }
        // Close progress notification if all relevant operations are finished
        if !self
            .pending_operations
            .values()
            .any(|(op, _)| op.show_progress_notification())
        {
            self.progress_operations.clear();
        }
        // The in-progress notification closes once nothing is pending.
        commands.push(self.update_notification());
        // Rescan and select based on operation
        commands.push(self.rescan_operation_selection(op_sel));

        Task::batch(commands)
    }

    fn handle_operation_errors(&mut self, errors: Vec<(u64, OperationError)>) -> Task<Message> {
        let mut tasks = Vec::new();
        let mut failed = Vec::new();
        for (id, err) in errors.into_iter() {
            if let Some((op, controller)) = self.pending_operations.remove(&id) {
                // What a move removed has left its place, as after a success, also when the move
                // was cancelled or a cancel came after it had ended.
                if let (
                    OperationErrorType::Cancelled { selection }
                    | OperationErrorType::Failed { selection, .. }
                    | OperationErrorType::Skipped { selection, .. },
                    Operation::Move { to, .. },
                ) = (&err.kind, &op)
                {
                    tasks.push(self.follow_moved_favorites(
                        &selection.moved,
                        &selection.kept_both,
                        to,
                    ));
                }
                // What a delete trashed before it was cancelled or skipped items is offered for Undo
                // once no dialog is left, also when the dialog is not shown.
                if let (
                    OperationErrorType::Cancelled { selection }
                    | OperationErrorType::Skipped { selection, .. },
                    Operation::Delete { .. },
                ) = (&err.kind, &op)
                    && !selection.trashed.is_empty()
                {
                    self.show_toast(HeldToast::Undo(selection.trashed.clone()));
                }
                // Only show dialog if not cancelled
                if !controller.is_cancelled() {
                    match &err.kind {
                        OperationErrorType::Generic(_)
                        | OperationErrorType::Failed { .. }
                        | OperationErrorType::Cancelled { .. } => {
                            failed.push(id);
                        }
                        // What the operation did is shown as a success would show it.
                        OperationErrorType::Skipped { selection, .. } => {
                            failed.push(id);
                            tasks.push(self.rescan_operation_selection(selection.clone()));
                        }
                        OperationErrorType::PasswordRequired { skipped, .. } => {
                            // What the archives before it skipped is listed as any skip is.
                            if !skipped.is_empty() {
                                failed.push(id);
                            }
                            tasks.extend(self.notify_password_required());
                            tasks.push(self.dialog_pages.push_back(DialogPage::ExtractPassword {
                                id,
                                password: String::new(),
                            }));
                        }
                    }
                }

                // Remove from progress
                self.progress_operations.remove(&id);
                self.failed_operations.insert(id, (op, controller, err));
                cap_operation_history(&mut self.failed_operations);
            }
        }
        if !failed.is_empty() {
            // With the window closed no dialog is seen, so a notification says what failed.
            tasks.extend(self.notify_failed_operations(&failed));
            tasks.push(
                self.dialog_pages
                    .push_back(DialogPage::FailedOperations(failed)),
            );
            tasks.push(widget::text_input::focus(self.dialog_text_input.clone()));
        }

        // Close progress notification if all relevant operations are finished
        if !self
            .pending_operations
            .values()
            .any(|(op, _)| op.show_progress_notification())
        {
            self.progress_operations.clear();
        }
        // The in-progress notification closes once nothing is pending.
        tasks.push(self.update_notification());
        Task::batch(tasks)
    }

    /// Points the favorites under each moved source at its new place, and those under an item
    /// that Keep both put under another name at that name.
    fn follow_moved_favorites(
        &mut self,
        sources: &[PathBuf],
        kept_both: &[(PathBuf, PathBuf)],
        to: &Path,
    ) -> Task<Message> {
        // An item that Keep both renamed comes first, since the first change that holds a
        // favorite moves it, and the change of a moved folder around the item would point it at
        // what holds its old name.
        let path_changes: Box<[_]> =
            kept_both
                .iter()
                .map(|(from, renamed)| (from.as_path(), renamed.clone()))
                .chain(sources.iter().filter_map(|from| {
                    from.file_name().map(|name| (from.as_path(), to.join(name)))
                }))
                .collect();
        if self.update_favorites(&path_changes) {
            self.update_config()
        } else {
            Task::none()
        }
    }

    fn remove_window(&mut self, id: &window::Id) {
        if let Some(window) = self.windows.remove(id)
            && let WindowKind::Desktop(entity) = window.kind
        {
            // Remove the tab from the tab model
            self.tab_model.remove(entity);
        }
    }

    fn rescan_operation_selection(&mut self, op_sel: OperationSelection) -> Task<Message> {
        log::info!("rescan_operation_selection {op_sel:?}");
        let entity = self.tab_model.active();
        let Some(tab) = self.tab_model.data::<Tab>(entity) else {
            return Task::none();
        };
        let Some(items) = tab.items_opt() else {
            return Task::none();
        };
        for item in items {
            if item.state.selected {
                if let Some(path) = item.path_opt()
                    && (op_sel.selected.contains(path) || op_sel.ignored.contains(path))
                {
                    // Ignore if path in selected or ignored paths
                    continue;
                }

                // Return if there is a previous selection not matching
                return Task::none();
            }
        }
        self.update_tab(entity, tab.location.clone(), Some(op_sel.selected))
    }

    fn update_tab(
        &mut self,
        entity: Entity,
        location: Location,
        selection_paths: Option<Vec<PathBuf>>,
    ) -> Task<Message> {
        if let Location::Search(_, term, ..) = location {
            self.search_set(entity, Some(term), selection_paths)
        } else {
            self.rescan_tab(entity, location, selection_paths)
        }
    }

    fn rescan_tab(
        &mut self,
        entity: Entity,
        location: Location,
        selection_paths: Option<Vec<PathBuf>>,
    ) -> Task<Message> {
        log::info!("rescan_tab {entity:?} {location:?} {selection_paths:?}");
        let Some(tab) = self.tab_model.data_mut::<Tab>(entity) else {
            return Task::none();
        };
        let request = tab.scans.begin();
        let icon_sizes = self.config.tab.icon_sizes;
        let mounter_items = self.mounter_items.clone();

        Task::future(async move {
            let location2 = location.clone();
            match tokio::task::spawn_blocking(move || location2.scan(icon_sizes)).await {
                Ok((parent_item_opt, mut items)) => {
                    #[cfg(feature = "gvfs")]
                    {
                        let mounter_paths: Box<[_]> = mounter_items
                            .values()
                            .flatten()
                            .filter_map(MounterItem::path)
                            .collect();
                        if !mounter_paths.is_empty() {
                            for item in &mut items {
                                item.is_mount_point =
                                    item.path_opt().is_some_and(|p| mounter_paths.contains(p));
                            }
                        }
                    }

                    cosmic::action::app(Message::TabRescan(
                        entity,
                        request,
                        location,
                        parent_item_opt,
                        items,
                        selection_paths,
                    ))
                }
                Err(err) => {
                    log::warn!("failed to rescan: {err}");
                    cosmic::action::app(Message::TabRescanFailed(entity, request))
                }
            }
        })
    }

    fn rescan_tab_if_idle(&mut self, entity: Entity, location: Location) -> Option<Task<Message>> {
        if self
            .tab_model
            .data_mut::<Tab>(entity)?
            .scans
            .defer_if_running()
        {
            return None;
        }
        Some(self.update_tab(entity, location, None))
    }

    fn refresh_tab_entries(
        &mut self,
        entity: Entity,
        paths: Vec<PathBuf>,
    ) -> Option<Task<Message>> {
        let tab = self.tab_model.data_mut::<Tab>(entity)?;
        let location = tab.location.clone();
        let sizes = tab.config.icon_sizes;
        let requests = tab.refresh_requests(paths);
        Some(Task::future(async move {
            let refreshed = tokio::task::spawn_blocking(move || {
                requests
                    .into_iter()
                    .map(|(path, work_id)| {
                        let item_opt = fs::metadata(&path).ok().and_then(|metadata| {
                            let name = path.file_name()?.to_str()?.to_owned();
                            Some(crate::item::item_from_entry(
                                path.clone(),
                                name,
                                metadata,
                                sizes,
                            ))
                        });
                        tab::EntryRefresh {
                            path,
                            work_id,
                            item_opt,
                        }
                    })
                    .collect()
            })
            .await
            .inspect_err(|err| log::warn!("failed to refresh watched entries: {err}"))
            .unwrap_or_default();
            cosmic::action::app(Message::TabRefreshEntries(entity, location, refreshed))
        }))
    }

    fn rescan_trash(&mut self) -> Task<Message> {
        let needs_reload: Box<[_]> = self
            .tab_model
            .iter()
            .filter_map(|entity| {
                let tab = self.tab_model.data::<Tab>(entity)?;
                tab.location
                    .is_trash()
                    .then_some((entity, tab.location.clone()))
            })
            .collect();

        let commands = needs_reload
            .into_iter()
            .filter_map(|(entity, location)| self.rescan_tab_if_idle(entity, location));

        Task::batch(commands)
    }

    fn refresh_trash_state() -> Task<Message> {
        let request = Trash::begin_refresh();
        Task::future(async move {
            match tokio::task::spawn_blocking(Trash::is_empty).await {
                Ok(is_empty) => {
                    cosmic::action::app(Message::TrashStateRefreshed(request, is_empty))
                }
                Err(err) => {
                    log::warn!("failed to read trash state: {err}");
                    cosmic::action::none()
                }
            }
        })
    }

    /// Rebuild the mime-app cache off-thread. Scanning every desktop entry (and resolving the
    /// default terminal) blocks, so it must never run inline in `update`/`view`/`init`;
    /// [`Message::MimeAppCacheLoaded`] swaps in the freshly built cache.
    fn refresh_mime_app_cache(&mut self) -> Task<Message> {
        let request = self.mime_cache_request.begin();
        Task::future(async move {
            match tokio::task::spawn_blocking(MimeAppCache::new).await {
                Ok(cache) => cosmic::action::app(Message::MimeAppCacheLoaded(request, cache)),
                Err(err) => {
                    log::warn!("failed to reload mime app cache: {err}");
                    cosmic::action::none()
                }
            }
        })
    }

    /// Build the [`crate::item::Item`] for `path` off the GUI thread and hand it to `to_message`.
    /// `item_from_path` does an `fs::metadata` plus a `read_dir`/gvfs stat, which blocks on a
    /// dead or slow mount.
    fn item_from_path_task(
        path: PathBuf,
        to_message: impl FnOnce(PathBuf, Box<crate::item::Item>) -> Message + Send + 'static,
    ) -> Task<Message> {
        Task::future(async move {
            match tokio::task::spawn_blocking(move || {
                let item = crate::item::item_from_path(&path, IconSizes::default());
                (path, item)
            })
            .await
            {
                Ok((path, Ok(item))) => cosmic::action::app(to_message(path, Box::new(item))),
                Ok((path, Err(err))) => {
                    log::warn!("failed to get item from path {}: {}", path.display(), err);
                    cosmic::action::none()
                }
                Err(err) => {
                    log::warn!("failed to get item from path: {err}");
                    cosmic::action::none()
                }
            }
        })
    }

    fn write_pasted_file(
        to: PathBuf,
        base_name: String,
        data: impl AsRef<[u8]> + Send + 'static,
        label: &'static str,
    ) -> Task<Message> {
        Task::future(async move {
            match tokio::task::spawn_blocking(move || {
                write_unique_file(&to, &base_name, data.as_ref())
            })
            .await
            {
                Ok(Ok(path)) => log::info!("pasted {label} saved to {}", path.display()),
                Ok(Err(err)) => log::error!("failed to save pasted {label}: {err}"),
                Err(err) => log::error!("failed to save pasted {label}: {err}"),
            }
            cosmic::action::none()
        })
    }

    fn rescan_recents(&mut self) -> Task<Message> {
        let needs_reload: Box<[_]> = self
            .tab_model
            .iter()
            .filter_map(|entity| {
                let tab = self.tab_model.data::<Tab>(entity)?;
                tab.location
                    .is_recents()
                    .then_some((entity, tab.location.clone()))
            })
            .collect();

        let commands = needs_reload
            .into_iter()
            .filter_map(|(entity, location)| self.rescan_tab_if_idle(entity, location));

        Task::batch(commands)
    }

    fn search_get(&self) -> Option<&str> {
        let entity = self.tab_model.active();
        let tab = self.tab_model.data::<Tab>(entity)?;
        match &tab.location {
            Location::Search(_, term, ..) => Some(term),
            _ => None,
        }
    }

    fn search_set_active(&mut self, term_opt: Option<String>) -> Task<Message> {
        let entity = self.tab_model.active();
        self.search_set(entity, term_opt, None)
    }

    fn search_set(
        &mut self,
        tab: Entity,
        term_opt: Option<String>,
        selection_paths: Option<Vec<PathBuf>>,
    ) -> Task<Message> {
        self.navigation.invalidate();
        self.preview_request.invalidate();
        let mut title_location_opt = None;
        if let Some(tab) = self.tab_model.data_mut::<Tab>(tab) {
            let location_opt = match term_opt {
                Some(term) => {
                    let search_location = if let Some(path) = tab.location.path_opt() {
                        Some(SearchLocation::Path(path.clone()))
                    } else if tab.location.is_recents() {
                        Some(SearchLocation::Recents)
                    } else if tab.location.is_trash() {
                        Some(SearchLocation::Trash)
                    } else {
                        None
                    };

                    search_location.map(|search_location| {
                        (
                            Location::Search(
                                search_location,
                                term,
                                tab.config.show_hidden,
                                Instant::now(),
                            ),
                            true,
                        )
                    })
                }
                None => match &tab.location {
                    Location::Search(search_location, ..) => match search_location {
                        SearchLocation::Path(path) => Some((Location::Path(path.clone()), false)),
                        SearchLocation::Recents => Some((Location::Recents, false)),
                        SearchLocation::Trash => Some((Location::Trash, false)),
                    },
                    _ => None,
                },
            };
            if let Some((location, focus_search)) = location_opt {
                tab.change_location(&location, None);
                title_location_opt = Some((tab.title(), tab.location.clone(), focus_search));
            }
        }
        if let Some((title, location, focus_search)) = title_location_opt {
            self.tab_model.text_set(tab, title);
            return Task::batch([
                self.update_title(),
                self.update_watcher(),
                self.rescan_tab(tab, location, selection_paths),
                if focus_search {
                    widget::text_input::focus(self.search_id.clone())
                } else {
                    Task::none()
                },
            ]);
        }
        Task::none()
    }

    fn selected_paths(
        &self,
        entity_opt: Option<Entity>,
    ) -> impl Iterator<Item = PathBuf> + use<'_> {
        let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
        self.tab_model
            .data::<Tab>(entity)
            .into_iter()
            .flat_map(|tab| {
                tab.selected_locations()
                    .into_iter()
                    .filter_map(Location::into_path_opt)
            })
    }

    // Selected paths paired with their cached directory flag, read from already-scanned
    // metadata so deciding dir-vs-file never stats the filesystem on the GUI thread.
    fn selected_paths_with_dir(&self, entity_opt: Option<Entity>) -> Vec<(PathBuf, bool)> {
        let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
        self.tab_model
            .data::<Tab>(entity)
            .map(Tab::selected_paths_with_dir)
            .unwrap_or_default()
    }

    /// Whether `name` already exists in `dir`, with its directory flag, read from the
    /// already-scanned listing of a tab showing `dir`: the dialog builders run in `view` every
    /// frame and must not block on a slow/network mount. `None` means absent, or that no open
    /// tab is showing `dir`; the create/rename operation remains the authoritative collision
    /// guard.
    fn existing_entry_in_dir(&self, dir: &Path, name: &str) -> Option<bool> {
        self.tab_model.iter().find_map(|entity| {
            let tab = self.tab_model.data::<Tab>(entity)?;
            tab.lists_directory(dir)
                .then(|| tab.find_entry_is_dir(name))
                .flatten()
        })
    }

    fn set_cut(&mut self, entity_opt: Option<Entity>) {
        let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
        if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
            tab.cut_selected();
        }
    }

    fn update_config(&mut self) -> Task<Message> {
        self.update_nav_model();
        // Tabs are collected first to placate the borrowck
        let tabs: Box<[_]> = self.tab_model.iter().collect();
        // Update main conf and each tab with the new config
        let commands = std::iter::once(cosmic::command::set_theme(self.config.app_theme.theme()))
            .chain(tabs.into_iter().map(|entity| {
                self.update(Message::TabMessage(
                    Some(entity),
                    tab::Message::Config(self.config.tab),
                ))
            }));
        Task::batch(commands)
    }

    fn update_desktop(&mut self) -> Task<Message> {
        let needs_reload: Box<[_]> = (self.tab_model.iter())
            .filter_map(|entity| {
                let tab = self.tab_model.data::<Tab>(entity)?;
                if let Location::Desktop(path, output, _) = &tab.location {
                    Some((
                        entity,
                        Location::Desktop(path.clone(), output.clone(), self.config.desktop),
                    ))
                } else {
                    None
                }
            })
            .collect();

        let mut commands = Vec::with_capacity(needs_reload.len());
        for (entity, location) in needs_reload {
            if let Some(tab) = self.tab_model.data_mut::<Tab>(entity) {
                tab.location = location.clone();
            }
            commands.push(self.update_tab(entity, location, None));
        }
        Task::batch(commands)
    }

    fn activate_nav_model_location(&mut self, location: &Location) {
        let nav_bar_id = self.nav_model.iter().find(|&id| {
            self.nav_model
                .data::<Location>(id)
                .is_some_and(|l| l == location)
        });

        if let Some(id) = nav_bar_id {
            self.nav_model.activate(id);
        } else {
            let active = self.nav_model.active();
            segmented_button::Selectable::deactivate(&mut self.nav_model, active);
        }
    }

    fn update_nav_model(&mut self) {
        let mut nav_model = segmented_button::ModelBuilder::default();

        if self.config.show_recents {
            nav_model = nav_model.insert(|b| {
                b.text(fl!("recents"))
                    .icon(icon::from_name("document-open-recent-symbolic"))
                    .data(Location::Recents)
            });
        }

        for (favorite_i, favorite) in self.config.favorites.iter().enumerate() {
            if let Some(path) = favorite.path_opt() {
                let name = favorite.display_name().unwrap_or_else(|| fl!("filesystem"));
                nav_model = nav_model.insert(move |b| {
                    // Favorites are directories; use the folder icon without stat-ing the
                    // path, which would block the GUI thread on slow/network mounts.
                    b.text(name.clone())
                        .icon(icon::icon(crate::item::folder_icon_symbolic(&path, 16)).size(16))
                        .data(match favorite {
                            Favorite::Network { uri, name, path } => {
                                Location::Network(uri.clone(), name.clone(), Some(path.to_owned()))
                            }
                            _ => Location::Path(path.clone()),
                        })
                        .data(FavoriteIndex(favorite_i))
                });
            }
        }

        nav_model = nav_model.insert(|b| {
            b.text(fl!("trash"))
                .icon(icon::icon(Trash::icon_symbolic(16)))
                .data(Location::Trash)
                .divider_above()
        });

        if !MOUNTERS.is_empty() {
            nav_model = nav_model.insert(|b| {
                b.text(fl!("networks"))
                    .icon(icon::icon(
                        icon::from_name("network-workgroup-symbolic")
                            .size(16)
                            .handle(),
                    ))
                    .data(Location::Network(
                        "network:///".to_string(),
                        fl!("networks"),
                        None,
                    ))
                    .divider_above()
            });
        }

        // Collect all mounter items
        let mut nav_items = Vec::new();
        for (key, items) in &self.mounter_items {
            nav_items.extend(items.iter().map(|item| (*key, item)));
        }
        // Sort by name lexically
        nav_items.sort_by(|a, b| LANGUAGE_SORTER.compare(&a.1.name(), &b.1.name()));
        // Add items to nav model
        for (i, (key, item)) in nav_items.into_iter().enumerate() {
            nav_model = nav_model.insert(|mut b| {
                b = b.text(item.name()).data(MounterData(key, item.clone()));
                let uri = item.uri();
                if let Some(path) = item.path() {
                    if item.is_remote() {
                        b = b.data(Location::Network(uri, item.name(), Some(path)));
                    } else {
                        b = b.data(Location::Path(path));
                    }
                } else if !uri.is_empty() {
                    b = b.data(Location::Network(uri, item.name(), None));
                }
                if let Some(icon) = item.icon(true) {
                    b = b.icon(icon::icon(icon).size(16));
                }
                if item.is_mounted() {
                    b = b.closable();
                }
                if i == 0 {
                    b = b.divider_above();
                }
                b
            });
        }

        self.nav_model = nav_model.build();

        let tab_entity = self.tab_model.active();
        if let Some(tab) = self.tab_model.data::<Tab>(tab_entity) {
            self.activate_nav_model_location(&tab.location.clone());
        }
    }

    /// Once nothing is pending, asks the app to exit, which it does when its window is closed,
    /// closing the in-progress notification on the way out. The desktop has no window to close
    /// and shows no in-progress notification, so it is asked nothing.
    fn update_notification(&mut self) -> Task<Message> {
        if !self.pending_operations.is_empty() {
            return Task::none();
        }
        match self.mode {
            Mode::App => Task::done(cosmic::action::app(Message::MaybeExit)),
            Mode::Desktop => Task::none(),
        }
    }

    /// Asks, while the window is closed, for the in-progress notification, which the exit then
    /// waits for. It is asked for once: the subscription that shows it runs on until the app exits.
    #[cfg(feature = "notify")]
    fn ask_for_notification(&mut self) {
        if !self.notification_asked {
            self.notification_asked = true;
            self.notification_requested = true;
        }
    }

    /// Whether the in-progress notification was asked for since the window closed, so that the
    /// subscription that shows it runs until the app exits and never shows a second one.
    fn notification_asked_for(&self) -> bool {
        #[cfg(feature = "notify")]
        {
            self.notification_asked
        }
        #[cfg(not(feature = "notify"))]
        {
            false
        }
    }

    /// A notification that says what a user who closed the window cannot see in a dialog, which
    /// the exit waits for to be sent. None while a window is open, on the desktop, and without
    /// notifications.
    fn notify_while_closed(&mut self, summary: String, body: String) -> Option<Task<Message>> {
        #[cfg(feature = "notify")]
        if matches!(self.mode, Mode::App) && self.core.main_window_id().is_none() {
            self.failure_notices_pending += 1;
            return Some(Task::future(async move {
                notify_failure(summary, body).await;
                cosmic::action::app(Message::FailureNotified)
            }));
        }
        #[cfg(not(feature = "notify"))]
        let _ = (summary, body);
        None
    }

    /// Notifications for the failures whose dialogs were left when the window closed, shown or
    /// queued behind another, which nobody can see now: one for the failed operations they list,
    /// and one for a missing password.
    fn notify_queued_failures(&mut self) -> Vec<Task<Message>> {
        let mut failed = Vec::new();
        let mut password = false;
        for (_, page) in &self.dialog_pages.pages {
            match page {
                DialogPage::FailedOperations(ids) => failed.extend(ids.iter().copied()),
                DialogPage::ExtractPassword { .. } => password = true,
                _ => {}
            }
        }
        let mut tasks = Vec::new();
        if !failed.is_empty() {
            tasks.extend(self.notify_failed_operations(&failed));
        }
        if password {
            tasks.extend(self.notify_password_required());
        }
        tasks
    }

    /// The notification, while the window is closed, of the failed operations `ids` as their
    /// dialog lists them.
    fn notify_failed_operations(&mut self, ids: &[u64]) -> Option<Task<Message>> {
        let summary = failed_operations_title(&self.failed_operations, ids);
        let body = failed_operations_text(&self.failed_operations, ids);
        self.notify_while_closed(summary, body)
    }

    /// The notification, while the window is closed, that an archive needs a password.
    fn notify_password_required(&mut self) -> Option<Task<Message>> {
        self.notify_while_closed(
            fl!("extract-password-required"),
            fl!("notification-password-required"),
        )
    }

    /// The task that answers Cancel to the operation that asked `page`, or `page` back when it
    /// asks an operation nothing.
    fn cancel_question(page: DialogPage) -> Result<Task<Message>, DialogPage> {
        match page {
            DialogPage::Replace { tx, .. } => Ok(Task::future(async move {
                let _ = tx.send(ReplaceResult::Cancel).await;
                cosmic::action::none()
            })),
            DialogPage::ItemError { tx, .. } => Ok(Task::future(async move {
                let _ = tx.send(ErrorResolution::Cancel).await;
                cosmic::action::none()
            })),
            other => Err(other),
        }
    }

    /// Runs `answers`, which cancel questions nobody can see, with a notification that says why.
    fn cancel_unseen(&mut self, answers: Vec<Task<Message>>) -> Task<Message> {
        if answers.is_empty() {
            return Task::none();
        }
        let notice = self.notify_while_closed(
            fl!("notification-cancelled-title"),
            fl!("notification-cancelled"),
        );
        Task::batch(answers.into_iter().chain(notice))
    }

    /// Whether a failure notification is still being sent, which the exit waits for.
    fn failure_notices_pending(&self) -> bool {
        #[cfg(feature = "notify")]
        {
            self.failure_notices_pending > 0
        }
        #[cfg(not(feature = "notify"))]
        {
            false
        }
    }

    /// Whether the in-progress notification asked for while the window is closed is still being
    /// shown, so that the app has neither its handle nor its failure yet.
    fn notification_awaited(&self) -> bool {
        #[cfg(feature = "notify")]
        {
            self.notification_requested
        }
        #[cfg(not(feature = "notify"))]
        {
            false
        }
    }

    /// Whether the app may exit: its window is closed, nothing is pending, and it knows whether
    /// there is an in-progress notification to close.
    fn exit_ready(&self) -> bool {
        self.core.main_window_id().is_none()
            && self.pending_operations.is_empty()
            && !self.notification_awaited()
            && !self.failure_notices_pending()
    }

    fn update_title(&mut self) -> Task<Message> {
        let window_title = match self.tab_model.text(self.tab_model.active()) {
            Some(tab_title) => format!("{tab_title} — {}", fl!("cosmic-files")),
            None => fl!("cosmic-files"),
        };
        if let Some(window_id) = self.core.main_window_id() {
            self.set_window_title(window_title, window_id)
        } else {
            Task::none()
        }
    }

    /// The directories the open tabs show — the set the watcher should be watching.
    fn open_directory_paths(&self) -> FxHashSet<PathBuf> {
        self.tab_model
            .iter()
            .filter_map(|entity| {
                let tab = self.tab_model.data::<Tab>(entity)?;
                tab.location.path_opt().cloned()
            })
            .collect()
    }

    fn leave_unmounted_paths(&mut self, unmounted: &[PathBuf]) -> Task<Message> {
        let mut commands = Vec::new();
        {
            let home_location = Location::Path(home_dir());
            let entities: Box<[_]> = self.tab_model.iter().collect();
            for entity in entities {
                let title_opt = self.tab_model.data_mut::<Tab>(entity).and_then(|tab| {
                    unmounted
                        .iter()
                        .any(|unmounted| {
                            tab.location
                                .path_opt()
                                .is_some_and(|location| location.starts_with(unmounted))
                        })
                        .then(|| {
                            tab.change_location(&home_location, None);
                            tab.title()
                        })
                });
                if let Some(title) = title_opt {
                    self.navigation.invalidate();
                    self.tab_model.text_set(entity, title);
                    commands.push(self.update_tab(entity, home_location.clone(), None));
                }
            }
            if !commands.is_empty() {
                commands.push(self.update_title());
                commands.push(self.update_watcher());
            }
        }

        Task::batch(commands)
    }

    fn update_watcher(&mut self) -> Task<Message> {
        let Some((watcher, old_paths)) = self.watcher_opt.take() else {
            // A watch update is already running off-thread; reconcile once it finishes.
            self.watcher_update_pending = true;
            return Task::none();
        };

        let new_paths = self.open_directory_paths();

        // watch()/unwatch() call inotify_add_watch, which resolves the path and blocks on a
        // cold/slow mount; run them off-thread and restore the watcher in WatcherUpdated.
        Task::future(async move {
            let requested = new_paths.clone();
            let watcher = tokio::task::spawn_blocking(move || {
                crate::watcher::reconcile(watcher, old_paths, new_paths)
            })
            .await;

            match watcher {
                Ok((watcher, new_paths)) => cosmic::action::app(Message::WatcherUpdated(
                    WatcherWrapper {
                        watcher_opt: Some(watcher),
                    },
                    new_paths,
                    requested,
                )),
                Err(err) => {
                    log::warn!("failed to update watcher: {err}");
                    cosmic::action::none()
                }
            }
        })
    }

    fn network_drive(&self) -> Element<'_, Message> {
        let cosmic_theme::Spacing {
            space_xxs, space_m, ..
        } = theme::spacing();
        let mut table = widget::column::with_capacity(8);
        for (i, line) in fl!("network-drive-schemes").lines().enumerate() {
            let mut row = widget::row::with_capacity(2);
            for part in line.split(',') {
                row = row.push(
                    widget::container(if i == 0 {
                        widget::text::heading(part.to_string())
                    } else {
                        widget::text::body(part.to_string())
                    })
                    .width(Length::Fill)
                    .padding(space_xxs),
                );
            }
            table = table.push(row);
            if i == 0 {
                table = table.push(widget::divider::horizontal::light());
            }
        }
        widget::column::with_children([
            widget::text::body(fl!("network-drive-description")).into(),
            table.into(),
        ])
        .spacing(space_m)
        .into()
    }

    fn desktop_view_options(&self) -> Element<'_, Message> {
        let cosmic_theme::Spacing {
            space_m, space_l, ..
        } = theme::spacing();
        let config = self.config.desktop;

        let show_on_desktop = settings::section()
            .title(fl!("show-on-desktop"))
            .add(
                settings::item::builder(fl!("desktop-folder-content")).toggler(
                    config.show_content,
                    move |show_content| {
                        Message::DesktopConfig(DesktopConfig {
                            show_content,
                            ..config
                        })
                    },
                ),
            )
            .add(settings::item::builder(fl!("mounted-drives")).toggler(
                config.show_mounted_drives,
                move |show_mounted_drives| {
                    Message::DesktopConfig(DesktopConfig {
                        show_mounted_drives,
                        ..config
                    })
                },
            ))
            .add(settings::item::builder(fl!("trash-folder-icon")).toggler(
                config.show_trash,
                move |show_trash| {
                    Message::DesktopConfig(DesktopConfig {
                        show_trash,
                        ..config
                    })
                },
            ));

        let icon_size = config.icon_size;
        let grid_spacing = config.grid_spacing;
        let icon_size_and_spacing = settings::section()
            .title(fl!("icon-size-and-spacing"))
            .add(
                settings::item::builder(fl!("icon-size"))
                    .description(format!("{icon_size}%"))
                    .control(
                        widget::slider(50..=500, icon_size.get(), move |new_value| {
                            Message::DesktopConfig(DesktopConfig {
                                icon_size: NonZeroU16::new(new_value).unwrap_or(icon_size),
                                ..config
                            })
                        })
                        .step(25u16),
                    ),
            )
            .add(
                settings::item::builder(fl!("grid-spacing"))
                    .description(format!("{grid_spacing}%"))
                    .control(
                        widget::slider(50..=500, grid_spacing.get(), move |new_value| {
                            Message::DesktopConfig(DesktopConfig {
                                grid_spacing: NonZeroU16::new(new_value).unwrap_or(grid_spacing),
                                ..config
                            })
                        })
                        .step(25u16),
                    ),
            );

        widget::column::with_capacity(2)
            .padding([0, space_l, space_l, space_l])
            .spacing(space_m)
            .push(show_on_desktop)
            .push(icon_size_and_spacing)
            .into()
    }

    fn edit_history(&self) -> Element<'_, Message> {
        let cosmic_theme::Spacing { space_m, .. } = theme::spacing();

        let mut children = Vec::new();

        //TODO: get height from theme?
        let progress_bar_height = Length::Fixed(4.0);

        if !self.pending_operations.is_empty() {
            let mut section = widget::settings::section().title(fl!("pending"));
            for (id, (op, controller)) in self.pending_operations.iter().rev() {
                let progress = controller.progress();
                section = section.add(widget::column::with_children([
                    widget::row::with_children([
                        widget::determinate_linear(progress)
                            .width(Length::Fill)
                            .girth(progress_bar_height)
                            .into(),
                        if controller.is_paused() {
                            widget::tooltip(
                                widget::button::icon(icon::from_name(
                                    "media-playback-start-symbolic",
                                ))
                                .on_press(Message::PendingPause(*id, false))
                                .padding(8),
                                widget::text::body(fl!("resume")),
                                widget::tooltip::Position::Top,
                            )
                            .into()
                        } else {
                            let pausable = controller.is_pausable();
                            widget::tooltip(
                                widget::button::icon(icon::from_name(
                                    "media-playback-pause-symbolic",
                                ))
                                .on_press_maybe(
                                    pausable.then_some(Message::PendingPause(*id, true)),
                                )
                                .padding(8),
                                widget::text::body(if pausable {
                                    fl!("pause")
                                } else {
                                    fl!("pause-unavailable")
                                }),
                                widget::tooltip::Position::Top,
                            )
                            .into()
                        },
                        widget::tooltip(
                            widget::button::icon(icon::from_name("window-close-symbolic"))
                                .on_press(Message::PendingCancel(*id))
                                .padding(8),
                            widget::text::body(fl!("cancel")),
                            widget::tooltip::Position::Top,
                        )
                        .into(),
                    ])
                    .align_y(Alignment::Center)
                    .into(),
                    widget::text::body(op.pending_text(progress, controller.state())).into(),
                ]));
            }
            children.push(section.into());
        }

        if !self.failed_operations.is_empty() {
            let mut section = widget::settings::section().title(fl!("failed"));
            for (op, controller, error) in self.failed_operations.values().rev() {
                let progress = controller.progress();
                section = section.add(widget::column::with_children([
                    widget::text::body(op.pending_text(progress, controller.state())).into(),
                    widget::text::body(error.to_string()).into(),
                ]));
            }
            children.push(section.into());
        }

        if !self.complete_operations.is_empty() {
            let mut section = widget::settings::section().title(fl!("complete"));
            for op in self.complete_operations.values().rev() {
                section = section.add(widget::text::body(op.completed_text()));
            }
            children.push(section.into());
        }

        if children.is_empty() {
            children.push(widget::text::body(fl!("no-history")).into());
        }

        widget::column::with_children(children)
            .spacing(space_m)
            .into()
    }

    fn preview<'a>(
        &'a self,
        entity_opt: &Option<Entity>,
        kind: &'a PreviewKind,
        context_drawer: bool,
    ) -> Element<'a, tab::Message> {
        let cosmic_theme::Spacing { space_l, .. } = theme::spacing();

        let mut children = Vec::with_capacity(1);
        let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
        let military_time = self.config.tab.military_time;
        match kind {
            PreviewKind::Custom(PreviewItem(item)) => {
                children.push(item.preview_view(Some(&self.mime_app_cache), military_time));
            }
            PreviewKind::Location(location) => {
                if let Some(tab) = self.tab_model.data::<Tab>(entity)
                    && let Some(items) = tab.items_opt()
                {
                    for item in items {
                        if item.location_opt.as_ref() == Some(location) {
                            children
                                .push(item.preview_view(Some(&self.mime_app_cache), military_time));
                            // Only show one property view to avoid issues like hangs when generating
                            // preview images on thousands of files
                            break;
                        }
                    }
                }
            }
            PreviewKind::Selected => {
                if let Some(tab) = self.tab_model.data::<Tab>(entity)
                    && let Some(items) = tab.items_opt()
                {
                    let preview_opt = {
                        let mut selected = items.iter().filter(|item| item.state.selected);

                        match (selected.next(), selected.next()) {
                            // At least two selected items
                            (Some(_), Some(_)) => {
                                Some(tab.multi_preview_view(Some(&self.mime_app_cache)))
                            }
                            // Exactly one selected item
                            (Some(item), None) => {
                                Some(item.preview_view(Some(&self.mime_app_cache), military_time))
                            }
                            // No selected items
                            _ => None,
                        }
                    };

                    if let Some(preview) = preview_opt {
                        children.push(preview);
                    }

                    if children.is_empty()
                        && let Some(item) = &tab.parent_item_opt
                    {
                        children.push(item.preview_view(Some(&self.mime_app_cache), military_time));
                    }
                }
            }
        }
        widget::column::with_children(children)
            .padding(if context_drawer {
                [0, 0, 0, 0]
            } else {
                [0, space_l, space_l, space_l]
            })
            .into()
    }

    fn settings(&self) -> Element<'_, Message> {
        let tab_config = self.config.tab;

        // TODO: Should dialog be updated here too?
        settings::view_column(vec![
            settings::section()
                .title(fl!("appearance"))
                .add({
                    let app_theme_selected = match self.config.app_theme {
                        AppTheme::Dark => 1,
                        AppTheme::Light => 2,
                        AppTheme::System => 0,
                    };
                    settings::item::builder(fl!("theme")).control(widget::dropdown(
                        &self.app_themes,
                        Some(app_theme_selected),
                        move |index| {
                            Message::AppTheme(match index {
                                1 => AppTheme::Dark,
                                2 => AppTheme::Light,
                                _ => AppTheme::System,
                            })
                        },
                    ))
                })
                .into(),
            settings::section()
                .title(fl!("type-to-search"))
                .add(
                    settings::item::builder(fl!("type-to-search-recursive")).radio(
                        TypeToSearch::Recursive,
                        Some(self.config.type_to_search),
                        Message::SetTypeToSearch,
                    ),
                )
                .add(
                    settings::item::builder(fl!("type-to-search-enter-path")).radio(
                        TypeToSearch::EnterPath,
                        Some(self.config.type_to_search),
                        Message::SetTypeToSearch,
                    ),
                )
                .add(settings::item::builder(fl!("type-to-search-select")).radio(
                    TypeToSearch::SelectByPrefix,
                    Some(self.config.type_to_search),
                    Message::SetTypeToSearch,
                ))
                .into(),
            settings::section()
                .title(fl!("other"))
                .add({
                    settings::item::builder(fl!("single-click")).toggler(
                        tab_config.single_click,
                        move |single_click| {
                            Message::TabConfig(TabConfig {
                                single_click,
                                ..tab_config
                            })
                        },
                    )
                })
                .add({
                    settings::item::builder(fl!("show-recents"))
                        .toggler(self.config.show_recents, Message::SetShowRecents)
                })
                .into(),
        ])
        .into()
    }

    // Update favorites based on renaming or moving dirs.
    fn update_favorites(&mut self, path_changes: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> bool {
        let mut favorites_changed = false;
        let favorites = self
            .config
            .favorites
            .iter()
            .map(|favorite| {
                match favorite {
                    Favorite::Path(path) => {
                        for (from, to) in path_changes.iter().map(|(f, t)| (f.as_ref(), t.as_ref()))
                        {
                            if path.starts_with(from)
                                && let Ok(relative) = path.strip_prefix(from)
                            {
                                favorites_changed = true;
                                return Favorite::from_path(join_relative(to, relative));
                            }
                        }
                    }
                    Favorite::Named { path, name } => {
                        for (from, to) in path_changes.iter().map(|(f, t)| (f.as_ref(), t.as_ref()))
                        {
                            if path.starts_with(from)
                                && let Ok(relative) = path.strip_prefix(from)
                            {
                                favorites_changed = true;
                                return Favorite::Named {
                                    path: join_relative(to, relative),
                                    name: name.clone(),
                                };
                            }
                        }
                    }
                    _ => {}
                }
                favorite.clone()
            })
            .collect();

        if favorites_changed {
            if let Some(config_handler) = &self.config_handler {
                match self.config.set_favorites(config_handler, favorites) {
                    Ok(updated) => {
                        if updated {
                            return true;
                        }
                    }
                    Err(err) => {
                        log::warn!("failed to update favorites after moving directories: {err:?}",);
                    }
                }
            } else {
                self.config.favorites = favorites;
                log::warn!(
                    "failed to update favorites after moving directories: no config handler",
                );
            }
        }

        false
    }
}

/// Implement [`Application`] to integrate with COSMIC.
impl Application for App {
    /// Default async executor to use with the app.
    type Executor = executor::Default;

    /// Argument received
    type Flags = Flags;

    /// Message type specific to our [`App`].
    type Message = Message;

    /// The unique application ID to supply to the window manager.
    const APP_ID: &'static str = "com.system76.CosmicFiles";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    /// Creates the application, and optionally emits command on initialize.
    fn init(mut core: Core, flags: Self::Flags) -> (Self, Task<Self::Message>) {
        core.window.context_is_overlay = false;
        match flags.mode {
            Mode::App => {
                core.window.show_context = flags.config.show_details;
            }
            Mode::Desktop => {
                core.window.content_container = false;
                core.window.show_window_menu = false;
                core.window.show_headerbar = false;
                core.window.sharp_corners = false;
                core.window.show_maximize = false;
                core.window.show_minimize = false;
                core.window.use_template = true;
            }
        }

        let app_themes = vec![fl!("match-desktop"), fl!("dark"), fl!("light")];

        let key_binds = key_binds(&match flags.mode {
            Mode::App => tab::Mode::App,
            Mode::Desktop => tab::Mode::Desktop,
        });

        // Create a dedicated thread for the compio runtime to handle operations on.
        // Supports io_uring on Linux, IOPC on Windows, and polling everywhere else.
        let (compio_tx, mut compio_rx) = mpsc::channel(1);
        let tokio_handle = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _tokio = tokio_handle.enter();
            compio::runtime::RuntimeBuilder::new()
                .build()
                .unwrap()
                .block_on(async move {
                    while let Some(task) = compio_rx.recv().await {
                        compio::runtime::spawn(task).detach();
                    }
                });
        });

        let about = About::default()
            .name(fl!("cosmic-files"))
            .icon(icon::from_name(Self::APP_ID))
            .version(env!("CARGO_PKG_VERSION"))
            .author("System76")
            .comments(fl!("comment"))
            .license("GPL-3.0-only")
            .license_url("https://spdx.org/licenses/GPL-3.0-only")
            .developers([("System76", "info@system76.com")])
            .links([
                (fl!("repository"), "https://github.com/pop-os/cosmic-files"),
                (
                    fl!("support"),
                    "https://github.com/pop-os/cosmic-files/issues",
                ),
            ]);

        if matches!(flags.mode, Mode::Desktop) {
            core.set_auto_blur(Auto::Window | Auto::Popup);
        }
        let mut app = Self {
            core,
            about,
            nav_bar_context_id: segmented_button::Entity::null(),
            nav_context_info: None,
            nav_context_request: crate::navigation::PendingRequest::default(),
            navigation: crate::navigation::PendingRequest::default(),
            preview_request: crate::navigation::PendingRequest::default(),
            mime_cache_request: crate::navigation::PendingRequest::default(),
            nav_model: segmented_button::ModelBuilder::default().build(),
            tab_model: segmented_button::ModelBuilder::default().build(),
            config_handler: flags.config_handler,
            state_handler: flags.state_handler,
            config: flags.config,
            state: flags.state,
            mode: flags.mode,
            app_themes,
            compio_tx,
            context_page: ContextPage::Preview(None, PreviewKind::Selected),
            dialog_pages: DialogPages::new(),
            dialog_text_input: widget::Id::new("Dialog Text Input"),
            exit_started: None,
            key_binds,
            margin: FxHashMap::default(),
            // Populated off-thread so scanning every desktop entry never blocks startup.
            mime_app_cache: MimeAppCache::empty(),
            modifiers: Modifiers::empty(),
            mounter_items: FxHashMap::default(),
            must_save_sort_names: false,
            network_drive_connecting: None,
            network_drive_input: String::new(),
            #[cfg(feature = "notify")]
            notification_asked: false,
            #[cfg(feature = "notify")]
            notification_opt: None,
            #[cfg(feature = "notify")]
            notification_requested: false,
            #[cfg(feature = "notify")]
            failure_notices_pending: 0,
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            overlap: FxHashMap::default(),
            pending_operation_id: 0,
            pending_operations: BTreeMap::new(),
            progress_operations: BTreeSet::new(),
            complete_operations: BTreeMap::new(),
            failed_operations: BTreeMap::new(),
            held_toasts: Vec::new(),
            shown_toasts: Vec::new(),
            toast_generation: 0,
            toast_seq: 0,
            scrollable_id: widget::Id::new("File Scrollable"),
            search_id: widget::Id::new("File Search"),
            size: None,
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            surface_ids: FxHashMap::default(),
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            surface_names: FxHashMap::default(),
            toasts: widget::toaster::Toasts::new(Message::CloseToast),
            watcher_opt: None,
            watcher_update_pending: false,
            windows: FxHashMap::default(),
            nav_dnd_hover: None,
            tab_dnd_hover: None,
            type_select_prefix: String::new(),
            type_select_last_key: None,
            nav_drag_id: DragId::new(),
            tab_drag_id: DragId::new(),
            auto_scroll_speed: None,
            file_dialog_opt: None,
            clipboard_cache: ClipboardCache::Empty,
            #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
            layer_sizes: FxHashMap::default(),
        };

        let mut commands = vec![
            app.update_config(),
            app.update(Message::CheckClipboard),
            // Compute the trash empty/full state off-thread so the nav icon never blocks init.
            App::refresh_trash_state(),
            // Scan desktop entries off-thread so the mime-app cache never blocks init.
            app.refresh_mime_app_cache(),
        ];

        // Resolving each launch location stats it (a file argument opens its parent with the
        // file selected), which blocks init on a slow mount; do it off-thread and open the
        // tabs in Message::OpenLaunchLocations.
        let launch_locations = flags.locations;
        let has_launch_locations = !launch_locations.is_empty();
        if has_launch_locations {
            commands.push(Task::future(async move {
                let resolved = tokio::task::spawn_blocking(move || {
                    launch_locations
                        .into_iter()
                        .map(|location| {
                            let redirect =
                                location.path_opt().filter(|path| path.is_file()).and_then(
                                    |path| Some((path.parent()?.to_path_buf(), path.clone())),
                                );
                            match redirect {
                                Some((parent, file)) => (Location::Path(parent), Some(vec![file])),
                                None => (location, None),
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                cosmic::action::app(Message::OpenLaunchLocations(resolved))
            }));
        }
        for location in flags.uris {
            if let Some(e) = app.nav_model.iter().find(|e| {
                app.nav_model.data::<Location>(*e).is_some_and(
                    |l| matches!(l, Location::Network(uri, ..) if *uri == *location.as_str()),
                )
            }) {
                commands.push(cosmic::task::message(cosmic::Action::App(
                    Message::NetworkDriveOpenEntityAfterMount { entity: e },
                )));
            }
        }

        // Launch locations open off-thread, so tab_model is still empty here even when
        // locations were given; gate the default tab on whether any were passed.
        if !has_launch_locations && app.tab_model.entity_at(0).is_none() {
            commands.push(app.open_default_tab());
        }

        (app, Task::batch(commands))
    }

    fn nav_bar(&self) -> Option<Element<'_, cosmic::Action<Self::Message>>> {
        if !self.core.nav_bar_active() {
            return None;
        }

        let nav_model = self.nav_model()?;

        let mut nav = cosmic::widget::nav_bar(nav_model, |entity| {
            cosmic::Action::Cosmic(cosmic::app::Action::NavBar(entity))
        })
        .drag_id(self.nav_drag_id)
        .on_dnd_enter(|entity, _| cosmic::Action::App(Message::DndEnterNav(entity)))
        .on_dnd_leave(|_| cosmic::Action::App(Message::DndExitNav))
        .on_dnd_drop(|entity, data, action| {
            cosmic::Action::App(Message::DndDropNav(entity, data, action))
        })
        .on_context(|entity| cosmic::Action::App(Message::NavBarContext(entity)))
        .on_close(|entity| cosmic::Action::App(Message::NavBarClose(entity)))
        .on_middle_press(|entity| {
            cosmic::Action::App(Message::NavMenuAction(NavMenuAction::OpenInNewTab(entity)))
        })
        .context_menu(self.nav_context_menu())
        .close_icon(icon::from_name("media-eject-symbolic").size(16).icon());

        #[cfg(feature = "wayland")]
        {
            nav = nav
                .window_id_maybe(self.core().main_window_id())
                .on_surface_action(|action| cosmic::Action::Surface(action.flatten()))
        }

        let mut nav = nav.into_container();

        if !self.core.is_condensed() {
            nav = nav.max_width(280);
        }

        Some(Element::from(
            nav.width(Length::Shrink).height(Length::Fill),
        ))
    }

    fn nav_context_menu(&self) -> Option<Vec<widget::menu::Tree<cosmic::Action<Self::Message>>>> {
        let items = self
            .nav_model
            .iter()
            .map(|entity| self.nav_context_items(entity));

        Some(cosmic::widget::menu::nav_context(
            &HashMap::new(),
            items.collect(),
        ))
    }

    fn nav_model(&self) -> Option<&segmented_button::SingleSelectModel> {
        match self.mode {
            Mode::App => Some(&self.nav_model),
            Mode::Desktop => None,
        }
    }

    fn on_nav_select(&mut self, entity: Entity) -> Task<Self::Message> {
        let request = self.navigation.begin();
        let tab_entity = self.tab_model.active();
        self.nav_model.activate(entity);
        if let Some(location) = self.nav_model.data::<Location>(entity) {
            // Path-bearing favorites/mounts need an existence check (and dir-vs-file decision)
            // that stats the path; on a dead or slow network favorite that blocks the GUI
            // thread, so compute it off-thread and branch in Message::NavSelectChecked.
            if let Some(path) = location.path_opt().cloned() {
                return Task::future(async move {
                    let (exists, is_dir) = tokio::task::spawn_blocking(move || {
                        (path.try_exists().unwrap_or(false), path.is_dir())
                    })
                    .await
                    .unwrap_or((false, false));
                    cosmic::action::app(Message::NavSelectChecked {
                        entity,
                        tab_entity,
                        request,
                        exists,
                        is_dir,
                    })
                });
            }
            // Locations without a path (Trash, Recents, Desktop, ...) open with no I/O.
            let message = Message::TabMessage(None, tab::Message::Location(location.clone()));
            return self.update(message);
        }
        if let Some(data) = self.nav_model.data::<MounterData>(entity)
            && let Some(mounter) = MOUNTERS.get(&data.0)
        {
            return mounter
                .mount(data.1.clone())
                .map(|()| cosmic::action::none());
        }
        Task::none()
    }

    fn on_app_exit(&mut self) -> Option<Message> {
        Some(Message::WindowClose)
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Self::Message> {
        Some(Message::WindowCloseRequested(id))
    }

    fn on_context_drawer(&mut self) -> Task<Self::Message> {
        if let ContextPage::Preview(..) = self.context_page {
            // Persist state of preview page
            if self.core.window.show_context != self.config.show_details {
                return self.update(Message::Preview(None));
            }
        }
        Task::none()
    }

    fn on_escape(&mut self) -> Task<Self::Message> {
        let task = self.handle_escape();
        self.with_toast_step(task)
    }

    /// Handle application events here.
    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        let task = self.handle_message(message);
        // Nested calls run the step too, harmlessly: it reads only state, and the outermost one
        // decides what is shown once the whole message has been handled.
        self.with_toast_step(task)
    }

    fn context_drawer(&self) -> Option<context_drawer::ContextDrawer<'_, Message>> {
        if !self.core.window.show_context {
            return None;
        }

        Some(match &self.context_page {
            ContextPage::About => context_drawer::about(
                &self.about,
                |url| Message::LaunchUrl(url.to_string()),
                Message::ToggleContextPage(ContextPage::About),
            ),
            ContextPage::EditHistory => context_drawer::context_drawer(
                self.edit_history(),
                Message::ToggleContextPage(ContextPage::EditHistory),
            )
            .title(fl!("edit-history")),
            ContextPage::NetworkDrive => {
                let mut text_input =
                    widget::text_input(fl!("enter-server-address"), &self.network_drive_input);
                let button = if self.network_drive_connecting.is_some() {
                    widget::button::standard(fl!("connecting"))
                } else {
                    text_input = text_input
                        .on_input(Message::NetworkDriveInput)
                        .on_submit(|_| Message::NetworkDriveSubmit);
                    widget::button::standard(fl!("connect")).on_press(Message::NetworkDriveSubmit)
                };
                context_drawer::context_drawer(
                    self.network_drive(),
                    Message::ToggleContextPage(ContextPage::NetworkDrive),
                )
                .title(fl!("add-network-drive"))
                .header(text_input)
                .footer(widget::row::with_children([
                    widget::space::horizontal().into(),
                    button.into(),
                ]))
            }
            ContextPage::Preview(entity_opt, kind) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                let actions = self
                    .tab_model
                    .data::<Tab>(entity)
                    .and_then(|tab| {
                        let mut selected =
                            tab.items_opt()?.iter().filter(|item| item.state.selected);

                        match (selected.next(), selected.next()) {
                            // Exactly one item
                            (Some(item), None) => Some(
                                item.preview_actions()
                                    .map(move |x| Message::TabMessage(Some(entity), x)),
                            ),
                            // Zero or more than one item
                            _ => None,
                        }
                    })
                    .unwrap_or_else(|| widget::space::horizontal().into());
                context_drawer::context_drawer(
                    self.preview(entity_opt, kind, true)
                        .map(move |x| Message::TabMessage(Some(entity), x)),
                    Message::ToggleContextPage(ContextPage::Preview(Some(entity), kind.clone())),
                )
                .actions(actions)
            }
            ContextPage::Settings => context_drawer::context_drawer(
                self.settings(),
                Message::ToggleContextPage(ContextPage::Settings),
            )
            .title(fl!("settings")),
        })
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        //TODO: should gallery view just be a dialog?
        let entity = self.tab_model.active();
        if let Some(tab) = self.tab_model.data::<Tab>(entity)
            && tab.gallery
        {
            return Some(
                tab.gallery_view()
                    .map(move |x| Message::TabMessage(Some(entity), x)),
            );
        }
        let dialog_page = self.dialog_pages.front()?;

        let cosmic_theme::Spacing {
            space_xxs, space_s, ..
        } = theme::spacing();

        let dialog = match dialog_page {
            DialogPage::Compress {
                paths,
                to,
                name,
                archive_type,
                password,
            } => {
                let mut dialog = widget::dialog().title(fl!("create-archive"));

                let complete_maybe = if name.is_empty() {
                    None
                } else if name == "." || name == ".." {
                    dialog = dialog.tertiary_action(widget::text::body(fl!(
                        "name-invalid",
                        filename = name.as_str()
                    )));
                    None
                } else if name.contains('/') {
                    dialog = dialog.tertiary_action(widget::text::body(fl!("name-no-slashes")));
                    None
                } else {
                    let extension = archive_type.extension();
                    let name = format!("{name}{extension}");
                    if self.existing_entry_in_dir(to, &name).is_some() {
                        dialog =
                            dialog.tertiary_action(widget::text::body(fl!("file-already-exists")));
                        None
                    } else {
                        if name.starts_with('.') {
                            dialog = dialog.tertiary_action(widget::text::body(fl!("name-hidden")));
                        }
                        Some(Message::DialogComplete)
                    }
                };

                let archive_types = ArchiveType::all();
                let selected = archive_types.iter().position(|&x| x == *archive_type);
                dialog = dialog
                    .primary_action(
                        widget::button::suggested(fl!("create"))
                            .on_press_maybe(complete_maybe.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(
                        widget::column::with_children([
                            widget::text::body(fl!("file-name")).into(),
                            widget::row::with_children([
                                widget::text_input("", name.as_str())
                                    .id(self.dialog_text_input.clone())
                                    .on_input(move |name| {
                                        Message::DialogUpdate(DialogPage::Compress {
                                            paths: paths.clone(),
                                            to: to.clone(),
                                            name,
                                            archive_type: *archive_type,
                                            password: password.clone(),
                                        })
                                    })
                                    .on_submit_maybe(
                                        complete_maybe.clone().map(|maybe| move |_| maybe.clone()),
                                    )
                                    .into(),
                                Element::from(widget::dropdown(
                                    archive_types,
                                    selected,
                                    move |index| index,
                                ))
                                .map(|index| {
                                    Message::DialogUpdate(DialogPage::Compress {
                                        paths: paths.clone(),
                                        to: to.clone(),
                                        name: name.clone(),
                                        archive_type: archive_types[index],
                                        password: password.clone(),
                                    })
                                }),
                            ])
                            .align_y(Alignment::Center)
                            .spacing(space_xxs)
                            .into(),
                        ])
                        .spacing(space_xxs),
                    );

                if *archive_type == ArchiveType::Zip {
                    let password_unwrapped = password.clone().unwrap_or_default();
                    dialog = dialog.control(widget::column::with_children([
                        widget::text::body(fl!("password")).into(),
                        widget::text_input("", password_unwrapped)
                            .password()
                            .on_input(move |password_unwrapped| {
                                Message::DialogUpdate(DialogPage::Compress {
                                    paths: paths.clone(),
                                    to: to.clone(),
                                    name: name.clone(),
                                    archive_type: *archive_type,
                                    password: Some(password_unwrapped),
                                })
                            })
                            .on_submit_maybe(complete_maybe.map(|maybe| move |_| maybe.clone()))
                            .into(),
                    ]));
                }

                dialog
            }
            DialogPage::EmptyTrash => widget::dialog()
                .title(fl!("empty-trash-title"))
                .body(fl!("empty-trash-warning"))
                .primary_action(
                    widget::button::suggested(fl!("empty-trash"))
                        .on_press(Message::DialogComplete)
                        .id(EMPTY_TRASH_BUTTON_ID.clone()),
                )
                .secondary_action(
                    widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                ),
            DialogPage::FailedOperations(ids) => {
                let error_text = failed_operations_text(&self.failed_operations, ids);
                let dialog = widget::dialog()
                    .title(failed_operations_title(&self.failed_operations, ids))
                    .body(error_text.clone())
                    .icon(icon::from_name("dialog-error").size(64))
                    .secondary_action(
                        widget::button::standard(fl!("copy-to-clipboard"))
                            .on_press(Message::CopyText(error_text)),
                    );
                if !retry_failed(&self.failed_operations, ids).is_empty() {
                    let label = if failed_operations_all_skipped(&self.failed_operations, ids) {
                        fl!("retry-skipped")
                    } else {
                        fl!("retry-failed")
                    };
                    dialog
                        .primary_action(
                            widget::button::suggested(label).on_press(Message::DialogComplete),
                        )
                        .tertiary_action(
                            widget::button::text(fl!("cancel")).on_press(Message::DialogCancel),
                        )
                } else {
                    dialog.primary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                }
            }
            DialogPage::ExtractPassword { id, password } => widget::dialog()
                .title(fl!("extract-password-required"))
                .icon(icon::from_name("dialog-error").size(64))
                .control(
                    widget::text_input("", password)
                        .password()
                        .on_input(move |password| {
                            Message::DialogUpdate(DialogPage::ExtractPassword { id: *id, password })
                        })
                        .on_submit(|_| Message::DialogComplete)
                        .id(self.dialog_text_input.clone()),
                )
                .primary_action(
                    widget::button::suggested(fl!("extract-here"))
                        .on_press(Message::DialogComplete),
                )
                .secondary_action(
                    widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                ),
            DialogPage::MountError {
                mounter_key: _,
                item: _,
                error,
            } => widget::dialog()
                .title(fl!("mount-error"))
                .body(error)
                .icon(icon::from_name("dialog-error").size(64))
                .primary_action(
                    widget::button::standard(fl!("try-again"))
                        .on_press(Message::DialogComplete)
                        .id(MOUNT_ERROR_TRY_AGAIN_BUTTON_ID.clone()),
                )
                .secondary_action(
                    widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                ),
            DialogPage::NetworkAuth {
                mounter_key,
                uri,
                auth,
                auth_tx,
            } => {
                //TODO: use URI!
                let mut controls = widget::column::with_capacity(4);
                let mut id_assigned = false;

                if let Some(username) = &auth.username_opt {
                    //TODO: what should submit do?
                    let mut input = widget::text_input(fl!("username"), username)
                        .on_input(move |value| {
                            Message::DialogUpdate(DialogPage::NetworkAuth {
                                mounter_key: *mounter_key,
                                uri: uri.clone(),
                                auth: MounterAuth {
                                    username_opt: Some(value),
                                    ..auth.clone()
                                },
                                auth_tx: auth_tx.clone(),
                            })
                        })
                        .on_submit(|_| Message::DialogComplete);
                    if !id_assigned {
                        input = input.id(self.dialog_text_input.clone());
                        id_assigned = true;
                    }
                    controls = controls.push(input);
                }

                if let Some(domain) = &auth.domain_opt {
                    //TODO: what should submit do?
                    let mut input = widget::text_input(fl!("domain"), domain)
                        .on_input(move |value| {
                            Message::DialogUpdate(DialogPage::NetworkAuth {
                                mounter_key: *mounter_key,
                                uri: uri.clone(),
                                auth: MounterAuth {
                                    domain_opt: Some(value),
                                    ..auth.clone()
                                },
                                auth_tx: auth_tx.clone(),
                            })
                        })
                        .on_submit(|_| Message::DialogComplete);
                    if !id_assigned {
                        input = input.id(self.dialog_text_input.clone());
                        id_assigned = true;
                    }
                    controls = controls.push(input);
                }

                if let Some(password) = &auth.password_opt {
                    //TODO: what should submit do?
                    //TODO: button for showing password
                    let mut input = widget::secure_input(fl!("password"), password, None, true)
                        .on_input(move |value| {
                            Message::DialogUpdate(DialogPage::NetworkAuth {
                                mounter_key: *mounter_key,
                                uri: uri.clone(),
                                auth: MounterAuth {
                                    password_opt: Some(value),
                                    ..auth.clone()
                                },
                                auth_tx: auth_tx.clone(),
                            })
                        })
                        .on_submit(|_| Message::DialogComplete);
                    if !id_assigned {
                        input = input.id(self.dialog_text_input.clone());
                    }
                    controls = controls.push(input);
                }

                if let Some(remember) = &auth.remember_opt {
                    //TODO: what should submit do?
                    //TODO: button for showing password
                    controls = controls.push(
                        widget::checkbox(*remember)
                            .label(fl!("remember-password"))
                            .on_toggle(move |value| {
                                Message::DialogUpdate(DialogPage::NetworkAuth {
                                    mounter_key: *mounter_key,
                                    uri: uri.clone(),
                                    auth: MounterAuth {
                                        remember_opt: Some(value),
                                        ..auth.clone()
                                    },
                                    auth_tx: auth_tx.clone(),
                                })
                            }),
                    );
                }

                let mut parts = auth.message.splitn(2, '\n');
                let title = parts.next().unwrap_or_default();
                let body = parts.next().unwrap_or_default();

                let mut widget = widget::dialog()
                    .title(title)
                    .body(body)
                    .control(controls.spacing(space_s))
                    .primary_action(
                        widget::button::suggested(fl!("connect")).on_press(Message::DialogComplete),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    );

                if let Some(_anonymous) = &auth.anonymous_opt {
                    widget = widget.tertiary_action(
                        widget::button::text(fl!("connect-anonymously")).on_press(
                            Message::DialogUpdateComplete(DialogPage::NetworkAuth {
                                mounter_key: *mounter_key,
                                uri: uri.clone(),
                                auth: MounterAuth {
                                    anonymous_opt: Some(true),
                                    ..auth.clone()
                                },
                                auth_tx: auth_tx.clone(),
                            }),
                        ),
                    );
                }

                widget
            }
            DialogPage::NetworkError {
                mounter_key: _,
                uri: _,
                error,
            } => widget::dialog()
                .title(fl!("network-drive-error"))
                .body(error)
                .icon(icon::from_name("dialog-error").size(64))
                .primary_action(
                    widget::button::standard(fl!("try-again")).on_press(Message::DialogComplete),
                )
                .secondary_action(
                    widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                ),
            DialogPage::NewItem { parent, name, dir } => {
                let mut dialog = widget::dialog().title(if *dir {
                    fl!("create-new-folder")
                } else {
                    fl!("create-new-file")
                });

                let complete_maybe = if name.is_empty() {
                    None
                } else if name == "." || name == ".." {
                    dialog = dialog.tertiary_action(widget::text::body(fl!(
                        "name-invalid",
                        filename = name.as_str()
                    )));
                    None
                } else if name.contains('/') {
                    dialog = dialog.tertiary_action(widget::text::body(fl!("name-no-slashes")));
                    None
                } else {
                    match self.existing_entry_in_dir(parent, name) {
                        Some(true) => {
                            dialog = dialog
                                .tertiary_action(widget::text::body(fl!("folder-already-exists")));
                            None
                        }
                        Some(false) => {
                            dialog = dialog
                                .tertiary_action(widget::text::body(fl!("file-already-exists")));
                            None
                        }
                        None => {
                            if name.starts_with('.') {
                                dialog =
                                    dialog.tertiary_action(widget::text::body(fl!("name-hidden")));
                            }
                            Some(Message::DialogComplete)
                        }
                    }
                };

                dialog
                    .primary_action(
                        widget::button::suggested(fl!("save"))
                            .on_press_maybe(complete_maybe.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(
                        widget::column::with_children([
                            widget::text::body(if *dir {
                                fl!("folder-name")
                            } else {
                                fl!("file-name")
                            })
                            .into(),
                            widget::text_input("", name.as_str())
                                .id(self.dialog_text_input.clone())
                                .on_input(move |name| {
                                    Message::DialogUpdate(DialogPage::NewItem {
                                        parent: parent.clone(),
                                        name,
                                        dir: *dir,
                                    })
                                })
                                .on_submit_maybe(complete_maybe.map(|maybe| move |_| maybe.clone()))
                                .into(),
                        ])
                        .spacing(space_xxs),
                    )
            }
            DialogPage::RunContextAction { action, paths } => {
                let name = self
                    .config
                    .context_actions
                    .get(*action)
                    .map_or_else(|| fl!("context-action"), |preset| preset.name.clone());

                widget::dialog()
                    .title(fl!("context-action-confirm-title", name = name))
                    .body(fl!("context-action-confirm-warning", items = paths.len()))
                    .icon(icon::from_name("dialog-error").size(64))
                    .primary_action(
                        widget::button::suggested(fl!("run"))
                            .on_press(Message::DialogComplete)
                            .id(CONFIRM_CONTEXT_ACTION_BUTTON_ID.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
            }
            DialogPage::OpenWith {
                path,
                mime,
                selected,
                store_opt,
                search_app_name,
                ..
            } => {
                let name = match path.file_name() {
                    Some(file_name) => file_name.to_str(),
                    None => path.as_os_str().to_str(),
                };

                let mut column = widget::list_column();
                let mut available_apps = self.mime_app_cache.get_apps_for_mime(mime, true);
                available_apps.retain(|(app, _)| {
                    app.name
                        .to_lowercase()
                        .trim()
                        .contains(search_app_name.to_lowercase().as_str().trim())
                });
                let item_height = 32.0;
                let mut displayed_default = false;
                let mut last_kind = MimeAppMatch::Exact;
                for (i, &(app, kind)) in available_apps.iter().enumerate() {
                    if kind != last_kind {
                        match kind {
                            MimeAppMatch::Related => {
                                column = column.add(widget::text::heading(fl!("related-apps")));
                            }
                            MimeAppMatch::Other => {
                                column = column.add(widget::text::heading(fl!("other-apps")));
                            }
                            _ => {}
                        }
                        last_kind = kind;
                    }
                    column = column.add(
                        widget::mouse_area(
                            widget::button::custom(
                                widget::row::with_children([
                                    icon(app.icon()).size(32).into(),
                                    if app.is_default(mime) && !displayed_default {
                                        displayed_default = true;
                                        widget::text::body(fl!(
                                            "default-app",
                                            name = Some(app.name.as_str())
                                        ))
                                        .into()
                                    } else {
                                        widget::text::body(app.name.clone()).into()
                                    },
                                    widget::space::horizontal().into(),
                                    if *selected == i {
                                        icon::from_name("checkbox-checked-symbolic").size(16).into()
                                    } else {
                                        widget::space::horizontal()
                                            .width(Length::Fixed(16.0))
                                            .into()
                                    },
                                ])
                                .spacing(space_s)
                                .height(Length::Fixed(item_height))
                                .align_y(Alignment::Center),
                            )
                            .width(Length::Fill)
                            .class(theme::Button::MenuItem)
                            .force_enabled(true),
                        )
                        .on_press(Message::OpenWithSelection(i))
                        .on_double_press(Message::DialogComplete),
                    );
                }

                let mut dialog = widget::dialog()
                    .title(fl!("open-with-title", name = name))
                    .primary_action(
                        widget::button::suggested(fl!("open"))
                            .on_press(Message::DialogComplete)
                            .id(CONFIRM_OPEN_WITH_BUTTON_ID.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(
                        widget::text_input::search_input(
                            fl!("search-application"),
                            search_app_name,
                        )
                        .id(self.dialog_text_input.clone())
                        .on_clear(Message::OpenWithSearchClear)
                        .on_input(move |search_app_name| {
                            Message::DialogUpdate(DialogPage::OpenWith {
                                path: path.clone(),
                                mime: mime.clone(),
                                selected: *selected,
                                store_opt: store_opt.clone(),
                                search_app_name,
                            })
                        })
                        .on_submit(|_| Message::DialogComplete),
                    )
                    .control(widget::scrollable(column).height({
                        let max_size = self
                            .size
                            .map_or(480.0, |size| (size.height - 256.0).min(480.0));
                        // (32 (item_height) + 5.0 (custom button padding)) + (space_xxs (list item spacing) * 2)
                        let scrollable_height = available_apps.len() as f32
                            * f32::from(space_xxs).mul_add(2.0, item_height + 5.0);

                        if scrollable_height > max_size {
                            Length::Fixed(max_size)
                        } else {
                            Length::Shrink
                        }
                    }));

                if let Some(app) = store_opt {
                    dialog = dialog.tertiary_action(
                        widget::button::text(fl!("browse-store", store = app.name.as_str()))
                            .on_press(Message::OpenWithBrowse),
                    );
                }

                dialog
            }
            DialogPage::PermanentlyDelete { paths } => {
                let target = if paths.len() == 1 {
                    format!(
                        "\"{}\"",
                        paths[0].file_name().map_or_else(
                            || paths[0].to_string_lossy(),
                            std::ffi::OsStr::to_string_lossy
                        )
                    )
                } else {
                    fl!("selected-items", items = paths.len())
                };

                widget::dialog()
                    .title(fl!("permanently-delete-question"))
                    .primary_action(
                        widget::button::destructive(fl!("delete"))
                            .on_press(Message::DialogComplete)
                            .id(PERMANENT_DELETE_BUTTON_ID.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(widget::text(fl!(
                        "permanently-delete-warning",
                        target = target
                    )))
            }
            DialogPage::DeleteTrash { items } => {
                let target = if items.len() == 1 {
                    format!("\"{}\"", items[0].name.to_string_lossy())
                } else {
                    fl!("selected-items", items = items.len())
                };

                widget::dialog()
                    .title(fl!("permanently-delete-question"))
                    .primary_action(
                        widget::button::destructive(fl!("delete"))
                            .on_press(Message::DialogComplete)
                            .id(DELETE_TRASH_BUTTON_ID.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(widget::text(fl!(
                        "permanently-delete-warning",
                        target = target
                    )))
            }
            DialogPage::ChangeSidebarLabel { entity, label } => {
                let entity = *entity;
                let complete_maybe = if label.trim().is_empty() {
                    None
                } else {
                    Some(Message::DialogComplete)
                };

                widget::dialog()
                    .title(fl!("change-sidebar-label"))
                    .primary_action(
                        widget::button::suggested(fl!("save"))
                            .on_press_maybe(complete_maybe.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(
                        widget::column::with_children([
                            widget::text::body(fl!("sidebar-label")).into(),
                            widget::text_input("", label.as_str())
                                .id(self.dialog_text_input.clone())
                                .on_input(move |label| {
                                    Message::DialogUpdate(DialogPage::ChangeSidebarLabel {
                                        entity,
                                        label,
                                    })
                                })
                                .on_submit_maybe(complete_maybe.map(|maybe| move |_| maybe.clone()))
                                .into(),
                        ])
                        .spacing(space_xxs),
                    )
            }
            DialogPage::RenameItem {
                from,
                parent,
                name,
                dir,
            } => {
                //TODO: combine logic with NewItem
                let mut dialog = widget::dialog().title(if *dir {
                    fl!("rename-folder")
                } else {
                    fl!("rename-file")
                });

                let complete_maybe = if name.is_empty() {
                    None
                } else if name == "." || name == ".." {
                    dialog = dialog.tertiary_action(widget::text::body(fl!(
                        "name-invalid",
                        filename = name.as_str()
                    )));
                    None
                } else if name.contains('/') {
                    dialog = dialog.tertiary_action(widget::text::body(fl!("name-no-slashes")));
                    None
                } else {
                    let path = parent.join(name);
                    // Skip the collision check when renaming to the same path (a no-op rename).
                    let existing = (*from != path)
                        .then(|| self.existing_entry_in_dir(parent, name))
                        .flatten();
                    match existing {
                        Some(true) => {
                            dialog = dialog
                                .tertiary_action(widget::text::body(fl!("folder-already-exists")));
                            None
                        }
                        Some(false) => {
                            dialog = dialog
                                .tertiary_action(widget::text::body(fl!("file-already-exists")));
                            None
                        }
                        None => {
                            if name.starts_with('.') {
                                dialog =
                                    dialog.tertiary_action(widget::text::body(fl!("name-hidden")));
                            }
                            Some(Message::DialogComplete)
                        }
                    }
                };

                dialog
                    .primary_action(
                        widget::button::suggested(fl!("rename-confirm"))
                            .on_press_maybe(complete_maybe.clone()),
                    )
                    .secondary_action(
                        widget::button::standard(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .control(
                        widget::column::with_children([
                            widget::text::body(if *dir {
                                fl!("folder-name")
                            } else {
                                fl!("file-name")
                            })
                            .into(),
                            widget::text_input("", name.as_str())
                                .id(self.dialog_text_input.clone())
                                .double_click_select_delimiter('.')
                                .on_input(move |name| {
                                    Message::DialogUpdate(DialogPage::RenameItem {
                                        from: from.clone(),
                                        parent: parent.clone(),
                                        name,
                                        dir: *dir,
                                    })
                                })
                                .on_submit_maybe(complete_maybe.map(|maybe| move |_| maybe.clone()))
                                .into(),
                        ])
                        .spacing(space_xxs),
                    )
            }
            DialogPage::Replace {
                from,
                to,
                multiple,
                keep_both,
                apply_to_all,
                conflict_count,
                tx,
            } => {
                let military_time = self.config.tab.military_time;
                let dialog = widget::dialog()
                    .title(fl!("replace-title", filename = to.name.as_str()))
                    .body(fl!("replace-warning-operation"))
                    .control(
                        to.replace_view(fl!("original-file"), military_time)
                            .map(|x| Message::TabMessage(None, x)),
                    )
                    .control(
                        from.replace_view(fl!("replace-with"), military_time)
                            .map(|x| Message::TabMessage(None, x)),
                    )
                    .primary_action(
                        widget::button::suggested(fl!("replace"))
                            .on_press(Message::ReplaceResult(ReplaceResult::Replace(
                                *apply_to_all,
                            )))
                            .id(REPLACE_BUTTON_ID.clone()),
                    );
                if *multiple {
                    let dialog = if *keep_both {
                        // Keep both answers this conflict only, so with Apply to all ticked it
                        // cannot be pressed.
                        dialog.control(
                            widget::button::standard(fl!("keep-both")).on_press_maybe(
                                (!*apply_to_all)
                                    .then_some(Message::ReplaceResult(ReplaceResult::KeepBoth)),
                            ),
                        )
                    } else {
                        dialog
                    };
                    dialog
                        .control(
                            widget::checkbox(*apply_to_all)
                                .label(format!("{} ({})", fl!("apply-to-all"), *conflict_count))
                                .on_toggle(|apply_to_all| {
                                    Message::DialogUpdate(DialogPage::Replace {
                                        from: from.clone(),
                                        to: to.clone(),
                                        multiple: *multiple,
                                        keep_both: *keep_both,
                                        apply_to_all,
                                        conflict_count: *conflict_count,
                                        tx: tx.clone(),
                                    })
                                }),
                        )
                        .secondary_action(
                            widget::button::standard(fl!("skip")).on_press(Message::ReplaceResult(
                                ReplaceResult::Skip(*apply_to_all),
                            )),
                        )
                        .tertiary_action(
                            widget::button::text(fl!("cancel"))
                                .on_press(Message::ReplaceResult(ReplaceResult::Cancel)),
                        )
                } else {
                    dialog
                        .secondary_action(
                            widget::button::standard(fl!("cancel"))
                                .on_press(Message::ReplaceResult(ReplaceResult::Cancel)),
                        )
                        .tertiary_action(
                            widget::button::text(fl!("keep-both"))
                                .on_press(Message::ReplaceResult(ReplaceResult::KeepBoth)),
                        )
                }
            }
            DialogPage::SetExecutableAndLaunch { path } => {
                let name = match path.file_name() {
                    Some(file_name) => file_name.to_str(),
                    None => path.as_os_str().to_str(),
                };
                widget::dialog()
                    .title(fl!("set-executable-and-launch"))
                    .primary_action(
                        widget::button::text(fl!("set-and-launch"))
                            .class(theme::Button::Suggested)
                            .on_press(Message::DialogComplete)
                            .id(SET_EXECUTABLE_AND_LAUNCH_CONFIRM_BUTTON_ID.clone()),
                    )
                    .secondary_action(
                        widget::button::text(fl!("cancel"))
                            .class(theme::Button::Standard)
                            .on_press(Message::DialogCancel),
                    )
                    .control(widget::text::text(fl!(
                        "set-executable-and-launch-description",
                        name = name
                    )))
            }
            DialogPage::ItemError {
                failure,
                apply_to_all,
                tx,
            } => {
                let filename = failure.path.file_name().map_or_else(
                    || failure.path.to_string_lossy(),
                    |name| name.to_string_lossy(),
                );
                let mut dialog = widget::dialog()
                    .title(item_error_title(&failure.action, &filename))
                    .body(failure.message.clone())
                    .icon(icon::from_name("dialog-error").size(64))
                    .control(widget::text::body(failure.path.display().to_string()));
                if failure.action.offers_delete_permanently() {
                    dialog = dialog.control(
                        widget::button::destructive(fl!("delete-permanently"))
                            .on_press(Message::ItemErrorResult(ErrorResolution::DeletePermanently)),
                    );
                }
                dialog
                    .control(
                        widget::checkbox(*apply_to_all)
                            .label(fl!("apply-to-all"))
                            .on_toggle(|apply_to_all| {
                                Message::DialogUpdate(DialogPage::ItemError {
                                    failure: failure.clone(),
                                    apply_to_all,
                                    tx: tx.clone(),
                                })
                            }),
                    )
                    .primary_action(
                        widget::button::suggested(fl!("retry"))
                            .on_press(Message::ItemErrorResult(ErrorResolution::Retry))
                            .id(ITEM_ERROR_RETRY_BUTTON_ID.clone()),
                    )
                    // Apply to all never retries: retrying every later failure could loop.
                    .secondary_action(widget::button::standard(fl!("skip")).on_press(
                        Message::ItemErrorResult(ErrorResolution::Skip(*apply_to_all)),
                    ))
                    .tertiary_action(
                        widget::button::text(fl!("cancel"))
                            .on_press(Message::ItemErrorResult(ErrorResolution::Cancel)),
                    )
            }
            DialogPage::FavoritePathError { path, .. } => widget::dialog()
                .title(fl!("favorite-path-error"))
                .body(fl!(
                    "favorite-path-error-description",
                    path = path.as_os_str().to_str()
                ))
                .icon(icon::from_name("dialog-error").size(64))
                .primary_action(
                    widget::button::destructive(fl!("remove"))
                        .on_press(Message::DialogComplete)
                        .id(FAVORITE_PATH_ERROR_REMOVE_BUTTON_ID.clone()),
                )
                .secondary_action(
                    widget::button::standard(fl!("keep")).on_press(Message::DialogCancel),
                ),
        };
        // What the dialog sends is stamped with its serial number: a click or a key that reaches
        // the app after the dialog has closed must not answer the dialog behind it.
        let serial = self.dialog_pages.front_serial()?;
        let dialog: Element<'_, Message> = dialog.into();
        Some(dialog.map(move |message| Message::ForDialog(serial, Box::new(message))))
    }

    fn footer(&self) -> Option<Element<'_, Message>> {
        if self.progress_operations.is_empty() {
            return None;
        }

        let cosmic_theme::Spacing {
            space_xs, space_s, ..
        } = theme::spacing();

        let mut title = String::new();
        let mut total_progress = 0.0;
        let mut count = 0;
        let pause_all = pause_all_action(
            self.pending_operations
                .values()
                .map(|(_, controller)| controller),
        );
        for (op, controller) in self.pending_operations.values() {
            if op.show_progress_notification() {
                let progress = controller.progress();
                if title.is_empty() {
                    title = op.pending_text(progress, controller.state());
                }
                total_progress += progress;
                count += 1;
            }
        }
        let running = count;
        // Adjust the progress bar so it does not jump around when operations finish
        for id in &self.progress_operations {
            if self.complete_operations.contains_key(id) {
                total_progress += 1.0;
                count += 1;
            }
        }
        let finished = count - running;
        total_progress /= count as f32;
        if running >= 1 && (running > 1 || finished > 0) {
            if finished > 0 {
                title = fl!(
                    "operations-running-finished",
                    running = running,
                    finished = finished,
                    percent = ((total_progress * 100.0) as i32)
                );
            } else {
                title = fl!(
                    "operations-running",
                    running = running,
                    percent = ((total_progress * 100.0) as i32)
                );
            }
        }

        //TODO: get height from theme?
        let progress_bar_height = Length::Fixed(4.0);
        let progress_bar = widget::determinate_linear(total_progress)
            .width(Length::Fill)
            .girth(progress_bar_height);

        let container = widget::layer_container(widget::column::with_children([
            widget::row::with_children([
                progress_bar.into(),
                if pause_all == PauseAllAction::Resume {
                    widget::tooltip(
                        widget::button::icon(icon::from_name("media-playback-start-symbolic"))
                            .on_press(Message::PendingPauseAll(false))
                            .padding(8),
                        widget::text::body(fl!("resume")),
                        widget::tooltip::Position::Top,
                    )
                    .into()
                } else {
                    let pausable = pause_all == PauseAllAction::Pause;
                    widget::tooltip(
                        widget::button::icon(icon::from_name("media-playback-pause-symbolic"))
                            .on_press_maybe(pausable.then_some(Message::PendingPauseAll(true)))
                            .padding(8),
                        widget::text::body(if pausable {
                            fl!("pause")
                        } else {
                            fl!("pause-all-unavailable")
                        }),
                        widget::tooltip::Position::Top,
                    )
                    .into()
                },
                widget::tooltip(
                    widget::button::icon(icon::from_name("window-close-symbolic"))
                        .on_press(Message::PendingCancelAll)
                        .padding(8),
                    widget::text::body(fl!("cancel")),
                    widget::tooltip::Position::Top,
                )
                .into(),
            ])
            .align_y(Alignment::Center)
            .into(),
            widget::text::body(title).into(),
            widget::space::vertical().height(space_s).into(),
            widget::row::with_children([
                widget::button::link(fl!("details"))
                    .on_press(Message::ToggleContextPage(ContextPage::EditHistory))
                    .padding(0)
                    .trailing_icon(true)
                    .into(),
                widget::space::horizontal().into(),
                widget::button::standard(fl!("dismiss"))
                    .on_press(Message::PendingDismiss)
                    .into(),
            ])
            .align_y(Alignment::Center)
            .into(),
        ]))
        .padding([8, space_xs])
        .layer(cosmic_theme::Layer::Primary);

        Some(container.into())
    }

    fn header_start(&self) -> Vec<Element<'_, Self::Message>> {
        vec![menu::menu_bar(
            &self.core,
            self.tab_model.active_data::<Tab>(),
            &self.config,
            &self.modifiers,
            &self.key_binds,
            self.clipboard_has_content(),
        )]
    }

    fn header_end(&self) -> Vec<Element<'_, Self::Message>> {
        let mut elements = Vec::with_capacity(2);

        if let Some(term) = self.search_get() {
            if self.core.is_condensed() {
                elements.push(
                    //TODO: selected state is not appearing different
                    widget::button::icon(icon::from_name("system-search-symbolic"))
                        .on_press(Message::SearchClear)
                        .padding(8)
                        .selected(true)
                        .into(),
                );
            } else {
                elements.push(
                    widget::text_input::search_input("", term)
                        .width(Length::Fixed(240.0))
                        .id(self.search_id.clone())
                        .on_clear(Message::SearchClear)
                        .on_input(Message::SearchInput)
                        .into(),
                );
            }
        } else {
            elements.push(
                widget::button::icon(icon::from_name("system-search-symbolic"))
                    .on_press(Message::SearchActivate)
                    .padding(8)
                    .into(),
            );
        }

        elements
    }

    /// Creates a view after each update.
    fn view(&self) -> Element<'_, Self::Message> {
        let cosmic_theme::Spacing {
            space_xxs, space_s, ..
        } = theme::spacing();

        let mut tab_column = widget::column::with_capacity(4);

        if self.core.is_condensed()
            && let Some(term) = self.search_get()
        {
            tab_column = tab_column.push(
                widget::container(
                    widget::text_input::search_input("", term)
                        .width(Length::Fill)
                        .id(self.search_id.clone())
                        .on_clear(Message::SearchClear)
                        .on_input(Message::SearchInput),
                )
                .padding(space_xxs),
            );
        }

        if self.tab_model.len() > 1 {
            tab_column = tab_column.push(
                widget::container(
                    widget::tab_bar::horizontal(&self.tab_model)
                        .button_height(32)
                        .button_spacing(space_xxs)
                        .enable_tab_drag(String::from("x-cosmic-files/tab-dnd"))
                        .on_reorder(Message::ReorderTab)
                        .tab_drag_threshold(25.)
                        .on_activate(Message::TabActivate)
                        .on_close(|entity| Message::TabClose(Some(entity)))
                        .on_dnd_enter(Message::DndEnterTab)
                        .on_dnd_leave(|_| Message::DndExitTab)
                        .on_dnd_drop(|entity, data, action| {
                            Message::DndDropTab(entity, data, action)
                        })
                        .drag_id(self.tab_drag_id),
                )
                .width(Length::Fill)
                .padding([0, space_s]),
            );
        }

        let entity = self.tab_model.active();
        if let Some(tab) = self.tab_model.data::<Tab>(entity) {
            let tab_view = tab
                .view(
                    &self.key_binds,
                    &self.modifiers,
                    self.clipboard_has_content(),
                    &self.config.context_actions,
                )
                .map(move |message| Message::TabMessage(Some(entity), message));
            tab_column = tab_column.push(tab_view);
        } else {
            //TODO
        }

        // The toaster is added on top of an empty element to ensure that it does not override context menus
        tab_column = tab_column.push(widget::toaster(&self.toasts, widget::space::horizontal()));

        let content: Element<_> = tab_column.into();

        // Uncomment to debug layout:
        //content.explain(cosmic::iced::Color::WHITE)
        content
    }

    fn view_window(&self, id: WindowId) -> Element<'_, Self::Message> {
        let content = match self.windows.get(&id) {
            Some(window) => match &window.kind {
                WindowKind::Desktop(entity) => {
                    let mut tab_column = widget::column::with_capacity(3);

                    let tab_view = match self.tab_model.data::<Tab>(*entity) {
                        Some(tab) => tab
                            .view(
                                &self.key_binds,
                                &window.modifiers,
                                self.clipboard_has_content(),
                                &self.config.context_actions,
                            )
                            .map(move |message| Message::TabMessage(Some(*entity), message)),
                        None => widget::space::vertical().into(),
                    };

                    tab_column = tab_column.push(tab_view);

                    // The toaster is added on top of an empty element to ensure that it does not override context menus
                    tab_column =
                        tab_column.push(widget::toaster(&self.toasts, widget::space::horizontal()));
                    return if let Some(margin) = self.margin.get(&id) {
                        if margin.0 >= 0. || margin.2 >= 0. {
                            tab_column = widget::column::with_children([
                                space::vertical().height(margin.0).into(),
                                tab_column.into(),
                                space::vertical().height(margin.2).into(),
                            ]);
                        }
                        if margin.1 >= 0. || margin.3 >= 0. {
                            Element::from(widget::row::with_children([
                                space::horizontal().width(margin.1).into(),
                                tab_column.into(),
                                space::horizontal().width(margin.3).into(),
                            ]))
                        } else {
                            tab_column.into()
                        }
                    } else {
                        tab_column.into()
                    };
                }
                WindowKind::DesktopViewOptions => self.desktop_view_options(),
                WindowKind::Dialogs(id) => match self.dialog() {
                    Some(element) => return widget::autosize::autosize(element, id.clone()).into(),
                    None => widget::space::horizontal().into(),
                },
                WindowKind::Preview(entity_opt, kind) => self
                    .preview(entity_opt, kind, false)
                    .map(|x| Message::TabMessage(*entity_opt, x)),
                WindowKind::FileDialog(..) => match &self.file_dialog_opt {
                    Some(dialog) => return dialog.view(id),
                    None => widget::text("Unknown window ID").into(),
                },
            },
            None => {
                //TODO: distinct views per monitor in desktop mode
                return self.view_main().map(|message| match message {
                    cosmic::Action::App(app) => app,
                    cosmic::Action::Cosmic(cosmic) => Message::Cosmic(cosmic),
                    cosmic::Action::Surface(action) => Message::Surface(action),
                    cosmic::Action::None => Message::None,
                });
            }
        };

        widget::container(widget::id_container(
            widget::scrollable(content),
            widget::Id::new("main container for files"),
        ))
        .width(Length::Fill)
        .height(Length::Fill)
        .class(theme::Container::WindowBackground)
        .into()
    }

    fn system_theme_update(
        &mut self,
        _keys: &[&'static str],
        _new_theme: &cosmic::cosmic_theme::Theme,
    ) -> Task<Self::Message> {
        self.update(Message::SystemThemeModeChange)
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        struct WatcherSubscription;
        struct TimeSubscription;
        #[cfg(all(
            not(feature = "desktop-applet"),
            not(target_os = "ios"),
            not(target_os = "android")
        ))]
        struct RecentsWatcherSubscription;

        let mut subscriptions = vec![
            //TODO: filter more events by window id
            event::listen_with(|event, status, window_id| match event {
                Event::Mouse(mouse::Event::ButtonPressed(button)) => match status {
                    event::Status::Ignored => Some(Message::Mouse(window_id, button)),
                    event::Status::Captured => None,
                },
                Event::Keyboard(KeyEvent::KeyPressed {
                    key,
                    physical_key,
                    modifiers,
                    text,
                    ..
                }) => match status {
                    event::Status::Ignored => {
                        Some(Message::Key(window_id, modifiers, key, physical_key, text))
                    }
                    event::Status::Captured => None,
                },
                Event::Keyboard(KeyEvent::ModifiersChanged(modifiers)) => {
                    Some(Message::ModifiersChanged(window_id, modifiers))
                }
                #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
                Event::Window(WindowEvent::Focused) => Some(Message::Focused(window_id)),
                #[cfg(not(all(feature = "wayland", feature = "desktop-applet")))]
                Event::Window(WindowEvent::Focused) => Some(Message::CheckClipboard),
                Event::Window(WindowEvent::CloseRequested) => Some(Message::WindowClose),
                Event::Window(WindowEvent::Opened { position: _, size }) => {
                    Some(Message::Size(window_id, size))
                }
                Event::Window(WindowEvent::Resized(s)) => Some(Message::Size(window_id, s)),
                #[cfg(all(feature = "wayland", feature = "desktop-applet"))]
                Event::PlatformSpecific(event::PlatformSpecific::Wayland(wayland_event)) => {
                    match wayland_event {
                        WaylandEvent::Output(output_event, output) => {
                            Some(Message::OutputEvent(output_event, output))
                        }
                        #[cfg(feature = "desktop")]
                        WaylandEvent::OverlapNotify(event, ..) => {
                            Some(Message::Overlap(window_id, event))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }),
            Config::subscription().map(|update| {
                if !update.errors.is_empty() {
                    log::info!(
                        "errors loading config {:?}: {:?}",
                        update.keys,
                        update.errors
                    );
                }
                Message::Config(update.config)
            }),
            cosmic_config::config_subscription::<_, TimeConfig>(
                TypeId::of::<TimeSubscription>(),
                TIME_CONFIG_ID.into(),
                1,
            )
            .map(|update| {
                if !update.errors.is_empty() {
                    log::info!(
                        "errors loading time config {:?}: {:?}",
                        update.keys,
                        update.errors
                    );
                }
                Message::TimeConfigChange(update.config)
            }),
            Subscription::run_with(TypeId::of::<WatcherSubscription>(), |_| {
                stream::channel(
                    100,
                    |mut output: futures::channel::mpsc::Sender<Message>| async move {
                        let watcher_res = {
                            let mut output = output.clone();
                            new_debouncer(
                                time::Duration::from_millis(250),
                                Some(time::Duration::from_millis(250)),
                                move |events_res: notify_debouncer_full::DebounceEventResult| {
                                    match events_res {
                                        Ok(mut events) => {
                                            log::debug!("{events:?}");

                                            events.retain(|event| {
                                            match &event.kind {
                                                notify::EventKind::Access(_) => {
                                                    // Data not mutated
                                                    false
                                                }
                                                notify::EventKind::Modify(
                                                    notify::event::ModifyKind::Metadata(e),
                                                ) if (*e != notify::event::MetadataKind::Any
                                                    && *e
                                                        != notify::event::MetadataKind::WriteTime) =>
                                                {
                                                    // Data not mutated nor modify time changed
                                                    false
                                                }
                                                _ => true
                                            }
                                        });

                                            if !events.is_empty() {
                                                match futures::executor::block_on(async {
                                                    output.send(Message::NotifyEvents(events)).await
                                                }) {
                                                    Ok(()) => {}
                                                    Err(err) => {
                                                        log::warn!(
                                                            "failed to send notify events: {err:?}"
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            log::warn!("failed to watch files: {err:?}");
                                        }
                                    }
                                },
                            )
                        };

                        match watcher_res {
                            Ok(watcher) => {
                                match output
                                    .send(Message::NotifyWatcher(WatcherWrapper {
                                        watcher_opt: Some(watcher),
                                    }))
                                    .await
                                {
                                    Ok(()) => {}
                                    Err(err) => {
                                        log::warn!("failed to send notify watcher: {err:?}");
                                    }
                                }
                            }
                            Err(err) => {
                                log::warn!("failed to create file watcher: {err:?}");
                            }
                        }

                        std::future::pending().await
                    },
                )
            }),
            #[cfg(feature = "desktop")]
            Subscription::run(|| {
                stream::channel(
                    1,
                    |mut output: futures::channel::mpsc::Sender<Message>| async move {
                        mime_app::watch(move || {
                            futures::executor::block_on(async {
                                _ = output.send(Message::ReloadMimeAppCache).await;
                            })
                        })
                        .await;

                        std::future::pending().await
                    },
                )
            }),
            #[cfg(all(
                not(feature = "desktop-applet"),
                not(target_os = "ios"),
                not(target_os = "android")
            ))]
            Subscription::run_with(TypeId::of::<RecentsWatcherSubscription>(), |_| {
                stream::channel(
                    1,
                    |mut output: futures::channel::mpsc::Sender<Message>| async move {
                        let Some(recents_path) = recently_used_xbel::dir() else {
                            log::warn!(
                                "failed to watch recents changes: .recently_used.xbel does not exist"
                            );
                            return std::future::pending().await;
                        };

                        let watcher_res = new_debouncer(
                            time::Duration::from_millis(250),
                            Some(time::Duration::from_millis(250)),
                            move |event_res: notify_debouncer_full::DebounceEventResult| {
                                match event_res {
                                    Ok(events) => {
                                        // Programs differ in how they modify the recents file so the
                                        // rescan is triggered on any event but access.
                                        if events.iter().any(|event| {
                                            let kind = event.kind;
                                            kind.is_create()
                                                || kind.is_modify()
                                                || kind.is_remove()
                                                || kind.is_other()
                                        }) && let Err(e) = futures::executor::block_on(async {
                                            output.send(Message::RescanRecents).await
                                        }) {
                                            log::warn!(
                                                "open recents tabs need to be updated but sending message failed: {e:?}"
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        log::warn!(
                                            "failed to watch recents file for changes: {e:?}"
                                        )
                                    }
                                }
                            },
                        );

                        match watcher_res {
                            Ok(mut watcher) => {
                                if let Err(e) = watcher
                                    .watch(&recents_path, notify::RecursiveMode::NonRecursive)
                                {
                                    log::warn!(
                                        "failed to add recents file `{}` to watcher: {}",
                                        recents_path.display(),
                                        e
                                    );
                                }

                                // Don't drop the watcher.
                                std::future::pending::<()>().await;
                            }
                            Err(e) => {
                                log::warn!("failed to create new watcher for recents file: {e:?}")
                            }
                        }

                        std::future::pending().await
                    },
                )
            }),
        ];

        if let Some(scroll_speed) = self.auto_scroll_speed {
            subscriptions.push(
                iced::time::every(time::Duration::from_millis(10))
                    .with(scroll_speed)
                    .map(|(scroll_speed, _)| Message::ScrollTab(scroll_speed)),
            );
        }

        subscriptions.extend(MOUNTERS.iter().map(|(key, mounter)| {
            mounter
                .subscription()
                .with(*key)
                .map(|(key, mounter_message)| match mounter_message {
                    MounterMessage::Items(items) => Message::MounterItems(key, items),
                    MounterMessage::MountResult(item, res) => Message::MountResult(key, item, res),
                    MounterMessage::NetworkAuth(uri, auth, auth_tx) => {
                        Message::NetworkAuth(key, uri, auth, auth_tx)
                    }
                    MounterMessage::NetworkResult(uri, res) => {
                        Message::NetworkResult(key, uri, res)
                    }
                    MounterMessage::TrashChanged => Message::RescanTrash,
                })
        }));

        if !self.pending_operations.is_empty() || self.notification_asked_for() {
            //TODO: inhibit suspend/shutdown?

            if self.core.main_window_id().is_some() {
                // Force refresh the UI every 100ms while an operation is active.
                if self
                    .pending_operations
                    .values()
                    .any(|(_, controller)| !controller.is_paused())
                {
                    subscriptions.push(
                        cosmic::iced::time::every(Duration::from_millis(100))
                            .map(|_| Message::None),
                    );
                }
            } else {
                // While the window is closed, the in-progress notification is shown once, and the
                // app is told whether it was, so that it can close it before it exits.
                // The desktop has no window to close and shows no such notification: one that was
                // still being shown when its last operation ended would never be closed.
                #[cfg(feature = "notify")]
                if matches!(self.mode, Mode::App) {
                    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
                    struct NotificationSubscription;
                    subscriptions.push(Subscription::run_with(
                        TypeId::of::<NotificationSubscription>(),
                        |_| {
                            stream::channel(
                                1,
                                move |mut msg_tx: futures::channel::mpsc::Sender<_>| async move {
                                    let shown = tokio::task::spawn_blocking(|| {
                                        notify_rust::Notification::new()
                                            .summary(&fl!("notification-in-progress"))
                                            .timeout(notify_rust::Timeout::Never)
                                            .show()
                                            .map_err(|err| err.to_string())
                                    })
                                    .await;
                                    let notification_opt = match shown {
                                        Ok(Ok(notification)) => {
                                            Some(Arc::new(std::sync::Mutex::new(notification)))
                                        }
                                        Ok(Err(err)) => {
                                            log::warn!("failed to create notification: {err}");
                                            None
                                        }
                                        Err(err) => {
                                            log::warn!(
                                                "failed to run the notification task: {err}"
                                            );
                                            None
                                        }
                                    };
                                    let _ =
                                        msg_tx.send(Message::Notification(notification_opt)).await;

                                    std::future::pending().await
                                },
                            )
                        },
                    ));
                }
            }
        }

        let mut selected_previews = Vec::new();
        match self.mode {
            Mode::App => {
                if self.core.window.show_context
                    && let ContextPage::Preview(entity_opt, PreviewKind::Selected) =
                        self.context_page
                {
                    selected_previews
                        .push(Some(entity_opt.unwrap_or_else(|| self.tab_model.active())));
                }
            }
            Mode::Desktop => {
                for window_kind in self.windows.values().map(|window| &window.kind) {
                    if let WindowKind::Preview(entity_opt, _) = window_kind {
                        selected_previews
                            .push(Some(entity_opt.unwrap_or_else(|| self.tab_model.active())));
                    }
                }
            }
        }

        subscriptions.extend(self.tab_model.iter().filter_map(|entity| {
            let tab = self.tab_model.data::<Tab>(entity)?;
            Some(
                tab.subscription(
                    selected_previews
                        .iter()
                        .any(|preview| preview.as_ref() == Some(entity).as_ref()),
                )
                .with(entity)
                .map(|(entity, tab_msg)| Message::TabMessage(Some(entity), tab_msg)),
            )
        }));

        if let Some(dialog) = &self.file_dialog_opt {
            subscriptions.push(dialog.subscription());
        };

        Subscription::batch(subscriptions)
    }
}

// Utilities to build a temporary file hierarchy for tests.
//
// Ideally, tests would use the cap-std crate which limits path traversal.
#[cfg(test)]
pub(crate) mod test_utils {
    use std::cmp::Ordering;
    use std::fs::File;
    use std::io::{self, Write};
    use std::iter;
    use std::path::Path;

    use log::{debug, trace};
    use tempfile::{TempDir, tempdir};

    use crate::config::{IconSizes, TabConfig, ThumbCfg};
    use crate::item::Item;

    use super::*;

    // Default number of files, directories, and nested directories for test file system
    pub const NUM_FILES: usize = 2;
    pub const NUM_HIDDEN: usize = 1;
    pub const NUM_DIRS: usize = 2;
    pub const NUM_NESTED: usize = 1;
    pub const NAME_LEN: usize = 5;

    /// Add `n` temporary files in `dir`
    ///
    /// Each file is assigned a numeric name from [0, n) with a prefix.
    pub fn file_flat_hier<D: AsRef<Path>>(dir: D, n: usize, prefix: &str) -> io::Result<Vec<File>> {
        let dir = dir.as_ref();
        (0..n)
            .map(|i| -> io::Result<File> {
                let name = format!("{prefix}{i}");
                let path = dir.join(&name);

                let mut file = File::create(path)?;
                file.write_all(name.as_bytes())?;

                Ok(file)
            })
            .collect()
    }

    // Random alphanumeric String of length `len`
    fn rand_string(len: usize) -> String {
        let mut rng = fastrand::Rng::new();
        iter::repeat_with(|| rng.alphanumeric()).take(len).collect()
    }

    /// Create a small, temporary file hierarchy.
    ///
    /// # Arguments
    ///
    /// * `files` - Number of files to create in temp directories
    /// * `hidden` - Number of hidden files to create
    /// * `dirs` - Number of directories to create
    /// * `nested` - Number of nested directories to create in new dirs
    /// * `name_len` - Length of randomized directory names
    pub fn simple_fs(
        files: usize,
        hidden: usize,
        dirs: usize,
        nested: usize,
        name_len: usize,
    ) -> io::Result<TempDir> {
        // Files created inside of a TempDir are deleted with the directory
        // TempDir won't leak resources as long as the destructor runs
        let root = tempdir()?;
        debug!("Root temp directory: {}", root.as_ref().display());
        trace!(
            "Creating {files} files and {hidden} hidden files in {dirs} temp dirs with {nested} nested temp dirs"
        );

        // All paths for directories and nested directories
        let paths = iter::repeat_with(|| {
            let root = root.as_ref();
            let current = rand_string(name_len);

            iter::once(root.join(&current)).chain(
                iter::repeat_with(move || {
                    let mut path = root.join(&current);
                    path.push(rand_string(name_len));
                    path
                })
                .take(nested),
            )
        })
        .take(dirs)
        .flatten();

        // Create directories from `paths` and add a few files
        for path in paths {
            fs::create_dir_all(&path)?;

            // Normal files
            file_flat_hier(&path, files, "")?;
            // Hidden files
            file_flat_hier(&path, hidden, ".")?;

            for entry in path.read_dir()? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    trace!("Created file: {}", entry.path().display());
                }
            }
        }

        Ok(root)
    }

    /// Empty file hierarchy
    pub fn empty_fs() -> io::Result<TempDir> {
        tempdir()
    }

    /// Sort files.
    ///
    /// Directories are placed before files.
    /// Files are lexically sorted.
    /// This is more or less copied right from the [Tab] code
    pub fn sort_files(a: &Path, b: &Path) -> Ordering {
        match (a.is_dir(), b.is_dir()) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => LANGUAGE_SORTER.compare(
                a.file_name()
                    .expect("temp entries should have names")
                    .to_str()
                    .expect("temp entries should be valid UTF-8"),
                b.file_name()
                    .expect("temp entries should have names")
                    .to_str()
                    .expect("temp entries should be valid UTF-8"),
            ),
        }
    }

    /// Read directory entries from `path` and sort.
    pub fn read_dir_sorted(path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut entries: Vec<_> = path
            .read_dir()?
            .map(|maybe_entry| maybe_entry.map(|entry| entry.path()))
            .collect::<io::Result<_>>()?;
        entries.sort_by(|a, b| sort_files(a, b));

        Ok(entries)
    }

    /// Filter `path` for directories
    pub fn filter_dirs(path: &Path) -> io::Result<impl Iterator<Item = PathBuf> + use<>> {
        Ok(path.read_dir()?.filter_map(|entry| {
            entry.ok().and_then(|entry| {
                let path = entry.path();
                path.is_dir().then_some(path)
            })
        }))
    }

    // Filter `path` for files
    pub fn filter_files(path: &Path) -> io::Result<impl Iterator<Item = PathBuf> + use<>> {
        Ok(path.read_dir()?.filter_map(|entry| {
            entry.ok().and_then(|entry| {
                let path = entry.path();
                path.is_file().then_some(path)
            })
        }))
    }

    /// Boiler plate for Tab tests
    pub fn tab_click_new(
        files: usize,
        hidden: usize,
        dirs: usize,
        nested: usize,
        name_len: usize,
    ) -> io::Result<(TempDir, Tab)> {
        let fs = simple_fs(files, hidden, dirs, nested, name_len)?;
        let path = fs.path();

        // New tab with items
        let location = Location::Path(path.to_owned());
        let (parent_item_opt, items) = location.scan(IconSizes::default());
        let mut tab = Tab::new(
            location,
            TabConfig::default(),
            ThumbCfg::default(),
            None,
            widget::Id::unique(),
            None,
        );
        tab.parent_item_opt = parent_item_opt;
        tab.set_items(items);

        // Ensure correct number of directories as a sanity check
        let items = tab.items_opt().expect("tab should be populated with Items");
        assert_eq!(NUM_DIRS, items.len());

        Ok((fs, tab))
    }

    /// Equality for [Path] and [Item].
    pub fn eq_path_item(path: &Path, item: &Item) -> bool {
        let name = path
            .file_name()
            .expect("temp entries should have names")
            .to_str()
            .expect("temp entries should be valid UTF-8");
        let is_dir = path.is_dir();

        // NOTE: I don't want to change `tab::hidden_attribute` to `pub(crate)` for
        // tests without asking
        #[cfg(not(target_os = "windows"))]
        let is_hidden = name.starts_with('.');

        #[cfg(target_os = "windows")]
        let is_hidden = {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
            let metadata = path.metadata().expect("fetching file metadata");
            metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN == FILE_ATTRIBUTE_HIDDEN
        };

        name == item.name
            && is_dir == item.metadata.is_dir()
            && path == item.path_opt().expect("item should have path")
            && is_hidden == item.hidden
    }

    /// Asserts `tab`'s location changed to `path`
    pub fn assert_eq_tab_path(tab: &Tab, path: &Path) {
        // Paths should be the same
        let Some(tab_path) = tab.location.path_opt() else {
            panic!("Expected tab's location to be a path");
        };

        assert_eq!(
            path,
            tab_path,
            "Tab's path is {} instead of being updated to {}",
            tab_path.display(),
            path.display()
        );
    }

    /// Assert that tab's items are equal to a path's entries.
    pub fn assert_eq_tab_path_contents(tab: &Tab, path: &Path) {
        let Some(tab_path) = tab.location.path_opt() else {
            panic!("Expected tab's location to be a path");
        };

        // Tab items are sorted so paths from read_dir must be too
        let entries = read_dir_sorted(path).expect("should be able to read paths from temp dir");

        // Check lengths.
        // `items_opt` is optional and the directory at `path` may have zero entries
        // Therefore, this doesn't panic if `items_opt` is None
        let items_len = tab.items_opt().map(Vec::len).unwrap_or_default();
        assert_eq!(entries.len(), items_len);

        assert!(
            entries
                .into_iter()
                .zip(tab.items_opt().map_or([].as_slice(), Vec::as_slice))
                .all(|(a, b)| eq_path_item(&a, b)),
            "Path ({}) and Tab path ({}) don't have equal contents",
            path.display(),
            tab_path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use notify_debouncer_full::DebouncedEvent;
    use notify_debouncer_full::notify::EventKind;
    use notify_debouncer_full::notify::event::{
        AccessKind, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind, RenameMode,
    };

    use super::{
        ListingChange, MAX_OPERATION_HISTORY, Mime, OpenTargets, Operation, PauseAllAction,
        cap_operation_history, classify_events, failed_operation_text, failed_operations_text,
        failed_operations_title, pause_all_action, retry_extract_with_password, retry_failed,
    };
    use crate::fl;
    use crate::operation::item_error::{ErrorResolution, ItemAction, ItemFailure};
    use crate::operation::{Controller, OperationError, OperationErrorType, OperationSelection};

    fn event(kind: EventKind, path: &str) -> DebouncedEvent {
        DebouncedEvent::new(
            notify_debouncer_full::notify::Event::new(kind).add_path(PathBuf::from(path)),
            Instant::now(),
        )
    }

    fn classify(kind: EventKind, path: &str) -> ListingChange {
        classify_events(&[event(kind, path)], Path::new("/dir"))
    }

    #[test]
    fn reading_a_listed_file_does_not_touch_the_listing() {
        assert!(matches!(
            classify(EventKind::Access(AccessKind::Read), "/dir/file.log"),
            ListingChange::None
        ));
    }

    #[test]
    fn writing_a_listed_file_refreshes_only_that_entry() {
        let ListingChange::Entries(paths) = classify(
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            "/dir/file.log",
        ) else {
            panic!("a write to a listed file should refresh that entry");
        };
        assert_eq!(vec![PathBuf::from("/dir/file.log")], paths);

        assert!(matches!(
            classify(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                "/dir/file.log"
            ),
            ListingChange::Entries(_)
        ));
    }

    #[test]
    fn changing_hidden_names_requires_a_listing_rescan() {
        assert!(matches!(
            classify(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                "/dir/.hidden"
            ),
            ListingChange::Structural
        ));
        assert!(matches!(
            classify(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                "/dir/.hidden"
            ),
            ListingChange::Structural
        ));
        assert!(matches!(
            classify(EventKind::Access(AccessKind::Read), "/dir/.hidden"),
            ListingChange::None
        ));
    }

    #[test]
    fn writing_below_a_listed_directory_changes_nothing_on_screen() {
        assert!(matches!(
            classify(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                "/dir/sub/file.log"
            ),
            ListingChange::None
        ));
    }

    #[test]
    fn adding_removing_or_renaming_an_entry_needs_a_rescan() {
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Any,
        ] {
            assert!(
                matches!(classify(kind, "/dir/file.log"), ListingChange::Structural),
                "{kind:?} should rescan"
            );
        }
    }

    #[test]
    fn a_tab_path_keeps_its_trailing_separator() {
        // Location::normalize() appends one unconditionally, so the comparison against an
        // event path's parent has to tolerate it.
        let dir = PathBuf::from("/dir/");
        let change = classify_events(
            &[event(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                "/dir/file.log",
            )],
            &dir,
        );
        assert!(
            matches!(change, ListingChange::Entries(_)),
            "a write to a listed file was not recognised against a normalized tab path"
        );
    }

    #[test]
    fn events_outside_the_listed_directory_are_ignored() {
        assert!(matches!(
            classify(EventKind::Create(CreateKind::File), "/elsewhere/file.log"),
            ListingChange::None
        ));
    }

    #[test]
    fn cap_operation_history_keeps_the_newest_and_bounds_growth() {
        let extra = 50;
        let mut history: BTreeMap<u64, ()> = (0..(MAX_OPERATION_HISTORY as u64 + extra))
            .map(|id| (id, ()))
            .collect();

        cap_operation_history(&mut history);

        assert_eq!(history.len(), MAX_OPERATION_HISTORY);
        assert!(!history.contains_key(&0));
        assert!(history.contains_key(&(MAX_OPERATION_HISTORY as u64 + extra - 1)));
    }

    #[test]
    fn retrying_an_evicted_operation_skips_instead_of_panicking() {
        let failed: BTreeMap<u64, (Operation, (), OperationError)> = BTreeMap::new();

        assert!(retry_extract_with_password(&failed, 7, "pw".to_string()).is_none());
    }

    #[test]
    fn retrying_a_non_extract_operation_is_refused() {
        let mut failed = BTreeMap::new();
        failed.insert(
            7,
            (
                Operation::PermanentlyDelete {
                    paths: Box::from([]),
                },
                (),
                OperationError::from_msg("failed"),
            ),
        );

        assert!(retry_extract_with_password(&failed, 7, "pw".to_string()).is_none());
    }

    #[test]
    fn retrying_an_extract_carries_the_password() {
        let mut failed = BTreeMap::new();
        failed.insert(
            7,
            (
                Operation::Extract {
                    paths: Box::from([PathBuf::from("archive.zip")]),
                    to: PathBuf::from("out"),
                    password: None,
                },
                (),
                password_stop("archive.zip", &[]),
            ),
        );

        let retry = retry_extract_with_password(&failed, 7, "pw".to_string());

        assert!(matches!(
            retry,
            Some(Operation::Extract { password: Some(password), .. }) if password == "pw"
        ));
    }

    fn password_stop(archive: &str, skipped: &[&str]) -> OperationError {
        OperationError {
            kind: OperationErrorType::PasswordRequired {
                archive: PathBuf::from(archive),
                skipped: skipped
                    .iter()
                    .map(|path| {
                        ItemFailure::new(Path::new(path), Path::new("/out"), "unreadable".into())
                    })
                    .collect(),
            },
        }
    }

    fn extract_of(names: &[&str]) -> Operation {
        Operation::Extract {
            paths: names.iter().map(PathBuf::from).collect(),
            to: PathBuf::from("/out"),
            password: None,
        }
    }

    // The retry extracts the archive that needs the password and those after it, never one before
    // it again; with the archive missing from the paths, all of them.
    #[test]
    fn a_password_retry_extracts_the_archive_that_asked_and_those_after_it() {
        let paths_of = |operation: Option<Operation>| match operation {
            Some(Operation::Extract { paths, .. }) => paths.into_vec(),
            other => panic!("expected an extract, got {other:?}"),
        };
        let mut failed = BTreeMap::new();
        failed.insert(
            1,
            (
                extract_of(&["/a.zip", "/b.zip", "/c.zip"]),
                (),
                password_stop("/b.zip", &[]),
            ),
        );
        failed.insert(
            2,
            (
                extract_of(&["/a.zip", "/b.zip"]),
                (),
                password_stop("/x.zip", &[]),
            ),
        );

        assert_eq!(
            paths_of(retry_extract_with_password(&failed, 1, "pw".into())),
            [PathBuf::from("/b.zip"), PathBuf::from("/c.zip")]
        );
        assert_eq!(
            paths_of(retry_extract_with_password(&failed, 2, "pw".into())),
            [PathBuf::from("/a.zip"), PathBuf::from("/b.zip")]
        );
    }

    // What an extract skipped before its password stop is listed and retried as any skip is, and
    // is not what the password retry extracts.
    #[test]
    fn the_skips_before_a_password_stop_are_listed_and_retried_apart() {
        let mut failed = BTreeMap::new();
        failed.insert(
            1,
            (
                extract_of(&["/a.zip", "/b.zip"]),
                (),
                password_stop("/b.zip", &["/a.zip"]),
            ),
        );
        failed.insert(
            2,
            (extract_of(&["/c.zip"]), (), password_stop("/c.zip", &[])),
        );

        assert!(
            super::skipped_items(&failed[&1].2).is_some_and(|items| items.len() == 1),
            "the skipped archive is listed"
        );
        assert!(super::skipped_items(&failed[&2].2).is_none());
        let retried = retry_failed(&failed, &[1, 2]);
        assert!(
            matches!(retried.as_slice(), [Operation::Extract { paths, .. }]
                if paths.as_ref() == [PathBuf::from("/a.zip")]),
            "{retried:?}"
        );
    }

    // An extract that stopped for a password after skipping archives asks for the password and
    // then lists what it skipped, with each skipped item's error.
    #[tokio::test]
    async fn a_password_stop_lists_the_archives_skipped_before_it() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.pending_operations.insert(
            7,
            (extract_of(&["/a.zip", "/b.zip"]), Controller::default()),
        );

        let _ = app.update(super::Message::PendingError(
            7,
            password_stop("/b.zip", &["/a.zip"]),
        ));

        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::ExtractPassword { id: 7, .. })
        ));
        let _ = app.update(super::Message::DialogCancel);
        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::FailedOperations(ids)) if ids == &[7]
        ));
        assert!(
            failed_operation_text(&app.failed_operations, 7)
                .is_some_and(|text| text.contains("/a.zip: unreadable")),
            "{:?}",
            failed_operation_text(&app.failed_operations, 7)
        );
        Ok(())
    }

    fn archive_paths(names: &[&str]) -> (Vec<PathBuf>, Vec<Mime>) {
        let zip: Mime = "application/zip".parse().expect("a valid mime");
        (
            names.iter().map(PathBuf::from).collect(),
            vec![zip; names.len()],
        )
    }

    #[test]
    fn archives_open_in_the_order_they_were_given() {
        let (paths, mimes) = archive_paths(&["/b.zip", "/a.zip", "/c.zip"]);

        match OpenTargets::classify(paths.clone(), mimes) {
            OpenTargets::Archives(ordered) => assert_eq!(ordered, paths),
            OpenTargets::ByMime(_) => panic!("archives should not be grouped by mime"),
        }
    }

    #[test]
    fn one_non_archive_groups_every_path_by_mime() {
        let (mut paths, mut mimes) = archive_paths(&["/a.zip"]);
        paths.push(PathBuf::from("/notes.txt"));
        mimes.push("text/plain".parse().expect("a valid mime"));

        match OpenTargets::classify(paths, mimes) {
            OpenTargets::ByMime(groups) => assert_eq!(groups.len(), 2),
            OpenTargets::Archives(_) => panic!("a text file is not an archive"),
        }
    }

    fn delete_failure(id: u64, err: &str) -> BTreeMap<u64, (Operation, (), String)> {
        let mut failed = BTreeMap::new();
        failed.insert(
            id,
            (
                Operation::Delete {
                    paths: vec![PathBuf::from("doc.txt")],
                },
                (),
                err.to_string(),
            ),
        );
        failed
    }

    #[test]
    fn a_failed_operation_carries_both_the_operation_and_its_error() {
        let failed = delete_failure(7, "Permission denied");

        let text = failed_operation_text(&failed, 7).expect("text for a failure still in history");

        let operation = &failed[&7].0;
        assert_eq!(
            text,
            format!("{}\nPermission denied", operation.failed_text())
        );
        assert!(
            !text.contains("Delete {"),
            "the body reads as plain words: {text}"
        );
    }

    #[test]
    fn a_failure_no_longer_in_the_history_has_no_text() {
        let failed: BTreeMap<u64, (Operation, (), String)> = BTreeMap::new();

        assert!(failed_operation_text(&failed, 7).is_none());
    }

    #[test]
    fn several_failures_read_as_one_blank_line_separated_block() {
        let mut failed = delete_failure(7, "Permission denied");
        failed.extend(delete_failure(8, "Read-only file system"));

        let text = failed_operations_text(&failed, &[7, 8]);

        assert_eq!(
            text,
            [
                failed_operation_text(&failed, 7).expect("the first failure"),
                failed_operation_text(&failed, 8).expect("the second failure"),
            ]
            .join("\n\n")
        );
    }

    #[test]
    fn failures_no_longer_in_the_history_are_skipped_rather_than_left_blank() {
        let failed = delete_failure(7, "Permission denied");

        let text = failed_operations_text(&failed, &[6, 7, 8]);

        assert_eq!(
            text,
            failed_operation_text(&failed, 7).expect("the only failure still in history")
        );
    }
    #[test]
    fn pasted_files_preserve_existing_content() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let first = super::write_unique_file(dir.path(), "pasted.txt", b"first")?;
        let second = super::write_unique_file(dir.path(), "pasted.txt", b"second")?;
        assert_ne!(first, second);
        assert_eq!(std::fs::read(first)?, b"first");
        assert_eq!(std::fs::read(second)?, b"second");
        Ok(())
    }

    #[test]
    fn concurrent_pastes_keep_both_payloads() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let barrier = std::sync::Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                super::write_unique_file(dir.path(), "pasted.txt", b"first")
            });
            let second = scope.spawn(|| {
                barrier.wait();
                super::write_unique_file(dir.path(), "pasted.txt", b"second")
            });
            (first.join().unwrap(), second.join().unwrap())
        });
        let (first, second) = (first?, second?);
        assert_ne!(first, second);
        assert_eq!(std::fs::read(first)?, b"first");
        assert_eq!(std::fs::read(second)?, b"second");
        Ok(())
    }

    fn test_app(dir: &tempfile::TempDir) -> super::App {
        use cosmic::Application;
        let mut core = cosmic::app::Core::default();
        core.set_main_window_id(Some(cosmic::iced::window::Id::unique()));
        let location = crate::location::Location::Path(dir.path().to_path_buf());
        let (mut app, _) = super::App::init(
            core,
            super::Flags {
                config_handler: None,
                config: crate::config::Config::default(),
                state_handler: None,
                state: crate::config::State::default(),
                mode: super::Mode::App,
                locations: vec![location.clone()],
                uris: Vec::new(),
            },
        );
        let _ = app.open_tab(location, true, None);
        app
    }

    async fn task_result(task: super::Task<super::Message>) -> super::Message {
        use cosmic::iced::futures::StreamExt;
        let mut stream = cosmic::iced::runtime::task::into_stream(task).unwrap();
        match stream.next().await.unwrap() {
            cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) => message,
            _ => panic!("the task must return an application message"),
        }
    }

    // Once nothing is pending the app is asked to exit, which it does only with its window closed,
    // whether or not an in-progress notification exists; while an operation is pending it is not.
    #[tokio::test]
    async fn nothing_pending_asks_to_exit_without_a_notification() -> std::io::Result<()> {
        use cosmic::iced::futures::StreamExt;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);

        let task = app.update_notification();
        assert!(matches!(task_result(task).await, super::Message::MaybeExit));

        app.pending_operations.insert(
            1,
            (
                delete_of(&["/d/a"]),
                crate::operation::Controller::default(),
            ),
        );
        let task = app.update_notification();
        assert!(
            cosmic::iced::runtime::task::into_stream(task).is_none_or(|mut stream| {
                // No message is queued while an operation runs.
                cosmic::iced::futures::executor::block_on(stream.next()).is_none()
            })
        );
        Ok(())
    }

    /// Whether a request to exit starts the exit, flushing what is queued and then ending the app.
    fn starts_exit(app: &mut super::App) -> bool {
        use cosmic::Application;
        cosmic::iced::runtime::task::into_stream(app.update(super::Message::MaybeExit)).is_some()
    }

    /// Every application message that `task` outputs.
    async fn task_messages(task: super::Task<super::Message>) -> Vec<super::Message> {
        use cosmic::iced::futures::StreamExt;
        let mut messages = Vec::new();
        if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                {
                    messages.push(message);
                }
            }
        }
        messages
    }

    fn replace_question(
        file: &Path,
        tx: tokio::sync::mpsc::Sender<crate::operation::ReplaceResult>,
    ) -> super::DialogPage {
        let item = || {
            Box::new(
                crate::item::item_from_path(file, crate::config::IconSizes::default()).unwrap(),
            )
        };
        super::DialogPage::Replace {
            from: item(),
            to: item(),
            multiple: false,
            keep_both: false,
            apply_to_all: false,
            conflict_count: 1,
            tx,
        }
    }

    // The Replace answer returns the task that hides the dialog window of the desktop with the
    // last dialog, as the other answers do.
    #[tokio::test]
    async fn the_last_replace_answer_hides_the_desktops_dialog_window() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let mut app = test_app(&dir);
        app.mode = super::Mode::Desktop;
        let (tx, _answers) = tokio::sync::mpsc::channel(1);
        let _ = app.update(super::Message::DialogPush(
            replace_question(&file, tx),
            None,
        ));

        let task = app.update(super::Message::ReplaceResult(
            crate::operation::ReplaceResult::Cancel,
        ));

        assert!(
            task_messages(task)
                .await
                .iter()
                .any(|message| matches!(message, super::Message::DesktopDialogs(false))),
            "the dialog window stays open"
        );
        Ok(())
    }

    // A dialog window that the compositor closes while dialogs are queued opens again for them;
    // with no dialog left it stays closed.
    #[tokio::test]
    async fn a_dialog_window_the_compositor_closes_opens_again_for_its_dialogs()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.mode = super::Mode::Desktop;
        let window = cosmic::iced::window::Id::unique();
        app.windows.insert(
            window,
            super::Window::new(super::WindowKind::Dialogs(cosmic::widget::Id::unique())),
        );
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));

        let task = app.update(super::Message::WindowCloseRequested(window));
        assert!(!app.windows.contains_key(&window));
        let opened = app
            .windows
            .values()
            .any(|window| matches!(window.kind, super::WindowKind::Dialogs(_)));
        assert!(opened, "the dialog has no window");
        drop(task);

        // With another dialog window still open, none opens.
        let other = cosmic::iced::window::Id::unique();
        app.windows.insert(
            other,
            super::Window::new(super::WindowKind::Dialogs(cosmic::widget::Id::unique())),
        );
        let before = app.windows.len();
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));
        let current = *app
            .windows
            .iter()
            .find(|(id, window)| {
                **id != other && matches!(window.kind, super::WindowKind::Dialogs(_))
            })
            .map(|(id, _)| id)
            .unwrap();
        let _ = app.update(super::Message::WindowCloseRequested(current));
        assert_eq!(
            app.windows.len(),
            before - 1,
            "a second dialog window opened"
        );
        let _ = app.update(super::Message::WindowCloseRequested(other));
        let _ = app.update(super::Message::DialogCancel);
        let _ = app.update(super::Message::DialogCancel);
        let window = *app
            .windows
            .iter()
            .find(|(_, window)| matches!(window.kind, super::WindowKind::Dialogs(_)))
            .map(|(id, _)| id)
            .unwrap();
        let _ = app.update(super::Message::WindowCloseRequested(window));
        assert!(
            !app.windows
                .values()
                .any(|window| matches!(window.kind, super::WindowKind::Dialogs(_))),
            "a window opened for no dialog"
        );
        Ok(())
    }

    // A dialog that arrives while the window of the last answer is closing opens in one window,
    // whether the close of the old window or the open that its push asks for is handled first.
    #[tokio::test]
    async fn a_dialog_that_arrives_while_its_window_closes_opens_in_one_window()
    -> std::io::Result<()> {
        use cosmic::Application;
        for close_first in [true, false] {
            let dir = tempfile::TempDir::new()?;
            let mut app = test_app(&dir);
            app.mode = super::Mode::Desktop;
            let closing = cosmic::iced::window::Id::unique();
            app.windows.insert(
                closing,
                super::Window::new(super::WindowKind::Dialogs(cosmic::widget::Id::unique())),
            );
            let _ = app.update(super::Message::DesktopDialogs(false));
            let open = app.update(super::Message::DialogPush(
                super::DialogPage::EmptyTrash,
                None,
            ));

            if close_first {
                let _ = app.update(super::Message::WindowCloseRequested(closing));
            }
            for message in task_messages(open).await {
                let _ = app.update(message);
            }
            if !close_first {
                let _ = app.update(super::Message::WindowCloseRequested(closing));
            }

            let windows = app
                .windows
                .values()
                .filter(|window| matches!(window.kind, super::WindowKind::Dialogs(_)))
                .count();
            assert_eq!(windows, 1, "close handled first: {close_first}");
        }
        Ok(())
    }

    // Closing a desktop window that is not a dialog window opens no dialog window.
    #[tokio::test]
    async fn closing_another_desktop_window_opens_no_dialog_window() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.mode = super::Mode::Desktop;
        let options = cosmic::iced::window::Id::unique();
        app.windows.insert(
            options,
            super::Window::new(super::WindowKind::DesktopViewOptions),
        );
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));

        let _ = app.update(super::Message::WindowCloseRequested(options));

        assert!(
            !app.windows
                .values()
                .any(|window| matches!(window.kind, super::WindowKind::Dialogs(_))),
            "a dialog window opened"
        );
        Ok(())
    }

    // The desktop has no window to close, so the end of its last operation never asks it to exit,
    // as it asks the app whose window is closed.
    #[tokio::test]
    async fn the_desktop_is_not_asked_to_exit_when_its_operations_end() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.mode = super::Mode::Desktop;
        // How the desktop applet's core is left with no main window.
        app.core
            .set_main_window_id(Some(cosmic::iced::window::Id::NONE));
        assert!(cosmic::iced::runtime::task::into_stream(app.update_notification()).is_none());
        Ok(())
    }

    // The desktop shows no in-progress notification for its operations, since none could be closed
    // when it arrives after the last operation has ended; the app with its window closed shows one.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn the_desktop_shows_no_in_progress_notification() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.mode = super::Mode::Desktop;
        // How the desktop applet's core is left with no main window.
        app.core
            .set_main_window_id(Some(cosmic::iced::window::Id::NONE));
        let desktop_idle = subscription_count(&app);
        app.pending_operations.insert(
            1,
            (
                delete_of(&["/d/a"]),
                crate::operation::Controller::default(),
            ),
        );
        let desktop = subscription_count(&app);

        app.mode = super::Mode::App;
        app.core.set_main_window_id(None);
        let closed_app = subscription_count(&app);
        app.pending_operations.clear();
        let closed_app_idle = subscription_count(&app);

        assert_eq!(
            desktop, desktop_idle,
            "the desktop subscribes to a notification"
        );
        assert_eq!(
            closed_app,
            closed_app_idle + 1,
            "the app with its window closed shows none"
        );
        Ok(())
    }

    // With its window closed, the app does not exit while its in-progress notification is still
    // being shown, so that it can close it; once it is told the notification failed, it exits.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn the_exit_waits_for_the_notification_being_shown() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.pending_operations.insert(
            1,
            (
                delete_of(&["/d/a"]),
                crate::operation::Controller::default(),
            ),
        );
        let _ = app.update(super::Message::WindowClose);
        app.pending_operations.clear();
        assert!(!starts_exit(&mut app));

        let task = app.update(super::Message::Notification(None));
        assert!(matches!(task_result(task).await, super::Message::MaybeExit));
        assert!(starts_exit(&mut app));
        Ok(())
    }

    // A request to exit ends the app only once its window is closed and no operation is pending.
    #[tokio::test]
    async fn exit_waits_for_a_closed_window_and_no_pending_operation() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        assert!(!starts_exit(&mut app));

        app.core.set_main_window_id(None);
        app.pending_operations.insert(
            1,
            (
                delete_of(&["/d/a"]),
                crate::operation::Controller::default(),
            ),
        );
        assert!(!starts_exit(&mut app));
        Ok(())
    }

    // Closing the window with no operation pending waits for no notification, so the app exits at
    // once.
    #[tokio::test]
    async fn closing_the_window_with_nothing_pending_exits_at_once() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let _ = app.update(super::Message::WindowClose);
        assert!(starts_exit(&mut app));
        Ok(())
    }

    // An operation that started and ended while the exit ran does not end the app: the exit runs
    // again, so that the notification of that operation is closed too.
    #[tokio::test]
    async fn an_operation_that_ran_during_the_exit_runs_the_exit_again() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        assert!(starts_exit(&mut app));

        // An operation starts and ends before the flush does.
        let _ = app.operation(delete_of(&["/d/a"]));
        app.pending_operations.clear();
        #[cfg(feature = "notify")]
        let _ = app.update(super::Message::Notification(None));

        let task = app.update(super::Message::PersistenceFlushed);
        assert!(cosmic::iced::runtime::task::into_stream(task).is_some());
        assert!(app.exit_started.is_some(), "the exit did not run again");
        Ok(())
    }

    // Once the exit has flushed with no operation started meanwhile, the app ends.
    #[tokio::test]
    #[should_panic(expected = "the app exited")]
    async fn the_exit_ends_the_app_once_flushed() {
        use cosmic::Application;
        let dir = tempfile::TempDir::new().unwrap();
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        assert!(starts_exit(&mut app));
        let _ = app.update(super::Message::PersistenceFlushed);
    }

    // An exit under way is not started again, so that a second request cannot end the app before
    // the first has closed the in-progress notification.
    #[tokio::test]
    async fn a_second_exit_request_waits_for_the_first() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        assert!(starts_exit(&mut app));
        assert!(!starts_exit(&mut app));
        Ok(())
    }

    // An operation that starts while the exit flushes keeps the app running, and the end of that
    // operation exits it.
    #[tokio::test]
    async fn an_operation_started_during_the_exit_exits_once_it_ends() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        let flushed = task_result(app.update(super::Message::MaybeExit)).await;
        assert!(matches!(flushed, super::Message::PersistenceFlushed));

        app.pending_operations.insert(
            1,
            (
                delete_of(&["/d/a"]),
                crate::operation::Controller::default(),
            ),
        );
        let _ = app.update(flushed);
        app.pending_operations.clear();
        assert!(starts_exit(&mut app));
        Ok(())
    }

    // An operation run while the window is open shows no in-progress notification, so closing the
    // window after it ended exits at once.
    #[tokio::test]
    async fn an_operation_run_with_the_window_open_asks_for_no_notification() -> std::io::Result<()>
    {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let _ = app.operation(delete_of(&["/d/a"]));
        app.pending_operations.clear();
        let _ = app.update(super::Message::WindowClose);
        assert!(starts_exit(&mut app));
        Ok(())
    }

    // An operation that starts after the window closed shows the in-progress notification, and the
    // app does not exit before it knows whether that notification was shown, so that it can close
    // it.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn an_operation_started_after_the_window_closed_waits_for_its_notification()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        let _ = app.operation(delete_of(&["/d/a"]));
        app.pending_operations.clear();
        assert!(!starts_exit(&mut app));

        let task = app.update(super::Message::Notification(None));
        assert!(matches!(task_result(task).await, super::Message::MaybeExit));
        assert!(starts_exit(&mut app));
        Ok(())
    }

    // The in-progress notification is asked for once after the window closes: an operation that
    // starts after it was answered adds no second wait.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn the_notification_is_asked_for_once_after_the_window_closes() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        let _ = app.operation(delete_of(&["/d/a"]));
        let _ = app.update(super::Message::Notification(None));
        let _ = app.operation(delete_of(&["/d/b"]));
        app.pending_operations.clear();
        assert!(starts_exit(&mut app));
        Ok(())
    }

    /// How many subscriptions the app runs.
    fn subscription_count(app: &super::App) -> usize {
        use cosmic::Application;
        cosmic::iced::runtime::futures::subscription::into_recipes(app.subscription()).len()
    }

    // While an operation runs with the window open, the app refreshes on a timer to show its
    // progress.
    #[tokio::test]
    async fn a_running_operation_refreshes_the_open_window() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let idle = test_app(&dir);
        let mut working = test_app(&dir);
        working.pending_operations.insert(
            1,
            (
                delete_of(&["/d/a"]),
                crate::operation::Controller::default(),
            ),
        );
        assert_eq!(subscription_count(&working), subscription_count(&idle) + 1);
        Ok(())
    }

    // Once asked for after the window closed, the subscription that shows the in-progress
    // notification runs until the app exits, also with nothing pending, so that it never shows a
    // second notification that nothing waits for.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn the_notification_subscription_runs_on_once_asked_for() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut never_asked = test_app(&dir);
        never_asked.core.set_main_window_id(None);
        let mut asked = test_app(&dir);
        asked.core.set_main_window_id(None);
        let _ = asked.operation(delete_of(&["/d/a"]));
        let _ = asked.update(super::Message::Notification(None));
        asked.pending_operations.clear();
        assert_eq!(
            subscription_count(&asked),
            subscription_count(&never_asked) + 1
        );
        Ok(())
    }

    // The desktop has no window to close, so its operations ask for no in-progress notification
    // whose subscription would outlive them.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn the_desktop_asks_for_no_notification() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut idle = test_app(&dir);
        idle.mode = super::Mode::Desktop;
        idle.core
            .set_main_window_id(Some(cosmic::iced::window::Id::NONE));
        let mut worked = test_app(&dir);
        worked.mode = super::Mode::Desktop;
        worked
            .core
            .set_main_window_id(Some(cosmic::iced::window::Id::NONE));
        let _ = worked.operation(delete_of(&["/d/a"]));
        worked.pending_operations.clear();
        assert_eq!(subscription_count(&worked), subscription_count(&idle));
        Ok(())
    }

    fn trashed_from(original: &str, deleted_secs: u64) -> crate::trash::TrashItem {
        let mut item = crate::trash::TrashItem::for_test(
            PathBuf::from(format!("/trash/{deleted_secs}")),
            PathBuf::from(original),
            crate::trash::TrashItemSize::Bytes(0),
        );
        item.time_deleted =
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(deleted_secs));
        item
    }

    fn delete_of(paths: &[&str]) -> Operation {
        Operation::Delete {
            paths: paths.iter().map(PathBuf::from).collect(),
        }
    }

    fn candidate(
        path: &str,
        deleted: u64,
        identity: crate::operation::Identity,
    ) -> (crate::trash::TrashItem, Option<crate::operation::Identity>) {
        (trashed_from(path, deleted), Some(identity))
    }

    // Undo restores the item this delete trashed, found by the identity its path had, and not one
    // trashed from the same place in the same second or later, nor a hard link of it, which shares
    // its identity, trashed from another place.
    #[test]
    fn undo_restores_the_item_with_the_recorded_identity() {
        let ours = candidate("/d/a", 10, (1, 1));
        let tied = candidate("/d/a", 10, (1, 2));
        let newer = candidate("/d/a", 20, (1, 3));
        let link = candidate("/d/b", 30, (1, 1));
        let candidates = [link, newer, ours.clone(), tied];

        assert_eq!(
            super::trash_items_of_delete(&candidates, &[(PathBuf::from("/d/a"), Some((1, 1)))]),
            [ours.0]
        );
    }

    // An item that has left the Trash is not replaced by another of its path: nothing is restored.
    #[test]
    fn undo_restores_nothing_when_its_item_left_the_trash() {
        let candidates = [candidate("/d/a", 20, (1, 2)), candidate("/d/a", 10, (1, 5))];

        assert!(
            super::trash_items_of_delete(&candidates, &[(PathBuf::from("/d/a"), Some((1, 1)))])
                .is_empty()
        );
    }

    // A path reported with no identity falls back to the newest item of the path, not an older
    // one trashed from the same place.
    #[test]
    fn undo_falls_back_to_the_newest_item_without_an_identity() {
        let old = (trashed_from("/d/a", 10), None);
        let new = (trashed_from("/d/a", 20), None);
        let oldest = (trashed_from("/d/a", 5), None);
        let other = (trashed_from("/d/b", 30), None);
        let candidates = [old, new.clone(), oldest, other];

        assert_eq!(
            super::trash_items_of_delete(&candidates, &[(PathBuf::from("/d/a"), None)]),
            [new.0]
        );
        assert!(
            super::trash_items_of_delete(&candidates, &[(PathBuf::from("/d/none"), None)])
                .is_empty()
        );
    }

    // Undo reads the identity of the stored copy of each trash item of any path the delete
    // reported, where the delete's rename put it, and leaves out the items of other paths.
    #[cfg(feature = "gvfs")]
    #[test]
    fn undo_reads_the_identity_of_each_stored_copy() -> std::io::Result<()> {
        use crate::trash::{TrashItem, TrashItemSize, item_from_trash_entry};
        let dir = tempfile::TempDir::new()?;
        let (ours, theirs) = (dir.path().join("1"), dir.path().join("2"));
        std::fs::write(&ours, "ours")?;
        std::fs::write(&theirs, "theirs")?;
        let size = TrashItemSize::Bytes(4);
        let items = [(&ours, "/d/a"), (&theirs, "/d/b")].map(|(stored, original)| {
            item_from_trash_entry(
                TrashItem::for_test(stored.clone(), PathBuf::from(original), size),
                size,
                crate::config::IconSizes::default(),
            )
        });
        let stored = crate::operation::identity(&ours);
        assert!(stored.is_some(), "the stored copy has no identity to match");

        let candidates = super::trash_candidates(
            &items,
            &[
                (PathBuf::from("/d/a"), stored),
                (PathBuf::from("/d/c"), None),
            ],
        );

        let found: Vec<_> = candidates
            .iter()
            .map(|(item, identity)| (item.original_path.clone(), *identity))
            .collect();
        assert_eq!(found, [(PathBuf::from("/d/a"), stored)]);
        Ok(())
    }

    // A delete that skipped items offers Undo for what it trashed once the dialog that lists the
    // skips has closed, however it closes: no toast shows while a dialog is open.
    #[tokio::test]
    async fn a_skipped_delete_offers_undo_once_its_dialog_closes() -> std::io::Result<()> {
        use cosmic::Application;
        let closers: [fn(&mut super::App); 3] = [
            |app| {
                let _ = app.update(super::Message::DialogCancel);
            },
            |app| {
                let _ = app.update(super::Message::DialogComplete);
            },
            |app| {
                let _ = app.on_escape();
            },
        ];
        for (closer, close) in closers.into_iter().enumerate() {
            let dir = tempfile::TempDir::new()?;
            let mut app = test_app(&dir);
            let id = 7;
            app.pending_operations
                .insert(id, (delete_of(&["/d/a", "/d/b"]), Controller::default()));
            let _ = app.update(super::Message::PendingError(
                id,
                OperationError {
                    kind: OperationErrorType::Skipped {
                        failures: vec![ItemFailure::new(
                            Path::new("/d/b"),
                            Path::new("/d/b"),
                            "busy".to_string(),
                        )],
                        selection: OperationSelection {
                            trashed: vec![(PathBuf::from("/d/a"), None)],
                            ..OperationSelection::default()
                        },
                    },
                },
            ));
            assert_eq!(undo_toasts(&app), 0, "an Undo toast under the dialog");

            close(&mut app);
            assert_eq!(
                undo_toasts(&app),
                1,
                "not one Undo toast after closer {closer} closed the dialog"
            );
        }
        Ok(())
    }

    /// Ends the delete `id` of `/d/a` and `/d/b` with `kind`, under `controller`.
    fn end_delete(app: &mut super::App, id: u64, controller: Controller, kind: OperationErrorType) {
        use cosmic::Application;
        app.pending_operations
            .insert(id, (delete_of(&["/d/a", "/d/b"]), controller));
        let _ = app.update(super::Message::PendingError(id, OperationError { kind }));
    }

    fn trashed_a() -> OperationSelection {
        OperationSelection {
            trashed: vec![(PathBuf::from("/d/a"), None)],
            ..OperationSelection::default()
        }
    }

    // A delete that the user cancelled, or that ended with skipped items and was cancelled after,
    // shows no dialog, and still offers Undo for what it trashed.
    #[tokio::test]
    async fn a_cancelled_delete_offers_undo_for_what_it_trashed() -> std::io::Result<()> {
        for kind in [
            OperationErrorType::Cancelled {
                selection: trashed_a(),
            },
            OperationErrorType::Skipped {
                failures: vec![ItemFailure::new(
                    Path::new("/d/b"),
                    Path::new("/d/b"),
                    "busy".to_string(),
                )],
                selection: trashed_a(),
            },
        ] {
            let dir = tempfile::TempDir::new()?;
            let mut app = test_app(&dir);
            let controller = Controller::default();
            controller.cancel();

            end_delete(&mut app, 7, controller, kind);

            assert_eq!(undo_toasts(&app), 1);
        }
        Ok(())
    }

    // A delete that completed offers Undo for what it trashed, and none for what the user deleted
    // for good instead.
    #[tokio::test]
    async fn a_completed_delete_offers_undo_only_for_what_it_trashed() -> std::io::Result<()> {
        use cosmic::Application;
        for (selection, offered) in [
            (trashed_a(), 1),
            (
                OperationSelection {
                    deleted: vec![PathBuf::from("/d/a"), PathBuf::from("/d/b")],
                    ..OperationSelection::default()
                },
                0,
            ),
        ] {
            let dir = tempfile::TempDir::new()?;
            let mut app = test_app(&dir);
            app.pending_operations
                .insert(7, (delete_of(&["/d/a", "/d/b"]), Controller::default()));

            let _ = app.update(super::Message::PendingResults(
                vec![(7, selection)],
                Vec::new(),
            ));

            assert_eq!(undo_toasts(&app), offered);
        }
        Ok(())
    }

    // A delete that trashed nothing offers no Undo, whether it was cancelled or skipped its items.
    #[tokio::test]
    async fn a_delete_that_trashed_nothing_offers_no_undo() -> std::io::Result<()> {
        for kind in [
            OperationErrorType::Cancelled {
                selection: OperationSelection::default(),
            },
            OperationErrorType::Skipped {
                failures: vec![ItemFailure::new(
                    Path::new("/d/b"),
                    Path::new("/d/b"),
                    "busy".to_string(),
                )],
                selection: OperationSelection::default(),
            },
        ] {
            let dir = tempfile::TempDir::new()?;
            let mut app = test_app(&dir);
            let controller = Controller::default();
            controller.cancel();

            end_delete(&mut app, 7, controller, kind);

            assert_eq!(undo_toasts(&app), 0);
        }
        Ok(())
    }

    // A skipped delete holds for its Undo exactly what it reported as trashed, identities
    // included, while its dialog is open.
    #[tokio::test]
    async fn a_skipped_delete_holds_undo_for_exactly_what_it_trashed() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let trashed = vec![(PathBuf::from("/d/a"), Some((1, 2)))];

        end_delete(
            &mut app,
            7,
            Controller::default(),
            OperationErrorType::Skipped {
                failures: vec![ItemFailure::new(
                    Path::new("/d/b"),
                    Path::new("/d/b"),
                    "busy".to_string(),
                )],
                selection: OperationSelection {
                    trashed: trashed.clone(),
                    ..OperationSelection::default()
                },
            },
        );

        assert!(matches!(
            app.held_toasts.as_slice(),
            [super::ToastRecord { toast: super::HeldToast::Undo(held), .. }] if *held == trashed
        ));
        Ok(())
    }

    // The toast of a completed delete counts what it reported as trashed, not every path it was
    // given.
    #[tokio::test]
    async fn a_completed_delete_counts_only_what_it_trashed() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.pending_operations
            .insert(7, (delete_of(&["/d/a", "/d/b"]), Controller::default()));

        let _ = app.update(super::Message::PendingResults(
            vec![(7, trashed_a())],
            Vec::new(),
        ));

        let counted = delete_of(&["/d/a"]).toast().expect("a delete has a toast");
        assert!(format!("{:?}", app.toasts).contains(&format!("{counted:?}")));
        Ok(())
    }

    /// Fails the delete `id` outright, under `controller`.
    #[cfg(feature = "notify")]
    fn fail_delete(app: &mut super::App, id: u64, controller: Controller) {
        use cosmic::Application;
        app.pending_operations
            .insert(id, (delete_of(&["/d/a"]), controller));
        let _ = app.update(super::Message::PendingError(
            id,
            OperationError {
                kind: OperationErrorType::Generic("busy".to_string()),
            },
        ));
    }

    // A failure while the window is closed is shown by a notification, which the exit waits for;
    // once it is sent the exit goes on.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn a_failure_with_the_window_closed_is_notified_before_the_app_exits()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);

        fail_delete(&mut app, 7, Controller::default());

        assert_eq!(app.failure_notices_pending, 1);
        assert!(!app.exit_ready(), "the app would exit before the notice");
        let task = app.update(super::Message::FailureNotified);
        assert_eq!(app.failure_notices_pending, 0);
        assert!(
            matches!(task_result(task).await, super::Message::PersistenceFlushed),
            "the exit did not start once the notice was sent"
        );
        Ok(())
    }

    // With the window open the dialog says it, the desktop shows it in a window of its own, and a
    // cancel the user made needs no notice.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn a_failure_is_notified_only_when_nobody_can_see_the_dialog() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut open = test_app(&dir);
        fail_delete(&mut open, 7, Controller::default());
        assert_eq!(open.failure_notices_pending, 0, "the window is open");

        let mut desktop = test_app(&dir);
        desktop.mode = super::Mode::Desktop;
        // How the desktop applet's core is left with no main window.
        desktop
            .core
            .set_main_window_id(Some(cosmic::iced::window::Id::NONE));
        fail_delete(&mut desktop, 7, Controller::default());
        assert_eq!(
            desktop.failure_notices_pending, 0,
            "the desktop shows the dialog"
        );

        let mut cancelled = test_app(&dir);
        cancelled.core.set_main_window_id(None);
        let controller = Controller::default();
        controller.cancel();
        fail_delete(&mut cancelled, 7, controller);
        assert_eq!(
            cancelled.failure_notices_pending, 0,
            "the user cancelled it"
        );
        Ok(())
    }

    /// Pushes the question `page` and returns the answer the operation that asked it has been
    /// given once every action of the push has run, if any.
    async fn answer_to_question<A: Send + 'static>(
        app: &mut super::App,
        page: super::DialogPage,
        mut rx: tokio::sync::mpsc::Receiver<A>,
    ) -> Option<A> {
        use cosmic::Application;
        run_to_end(app.update(super::Message::DialogPush(page, None))).await;
        rx.try_recv().ok()
    }

    // A question that an operation asks while the window is closed is answered with Cancel at once,
    // so the operation ends instead of waiting for an answer nobody can give, and the app can exit.
    #[tokio::test]
    async fn a_question_asked_with_the_window_closed_is_answered_with_cancel() -> std::io::Result<()>
    {
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let item = || {
            Box::new(
                crate::item::item_from_path(&file, crate::config::IconSizes::default()).unwrap(),
            )
        };

        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let replace = super::DialogPage::Replace {
            from: item(),
            to: item(),
            multiple: false,
            keep_both: false,
            apply_to_all: false,
            conflict_count: 1,
            tx,
        };
        assert!(matches!(
            answer_to_question(&mut app, replace, rx).await,
            Some(crate::operation::ReplaceResult::Cancel)
        ));
        assert!(app.dialog_pages.front().is_none(), "a dialog nobody sees");

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let item_error = super::DialogPage::ItemError {
            failure: ItemFailure::new(&file, &file, "busy".to_string()),
            apply_to_all: false,
            tx,
        };
        assert!(matches!(
            answer_to_question(&mut app, item_error, rx).await,
            Some(ErrorResolution::Cancel)
        ));
        assert!(app.dialog_pages.front().is_none(), "a dialog nobody sees");
        #[cfg(feature = "notify")]
        assert_eq!(app.failure_notices_pending, 2, "nothing says why it ended");
        Ok(())
    }

    // With the window open, or on the desktop, the question is shown and waits for its answer.
    #[tokio::test]
    async fn a_question_asked_where_it_can_be_seen_waits_for_its_answer() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        for desktop in [false, true] {
            let mut app = test_app(&dir);
            if desktop {
                app.mode = super::Mode::Desktop;
                app.core.set_main_window_id(None);
            }
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let item_error = super::DialogPage::ItemError {
                failure: ItemFailure::new(&file, &file, "busy".to_string()),
                apply_to_all: false,
                tx,
            };
            let answer = answer_to_question(&mut app, item_error, rx).await;
            assert!(answer.is_none(), "answered unasked, desktop: {desktop}");
            assert!(
                matches!(
                    app.dialog_pages.front(),
                    Some(super::DialogPage::ItemError { .. })
                ),
                "not shown, desktop: {desktop}"
            );
        }
        Ok(())
    }

    // A question still waiting when the window closes can no longer be seen, so it is answered with
    // Cancel whether it is shown or queued, one notification says why, and a dialog that asks
    // nothing stays.
    #[tokio::test]
    async fn a_question_waiting_when_the_window_closes_is_answered_with_cancel()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let item = || {
            Box::new(
                crate::item::item_from_path(&file, crate::config::IconSizes::default()).unwrap(),
            )
        };
        let mut app = test_app(&dir);
        let (tx, mut shown) = tokio::sync::mpsc::channel(1);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::Replace {
                from: item(),
                to: item(),
                multiple: false,
                keep_both: false,
                apply_to_all: false,
                conflict_count: 1,
                tx,
            },
            None,
        ));
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));
        let mut queued = open_item_error_dialog(&mut app);

        run_to_end(app.update(super::Message::WindowClose)).await;

        assert_eq!(
            shown.try_recv(),
            Ok(crate::operation::ReplaceResult::Cancel)
        );
        assert_eq!(queued.try_recv(), Ok(ErrorResolution::Cancel));
        assert!(
            matches!(
                app.dialog_pages.front(),
                Some(super::DialogPage::EmptyTrash)
            ),
            "a dialog that asks nothing was closed"
        );
        #[cfg(feature = "notify")]
        assert_eq!(
            app.failure_notices_pending, 1,
            "not one notice says why they ended"
        );
        Ok(())
    }

    // An operation paused when the window closes is resumed, so that it ends and the app exits,
    // and one the user cancelled stays cancelled.
    #[tokio::test]
    async fn an_operation_paused_when_the_window_closes_is_resumed() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let paused = Controller::default();
        paused.set_state(crate::operation::ControllerState::Paused);
        app.pending_operations
            .insert(3, (delete_of(&["/a"]), paused.clone()));
        let cancelled = Controller::default();
        cancelled.cancel();
        app.pending_operations
            .insert(4, (delete_of(&["/b"]), cancelled.clone()));

        run_to_end(app.update(super::Message::WindowClose)).await;

        assert_eq!(
            paused.state(),
            crate::operation::ControllerState::Running,
            "the paused operation was left paused"
        );
        assert_eq!(
            cancelled.state(),
            crate::operation::ControllerState::Cancelled,
            "the cancelled operation was restarted"
        );
        app.pending_operations.clear();
        Ok(())
    }

    // The failures whose dialogs were queued behind another when the window closed are notified,
    // once for the failed operations however many dialogs list them, and once for a missing
    // password, since nobody sees them.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn failure_dialogs_queued_when_the_window_closes_are_notified() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));
        skip_in_delete(&mut app, 1, "/kept", "/skipped");
        skip_in_delete(&mut app, 2, "/kept2", "/skipped2");
        app.pending_operations.insert(
            7,
            (
                Operation::Extract {
                    paths: Box::new([PathBuf::from("/a.zip")]),
                    to: PathBuf::from("/"),
                    password: None,
                },
                Controller::default(),
            ),
        );
        let _ = app.update(super::Message::PendingError(
            7,
            password_stop("/a.zip", &[]),
        ));
        assert_eq!(app.failure_notices_pending, 0, "the window is open");

        // Each notice is a task that reports back when it is sent, which the exit waits for.
        let mut sent = 0;
        let task = app.update(super::Message::WindowClose);
        if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
            use cosmic::iced::futures::StreamExt;
            while let Some(action) = stream.next().await {
                if matches!(
                    action,
                    cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                        super::Message::FailureNotified
                    ))
                ) {
                    sent += 1;
                }
            }
        }

        assert_eq!(
            app.failure_notices_pending, 2,
            "one notice for the failed operations and one for the password"
        );
        assert_eq!(
            sent, 2,
            "a notice that is never sent holds the exit for ever"
        );
        Ok(())
    }

    // An extract that needs a password while the window is closed says so in a notification, since
    // its dialog cannot be seen.
    #[cfg(feature = "notify")]
    #[tokio::test]
    async fn a_password_needed_with_the_window_closed_is_notified() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.core.set_main_window_id(None);
        app.pending_operations.insert(
            7,
            (
                Operation::Extract {
                    paths: Box::new([PathBuf::from("/a.zip")]),
                    to: PathBuf::from("/"),
                    password: None,
                },
                Controller::default(),
            ),
        );

        let _ = app.update(super::Message::PendingError(
            7,
            password_stop("/a.zip", &[]),
        ));

        assert_eq!(app.failure_notices_pending, 1);
        assert!(!app.exit_ready());
        Ok(())
    }

    fn complete_delete(app: &mut super::App, id: u64) {
        use cosmic::Application;
        app.pending_operations
            .insert(id, (delete_of(&["/d/a"]), Controller::default()));
        let _ = app.update(super::Message::PendingResults(
            vec![(id, trashed_a())],
            Vec::new(),
        ));
    }

    fn open_empty_trash_dialog(app: &mut super::App) {
        use cosmic::Application;
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));
    }

    // A toast for an operation that finished under a dialog is shown when the dialog closes.
    #[tokio::test]
    async fn a_toast_finished_under_a_dialog_is_shown_when_it_closes() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        open_empty_trash_dialog(&mut app);

        complete_delete(&mut app, 7);
        assert_eq!(undo_toasts(&app), 0, "a toast under the dialog");

        let _ = app.update(super::Message::DialogCancel);
        assert_eq!(undo_toasts(&app), 1);
        Ok(())
    }

    // The gallery hides toasts as a dialog does: a toast waits until it is closed.
    #[tokio::test]
    async fn a_toast_finished_under_the_gallery_is_shown_when_it_closes() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        app.tab_model
            .data_mut::<crate::tab::Tab>(entity)
            .unwrap()
            .gallery = true;

        complete_delete(&mut app, 7);
        assert_eq!(undo_toasts(&app), 0, "a toast under the gallery");

        let _ = app.on_escape();
        assert_eq!(undo_toasts(&app), 1);
        Ok(())
    }

    // A toast that a dialog hides within its time is taken out and shown in full once it closes.
    #[tokio::test]
    async fn a_shown_toast_that_a_dialog_hides_is_shown_again() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        complete_delete(&mut app, 7);
        assert_eq!(undo_toasts(&app), 1);

        open_empty_trash_dialog(&mut app);
        assert_eq!(undo_toasts(&app), 0, "the toast stays under the dialog");
        assert_eq!(app.held_toasts.len(), 1);

        let _ = app.update(super::Message::DialogCancel);
        assert_eq!(undo_toasts(&app), 1);
        assert!(app.held_toasts.is_empty());
        Ok(())
    }

    // A toast older than its time has run out: a dialog does not bring it back.
    #[tokio::test]
    async fn an_expired_toast_is_not_shown_again() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        complete_delete(&mut app, 7);
        let long_ago = std::time::Instant::now() - super::TOAST_TIME * 2;
        app.shown_toasts[0].0 = long_ago;

        open_empty_trash_dialog(&mut app);

        assert!(app.held_toasts.is_empty());
        assert!(app.shown_toasts.is_empty());
        Ok(())
    }

    // The timer of a toast pushed before the toasts were rebuilt does not close the toast shown
    // again, which the rebuilt toasts hand the same key. The paused clock ends the first timer.
    #[tokio::test(start_paused = true)]
    async fn a_stale_toast_timer_leaves_the_toast_shown_again() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.show_toast(super::HeldToast::Undo(vec![(PathBuf::from("/d/a"), None)]));
        let first_timer = app
            .toast_step(Instant::now())
            .pop()
            .expect("the toast is pushed");
        open_empty_trash_dialog(&mut app);
        let _ = app.update(super::Message::DialogCancel);
        assert_eq!(undo_toasts(&app), 1, "the toast is shown again");

        let timed_out = task_result(first_timer).await;
        let _ = app.update(timed_out);

        assert_eq!(undo_toasts(&app), 1, "the first timer closed the toast shown again");
        Ok(())
    }

    // An undone toast is not shown again under a dialog that opens soon after.
    #[tokio::test]
    async fn an_undone_toast_is_not_shown_again() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        complete_delete(&mut app, 7);
        let seq = app.shown_toasts[0].1.seq;

        let _ = app.update(super::Message::UndoTrash(
            app.toast_generation,
            seq,
            cosmic::widget::ToastId::default(),
            std::sync::Arc::from(vec![(PathBuf::from("/d/a"), None)]),
        ));
        open_empty_trash_dialog(&mut app);

        assert!(app.held_toasts.is_empty());
        assert!(app.shown_toasts.is_empty());
        Ok(())
    }

    // In desktop mode a dialog has its own window, so it hides no toast.
    #[tokio::test]
    async fn a_desktop_toast_is_not_held_by_a_dialog() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.mode = super::Mode::Desktop;
        open_empty_trash_dialog(&mut app);

        complete_delete(&mut app, 7);

        assert_eq!(undo_toasts(&app), 1);
        assert!(app.held_toasts.is_empty());
        Ok(())
    }

    // A toast and a dialog raised by one message: the toast waits for the dialog.
    #[tokio::test]
    async fn a_toast_and_a_dialog_raised_in_one_message_wait_for_the_dialog() -> std::io::Result<()>
    {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.pending_operations
            .insert(7, (delete_of(&["/d/a"]), Controller::default()));
        app.pending_operations
            .insert(8, (delete_of(&["/e/a", "/e/b"]), Controller::default()));

        let _ = app.update(super::Message::PendingResults(
            vec![(7, trashed_a())],
            vec![(
                8,
                OperationError {
                    kind: OperationErrorType::Skipped {
                        failures: vec![ItemFailure::new(
                            Path::new("/e/b"),
                            Path::new("/e/b"),
                            "busy".to_string(),
                        )],
                        selection: OperationSelection::default(),
                    },
                },
            )],
        ));
        assert_eq!(undo_toasts(&app), 0, "a toast under the dialog");

        let _ = app.update(super::Message::DialogCancel);
        assert_eq!(undo_toasts(&app), 1);
        Ok(())
    }

    fn rename_dialog(from: &str, name: &str) -> super::DialogPage {
        super::DialogPage::RenameItem {
            from: PathBuf::from(from),
            parent: PathBuf::from("/d"),
            name: name.to_string(),
            dir: false,
        }
    }

    // An update from a dialog that has closed leaves the dialog now in front unchanged.
    #[test]
    fn an_update_from_a_closed_dialog_leaves_the_front_dialog() {
        let mut pages = super::DialogPages::new();
        let _ = pages.push_back(super::DialogPage::FailedOperations(vec![1]));

        assert!(!pages.update_front(rename_dialog("/d/a", "b")));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::FailedOperations(ids)) if ids == &[1]
        ));
    }

    // An update from the front dialog replaces it.
    #[test]
    fn an_update_from_the_front_dialog_replaces_it() {
        let mut pages = super::DialogPages::new();
        let _ = pages.push_back(rename_dialog("/d/a", "a"));

        assert!(pages.update_front(rename_dialog("/d/a", "b")));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::RenameItem { name, .. }) if name == "b"
        ));
    }

    // Of several Rename dialogs queued by one Rename, only the front one's own update applies.
    #[test]
    fn an_update_for_another_rename_dialog_is_ignored() {
        let mut pages = super::DialogPages::new();
        let _ = pages.push_back(rename_dialog("/d/a", "a"));
        let _ = pages.push_back(rename_dialog("/d/b", "b"));

        assert!(!pages.update_front(rename_dialog("/d/b", "x")));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::RenameItem { name, .. }) if name == "a"
        ));
    }

    // An update that the front dialog does not take is not its answer either: the dialog stays.
    #[tokio::test]
    async fn a_rejected_update_and_complete_leaves_the_front_dialog() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::FailedOperations(vec![1]),
            None,
        ));

        let _ = app.update(super::Message::DialogUpdateComplete(rename_dialog(
            "/d/a", "b",
        )));

        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::FailedOperations(_))
        ));
        Ok(())
    }

    // A question of another operation answers on another channel: an update from a closed one
    // leaves the question in front as it was, and the front question's own update still applies.
    #[tokio::test]
    async fn an_update_from_another_operations_question_is_ignored() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let item = || {
            Box::new(
                crate::item::item_from_path(file.as_path(), crate::config::IconSizes::default())
                    .unwrap(),
            )
        };
        let replace = |apply_to_all, tx| super::DialogPage::Replace {
            from: item(),
            to: item(),
            multiple: true,
            keep_both: false,
            apply_to_all,
            conflict_count: 2,
            tx,
        };
        let (front, _front_answers) = tokio::sync::mpsc::channel(1);
        let (closed, _closed_answers) = tokio::sync::mpsc::channel(1);
        let mut pages = super::DialogPages::new();
        let _ = pages.push_back(replace(false, front.clone()));

        assert!(!pages.update_front(replace(true, closed)));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::Replace { apply_to_all: false, .. })
        ));
        assert!(pages.update_front(replace(true, front)));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::Replace { apply_to_all: true, .. })
        ));

        let item_error = |apply_to_all, tx| super::DialogPage::ItemError {
            failure: unreadable_item(),
            apply_to_all,
            tx,
        };
        let (front, _front_answers) = tokio::sync::mpsc::channel(1);
        let (closed, _closed_answers) = tokio::sync::mpsc::channel(1);
        let mut pages = super::DialogPages::new();
        let _ = pages.push_back(item_error(false, front.clone()));

        assert!(!pages.update_front(item_error(true, closed)));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::ItemError { apply_to_all: false, .. })
        ));
        assert!(pages.update_front(item_error(true, front)));
        assert!(matches!(
            pages.front(),
            Some(super::DialogPage::ItemError { apply_to_all: true, .. })
        ));
        Ok(())
    }

    // A toast taken back under a dialog was raised before the ones held under it, so it is
    // shown before them when the dialog closes.
    #[tokio::test]
    async fn a_toast_taken_back_comes_before_the_ones_held_after_it() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        complete_delete(&mut app, 7);
        app.pending_operations
            .insert(8, (delete_of(&["/d/a"]), Controller::default()));
        app.pending_operations
            .insert(9, (delete_of(&["/e/a", "/e/b"]), Controller::default()));

        let _ = app.update(super::Message::PendingResults(
            vec![(8, trashed_a())],
            vec![(
                9,
                OperationError {
                    kind: OperationErrorType::Skipped {
                        failures: vec![ItemFailure::new(
                            Path::new("/e/b"),
                            Path::new("/e/b"),
                            "busy".to_string(),
                        )],
                        selection: OperationSelection::default(),
                    },
                },
            )],
        ));

        let held: Vec<u64> = app.held_toasts.iter().map(|record| record.seq).collect();
        assert_eq!(held.len(), 2);
        assert!(held[0] < held[1], "held in the order raised: {held:?}");
        Ok(())
    }

    // The toast of a finished operation other than a delete waits under a dialog as an Undo does,
    // and an operation without a toast adds none.
    #[tokio::test]
    async fn an_operation_toast_finished_under_a_dialog_is_shown_when_it_closes()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let compress = Operation::Compress {
            paths: vec![PathBuf::from("/d/a")],
            to: PathBuf::from("/d/a.zip"),
            archive_type: super::ArchiveType::Zip,
            password: None,
        };
        let text = format!("{:?}", compress.toast().expect("a compress has a toast"));
        app.pending_operations
            .insert(7, (compress, Controller::default()));
        app.pending_operations.insert(
            8,
            (
                Operation::Copy {
                    paths: vec![PathBuf::from("/d/b")],
                    to: PathBuf::from("/e"),
                },
                Controller::default(),
            ),
        );
        open_empty_trash_dialog(&mut app);

        let _ = app.update(super::Message::PendingResults(
            vec![
                (7, OperationSelection::default()),
                (8, OperationSelection::default()),
            ],
            Vec::new(),
        ));
        assert!(
            !format!("{:?}", app.toasts).contains(&text),
            "a toast under the dialog"
        );

        let _ = app.update(super::Message::DialogCancel);
        assert!(format!("{:?}", app.toasts).contains(&text));
        assert_eq!(app.shown_toasts.len(), 1, "a copy has no toast");
        Ok(())
    }

    // An Undo used on a toast that a dialog has just taken back drops it from the held toasts too:
    // it is not shown again when the dialog closes.
    #[tokio::test]
    async fn an_undo_of_a_toast_taken_back_is_not_shown_again() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        complete_delete(&mut app, 7);
        let (generation, seq) = (app.toast_generation, app.shown_toasts[0].1.seq);
        open_empty_trash_dialog(&mut app);

        let _ = app.update(super::Message::UndoTrash(
            generation,
            seq,
            cosmic::widget::ToastId::default(),
            std::sync::Arc::from(vec![(PathBuf::from("/d/a"), None)]),
        ));
        let _ = app.update(super::Message::DialogCancel);

        assert_eq!(undo_toasts(&app), 0);
        Ok(())
    }

    // An answer that a dialog sends after it has closed (a second Enter in the same batch of
    // events) does not answer the dialog behind it.
    #[tokio::test]
    async fn an_answer_from_a_closed_dialog_leaves_the_dialog_behind() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        open_empty_trash_dialog(&mut app);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::PermanentlyDelete {
                paths: vec![PathBuf::from("/d/a")].into(),
            },
            None,
        ));
        let closing = app.dialog_pages.front_serial().unwrap();
        let answer = |serial, message| super::Message::ForDialog(serial, Box::new(message));

        let _ = app.update(answer(closing, super::Message::DialogCancel));
        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::PermanentlyDelete { .. })
        ));
        let _ = app.update(answer(closing, super::Message::DialogCancel));
        let _ = app.update(answer(closing, super::Message::DialogComplete));

        assert!(
            matches!(
                app.dialog_pages.front(),
                Some(super::DialogPage::PermanentlyDelete { .. })
            ),
            "a stale answer closed the dialog behind"
        );
        let front = app.dialog_pages.front_serial().unwrap();
        let _ = app.update(answer(front, super::Message::DialogCancel));
        assert!(app.dialog_pages.front().is_none());
        Ok(())
    }

    // A question is answered only by its own dialog: a stale answer neither sends on its channel
    // nor closes it.
    #[tokio::test]
    async fn a_stale_answer_does_not_answer_the_question_behind() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a")?;
        let mut app = test_app(&dir);
        open_empty_trash_dialog(&mut app);
        let closing = app.dialog_pages.front_serial().unwrap();
        let item = || {
            Box::new(
                crate::item::item_from_path(file.as_path(), crate::config::IconSizes::default())
                    .unwrap(),
            )
        };
        let (tx, mut answers) = tokio::sync::mpsc::channel(1);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::Replace {
                from: item(),
                to: item(),
                multiple: false,
                keep_both: false,
                apply_to_all: false,
                conflict_count: 1,
                tx,
            },
            None,
        ));
        let answer = |serial, message| super::Message::ForDialog(serial, Box::new(message));
        let _ = app.update(answer(closing, super::Message::DialogCancel));

        run_to_end(app.update(answer(
            closing,
            super::Message::ReplaceResult(crate::operation::ReplaceResult::Cancel),
        )))
        .await;
        assert!(answers.try_recv().is_err(), "a stale answer was sent");
        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::Replace { .. })
        ));

        let front = app.dialog_pages.front_serial().unwrap();
        run_to_end(app.update(answer(
            front,
            super::Message::ReplaceResult(crate::operation::ReplaceResult::Cancel),
        )))
        .await;
        assert!(
            matches!(answers.try_recv(), Ok(crate::operation::ReplaceResult::Cancel)),
            "its own answer was not sent"
        );
        assert!(
            app.dialog_pages.front().is_none(),
            "its own answer did not close it"
        );
        Ok(())
    }

    // An update keeps the dialog's serial number, so what its view sends after the update in the
    // same batch of events (a typed name, then Enter) still reaches that dialog.
    #[tokio::test]
    async fn a_dialog_still_takes_its_answer_after_its_own_update() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let new_item = |name: &str| super::DialogPage::NewItem {
            parent: dir.path().to_path_buf(),
            name: name.to_string(),
            dir: false,
        };
        let _ = app.update(super::Message::DialogPush(new_item(""), None));
        let serial = app.dialog_pages.front_serial().unwrap();
        let answer = |message| super::Message::ForDialog(serial, Box::new(message));

        let _ = app.update(answer(super::Message::DialogUpdate(new_item("a"))));
        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::NewItem { name, .. }) if name == "a"
        ));
        let _ = app.update(answer(super::Message::DialogCancel));

        assert!(
            app.dialog_pages.front().is_none(),
            "an answer after the dialog's own update was ignored"
        );
        Ok(())
    }

    /// How many toasts offer Undo: the toast list shows its toasts only through `Debug`.
    fn undo_toasts(app: &super::App) -> usize {
        format!("{:?}", app.toasts)
            .matches(&format!("{:?}", fl!("undo")))
            .count()
    }

    /// Ends the delete `id` of `kept` and `skipped` with `skipped` skipped, which opens its
    /// failed-operations dialog.
    fn skip_in_delete(app: &mut super::App, id: u64, kept: &str, skipped: &str) {
        use cosmic::Application;
        app.pending_operations
            .insert(id, (delete_of(&[kept, skipped]), Controller::default()));
        let _ = app.update(super::Message::PendingError(
            id,
            OperationError {
                kind: OperationErrorType::Skipped {
                    failures: vec![ItemFailure::new(
                        Path::new(skipped),
                        Path::new(skipped),
                        "busy".to_string(),
                    )],
                    selection: OperationSelection {
                        trashed: vec![(PathBuf::from(kept), None)],
                        ..OperationSelection::default()
                    },
                },
            },
        ));
    }

    // The Undo of a skipped delete waits while another dialog is queued behind the one that lists
    // the skips, since a toast shown under a dialog expires there, and is offered once, when the
    // last dialog closes, whichever answer closes it.
    #[tokio::test]
    async fn a_skipped_delete_offers_undo_once_no_dialog_is_left() -> std::io::Result<()> {
        use cosmic::Application;
        type Step = fn(&mut super::App, &Path);
        let cases: [(&str, Step, Step, usize); 7] = [
            (
                "a second skipped delete",
                |app, _| skip_in_delete(app, 8, "/e/a", "/e/b"),
                |app, _| {
                    let _ = app.update(super::Message::DialogCancel);
                },
                2,
            ),
            (
                "the empty trash dialog, escaped",
                |app, _| {
                    let _ = app.update(super::Message::DialogPush(
                        super::DialogPage::EmptyTrash,
                        None,
                    ));
                },
                |app, _| {
                    let _ = app.on_escape();
                },
                1,
            ),
            (
                "the empty trash dialog, cancelled",
                |app, _| {
                    let _ = app.update(super::Message::DialogPush(
                        super::DialogPage::EmptyTrash,
                        None,
                    ));
                },
                |app, _| {
                    let _ = app.update(super::Message::DialogCancel);
                },
                1,
            ),
            (
                "the empty trash dialog, confirmed",
                |app, _| {
                    let _ = app.update(super::Message::DialogPush(
                        super::DialogPage::EmptyTrash,
                        None,
                    ));
                },
                |app, _| {
                    let _ = app.update(super::Message::DialogComplete);
                },
                1,
            ),
            (
                "an open-with dialog left for the app store",
                |app, file| {
                    let _ = app.update(super::Message::DialogPush(
                        super::DialogPage::OpenWith {
                            path: file.to_path_buf(),
                            mime: mime_guess::mime::TEXT_PLAIN,
                            selected: 0,
                            store_opt: Some(std::sync::Arc::new(
                                crate::mime_app::MimeApp::without_command("store"),
                            )),
                            search_app_name: String::new(),
                        },
                        None,
                    ));
                },
                |app, _| {
                    let _ = app.update(super::Message::OpenWithBrowse);
                },
                1,
            ),
            (
                "an item error",
                |app, _| {
                    let _ = open_item_error_dialog(app);
                },
                |app, _| {
                    let _ = app.update(super::Message::ItemErrorResult(ErrorResolution::Skip(
                        false,
                    )));
                },
                1,
            ),
            (
                "a replace question",
                |app, file| {
                    let item = || {
                        Box::new(
                            crate::item::item_from_path(file, crate::config::IconSizes::default())
                                .unwrap(),
                        )
                    };
                    let (tx, _) = tokio::sync::mpsc::channel(1);
                    let _ = app.update(super::Message::DialogPush(
                        super::DialogPage::Replace {
                            from: item(),
                            to: item(),
                            multiple: false,
                            keep_both: false,
                            apply_to_all: false,
                            conflict_count: 1,
                            tx,
                        },
                        None,
                    ));
                },
                |app, _| {
                    let _ = app.update(super::Message::ReplaceResult(
                        crate::operation::ReplaceResult::Cancel,
                    ));
                },
                1,
            ),
        ];
        for (behind, queue, answer, offered) in cases {
            let dir = tempfile::TempDir::new()?;
            let file = dir.path().join("a.txt");
            std::fs::write(&file, b"a")?;
            let mut app = test_app(&dir);
            skip_in_delete(&mut app, 7, "/d/a", "/d/b");
            queue(&mut app, &file);

            let _ = app.update(super::Message::DialogCancel);
            assert_eq!(undo_toasts(&app), 0, "an Undo toast under {behind}");

            answer(&mut app, &file);
            assert_eq!(undo_toasts(&app), offered, "after {behind} closed");

            let _ = app.update(super::Message::DialogPush(
                super::DialogPage::EmptyTrash,
                None,
            ));
            let _ = app.update(super::Message::DialogCancel);
            assert_eq!(
                undo_toasts(&app),
                offered,
                "an Undo offered again after {behind}"
            );
        }
        Ok(())
    }

    fn unreadable_item() -> ItemFailure {
        ItemFailure::new(
            Path::new("/source/unreadable.txt"),
            Path::new("/destination/unreadable.txt"),
            "Permission denied (os error 13)".to_string(),
        )
    }

    /// Opens an item error dialog in `app`, returning the end the operation awaits its answer on.
    fn open_item_error_dialog(
        app: &mut super::App,
    ) -> tokio::sync::mpsc::Receiver<ErrorResolution> {
        use cosmic::Application;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::ItemError {
                failure: unreadable_item(),
                apply_to_all: false,
                tx,
            },
            None,
        ));
        rx
    }

    /// Runs every action of `task` to its end.
    async fn run_to_end(task: super::Task<super::Message>) {
        use cosmic::iced::futures::StreamExt;
        if let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) {
            while stream.next().await.is_some() {}
        }
    }

    /// A copy or move failure that skipped each `(from, to)` item.
    fn skipped(items: &[(&str, &str)]) -> OperationError {
        OperationError {
            kind: OperationErrorType::Skipped {
                failures: items
                    .iter()
                    .map(|(from, to)| {
                        ItemFailure::new(
                            Path::new(from),
                            Path::new(to),
                            "Permission denied (os error 13)".to_string(),
                        )
                    })
                    .collect(),
                selection: OperationSelection::default(),
            },
        }
    }

    fn failed_moving(moved: &[&str]) -> OperationError {
        let selection = crate::operation::OperationSelection {
            moved: moved.iter().map(PathBuf::from).collect(),
            ..Default::default()
        };
        OperationError {
            kind: OperationErrorType::Failed {
                message: "failed to sync".to_string(),
                selection,
            },
        }
    }

    // A move that failed after renaming some sources whole points the favorites of those sources
    // at their new place, and a retry runs only the sources it did not move.
    #[tokio::test]
    async fn a_move_that_failed_after_renaming_follows_the_favorites_and_retries_the_rest()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/photos")),
            crate::config::Favorite::Path(PathBuf::from("/src/notes")),
        ];
        let id = 7;
        let moving = Operation::Move {
            paths: ["/src/photos", "/src/notes"].map(PathBuf::from).into(),
            to: PathBuf::from("/dst"),
            cross_device_copy: false,
        };
        app.pending_operations
            .insert(id, (moving.clone(), Controller::default()));

        let _ = app.update(super::Message::PendingError(
            id,
            failed_moving(&["/src/photos"]),
        ));

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/dst/photos")),
                crate::config::Favorite::Path(PathBuf::from("/src/notes")),
            ]
        );
        let failed = BTreeMap::from([(id, (moving, (), failed_moving(&["/src/photos"])))]);
        let retried = super::retry_failed(&failed, &[id]);
        assert_eq!(retried.len(), 1);
        let Operation::Move { paths, .. } = &retried[0] else {
            panic!("expected a move");
        };
        assert_eq!(paths.as_ref(), [PathBuf::from("/src/notes")]);
        Ok(())
    }

    // A move that failed after renaming some sources whole is listed in the failed-operations
    // dialog with its error, as any operation that failed is.
    #[tokio::test]
    async fn a_move_that_failed_after_renaming_is_listed_with_its_error() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let id = 7;
        app.pending_operations.insert(
            id,
            (
                Operation::Move {
                    paths: ["/src/photos", "/src/notes"].map(PathBuf::from).into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: false,
                },
                Controller::default(),
            ),
        );

        let _ = app.update(super::Message::PendingError(
            id,
            failed_moving(&["/src/photos"]),
        ));

        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::FailedOperations(ids)) if ids == &[id]
        ));
        assert!(
            failed_operation_text(&app.failed_operations, id)
                .is_some_and(|text| text.ends_with("\nfailed to sync")),
            "{:?}",
            failed_operation_text(&app.failed_operations, id)
        );
        Ok(())
    }

    /// `skipped(items)` from a move that removed the sources `moved`.
    fn skipped_moving(items: &[(&str, &str)], moved: &[&str]) -> OperationError {
        let mut err = skipped(items);
        if let OperationErrorType::Skipped { selection, .. } = &mut err.kind {
            selection.moved = moved.iter().map(PathBuf::from).collect();
        }
        err
    }

    fn copy(paths: &[&str], to: &str) -> Operation {
        Operation::Copy {
            paths: paths.iter().map(PathBuf::from).collect(),
            to: PathBuf::from(to),
        }
    }

    // An operation that failed outright runs again as it was; one that skipped items runs those
    // items again; one that was cancelled or needs a password, or has left the history, adds none.
    #[test]
    fn retry_failed_runs_each_failure_the_way_it_can_be_run_again() {
        let generic = |text: &str| OperationError {
            kind: OperationErrorType::Generic(text.to_string()),
        };
        let delete = Operation::Delete {
            paths: vec![PathBuf::from("/home/a")],
        };
        let failed = BTreeMap::from([
            (1, (delete.clone(), (), generic("Permission denied"))),
            (
                2,
                (
                    copy(&["/src/a.txt", "/src/b.txt"], "/dst"),
                    (),
                    skipped(&[("/src/b.txt", "/dst/b.txt")]),
                ),
            ),
            (3, (delete.clone(), (), password_stop("/a.zip", &[]))),
            (
                4,
                (
                    delete.clone(),
                    (),
                    OperationError {
                        kind: OperationErrorType::Cancelled {
                            selection: OperationSelection::default(),
                        },
                    },
                ),
            ),
        ]);

        assert_eq!(super::retry_failed(&failed, &[1]), [delete]);
        assert_eq!(
            super::retry_failed(&failed, &[2]),
            [copy(&["/src/b.txt"], "/dst")]
        );
        assert!(super::retry_failed(&failed, &[3, 4, 5]).is_empty());
    }

    // Every operation names itself in plain words, with what it was doing to which items. All
    // are given the same items, so two that share a message read alike; a new file reads as a
    // new folder does, so only the folder is listed.
    #[test]
    fn a_failed_operation_is_named_in_plain_words() {
        let item = crate::trash::TrashItem::for_test(
            PathBuf::from("/trash/files/doc"),
            PathBuf::from("/home/doc"),
            crate::trash::TrashItemSize::Entries(0),
        );
        let path = || PathBuf::from("/home/docs/report.txt");
        let to = || PathBuf::from("/dst");
        let operations = [
            Operation::Copy {
                paths: vec![path()],
                to: to(),
            },
            Operation::Compress {
                paths: vec![path()],
                to: to(),
                archive_type: super::ArchiveType::Zip,
                password: None,
            },
            Operation::Delete {
                paths: vec![path()],
            },
            Operation::DeleteTrash {
                items: vec![item.clone()],
            },
            Operation::EmptyTrash,
            Operation::Extract {
                paths: Box::new([path()]),
                to: to(),
                password: None,
            },
            Operation::Move {
                paths: vec![path()],
                to: to(),
                cross_device_copy: false,
            },
            Operation::NewFolder { path: path() },
            Operation::PermanentlyDelete {
                paths: vec![path()].into(),
            },
            Operation::RemoveFromRecents {
                paths: vec![path()].into(),
            },
            Operation::Rename {
                from: path(),
                to: PathBuf::from("/home/docs/other.txt"),
            },
            Operation::Restore { items: vec![item] },
            Operation::SetExecutableAndLaunch { path: path() },
            Operation::SetPermissions {
                path: path(),
                mode: 0o644,
            },
        ];

        let mut texts = Vec::new();
        for operation in &operations {
            let text = operation.failed_text();
            assert!(!text.is_empty() && !text.contains('{') && !text.contains("Operation"));
            texts.push(text);
        }
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), operations.len(), "two operations read alike");
        let copy_text = operations[0].failed_text();
        assert!(
            copy_text.contains("docs") && copy_text.contains("dst"),
            "a copy names the folder it copied from and the one it copied to: {copy_text}"
        );
    }

    // A delete's history entry keeps only what went to the Trash, and a delete whose items were
    // all deleted for good is a permanent delete.
    #[test]
    fn a_delete_finishes_as_what_it_did() {
        let (a, b) = (PathBuf::from("/home/a"), PathBuf::from("/home/b"));
        let delete = |paths: &[&PathBuf]| Operation::Delete {
            paths: paths.iter().map(|path| (*path).clone()).collect(),
        };

        assert_eq!(
            super::without_permanent_deletes(delete(&[&a, &b]), &[b.clone()]),
            delete(&[&a])
        );
        assert_eq!(
            super::without_permanent_deletes(delete(&[&a, &b]), &[]),
            delete(&[&a, &b])
        );
        assert_eq!(
            super::without_permanent_deletes(delete(&[&a]), &[a.clone()]),
            Operation::PermanentlyDelete {
                paths: vec![a.clone()].into()
            }
        );
    }

    // A finished delete keeps in its history entry only what went to the Trash; what the user
    // deleted for good there is left out.
    #[tokio::test]
    async fn a_finished_delete_records_only_what_went_to_the_trash() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let (trashed, deleted) = (PathBuf::from("/home/a"), PathBuf::from("/home/b"));
        let id = 7;
        app.pending_operations.insert(
            id,
            (
                Operation::Delete {
                    paths: vec![trashed.clone(), deleted.clone()],
                },
                Controller::default(),
            ),
        );

        let _ = app.update(super::Message::PendingComplete(
            id,
            OperationSelection {
                deleted: vec![deleted],
                ..OperationSelection::default()
            },
        ));

        assert_eq!(
            app.complete_operations.get(&id),
            Some(&Operation::Delete {
                paths: vec![trashed]
            })
        );
        Ok(())
    }

    // Only a delete to the Trash offers to delete the item for good.
    #[test]
    fn only_a_delete_to_the_trash_offers_delete_permanently() {
        let item = crate::trash::TrashItem::for_test(
            PathBuf::from("/trash/files/doc"),
            PathBuf::from("/home/doc"),
            crate::trash::TrashItemSize::Entries(0),
        );
        let offered = |action: ItemAction| action.offers_delete_permanently();

        assert!(offered(ItemAction::Delete));
        assert!(!offered(ItemAction::CopyMove));
        assert!(!offered(ItemAction::PermanentlyDelete));
        assert!(!offered(ItemAction::DeleteFromTrash(item.clone())));
        assert!(!offered(ItemAction::Restore(item)));
    }

    // The dialog names what the operation was doing to the item.
    #[test]
    fn the_item_error_dialog_title_names_the_action() {
        let item = crate::trash::TrashItem::for_test(
            PathBuf::from("/trash/files/doc"),
            PathBuf::from("/home/doc"),
            crate::trash::TrashItemSize::Entries(0),
        );
        let cases = [
            (ItemAction::CopyMove, fl!("item-error-title", filename = "doc")),
            (
                ItemAction::Delete,
                fl!("item-error-delete-title", filename = "doc"),
            ),
            (
                ItemAction::PermanentlyDelete,
                fl!("item-error-permanently-delete-title", filename = "doc"),
            ),
            (
                ItemAction::DeleteFromTrash(item.clone()),
                fl!("item-error-delete-from-trash-title", filename = "doc"),
            ),
            (
                ItemAction::Restore(item),
                fl!("item-error-restore-title", filename = "doc"),
            ),
            (
                ItemAction::Extract,
                fl!("item-error-extract-title", filename = "doc"),
            ),
            (
                ItemAction::Compress,
                fl!("item-error-compress-title", filename = "doc"),
            ),
        ];

        for (action, expected) in &cases {
            assert_eq!(&super::item_error_title(action, "doc"), expected);
        }
        let mut titles: Vec<_> = cases.iter().map(|(_, title)| title.clone()).collect();
        titles.sort();
        titles.dedup();
        assert_eq!(titles.len(), cases.len(), "two actions share a title");
    }

    // Retry skipped copies each skipped item again into the folder it was to land in, one copy
    // per destination folder, in the order the items failed.
    #[test]
    fn retry_skipped_requeues_one_operation_per_destination() {
        let failed = BTreeMap::from([(
            7,
            (
                copy(&["/src/photos", "/src/notes.txt"], "/dst"),
                (),
                skipped(&[
                    ("/src/photos/a.jpg", "/dst/photos/a.jpg"),
                    ("/src/notes.txt", "/dst/notes.txt"),
                    ("/src/photos/raw/c.raw", "/dst/photos/raw/c.raw"),
                    ("/src/photos/b.jpg", "/dst/photos/b.jpg"),
                ]),
            ),
        )]);

        assert_eq!(
            retry_failed(&failed, &[7]),
            [
                copy(&["/src/photos/a.jpg", "/src/photos/b.jpg"], "/dst/photos"),
                copy(&["/src/notes.txt"], "/dst"),
                copy(&["/src/photos/raw/c.raw"], "/dst/photos/raw"),
            ]
        );
    }

    // A move that removes its sources, even when it copies them onto another device, is retried
    // as one move of each source it was given that still holds a skipped item; a source whose
    // name merely starts like one is not.
    #[test]
    fn retry_skipped_of_a_move_moves_each_source_holding_a_skipped_item() {
        let failed = BTreeMap::from([(
            7,
            (
                Operation::Move {
                    paths: ["/src/a", "/src/ab", "/src/c"].map(PathBuf::from).into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: false,
                },
                (),
                skipped(&[("/src/c", "/dst/c"), ("/src/ab/x/y.txt", "/dst/ab/x/y.txt")]),
            ),
        )]);

        assert_eq!(
            retry_failed(&failed, &[7]),
            [Operation::Move {
                paths: ["/src/ab", "/src/c"].map(PathBuf::from).into(),
                to: PathBuf::from("/dst"),
                cross_device_copy: false,
            }]
        );
    }

    // A drag-and-drop move may have copied onto another device and kept every source, so Retry
    // skipped moves only the skipped items, each into the folder it was to land in.
    #[test]
    fn retry_skipped_of_a_cross_device_move_moves_only_the_skipped_items() {
        let failed = BTreeMap::from([(
            7,
            (
                Operation::Move {
                    paths: ["/src/a", "/src/c"].map(PathBuf::from).into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: true,
                },
                (),
                skipped(&[("/src/c", "/dst/c"), ("/src/a/x/y.txt", "/dst/a/x/y.txt")]),
            ),
        )]);

        assert_eq!(
            retry_failed(&failed, &[7]),
            [
                Operation::Move {
                    paths: vec![PathBuf::from("/src/c")],
                    to: PathBuf::from("/dst"),
                    cross_device_copy: true,
                },
                Operation::Move {
                    paths: vec![PathBuf::from("/src/a/x/y.txt")],
                    to: PathBuf::from("/dst/a/x"),
                    cross_device_copy: true,
                },
            ]
        );
    }

    // A drag-and-drop move's failed source removals reached their destination on its own device,
    // so Retry skipped moves each source holding one again whole, as it does for a keyboard move,
    // which removes it and the folders kept for it; the other skipped items go by the folder each
    // was to land in.
    #[test]
    fn retry_skipped_of_a_drag_retries_the_sources_it_failed_to_remove() {
        let drag = || Operation::Move {
            paths: ["/src/a", "/src/c"].map(PathBuf::from).into(),
            to: PathBuf::from("/dst"),
            cross_device_copy: true,
        };
        let with_removal = |mut err: OperationError| {
            let OperationErrorType::Skipped { failures, .. } = &mut err.kind else {
                unreachable!("skipped builds a Skipped error");
            };
            failures[0].removal = true;
            err
        };
        let failed = BTreeMap::from([
            (
                7,
                (
                    drag(),
                    (),
                    with_removal(skipped(&[("/src/a/x", "/dst/a/x"), ("/src/c", "/dst/c")])),
                ),
            ),
            (
                8,
                (
                    drag(),
                    (),
                    with_removal(skipped(&[("/src/a/x", "/dst/a/x")])),
                ),
            ),
        ]);

        assert_eq!(
            retry_failed(&failed, &[7]),
            [
                Operation::Move {
                    paths: vec![PathBuf::from("/src/c")],
                    to: PathBuf::from("/dst"),
                    cross_device_copy: true,
                },
                Operation::Move {
                    paths: vec![PathBuf::from("/src/a")],
                    to: PathBuf::from("/dst"),
                    cross_device_copy: true,
                }
            ]
        );
        assert_eq!(
            retry_failed(&failed, &[8]),
            [Operation::Move {
                paths: vec![PathBuf::from("/src/a")],
                to: PathBuf::from("/dst"),
                cross_device_copy: true,
            }]
        );
    }

    // The failed-operations dialog says items were skipped only when every operation it lists
    // skipped items rather than failing outright.
    #[test]
    fn only_operations_that_skipped_items_are_titled_as_skips() {
        let failed = BTreeMap::from([
            (
                6,
                (
                    copy(&["/src/a.txt"], "/dst"),
                    (),
                    OperationError::from_msg("No space left on device"),
                ),
            ),
            (
                7,
                (
                    copy(&["/src/b.txt"], "/dst"),
                    (),
                    skipped(&[("/src/b.txt", "/dst/b.txt")]),
                ),
            ),
        ]);

        let skipped_title = failed_operations_title(&failed, &[7]);
        assert_eq!(skipped_title, crate::fl!("items-skipped-title"));
        assert_ne!(failed_operations_title(&failed, &[6, 7]), skipped_title);
        assert_ne!(failed_operations_title(&failed, &[6]), skipped_title);
    }

    // The failed-operations title counts the operations it lists that are still in the history.
    #[test]
    fn the_failed_operations_title_counts_the_operations_it_lists() {
        let failure = |path: &str| {
            (
                copy(&[path], "/dst"),
                (),
                OperationError::from_msg("No space left on device"),
            )
        };
        let failed = BTreeMap::from([(6, failure("/src/a.txt")), (7, failure("/src/b.txt"))]);

        assert_eq!(
            failed_operations_title(&failed, &[6, 5]),
            failed_operations_title(&failed, &[7])
        );
        assert_ne!(
            failed_operations_title(&failed, &[6]),
            failed_operations_title(&failed, &[6, 7])
        );
    }

    // A move that skipped items points the favorites of each source it removed at its new place,
    // and leaves the others where they are: one still holding a skipped item, and one kept for a
    // file the user chose not to replace, which holds no skipped item. It lists the skips.
    #[tokio::test]
    async fn a_move_that_skipped_items_follows_only_the_favorites_that_left() -> std::io::Result<()>
    {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/left/inner")),
            crate::config::Favorite::Path(PathBuf::from("/src/kept")),
            crate::config::Favorite::Path(PathBuf::from("/src/replace-kept")),
        ];
        let id = 7;
        app.pending_operations.insert(
            id,
            (
                Operation::Move {
                    paths: ["/src/left", "/src/kept", "/src/replace-kept"]
                        .map(PathBuf::from)
                        .into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: false,
                },
                Controller::default(),
            ),
        );

        let _ = app.update(super::Message::PendingError(
            id,
            skipped_moving(&[("/src/kept/x.txt", "/dst/kept/x.txt")], &["/src/left"]),
        ));

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/dst/left/inner")),
                crate::config::Favorite::Path(PathBuf::from("/src/kept")),
                crate::config::Favorite::Path(PathBuf::from("/src/replace-kept")),
            ]
        );
        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::FailedOperations(ids)) if ids == &[id]
        ));
        assert!(matches!(
            app.failed_operations.get(&id),
            Some((_, _, err)) if matches!(err.kind, OperationErrorType::Skipped { .. })
        ));
        Ok(())
    }

    // A favorite of a file or folder that is itself moved or renamed is saved at the new path
    // exactly, with no trailing separator, as one of something inside it is.
    #[tokio::test]
    async fn a_favorite_of_a_moved_item_has_no_trailing_separator() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/notes.txt")),
            crate::config::Favorite::Named {
                path: PathBuf::from("/src/album"),
                name: "Album".to_string(),
            },
            crate::config::Favorite::Path(PathBuf::from("/src/album/2024")),
        ];

        app.update_favorites(&[
            ("/src/notes.txt", "/dst/notes.txt"),
            ("/src/album", "/dst/album"),
        ]);

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/dst/notes.txt")),
                crate::config::Favorite::Named {
                    path: PathBuf::from("/dst/album"),
                    name: "Album".to_string(),
                },
                crate::config::Favorite::Path(PathBuf::from("/dst/album/2024")),
            ]
        );
        for favorite in &app.config.favorites {
            let path = match favorite {
                crate::config::Favorite::Path(path)
                | crate::config::Favorite::Named { path, .. } => path,
                _ => continue,
            };
            assert!(
                !path.as_os_str().to_string_lossy().ends_with('/'),
                "{path:?}"
            );
        }
        Ok(())
    }

    // A drag-and-drop move that skipped items points the favorites of each source it removed at
    // its new place, and leaves those of the sources it kept, including any it copied onto
    // another drive, where they are.
    #[tokio::test]
    async fn a_drag_that_skipped_items_follows_only_the_favorites_it_removed() -> std::io::Result<()>
    {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/photos")),
            crate::config::Favorite::Path(PathBuf::from("/src/notes.txt")),
            crate::config::Favorite::Path(PathBuf::from("/src/album/2024")),
        ];
        let id = 7;
        app.pending_operations.insert(
            id,
            (
                Operation::Move {
                    paths: ["/src/photos", "/src/notes.txt", "/src/album"]
                        .map(PathBuf::from)
                        .into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: true,
                },
                Controller::default(),
            ),
        );

        let _ = app.update(super::Message::PendingError(
            id,
            skipped_moving(&[("/src/photos/2023", "/dst/photos/2023")], &["/src/album"]),
        ));

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/src/photos")),
                crate::config::Favorite::Path(PathBuf::from("/src/notes.txt")),
                crate::config::Favorite::Path(PathBuf::from("/dst/album/2024")),
            ]
        );
        Ok(())
    }

    // A move that ends as a success points the favorites of each source it removed at its new
    // place, and leaves those of a source it kept where they are.
    #[tokio::test]
    async fn a_move_follows_only_the_favorites_of_the_sources_it_removed() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/moved/inner")),
            crate::config::Favorite::Path(PathBuf::from("/src/kept")),
        ];
        let id = 7;
        app.pending_operations.insert(
            id,
            (
                Operation::Move {
                    paths: ["/src/moved", "/src/kept"].map(PathBuf::from).into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: true,
                },
                Controller::default(),
            ),
        );

        let _ = app.update(super::Message::PendingComplete(
            id,
            OperationSelection {
                moved: vec![PathBuf::from("/src/moved")],
                ..OperationSelection::default()
            },
        ));

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/dst/moved/inner")),
                crate::config::Favorite::Path(PathBuf::from("/src/kept")),
            ]
        );
        Ok(())
    }

    // A move, finished or cancelled, points the favorite of an item that Keep both put under
    // another name at that name, also inside a folder it moved, whose other favorites follow the
    // folder.
    #[tokio::test]
    async fn a_move_follows_the_favorite_of_an_item_kept_both_to_its_new_name()
    -> std::io::Result<()> {
        use cosmic::Application;
        for cancelled in [false, true] {
            let dir = tempfile::TempDir::new()?;
            let mut app = test_app(&dir);
            app.config.favorites = vec![
                crate::config::Favorite::Path(PathBuf::from("/src/d/a.txt")),
                crate::config::Favorite::Path(PathBuf::from("/src/d/b.txt")),
                crate::config::Favorite::Path(PathBuf::from("/src/c.txt")),
            ];
            let id = 7;
            let controller = Controller::default();
            app.pending_operations.insert(
                id,
                (
                    Operation::Move {
                        paths: ["/src/d", "/src/c.txt"].map(PathBuf::from).into(),
                        to: PathBuf::from("/dst"),
                        cross_device_copy: false,
                    },
                    controller.clone(),
                ),
            );
            let selection = OperationSelection {
                moved: vec![PathBuf::from("/src/d")],
                kept_both: vec![
                    (
                        PathBuf::from("/src/d/a.txt"),
                        PathBuf::from("/dst/d/a (2).txt"),
                    ),
                    (PathBuf::from("/src/c.txt"), PathBuf::from("/dst/c (2).txt")),
                ],
                ..OperationSelection::default()
            };
            let message = if cancelled {
                controller.cancel();
                super::Message::PendingError(
                    id,
                    OperationError {
                        kind: OperationErrorType::Cancelled { selection },
                    },
                )
            } else {
                super::Message::PendingComplete(id, selection)
            };

            let _ = app.update(message);

            assert_eq!(
                app.config.favorites,
                [
                    crate::config::Favorite::Path(PathBuf::from("/dst/d/a (2).txt")),
                    crate::config::Favorite::Path(PathBuf::from("/dst/d/b.txt")),
                    crate::config::Favorite::Path(PathBuf::from("/dst/c (2).txt")),
                ],
                "cancelled: {cancelled}"
            );
        }
        Ok(())
    }

    // A move cancelled after it removed a source points the favorites under that source at its
    // new place, leaves those of a source it left unrun where they are, and shows no dialog.
    #[tokio::test]
    async fn a_cancelled_move_follows_only_the_favorites_of_the_sources_it_removed()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/moved/inner")),
            crate::config::Favorite::Path(PathBuf::from("/src/unrun")),
        ];
        let id = 7;
        let controller = Controller::default();
        app.pending_operations.insert(
            id,
            (
                Operation::Move {
                    paths: ["/src/moved", "/src/unrun"].map(PathBuf::from).into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: false,
                },
                controller.clone(),
            ),
        );
        controller.cancel();

        let _ = app.update(super::Message::PendingError(
            id,
            OperationError {
                kind: OperationErrorType::Cancelled {
                    selection: OperationSelection {
                        moved: vec![PathBuf::from("/src/moved")],
                        ..OperationSelection::default()
                    },
                },
            },
        ));

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/dst/moved/inner")),
                crate::config::Favorite::Path(PathBuf::from("/src/unrun")),
            ]
        );
        assert!(app.dialog_pages.front().is_none());
        Ok(())
    }

    // A move that ended listing its skips points the favorites of each source it removed at its
    // new place also when a cancel from the panel came after it ended, and shows no dialog.
    #[tokio::test]
    async fn a_move_cancelled_after_it_skipped_items_follows_the_favorites_that_left()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        app.config.favorites = vec![
            crate::config::Favorite::Path(PathBuf::from("/src/left/inner")),
            crate::config::Favorite::Path(PathBuf::from("/src/kept")),
        ];
        let id = 7;
        let controller = Controller::default();
        app.pending_operations.insert(
            id,
            (
                Operation::Move {
                    paths: ["/src/left", "/src/kept"].map(PathBuf::from).into(),
                    to: PathBuf::from("/dst"),
                    cross_device_copy: false,
                },
                controller.clone(),
            ),
        );
        controller.cancel();

        let _ = app.update(super::Message::PendingError(
            id,
            skipped_moving(&[("/src/kept/x.txt", "/dst/kept/x.txt")], &["/src/left"]),
        ));

        assert_eq!(
            app.config.favorites,
            [
                crate::config::Favorite::Path(PathBuf::from("/dst/left/inner")),
                crate::config::Favorite::Path(PathBuf::from("/src/kept")),
            ]
        );
        assert!(app.dialog_pages.front().is_none());
        Ok(())
    }

    // Retry skipped in the failed-operations dialog queues the retries of what it lists.
    #[tokio::test]
    async fn retry_skipped_in_the_dialog_queues_what_was_skipped() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let id = 7;
        app.failed_operations.insert(
            id,
            (
                copy(&["/src/a.txt"], "/dst"),
                Controller::default(),
                skipped(&[("/src/a.txt", "/dst/a.txt")]),
            ),
        );
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::FailedOperations(vec![id]),
            None,
        ));

        let _ = app.update(super::Message::DialogComplete);

        let queued: Vec<Operation> = app
            .pending_operations
            .values()
            .map(|(operation, _)| operation.clone())
            .collect();
        assert_eq!(queued, [copy(&["/src/a.txt"], "/dst")]);
        Ok(())
    }

    // Retry in the failed-operations dialog runs an operation that failed outright again as it
    // was.
    #[tokio::test]
    async fn retry_in_the_dialog_runs_a_failed_operation_again() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let id = 7;
        app.failed_operations.insert(
            id,
            (
                copy(&["/src/a.txt", "/src/b.txt"], "/dst"),
                Controller::default(),
                OperationError::from_msg("No space left on device"),
            ),
        );
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::FailedOperations(vec![id]),
            None,
        ));

        let _ = app.update(super::Message::DialogComplete);

        let queued: Vec<Operation> = app
            .pending_operations
            .values()
            .map(|(operation, _)| operation.clone())
            .collect();
        assert_eq!(queued, [copy(&["/src/a.txt", "/src/b.txt"], "/dst")]);
        Ok(())
    }

    // Each answer of the item error dialog closes it and reaches the operation waiting on it.
    #[tokio::test]
    async fn item_error_dialog_routes_its_result_to_the_operation() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        for answer in [
            ErrorResolution::Retry,
            ErrorResolution::Skip(false),
            ErrorResolution::Skip(true),
            ErrorResolution::Cancel,
        ] {
            let mut app = test_app(&dir);
            let mut rx = open_item_error_dialog(&mut app);

            run_to_end(app.update(super::Message::ItemErrorResult(answer))).await;

            assert_eq!(rx.recv().await, Some(answer));
            assert!(
                app.dialog_pages.front().is_none(),
                "the dialog answered {answer:?} is still open"
            );
        }
        Ok(())
    }

    // An answer that reaches another dialog leaves that dialog open and answers no operation.
    #[tokio::test]
    async fn an_item_error_answer_leaves_another_dialog_in_place() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let _ = app.update(super::Message::DialogPush(
            super::DialogPage::EmptyTrash,
            None,
        ));
        let mut rx = open_item_error_dialog(&mut app);

        run_to_end(
            app.update(super::Message::ItemErrorResult(ErrorResolution::Skip(
                false,
            ))),
        )
        .await;

        assert!(matches!(
            app.dialog_pages.front(),
            Some(super::DialogPage::EmptyTrash)
        ));
        assert_eq!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
        Ok(())
    }

    // Closing the item error dialog without an answer, by its close button or Escape, cancels
    // the operation that asked.
    #[tokio::test]
    async fn closing_the_item_error_dialog_cancels() -> std::io::Result<()> {
        use cosmic::Application;
        use cosmic::iced::futures::{StreamExt, channel::mpsc, future};
        let dir = tempfile::TempDir::new()?;
        let closes: [fn(&mut super::App) -> super::Task<super::Message>; 2] = [
            |app| app.update(super::Message::DialogCancel),
            |app| app.on_escape(),
        ];
        for close in closes {
            let mut app = test_app(&dir);
            let (msg_tx, mut msg_rx) = mpsc::channel(1);
            let ask = crate::operation::handle_item_error(
                std::sync::Arc::new(tokio::sync::Mutex::new(msg_tx)),
                unreadable_item(),
            );
            let answer_by_closing = async {
                let push = msg_rx
                    .next()
                    .await
                    .expect("the operation asks through a dialog");
                let _ = app.update(push);
                assert!(matches!(
                    app.dialog_pages.front(),
                    Some(super::DialogPage::ItemError { .. })
                ));
                run_to_end(close(&mut app)).await;
            };

            let (answer, ()) = future::join(ask, answer_by_closing).await;

            assert_eq!(answer, ErrorResolution::Cancel);
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_launch_resolution_opens_a_usable_tab_in_a_tabless_app() -> std::io::Result<()> {
        use cosmic::Application;
        use cosmic::iced::futures::StreamExt;

        let dir = tempfile::TempDir::new()?;
        let mut core = cosmic::app::Core::default();
        core.set_main_window_id(Some(cosmic::iced::window::Id::unique()));
        let (mut app, _) = super::App::init(
            core,
            super::Flags {
                config_handler: None,
                config: crate::config::Config::default(),
                state_handler: None,
                state: crate::config::State::default(),
                mode: super::Mode::App,
                locations: vec![crate::location::Location::Path(dir.path().to_path_buf())],
                uris: Vec::new(),
            },
        );
        assert!(app.tab_model.entity_at(0).is_none());

        let fallback = app.update(super::Message::OpenLaunchLocations(Vec::new()));
        let entity = app
            .tab_model
            .entity_at(0)
            .expect("a fallback tab must open");
        assert_eq!(app.tab_model.active(), entity);
        let tab = app.tab_model.data::<crate::tab::Tab>(entity).unwrap();
        assert_eq!(tab.location.path_opt(), Some(&std::env::current_dir()?));
        let mut fallback = cosmic::iced::runtime::task::into_stream(fallback).unwrap();
        let mut listed = false;
        while let Some(action) = fallback.next().await {
            if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                message @ super::Message::TabRescan(..),
            )) = action
            {
                let _ = app.update(message);
                listed = true;
            }
        }
        assert!(listed, "the fallback tab must complete its initial listing");
        assert!(
            app.tab_model
                .data::<crate::tab::Tab>(entity)
                .unwrap()
                .items_opt()
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn clean_exit_waits_for_queued_persistence() -> std::io::Result<()> {
        use cosmic::Application;
        const CHILD_PROFILE: &str = "COSMIC_TEST_EXIT_PROFILE";
        if let Some(profile) = std::env::var_os(CHILD_PROFILE) {
            let profile = std::path::PathBuf::from(profile);
            return tokio::runtime::Runtime::new().unwrap().block_on(async {
                let dir = tempfile::TempDir::new_in(&profile)?;
                let path = dir.path().join("saved-before-exit.txt");
                std::fs::write(&path, b"content")?;
                let mut app = test_app(&dir);
                crate::recents::record_recently_used(vec![path], "test");
                app.core.set_main_window_id(None);
                let _ = task_result(app.update(super::Message::MaybeExit)).await;
                let history =
                    std::fs::read_to_string(profile.join(".local/share/recently-used.xbel"))?;
                assert!(history.contains("saved-before-exit.txt"));
                std::fs::write(profile.join("drained"), b"complete")
            });
        }
        let profile = tempfile::TempDir::new()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "app::tests::clean_exit_waits_for_queued_persistence",
                "--nocapture",
            ])
            .env(CHILD_PROFILE, profile.path())
            .env("HOME", profile.path())
            .env("XDG_DATA_HOME", profile.path().join(".local/share"))
            .env("XDG_CONFIG_HOME", profile.path().join(".config"))
            .status()?;
        assert!(status.success());
        assert!(profile.path().join("drained").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_watch_does_not_resubmit_without_a_new_request() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let path = dir.path().join("missing");
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        app.tab_model
            .data_mut::<crate::tab::Tab>(entity)
            .unwrap()
            .location = crate::location::Location::Path(path);
        let watcher = notify_debouncer_full::new_debouncer(
            std::time::Duration::from_millis(100),
            None,
            |_events| {},
        )
        .unwrap();
        app.watcher_opt = Some((watcher, Default::default()));
        app.watcher_update_pending = false;
        let result = task_result(app.update_watcher()).await;
        let followup = app.update(result);
        assert_eq!(followup.units(), 0);
        assert!(app.watcher_opt.as_ref().unwrap().1.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn sidebar_metadata_from_an_older_menu_cannot_replace_current_facts()
    -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let path = dir.path().join("favorite");
        std::fs::write(&path, b"file")?;
        let mut app = test_app(&dir);
        let entity = app
            .nav_model
            .insert()
            .text("Favorite")
            .data(crate::location::Location::Path(path.clone()))
            .id();
        let old = task_result(app.update(super::Message::NavBarContext(entity))).await;
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        let current = task_result(app.update(super::Message::NavBarContext(entity))).await;
        let _ = app.update(current);
        let _ = app.update(old);
        assert!(app.nav_context_info.as_ref().unwrap().1.is_dir);
        assert!(!app.nav_context_info.as_ref().unwrap().1.is_file);
        Ok(())
    }

    #[tokio::test]
    async fn an_unmounted_path_invalidates_pending_navigation() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let request = app.navigation.begin();
        let _ = app.leave_unmounted_paths(&[dir.path().to_path_buf()]);
        let _ = app.update(super::Message::NavigationResolved {
            entity,
            request,
            target: Some((
                crate::location::Location::Path(dir.path().to_path_buf()),
                None,
            )),
        });
        assert_eq!(
            app.tab_model
                .data::<crate::tab::Tab>(entity)
                .unwrap()
                .location
                .path_opt(),
            Some(&crate::home_dir())
        );
        Ok(())
    }

    #[tokio::test]
    async fn sidebar_drop_navigation_invalidates_pending_location_resolution() -> std::io::Result<()>
    {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let target = crate::location::Location::Path(dir.path().join("target"));
        std::fs::create_dir(target.path_opt().unwrap())?;
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let request = app.navigation.begin();
        app.nav_dnd_hover = Some((
            target.clone(),
            std::time::Instant::now() - super::HOVER_DURATION,
        ));
        let _ = app.update(super::Message::DndHoverLocTimeout(target.clone()));
        let _ = app.update(super::Message::NavigationResolved {
            entity,
            request,
            target: Some((
                crate::location::Location::Path(dir.path().to_path_buf()),
                None,
            )),
        });
        assert_eq!(
            app.tab_model
                .data::<crate::tab::Tab>(entity)
                .unwrap()
                .location,
            target
        );
        Ok(())
    }

    #[tokio::test]
    async fn review_an_old_scan_cannot_replace_a_newer_listing() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let location = crate::location::Location::Path(dir.path().to_path_buf());
        let old_result = task_result(app.rescan_tab(entity, location.clone(), None)).await;
        std::fs::write(dir.path().join("new.txt"), b"new")?;
        let new_result = task_result(app.rescan_tab(entity, location, None)).await;
        let _ = app.update(new_result);
        let _ = app.update(old_result);
        let tab = app.tab_model.data::<crate::tab::Tab>(entity).unwrap();
        assert_eq!(tab.items_opt().unwrap().len(), 1);
        assert_eq!(tab.items_opt().unwrap()[0].name, "new.txt");
        Ok(())
    }

    #[tokio::test]
    async fn a_direct_scan_and_watcher_scan_keep_their_own_completions() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let location = crate::location::Location::Path(dir.path().to_path_buf());
        let initial = task_result(app.rescan_tab(entity, location.clone(), None)).await;
        let _ = app.update(initial);
        let old = task_result(app.rescan_tab_if_idle(entity, location.clone()).unwrap()).await;
        std::fs::write(dir.path().join("new.txt"), b"new")?;
        let current = task_result(app.rescan_tab(entity, location.clone(), None)).await;
        assert!(app.rescan_tab_if_idle(entity, location.clone()).is_none());
        let _ = app.update(current);
        let _ = app.update(old);
        assert!(app.rescan_tab_if_idle(entity, location).is_none());
        assert_eq!(
            app.tab_model
                .data::<crate::tab::Tab>(entity)
                .unwrap()
                .items_opt()
                .unwrap()[0]
                .name,
            "new.txt"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_scan_releases_only_its_own_request() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let scans = &mut app
            .tab_model
            .data_mut::<crate::tab::Tab>(entity)
            .unwrap()
            .scans;
        let old = scans.begin();
        let current = scans.begin();
        let _ = app.update(super::Message::TabRescanFailed(entity, old));
        assert!(
            app.tab_model
                .data_mut::<crate::tab::Tab>(entity)
                .unwrap()
                .scans
                .defer_if_running()
        );
        let _ = app.update(super::Message::TabRescanFailed(entity, current));
        assert_eq!(
            app.tab_model
                .data_mut::<crate::tab::Tab>(entity)
                .unwrap()
                .scans
                .finish(current),
            None
        );
        assert!(
            app.tab_model
                .data_mut::<crate::tab::Tab>(entity)
                .unwrap()
                .scans
                .defer_if_running()
        );
        Ok(())
    }

    #[tokio::test]
    async fn review_a_pending_sidebar_stat_does_not_offer_directory_actions() -> std::io::Result<()>
    {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"notes")?;
        let entity = app
            .nav_model
            .insert()
            .text("Notes")
            .data(crate::location::Location::Path(path))
            .id();
        app.config.context_actions = [
            crate::context_action::ContextActionSelection::Files,
            crate::context_action::ContextActionSelection::Folders,
            crate::context_action::ContextActionSelection::Any,
        ]
        .into_iter()
        .map(|selection| crate::context_action::ContextActionPreset {
            name: "Action".into(),
            selection,
            ..Default::default()
        })
        .collect();
        app.nav_context_info = None;
        let items = app.nav_context_items(entity);
        assert!(!items.iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(
                _,
                _,
                super::NavMenuAction::OpenInNewTab(_)
                    | super::NavMenuAction::OpenInNewWindow(_)
                    | super::NavMenuAction::RunContextAction(_, 0 | 1)
            )
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(_, _, super::NavMenuAction::Preview(_))
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(_, _, super::NavMenuAction::RunContextAction(_, 2))
        )));
        Ok(())
    }

    #[tokio::test]
    async fn sidebar_actions_follow_loaded_file_and_folder_metadata() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app
            .nav_model
            .insert()
            .text("Favorite")
            .data(crate::location::Location::Path(dir.path().to_path_buf()))
            .id();
        app.nav_context_info = Some((
            entity,
            super::NavContextInfo {
                is_file: true,
                ..Default::default()
            },
        ));
        assert!(app.nav_context_items(entity).iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(_, _, super::NavMenuAction::OpenWith(_))
        )));
        assert!(!app.nav_context_items(entity).iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(_, _, super::NavMenuAction::OpenInNewTab(_))
        )));
        app.nav_context_info = Some((
            entity,
            super::NavContextInfo {
                is_dir: true,
                ..Default::default()
            },
        ));
        assert!(app.nav_context_items(entity).iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(_, _, super::NavMenuAction::OpenInNewTab(_))
        )));
        Ok(())
    }

    #[tokio::test]
    async fn virtual_sidebar_locations_do_not_wait_for_path_metadata() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app
            .nav_model
            .insert()
            .text("Recent")
            .data(crate::location::Location::Recents)
            .id();
        app.nav_context_info = None;
        assert!(app.nav_context_items(entity).iter().any(|item| matches!(
            item,
            cosmic::widget::menu::Item::Button(_, _, super::NavMenuAction::OpenInNewTab(_))
        )));
        Ok(())
    }

    #[tokio::test]
    async fn a_current_preview_result_opens_its_item() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let request = app.preview_request.begin();
        let item =
            crate::item::item_from_path(dir.path(), crate::config::IconSizes::default()).unwrap();
        let _ = app.update(super::Message::PreviewReady(request, None, Box::new(item)));
        assert!(matches!(
            app.context_page,
            super::ContextPage::Preview(_, super::PreviewKind::Custom(_))
        ));
        assert!(app.core.window.show_context);
        Ok(())
    }

    #[tokio::test]
    async fn a_preview_result_cannot_reopen_dismissed_details() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let request = app.preview_request.begin();
        let _ = app.update(super::Message::SetShowDetails(false));
        let item =
            crate::item::item_from_path(dir.path(), crate::config::IconSizes::default()).unwrap();
        let _ = app.update(super::Message::PreviewReady(request, None, Box::new(item)));
        assert!(!app.core.window.show_context);
        assert!(!matches!(
            app.context_page,
            super::ContextPage::Preview(_, super::PreviewKind::Custom(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_preview_result_cannot_replace_newer_context() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let request = app.preview_request.begin();
        let _ = app.update(super::Message::ToggleContextPage(
            super::ContextPage::Settings,
        ));
        let item =
            crate::item::item_from_path(dir.path(), crate::config::IconSizes::default()).unwrap();
        let _ = app.update(super::Message::PreviewReady(request, None, Box::new(item)));
        assert!(matches!(app.context_page, super::ContextPage::Settings));
        Ok(())
    }

    #[tokio::test]
    async fn opening_a_new_tab_invalidates_pending_navigation() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let request = app.navigation.begin();
        let previous_tab = app.tab_model.active();
        let _ = app.update(super::Message::TabNew);
        assert_ne!(app.tab_model.active(), previous_tab);
        assert!(!app.navigation.is_current(&request));
        Ok(())
    }

    #[tokio::test]
    async fn an_obsolete_mount_cannot_redirect_the_active_tab() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app
            .nav_model
            .insert()
            .text("Trash")
            .data(crate::location::Location::Trash)
            .id();
        let tab_entity = app.tab_model.active();
        let request = app.navigation.begin();
        let _ = app.navigation.begin();
        let _ = app.update(super::Message::NavigationMounted {
            entity,
            tab_entity,
            request,
        });
        assert_eq!(
            app.tab_model
                .data::<crate::tab::Tab>(tab_entity)
                .unwrap()
                .location
                .path_opt(),
            Some(&dir.path().to_path_buf())
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_current_mount_continues_the_requested_navigation() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let entity = app
            .nav_model
            .insert()
            .text("Trash")
            .data(crate::location::Location::Trash)
            .id();
        let tab_entity = app.tab_model.active();
        let request = app.navigation.begin();
        let _ = app.update(super::Message::NavigationMounted {
            entity,
            tab_entity,
            request,
        });
        assert_eq!(
            app.tab_model
                .data::<crate::tab::Tab>(tab_entity)
                .unwrap()
                .location,
            crate::location::Location::Trash
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_older_mime_reload_cannot_consume_the_current_request() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let stale = app.mime_cache_request.begin();
        let current = app.mime_cache_request.begin();
        let _ = app.update(super::Message::MimeAppCacheLoaded(
            stale,
            crate::mime_app::MimeAppCache::empty(),
        ));
        assert!(app.mime_cache_request.is_current(&current));
        let _ = app.update(super::Message::MimeAppCacheLoaded(
            current.clone(),
            crate::mime_app::MimeAppCache::empty(),
        ));
        assert!(!app.mime_cache_request.is_current(&current));
        Ok(())
    }
    #[tokio::test]
    async fn searching_invalidates_a_pending_preview() -> std::io::Result<()> {
        use cosmic::Application;
        let dir = tempfile::TempDir::new()?;
        let mut app = test_app(&dir);
        let request = app.preview_request.begin();
        let _ = app.update(super::Message::SearchInput("report".into()));
        let item =
            crate::item::item_from_path(dir.path(), crate::config::IconSizes::default()).unwrap();
        let _ = app.update(super::Message::PreviewReady(request, None, Box::new(item)));
        assert!(!matches!(
            app.context_page,
            super::ContextPage::Preview(_, super::PreviewKind::Custom(_))
        ));
        Ok(())
    }

    // A folder opened from the Trash is a plain path location, so its children are already in
    // the Trash: deleting them must ask to remove them for good rather than trash them again.
    #[tokio::test]
    async fn deleting_a_trashed_folders_children_asks_to_delete_them_permanently()
    -> std::io::Result<()> {
        use cosmic::Application;

        let dir = tempfile::TempDir::new()?;
        let child = dir.path().join("trashed.txt");
        let local = dir.path().join("local.txt");
        std::fs::write(&child, b"")?;
        std::fs::write(&local, b"")?;
        let mut trashed = crate::item::item_from_path(&child, crate::config::IconSizes::default())
            .expect("a written file should resolve to an item");
        let size = crate::trash::TrashItemSize::Bytes(0);
        trashed.metadata = crate::item::ItemMetadata::Trash {
            size,
            entry: crate::trash::TrashItem::for_test(
                child.clone(),
                dir.path().join("documents").join("trashed.txt"),
                size,
            ),
        };
        let kept = crate::item::item_from_path(&local, crate::config::IconSizes::default())
            .expect("a written file should resolve to an item");

        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let tab = app.tab_model.data_mut::<crate::tab::Tab>(entity).unwrap();
        tab.set_items(vec![trashed, kept]);
        tab.items_opt
            .as_mut()
            .unwrap()
            .iter_mut()
            .for_each(|item| item.state.selected = true);

        match task_result(app.update(super::Message::Delete(None))).await {
            super::Message::DeleteClassified {
                trash_paths,
                dialog_paths,
            } => {
                assert_eq!(trash_paths, vec![local]);
                assert_eq!(dialog_paths, vec![child]);
            }
            _ => panic!("deleting must classify the selection"),
        }
        Ok(())
    }

    // The menus offer "Move to Trash" for a local symlink whose target is gone, so deleting it
    // must trash the link rather than ask to delete it permanently.
    #[tokio::test]
    async fn deleting_a_dangling_symlink_trashes_it() -> std::io::Result<()> {
        use cosmic::Application;

        let dir = tempfile::TempDir::new()?;
        let link = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("missing"), &link)?;
        // Search lists a dangling link with the link's own metadata.
        let item = crate::item::item_from_entry(
            link.clone(),
            "dangling".into(),
            std::fs::symlink_metadata(&link)?,
            crate::config::IconSizes::default(),
        );
        assert!(item.metadata.can_trash());

        let mut app = test_app(&dir);
        let entity = app.tab_model.active();
        let tab = app.tab_model.data_mut::<crate::tab::Tab>(entity).unwrap();
        tab.set_items(vec![item]);
        tab.items_opt.as_mut().unwrap()[0].state.selected = true;

        match task_result(app.update(super::Message::Delete(None))).await {
            super::Message::DeleteClassified {
                trash_paths,
                dialog_paths,
            } => {
                assert_eq!(trash_paths, vec![link]);
                assert!(dialog_paths.is_empty());
            }
            _ => panic!("deleting must classify the selection"),
        }
        Ok(())
    }

    // The footer's pause button pauses while a running operation can pause.
    #[test]
    fn pause_all_pauses_while_a_running_operation_can_pause() {
        let (running, paused, unpausable) = (
            Controller::default(),
            Controller::default(),
            Controller::default(),
        );
        paused.pause();
        unpausable.set_pausable(false);
        assert_eq!(
            pause_all_action([&unpausable, &paused, &running]),
            PauseAllAction::Pause
        );
    }

    // A copy that cannot pause is shown so on the footer, not as a pause that does nothing.
    #[test]
    fn pause_all_is_unavailable_while_only_unpausable_work_runs() {
        let unpausable = Controller::default();
        unpausable.set_pausable(false);
        assert_eq!(pause_all_action([&unpausable]), PauseAllAction::Unavailable);
    }

    // Paused operations stay resumable from the footer beside a copy that cannot pause.
    #[test]
    fn pause_all_resumes_once_no_running_operation_can_pause() {
        let (paused, unpausable) = (Controller::default(), Controller::default());
        paused.pause();
        unpausable.set_pausable(false);
        assert_eq!(
            pause_all_action([&unpausable, &paused]),
            PauseAllAction::Resume
        );
    }

    #[test]
    fn pause_all_resumes_with_nothing_pending() {
        assert_eq!(pause_all_action([]), PauseAllAction::Resume);
    }
}
