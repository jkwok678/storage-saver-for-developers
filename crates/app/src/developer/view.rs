//! The Developer view: grouped cleanup recommendations with conservative sizing and Trash actions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, ElementId, Entity, EventEmitter,
    FontWeight, PathPromptOptions, Role, ScrollHandle, SharedString, Subscription, Task,
    TestSupportExt as _, Toggled, Window, div, prelude::*, px, rgb,
};
use storage_saver_core::dev::{
    DevGroup, DevItem, DevSafety, DevTrashOutcome, DevTrashRequest, DockerItem,
    DockerRemoveBatchResult, DockerRemoveRequest, DockerSection, DockerState, ReclaimableSize,
};

use super::prefs::Prefs;
use super::scan::DevScan;
use crate::ai::style::{RED, filled, primary};
use crate::disclaimer;
use crate::format::format_bytes;
use crate::icons::AppIcon;
use crate::paths::Os;
use crate::state::{AppEvent, AppState};
use crate::theme::{BLUE, GREY, palette};

type ShowFile = Rc<dyn Fn(&Path, &App)>;

/// Rows drawn at first, and added by each "Show more".
pub(super) const ROW_PAGE: usize = 200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SafetyFilter {
    #[default]
    All,
    Safe,
    Review,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AgeFilter {
    #[default]
    Any,
    Week,
    Month,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Filters {
    pub safety: SafetyFilter,
    pub age: AgeFilter,
}

impl Filters {
    fn matches(self, item: &DevItem, now: u64) -> bool {
        let safe_enough = match self.safety {
            SafetyFilter::All => true,
            SafetyFilter::Safe => item.safety == DevSafety::Safe,
            SafetyFilter::Review => item.safety == DevSafety::Review,
        };
        let days = match self.age {
            AgeFilter::Any => return safe_enough,
            AgeFilter::Week => 7,
            AgeFilter::Month => 30,
        };
        // An unknown age only appears under "Any age".
        safe_enough
            && item
                .modified
                .is_some_and(|modified| now.saturating_sub(modified) >= days * 86_400)
    }
}

/// What removing some items would free.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Estimate {
    /// Sum of the sizes that are known.
    pub bytes: u64,
    pub known: bool,
    /// Some of `bytes` are only a maximum.
    pub up_to: bool,
    /// Items with no size.
    pub unmeasured: usize,
}

impl Estimate {
    fn add(&mut self, size: ReclaimableSize) {
        let bytes = match size {
            ReclaimableSize::AtLeast(n) => n,
            ReclaimableSize::UpTo(n) => {
                self.up_to = true;
                n
            }
            ReclaimableSize::Measuring | ReclaimableSize::NotApplicable => {
                self.unmeasured += 1;
                return;
            }
        };
        self.known = true;
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn bound(self) -> &'static str {
        if self.up_to { "up to" } else { "at least" }
    }

    /// For items still selected. `scanning` says whether missing sizes may yet arrive.
    pub(super) fn summary(self, scanning: bool) -> String {
        let missing = (self.unmeasured > 0).then(|| {
            if scanning {
                format!("still measuring {}", self.unmeasured)
            } else {
                format!("size unknown for {}", self.unmeasured)
            }
        });
        let known = self
            .known
            .then(|| format!("Frees {} {}", self.bound(), format_bytes(self.bytes)));
        match (known, missing) {
            (Some(known), Some(missing)) => format!("{known} · {missing}"),
            (Some(known), None) => known,
            (None, Some(missing)) => capitalized(&missing),
            (None, None) => String::new(),
        }
    }

    /// For items already in the Trash.
    pub(super) fn after_move(self, trash_name: &str) -> String {
        let mut text = if self.known && self.bytes > 0 {
            format!(
                "Empty the {trash_name} to free {} {}.",
                self.bound(),
                format_bytes(self.bytes)
            )
        } else {
            format!("Empty the {trash_name} to reclaim space.")
        };
        if self.unmeasured > 0 {
            text.push_str(&format!(" Size unknown for {}.", self.unmeasured));
        }
        text
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeveloperEvent {
    AskAi { prompt: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CleanupMode {
    Idle,
    Confirm,
    Moving,
    Done {
        moved: usize,
        failed: usize,
        freed: Estimate,
    },
    DockerDone {
        removed: usize,
        failed: usize,
        disk_before: Option<u64>,
        disk_after: Option<u64>,
    },
}

pub struct DeveloperView {
    pub(super) state: Entity<AppState>,
    pub(super) scan: Entity<DevScan>,
    pub(super) group: DevGroup,
    pub(super) selected: HashSet<String>,
    pub(super) docker_selected: HashSet<String>,
    pub(super) expanded: Option<String>,
    pub(super) copied_id: Option<String>,
    pub(super) mode: CleanupMode,
    pub(super) filters: Filters,
    /// How many of the largest rows are drawn.
    row_limit: usize,
    pub(super) prefs: Prefs,
    pub(super) reveal_error: Option<String>,
    pub(super) open_docker_error: Option<String>,
    /// Shows a file or folder in the file manager. Tests replace it.
    pub(super) show_file: ShowFile,
    reveal_task: Task<()>,
    folder_task: Task<()>,
    open_docker_task: Task<()>,
    scroll: ScrollHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<DeveloperEvent> for DeveloperView {}

impl DeveloperView {
    pub fn new(state: Entity<AppState>, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let backend = state.read(cx).backend();
        let prefs = Prefs::load();
        let roots = prefs.project_roots().to_vec();
        let scan = cx.new(|_| {
            let mut scan = DevScan::new(backend);
            scan.set_project_roots(roots);
            scan
        });
        let subscriptions = [
            cx.observe(&scan, |this, _, cx| {
                // A scan drops items too small to list.
                this.prune_selected(cx);
                cx.notify();
            }),
            cx.subscribe(&state, |this, _, event, cx| {
                if let AppEvent::Trashed(path) = event {
                    this.scan.update(cx, |scan, cx| scan.forget(path, cx));
                    this.prune_selected(cx);
                }
            }),
        ];
        let mut this = Self {
            state,
            scan,
            group: DevGroup::TempFiles,
            selected: HashSet::new(),
            docker_selected: HashSet::new(),
            expanded: None,
            copied_id: None,
            mode: CleanupMode::Idle,
            filters: Filters::default(),
            row_limit: ROW_PAGE,
            prefs,
            reveal_error: None,
            open_docker_error: None,
            show_file: Rc::new(|path, cx| cx.reveal_path(path)),
            reveal_task: Task::ready(()),
            folder_task: Task::ready(()),
            open_docker_task: Task::ready(()),
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.start(cx);
        this
    }

    pub(super) fn start(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        self.docker_selected.clear();
        self.expanded = None;
        self.copied_id = None;
        self.reveal_error = None;
        self.open_docker_error = None;
        self.mode = CleanupMode::Idle;
        self.row_limit = ROW_PAGE;
        self.scan.update(cx, |scan, cx| scan.start(cx));
    }

    fn refresh_docker(&mut self, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving {
            return;
        }
        self.docker_selected.clear();
        self.expanded = None;
        self.open_docker_error = None;
        if matches!(
            self.mode,
            CleanupMode::Confirm | CleanupMode::DockerDone { .. }
        ) {
            self.mode = CleanupMode::Idle;
        }
        self.scan.update(cx, |scan, cx| scan.refresh_docker(cx));
    }

    fn open_docker(&mut self, cx: &mut Context<Self>) {
        let backend = self.state.read(cx).backend();
        self.open_docker_error = None;
        cx.notify();
        let job = cx.background_spawn(async move { backend.open_docker_app() });
        self.open_docker_task = cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                this.open_docker_error = result.err();
                cx.notify();
            })
            .ok();
        });
    }

    fn stop_or_start(&mut self, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving {
            return;
        }
        if self.scan.read(cx).scanning() {
            self.scan.update(cx, |scan, cx| scan.stop(cx));
        } else {
            self.start(cx);
        }
    }

    fn prune_selected(&mut self, cx: &mut Context<Self>) {
        let changed = {
            let scan = self.scan.read(cx);
            let before = self.selected.len();
            self.selected.retain(|id| {
                scan.item_by_id(id)
                    .is_some_and(|item| item.safety.selectable() && !scan.is_moved(id))
            });
            self.selected.len() != before
        };
        if changed {
            if self.mode == CleanupMode::Confirm && self.selected_in_group(cx).is_empty() {
                self.mode = CleanupMode::Idle;
            }
            cx.notify();
        }
    }

    /// The current group's items that pass the filters, largest first.
    fn filtered_items<'a>(&self, cx: &'a App) -> Vec<&'a DevItem> {
        let now = now_secs();
        let mut items = self.scan.read(cx).group_items(self.group);
        items.retain(|item| self.filters.matches(item, now));
        items
    }

    /// The rows drawn, and how many are held back. Selected and failed rows are always drawn.
    fn visible_items<'a>(&self, cx: &'a App) -> (Vec<&'a DevItem>, usize) {
        let scan = self.scan.read(cx);
        let mut items = self.filtered_items(cx);
        let total = items.len();
        let mut position = 0;
        items.retain(|item| {
            position += 1;
            position <= self.row_limit
                || self.selected.contains(&item.id)
                || scan.move_error(&item.id).is_some()
        });
        let hidden = total - items.len();
        (items, hidden)
    }

    fn selected_in_group<'a>(&self, cx: &'a App) -> Vec<&'a DevItem> {
        let scan = self.scan.read(cx);
        self.filtered_items(cx)
            .into_iter()
            .filter(|item| {
                item.safety.selectable()
                    && !scan.is_moved(&item.id)
                    && self.selected.contains(&item.id)
            })
            .collect()
    }

    fn selected_docker_items<'a>(&self, cx: &'a App) -> Vec<&'a DockerItem> {
        let scan = self.scan.read(cx);
        scan.docker_items()
            .iter()
            .filter(|item| {
                item.safety.selectable()
                    && !scan.docker_is_removed(&item.id)
                    && self.docker_selected.contains(&item.id)
            })
            .collect()
    }

    fn select_group(&mut self, group: DevGroup, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving || self.group == group {
            return;
        }
        self.group = group;
        self.row_limit = ROW_PAGE;
        self.expanded = None;
        self.copied_id = None;
        self.reveal_error = None;
        self.open_docker_error = None;
        if matches!(
            self.mode,
            CleanupMode::Confirm | CleanupMode::Done { .. } | CleanupMode::DockerDone { .. }
        ) {
            self.mode = CleanupMode::Idle;
        }
        self.scroll.scroll_to_item(0);
        cx.notify();
    }

    fn set_filters(&mut self, filters: Filters, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving || self.filters == filters {
            return;
        }
        self.filters = filters;
        self.row_limit = ROW_PAGE;
        self.expanded = None;
        self.mode = CleanupMode::Idle;
        // Nothing out of sight may stay selected, in this group or another.
        let now = now_secs();
        let scan = self.scan.read(cx);
        self.selected.retain(|id| {
            scan.item_by_id(id)
                .is_some_and(|item| filters.matches(item, now))
        });
        self.scroll.scroll_to_item(0);
        cx.notify();
    }

    pub(super) fn show_more(&mut self, cx: &mut Context<Self>) {
        self.row_limit += ROW_PAGE;
        cx.notify();
    }

    fn add_folders(&mut self, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving {
            return;
        }
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add".into()),
        });
        self.folder_task = cx.spawn(async move |this, cx| {
            let chosen = paths.await;
            this.update(cx, |this, cx| match chosen {
                Ok(Ok(Some(folders))) => {
                    let mut added = false;
                    for folder in folders {
                        added |= this.prefs.add_project_root(folder);
                    }
                    if added {
                        this.rescan_folders(cx);
                    }
                }
                Ok(Err(error)) => {
                    this.reveal_error = Some(error.to_string());
                    cx.notify();
                }
                Ok(Ok(None)) | Err(_) => {}
            })
            .ok();
        });
    }

    fn remove_folder(&mut self, folder: &PathBuf, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving {
            return;
        }
        self.prefs.remove_project_root(folder);
        self.rescan_folders(cx);
    }

    fn rescan_folders(&mut self, cx: &mut Context<Self>) {
        let roots = self.prefs.project_roots().to_vec();
        self.scan
            .update(cx, |scan, _| scan.set_project_roots(roots));
        // A move under way keeps its list; the next scan searches the new folders.
        if self.mode != CleanupMode::Moving {
            self.start(cx);
        }
        cx.notify();
    }

    fn toggle_select(&mut self, id: String, cx: &mut Context<Self>) {
        if matches!(self.mode, CleanupMode::Moving | CleanupMode::Confirm) {
            return;
        }
        let allowed = {
            let scan = self.scan.read(cx);
            scan.item_by_id(&id)
                .is_some_and(|item| item.safety.selectable() && !scan.is_moved(&id))
        };
        if !allowed {
            return;
        }
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        if matches!(self.mode, CleanupMode::Done { .. }) {
            self.mode = CleanupMode::Idle;
        }
        cx.notify();
    }

    fn toggle_docker_select(&mut self, id: String, cx: &mut Context<Self>) {
        if matches!(self.mode, CleanupMode::Moving | CleanupMode::Confirm) {
            return;
        }
        let allowed = {
            let scan = self.scan.read(cx);
            scan.docker_item_by_id(&id)
                .is_some_and(|item| item.safety.selectable() && !scan.docker_is_removed(&id))
        };
        if !allowed {
            return;
        }
        if !self.docker_selected.remove(&id) {
            self.docker_selected.insert(id);
        }
        if matches!(self.mode, CleanupMode::DockerDone { .. }) {
            self.mode = CleanupMode::Idle;
        }
        cx.notify();
    }

    fn select_safe(&mut self, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Moving {
            return;
        }
        if self.group == DevGroup::Docker {
            let safe_ids: Vec<String> = {
                let scan = self.scan.read(cx);
                scan.docker_items()
                    .iter()
                    .filter(|item| {
                        item.safety == DevSafety::Safe && !scan.docker_is_removed(&item.id)
                    })
                    .map(|item| item.id.clone())
                    .collect()
            };
            for id in safe_ids {
                self.docker_selected.insert(id);
            }
            self.mode = CleanupMode::Idle;
            cx.notify();
            return;
        }
        let safe_ids: Vec<String> = {
            let scan = self.scan.read(cx);
            self.visible_items(cx)
                .0
                .into_iter()
                .filter(|item| item.safety == DevSafety::Safe && !scan.is_moved(&item.id))
                .map(|item| item.id.clone())
                .collect()
        };
        for id in safe_ids {
            self.selected.insert(id);
        }
        self.mode = CleanupMode::Idle;
        cx.notify();
    }

    fn toggle_expand(&mut self, id: String, cx: &mut Context<Self>) {
        if self.expanded.as_deref() == Some(id.as_str()) {
            self.expanded = None;
        } else {
            self.expanded = Some(id);
        }
        self.copied_id = None;
        self.reveal_error = None;
        cx.notify();
    }

    fn copy_command(&mut self, id: String, command: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(command));
        self.copied_id = Some(id);
        cx.notify();
    }

    fn reveal(&mut self, path: String, cx: &mut Context<Self>) {
        // The file manager does not say when a path is gone, and a sleeping drive answers slowly.
        let found = cx.background_spawn({
            let path = path.clone();
            async move { std::fs::symlink_metadata(path) }
        });
        self.reveal_task = cx.spawn(async move |this, cx| {
            let found = found.await;
            this.update(cx, |this, cx| {
                match found {
                    Ok(_) => (this.show_file)(Path::new(&path), cx),
                    Err(error) => this.reveal_error = Some(error.to_string()),
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn ask_trash(&mut self, cx: &mut Context<Self>) {
        let empty = if self.group == DevGroup::Docker {
            self.selected_docker_items(cx).is_empty()
        } else {
            self.selected_in_group(cx).is_empty()
        };
        if self.mode == CleanupMode::Moving || empty {
            return;
        }
        self.mode = CleanupMode::Confirm;
        cx.notify();
    }

    fn cancel_trash(&mut self, cx: &mut Context<Self>) {
        if self.mode == CleanupMode::Confirm {
            self.mode = CleanupMode::Idle;
            cx.notify();
        }
    }

    fn confirm_trash(&mut self, cx: &mut Context<Self>) {
        if self.mode != CleanupMode::Confirm {
            return;
        }
        if self.group == DevGroup::Docker {
            self.confirm_docker_remove(cx);
            return;
        }
        let targets: Vec<(DevTrashRequest, ReclaimableSize)> = self
            .selected_in_group(cx)
            .into_iter()
            .filter_map(|item| {
                let path = item.path.clone()?;
                Some((
                    DevTrashRequest {
                        id: item.id.clone(),
                        path,
                        kind: item.kind.clone(),
                    },
                    item.reclaimable,
                ))
            })
            .collect();
        if targets.is_empty() {
            self.mode = CleanupMode::Idle;
            cx.notify();
            return;
        }
        let Some(moving) = self.state.read(cx).begin_move() else {
            self.reveal_error = Some("An update is being installed.".into());
            self.mode = CleanupMode::Idle;
            cx.notify();
            return;
        };
        let backend = self.state.read(cx).backend();
        let mut requests = Vec::with_capacity(targets.len());
        let mut sizes = HashMap::with_capacity(targets.len());
        for (request, size) in targets {
            sizes.insert(request.id.clone(), size);
            requests.push(request);
        }

        self.mode = CleanupMode::Moving;
        self.reveal_error = None;
        cx.notify();

        let job = cx.background_spawn(async move {
            let _moving = moving;
            backend.trash_dev_items(&requests)
        });
        // Not held by the view, so that leaving the tab cannot cancel the move or lose it.
        let (state, view) = (self.state.clone(), cx.weak_entity());
        App::spawn(cx, async move |cx| {
            let outcomes = job.await;
            let trashed: Vec<String> = outcomes
                .iter()
                .filter(|outcome| outcome.result.is_ok())
                .map(|outcome| outcome.path.clone())
                .collect();
            // First, so the rows are marked as moved before they hear of it from the state.
            view.update(cx, |this, cx| this.finish_trash(outcomes, sizes, cx))
                .ok();
            state.update(cx, |state, cx| {
                for path in trashed {
                    state.item_trashed(&path, cx);
                }
            });
        })
        .detach();
    }

    fn finish_trash(
        &mut self,
        outcomes: Vec<DevTrashOutcome>,
        sizes: HashMap<String, ReclaimableSize>,
        cx: &mut Context<Self>,
    ) {
        self.scan
            .update(cx, |scan, cx| scan.record_trash_outcomes(&outcomes, cx));

        let mut moved = 0usize;
        let mut failed = 0usize;
        let mut freed = Estimate::default();
        for outcome in outcomes {
            match outcome.result {
                Ok(_) => {
                    moved += 1;
                    self.selected.remove(&outcome.id);
                    if let Some(&size) = sizes.get(&outcome.id) {
                        freed.add(size);
                    }
                }
                Err(_) => {
                    failed += 1;
                }
            }
        }
        self.expanded = None;
        self.copied_id = None;
        self.mode = CleanupMode::Done {
            moved,
            failed,
            freed,
        };
        cx.notify();
    }

    fn confirm_docker_remove(&mut self, cx: &mut Context<Self>) {
        let requests: Vec<DockerRemoveRequest> = self
            .selected_docker_items(cx)
            .into_iter()
            .map(|item| DockerRemoveRequest {
                id: item.id.clone(),
                kind: item.kind.clone(),
            })
            .collect();
        if requests.is_empty() {
            self.mode = CleanupMode::Idle;
            cx.notify();
            return;
        }
        let Some(moving) = self.state.read(cx).begin_move() else {
            self.reveal_error = Some("An update is being installed.".into());
            self.mode = CleanupMode::Idle;
            cx.notify();
            return;
        };
        let backend = self.state.read(cx).backend();
        self.mode = CleanupMode::Moving;
        self.reveal_error = None;
        cx.notify();

        let job = cx.background_spawn(async move {
            let _moving = moving;
            backend.remove_docker_items(&requests)
        });
        // As for the Trash, the removal outlives the view.
        let (state, view) = (self.state.clone(), cx.weak_entity());
        App::spawn(cx, async move |cx| {
            let result = job.await;
            view.update(cx, |this, cx| this.finish_docker_remove(result, cx))
                .ok();
            state.update(cx, |state, cx| state.refresh_summary(cx));
        })
        .detach();
    }

    fn finish_docker_remove(&mut self, result: DockerRemoveBatchResult, cx: &mut Context<Self>) {
        self.scan
            .update(cx, |scan, cx| scan.record_docker_outcomes(&result, cx));

        let mut removed = 0usize;
        let mut failed = 0usize;
        for outcome in &result.outcomes {
            match outcome.result {
                Ok(()) => {
                    removed += 1;
                    self.docker_selected.remove(&outcome.id);
                }
                Err(_) => {
                    failed += 1;
                }
            }
        }
        self.expanded = None;
        self.copied_id = None;
        self.mode = CleanupMode::DockerDone {
            removed,
            failed,
            disk_before: result.disk_image_before,
            disk_after: result.disk_image_after,
        };
        cx.notify();
    }

    fn heading(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (scanning, scanned, stopped, scan_error) = {
            let scan = self.scan.read(cx);
            (
                scan.scanning(),
                scan.scanned(),
                scan.stopped(),
                scan.error.clone(),
            )
        };
        let error = self.reveal_error.clone().or(scan_error);
        let moving = self.mode == CleanupMode::Moving;

        let (failed, status_text, show_spinner) = if let Some(err) = error {
            (true, err, false)
        } else if stopped {
            (
                false,
                "Scan stopped · showing what was found".to_string(),
                false,
            )
        } else if scanning || !scanned {
            (
                false,
                "Scanning your home and temp folders…".to_string(),
                true,
            )
        } else {
            (
                false,
                "Finished scanning your home and temp folders".to_string(),
                false,
            )
        };
        let status_label = SharedString::from(status_text);

        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap(px(12.0))
                    .child(
                        div()
                            .id("heading")
                            .role(Role::Heading)
                            .aria_label("Developer files")
                            .flex_none()
                            .text_size(px(17.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Developer files"),
                    )
                    .child(
                        div()
                            .id("status")
                            .test_support()
                            .role(Role::Status)
                            .aria_label(status_label.clone())
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .text_size(px(12.5))
                            .text_color(if failed {
                                cx.theme().danger
                            } else {
                                cx.theme().muted_foreground
                            })
                            .when(show_spinner, |this| {
                                this.child(Spinner::new().small().color(cx.theme().link))
                            })
                            .child(div().min_w_0().truncate().child(status_label)),
                    ),
            )
            .child(
                div().flex_none().child(
                    Button::new("scan-action")
                        .link()
                        .compact()
                        .disabled(moving)
                        .label(if scanning { "Stop" } else { "Scan again" })
                        .on_click(cx.listener(|this, _, _, cx| this.stop_or_start(cx))),
                ),
            )
    }

    fn rail(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (group_totals, docker_sub): ([(DevGroup, u64); 5], String) = {
            let scan = self.scan.read(cx);
            let totals = DevGroup::ALL.map(|group| (group, scan.group_total(group)));
            let docker_sub = if let Some(bytes) = scan.docker_disk_bytes().filter(|&b| b > 0) {
                format_bytes(bytes)
            } else if scan.docker_loading && scan.docker.is_none() {
                "Checking…".to_string()
            } else {
                match scan.docker.as_ref().map(|d| &d.state) {
                    Some(DockerState::NotInstalled { .. }) => "Not installed".to_string(),
                    Some(DockerState::RemoteContext { .. }) => "Remote".to_string(),
                    _ => "–".to_string(),
                }
            };
            (totals, docker_sub)
        };
        let moving = self.mode == CleanupMode::Moving;
        let active_bg = rgb(palette(cx).toggle_on);
        let hover_bg = cx.theme().table_hover;

        let items = group_totals.into_iter().map(|(group, total)| {
            let active = self.group == group;
            let sub = if group == DevGroup::Docker {
                docker_sub.clone()
            } else if total > 0 {
                format_bytes(total)
            } else {
                "–".to_string()
            };
            div()
                .id(group.id())
                .test_support()
                .role(Role::Tab)
                .aria_selected(active)
                .aria_label(format!("{}, {sub}", group.label()))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(7.0))
                .when(!moving, |el| el.cursor_pointer())
                .when(active, |el| el.bg(active_bg))
                .when(!active && !moving, |el| {
                    el.hover(move |style| style.bg(hover_bg))
                })
                .when(!active && moving, |el| el.opacity(0.6))
                .on_click(cx.listener(move |this, _, _, cx| this.select_group(group, cx)))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(group.label()),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(cx.theme().muted_foreground)
                        .truncate()
                        .child(sub),
                )
        });

        div()
            .id("groups")
            .role(Role::TabList)
            .aria_label("Developer file groups")
            .w(px(164.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(items)
    }

    fn docker_panel(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (loading, state) = {
            let scan = self.scan.read(cx);
            (
                scan.docker_loading,
                scan.docker.as_ref().map(|d| d.state.clone()),
            )
        };

        if loading && state.is_none() {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .px(px(28.0))
                .text_center()
                .child(Spinner::new().small().color(cx.theme().link))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(cx.theme().muted_foreground)
                        .child("Checking Docker…"),
                )
                .into_any_element();
        }

        let Some(state) = state else {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .px(px(28.0))
                .text_center()
                .child(Spinner::new().small().color(cx.theme().link))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(cx.theme().muted_foreground)
                        .child("Checking Docker…"),
                )
                .into_any_element();
        };

        let outline = rgb(palette(cx).outline);
        let refresh_button = |cx: &mut Context<Self>| {
            Button::new("refresh-docker")
                .small()
                .outline()
                .border_color(outline)
                .label("Check again")
                .on_click(cx.listener(|this, _, _, cx| this.refresh_docker(cx)))
        };

        match state {
            DockerState::Stopped {
                disk_image_bytes, ..
            } => {
                let detail = match disk_image_bytes {
                    Some(b) => format!(
                        "Its disk image takes up {}. Open Docker to see the images, containers, \
                         build cache, and volumes inside.",
                        format_bytes(b)
                    ),
                    None => "Open Docker to see the images, containers, build cache, and volumes \
                             inside."
                        .to_string(),
                };
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.0))
                    .px(px(28.0))
                    .text_center()
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Docker isn’t running"),
                    )
                    .child(
                        div()
                            .max_w(px(380.0))
                            .text_size(px(12.5))
                            .text_color(cx.theme().muted_foreground)
                            .child(detail),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .pt(px(4.0))
                            .child(
                                primary(Button::new("open-docker").small(), cx)
                                    .label("Open Docker")
                                    .on_click(cx.listener(|this, _, _, cx| this.open_docker(cx))),
                            )
                            .child(refresh_button(cx)),
                    )
                    .children(self.open_docker_error.clone().map(|err| {
                        div()
                            .max_w(px(380.0))
                            .text_size(px(11.5))
                            .text_color(rgb(palette(cx).delete))
                            .child(err)
                    }))
                    .into_any_element()
            }
            DockerState::NotInstalled {
                disk_image_bytes, ..
            } => {
                let detail = match disk_image_bytes {
                    Some(b) => format!(
                        "Docker isn’t installed on this system, but a leftover disk image takes \
                         up {}.",
                        format_bytes(b)
                    ),
                    None => "Install Docker Desktop to inspect images, containers, build cache, \
                             and volumes."
                        .to_string(),
                };
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .px(px(28.0))
                    .text_center()
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Docker isn’t installed"),
                    )
                    .child(
                        div()
                            .max_w(px(380.0))
                            .text_size(px(12.5))
                            .text_color(cx.theme().muted_foreground)
                            .child(detail),
                    )
                    .into_any_element()
            }
            DockerState::RemoteContext { context, host, .. } => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .px(px(28.0))
                .text_center()
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Remote Docker context"),
                )
                .child(
                    div()
                        .max_w(px(400.0))
                        .text_size(px(12.5))
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "Your active Docker context “{context}” points to remote host {host}. \
                             Local cleanup is disabled to protect remote servers."
                        )),
                )
                .child(refresh_button(cx))
                .into_any_element(),
            DockerState::Error { message, .. } => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .px(px(28.0))
                .text_center()
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Couldn’t inspect Docker"),
                )
                .child(
                    div()
                        .max_w(px(400.0))
                        .text_size(px(12.5))
                        .text_color(cx.theme().muted_foreground)
                        .child(message),
                )
                .child(refresh_button(cx))
                .into_any_element(),
            DockerState::Running {
                disk_image_bytes,
                items,
                ..
            } => self
                .docker_running_panel(disk_image_bytes, &items, loading, cx)
                .into_any_element(),
        }
    }

    fn docker_running_panel(
        &self,
        disk_image_bytes: Option<u64>,
        items: &[DockerItem],
        loading: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let has_safe = {
            let scan = self.scan.read(cx);
            items
                .iter()
                .any(|item| item.safety == DevSafety::Safe && !scan.docker_is_removed(&item.id))
        };
        let moving = self.mode == CleanupMode::Moving;
        let header_label = match disk_image_bytes {
            Some(b) => format!("Disk image: {}", format_bytes(b)),
            None => "Docker running".to_string(),
        };

        let top_bar = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(12.0))
            .py(px(7.0))
            .bg(rgb(palette(cx).table_bar))
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(12.0))
                    .text_color(cx.theme().muted_foreground)
                    .when(loading, |this| {
                        this.child(Spinner::new().small().color(cx.theme().link))
                    })
                    .child(header_label),
            )
            .child(
                Button::new("select-safe")
                    .link()
                    .compact()
                    .disabled(moving || !has_safe)
                    .label("Select safe items")
                    .on_click(cx.listener(|this, _, _, cx| this.select_safe(cx))),
            );

        let body: AnyElement = if items.is_empty() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.0))
                .py(px(28.0))
                .text_center()
                .text_size(px(12.5))
                .text_color(cx.theme().muted_foreground)
                .child("No Docker images, build cache, containers, or volumes found.")
                .into_any_element()
        } else {
            let mut children: Vec<AnyElement> = Vec::new();
            let mut idx = 0usize;
            for section in DockerSection::ALL {
                let section_items: Vec<&DockerItem> = items
                    .iter()
                    .filter(|item| item.section == section)
                    .collect();
                if section_items.is_empty() {
                    continue;
                }
                children.push(
                    div()
                        .px(px(12.0))
                        .py(px(5.0))
                        .bg(rgb(palette(cx).table_bar))
                        .border_b_1()
                        .border_color(cx.theme().table_row_border)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child(section.label())
                        .into_any_element(),
                );
                for item in section_items {
                    children.push(self.docker_row(idx, item, cx).into_any_element());
                    idx += 1;
                }
            }
            div()
                .id("docker-items")
                .role(Role::List)
                .aria_label("Docker items")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children(children)
                .into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(top_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(body)
                    .vertical_scrollbar(&self.scroll),
            )
            .child(self.docker_footer(cx))
    }

    fn docker_row(
        &self,
        idx: usize,
        item: &DockerItem,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (removed, remove_error) = {
            let scan = self.scan.read(cx);
            (
                scan.docker_is_removed(&item.id),
                scan.docker_remove_error(&item.id).map(str::to_string),
            )
        };
        let selectable = item.safety.selectable() && !removed;
        let checked = selectable && self.docker_selected.contains(&item.id);
        let checkbox_disabled =
            !selectable || matches!(self.mode, CleanupMode::Moving | CleanupMode::Confirm);
        let expanded = self.expanded.as_deref() == Some(item.id.as_str());

        let (pill_bg, pill_fg, pill_label) = match item.safety {
            DevSafety::Safe => {
                let (bg, fg) = palette(cx).safe;
                (rgb(bg).into(), rgb(fg).into(), item.safety.label())
            }
            DevSafety::Review => {
                let (bg, fg) = palette(cx).review;
                (rgb(bg).into(), rgb(fg).into(), item.safety.label())
            }
            DevSafety::Keep => (cx.theme().muted, cx.theme().muted_foreground, "View only"),
            DevSafety::Command | DevSafety::InUse => (
                cx.theme().muted,
                cx.theme().muted_foreground,
                item.safety.label(),
            ),
        };

        let subtitle = if removed {
            div()
                .truncate()
                .text_size(px(11.5))
                .text_color(rgb(palette(cx).moved))
                .child("✓ Removed")
        } else if let Some(err) = remove_error {
            div().text_size(px(11.5)).child(row_error(idx, err, cx))
        } else {
            div()
                .truncate()
                .text_size(px(11.5))
                .text_color(cx.theme().muted_foreground)
                .child(item.subtitle.clone())
        };

        let allocated = item
            .allocated_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "–".into());
        let reclaimable_label = if selectable {
            item.reclaimable_bytes
                .map(|r| format!("frees up to {}", format_bytes(r)))
        } else {
            None
        };

        let checkbox = {
            let id = item.id.clone();
            let outline = rgb(palette(cx).outline);
            div()
                .id(("docker-select", idx))
                .test_support()
                .role(Role::CheckBox)
                .aria_label(format!("Select {}", item.title))
                .aria_toggled(if checked {
                    Toggled::True
                } else {
                    Toggled::False
                })
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .w(px(16.0))
                .h(px(16.0))
                .rounded(px(4.0))
                .border_1()
                .map(|el| {
                    if checked {
                        el.bg(rgb(BLUE)).border_color(rgb(BLUE)).child(
                            Icon::from(AppIcon::Check)
                                .size(px(11.0))
                                .text_color(gpui_kit::white()),
                        )
                    } else {
                        el.border_color(outline)
                    }
                })
                .when(checkbox_disabled, |el| el.opacity(0.4))
                .when(!checkbox_disabled, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_docker_select(id.clone(), cx);
                        }))
                })
        };

        let expand_area = {
            let id = item.id.clone();
            div()
                .id(("docker-expand", idx))
                .test_support()
                .role(Role::Button)
                .aria_expanded(expanded)
                .aria_label(item.title.clone())
                .flex_1()
                .min_w_0()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_expand(id.clone(), cx);
                }))
                .child(
                    div()
                        .truncate()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(item.title.clone()),
                )
                .child(subtitle)
        };

        let drawer = expanded.then(|| self.docker_drawer(idx, item, cx));

        div()
            .id(("docker-row", idx))
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(cx.theme().table_row_border)
            .when(removed, |el| el.opacity(0.8))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .child(checkbox)
                    .child(expand_area)
                    .child(
                        div()
                            .flex_none()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(pill_bg)
                            .text_color(pill_fg)
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(pill_label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(108.0))
                            .text_right()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(allocated),
                            )
                            .children(reclaimable_label.map(|label| {
                                div()
                                    .text_size(px(10.5))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(label)
                            })),
                    ),
            )
            .children(drawer)
    }

    fn docker_drawer(
        &self,
        idx: usize,
        item: &DockerItem,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let prompt = match item.reference.as_deref() {
            Some(reference) if !reference.is_empty() && reference != item.title => format!(
                "What is Docker {} `{}` ({}), and is it safe to remove?",
                item.section.label().to_lowercase(),
                item.title,
                reference
            ),
            _ => format!(
                "What is Docker {} `{}`, and is it safe to remove?",
                item.section.label().to_lowercase(),
                item.title
            ),
        };
        let ask_button = small(("docker-ask-ai", idx))
            .outline()
            .border_color(rgb(palette(cx).outline))
            .icon(Icon::from(AppIcon::Sparkles))
            .label("Ask AI")
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(DeveloperEvent::AskAi {
                    prompt: prompt.clone(),
                });
            }));

        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pl(px(40.0))
            .pr(px(12.0))
            .pb(px(10.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(palette(cx).reason))
                    .child(item.explanation.clone()),
            )
            .children(item.reference.clone().map(|reference| {
                div()
                    .text_size(px(11.0))
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(rgb(GREY))
                    .child(reference)
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.0))
                    .pt(px(2.0))
                    .child(ask_button),
            )
    }

    fn docker_footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let trash_name = Os::current().trash_name();
        let (selected_count, selected_titles, reclaimable_sum) = {
            let selected_items = self.selected_docker_items(cx);
            let selected_count = selected_items.len();
            let titles: Vec<String> = selected_items
                .iter()
                .map(|item| item.title.clone())
                .collect();
            let sum: u64 = selected_items
                .iter()
                .map(|item| item.reclaimable_bytes.unwrap_or(0))
                .sum();
            (selected_count, titles, sum)
        };

        let base = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .min_h(px(52.0))
            .px(px(12.0))
            .py(px(9.0))
            .border_t_1();

        match self.mode {
            CleanupMode::Confirm => {
                let (bg, border) = palette(cx).confirm;
                let detail =
                    format!("Docker items do not go to the {trash_name} and cannot be restored.");
                let names = selected_titles.into_iter().enumerate().map(|(idx, title)| {
                    div()
                        .id(("confirm-name", idx))
                        .test_support()
                        .role(Role::ListItem)
                        .aria_label(title.clone())
                        .child(title)
                });
                let names = div()
                    .id("confirm-names")
                    .role(Role::List)
                    .aria_label("Items to remove")
                    .flex()
                    .flex_col()
                    .max_h(px(96.0))
                    .overflow_y_scroll()
                    .text_size(px(11.5))
                    .children(names);
                base.bg(rgb(bg))
                    .border_color(rgb(border))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(palette(cx).delete))
                                    .child(format!(
                                        "Permanently remove {}?",
                                        count_label(selected_count)
                                    )),
                            )
                            .child(names)
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(detail),
                            )
                            .child(reminder_line(cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("cancel-trash")
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| this.cancel_trash(cx))),
                            )
                            .child(
                                filled(Button::new("confirm-trash").small(), RED, 0xd70015, cx)
                                    .label("Remove")
                                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                        if event.click_count() > 1 {
                                            return;
                                        }
                                        this.confirm_trash(cx);
                                    })),
                            ),
                    )
            }
            CleanupMode::Moving => base.border_color(cx.theme().border).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(12.5))
                    .text_color(cx.theme().muted_foreground)
                    .child(Spinner::new().small().color(cx.theme().link))
                    .child(format!("Removing {}…", count_label(selected_count))),
            ),
            CleanupMode::DockerDone {
                removed,
                failed,
                disk_before,
                disk_after,
            } => {
                let (headline, color) = if removed > 0 {
                    let mut text = format!("✓ Removed {}", count_label(removed));
                    if failed > 0 {
                        text.push_str(&format!(" · {failed} failed"));
                    }
                    (text, rgb(palette(cx).moved))
                } else if failed > 0 {
                    (
                        format!("{failed} could not be removed"),
                        rgb(palette(cx).delete),
                    )
                } else {
                    ("No items removed".to_string(), rgb(GREY))
                };
                let subtitle = match (disk_before, disk_after) {
                    (Some(before), Some(after)) if before > after => format!(
                        "Disk image shrunk from {} to {}.",
                        format_bytes(before),
                        format_bytes(after)
                    ),
                    _ if removed > 0 => {
                        "Docker may take a moment to return disk space.".to_string()
                    }
                    _ => "See the error on each item above.".to_string(),
                };
                base.border_color(cx.theme().border).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(headline),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(cx.theme().muted_foreground)
                                .child(subtitle),
                        ),
                )
            }
            CleanupMode::Idle | CleanupMode::Done { .. } => {
                if selected_count == 0 {
                    base.border_color(cx.theme().border).child(
                        div()
                            .text_size(px(12.5))
                            .text_color(cx.theme().muted_foreground)
                            .child("Select items to remove"),
                    )
                } else {
                    base.border_color(cx.theme().border)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(format!("{} selected", count_label(selected_count))),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "Frees up to {}",
                                            format_bytes(reclaimable_sum)
                                        )),
                                ),
                        )
                        .child(
                            filled(Button::new("ask-trash").small(), RED, 0xd70015, cx)
                                .label("Remove…")
                                .on_click(cx.listener(|this, _, _, cx| this.ask_trash(cx))),
                        )
                }
            }
        }
    }

    fn group_panel(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (scanning, stopped, items, hidden, group_empty, has_safe) = {
            let scan = self.scan.read(cx);
            let (visible, hidden) = self.visible_items(cx);
            let has_safe = visible
                .iter()
                .any(|item| item.safety == DevSafety::Safe && !scan.is_moved(&item.id));
            let cloned: Vec<DevItem> = visible.into_iter().cloned().collect();
            (
                scan.scanning(),
                scan.stopped(),
                cloned,
                hidden,
                !scan.items().iter().any(|item| item.group == self.group),
                has_safe,
            )
        };
        let moving = self.mode == CleanupMode::Moving;

        let top_bar = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(12.0))
            .py(px(7.0))
            .bg(rgb(palette(cx).table_bar))
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(12.0))
                    .text_color(cx.theme().muted_foreground)
                    .when(scanning, |this| {
                        this.child(Spinner::new().small().color(cx.theme().link))
                    })
                    .child("Largest first"),
            )
            .child(
                Button::new("select-safe")
                    .link()
                    .compact()
                    .disabled(moving || !has_safe)
                    .label("Select safe items")
                    .on_click(cx.listener(|this, _, _, cx| this.select_safe(cx))),
            );

        let body: AnyElement = if items.is_empty() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.0))
                .py(px(28.0))
                .text_center()
                .text_size(px(12.5))
                .text_color(cx.theme().muted_foreground)
                .child(if !group_empty {
                    "No items match these filters."
                } else if scanning {
                    "Scanning…"
                } else if stopped {
                    "Nothing was found here before the scan stopped."
                } else {
                    "No items found in this group."
                })
                .into_any_element()
        } else {
            let mut rows: Vec<AnyElement> = items
                .iter()
                .enumerate()
                .map(|(idx, item)| self.row(idx, item, cx).into_any_element())
                .collect();
            if hidden > 0 {
                rows.push(
                    div()
                        .flex()
                        .justify_center()
                        .py(px(8.0))
                        .child(
                            Button::new("show-more")
                                .link()
                                .compact()
                                .label(format!("Show more ({hidden} not shown)"))
                                .on_click(cx.listener(|this, _, _, cx| this.show_more(cx))),
                        )
                        .into_any_element(),
                );
            }
            div()
                .id("dev-items")
                .role(Role::List)
                .aria_label(self.group.label())
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children(rows)
                .into_any_element()
        };

        let folders = (self.group == DevGroup::Projects).then(|| self.folders(cx));

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(top_bar)
            .child(self.filter_bar(cx))
            .children(folders)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(body)
                    .vertical_scrollbar(&self.scroll),
            )
            .child(self.footer(cx))
    }

    fn filter_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let filters = self.filters;
        let moving = self.mode == CleanupMode::Moving;
        let choice = |id: &'static str, label: &'static str, next: Filters| {
            Button::new(id)
                .ghost()
                .xsmall()
                .label(label)
                .role(Role::Tab)
                .selected(next == filters)
                .aria_selected(next == filters)
                .disabled(moving)
                .on_click(cx.listener(move |this, _, _, cx| this.set_filters(next, cx)))
        };
        let segmented = |id: &'static str, label: &'static str, choices: [Button; 3]| {
            div()
                .id(id)
                .role(Role::TabList)
                .aria_label(label)
                .flex()
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(7.0))
                .bg(rgb(palette(cx).tab_track))
                .children(choices)
        };
        let safety = |safety| Filters { safety, ..filters };
        let age = |age| Filters { age, ..filters };

        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(cx.theme().border)
            .child(segmented(
                "safety-filter",
                "Safety",
                [
                    choice("filter-all", "All", safety(SafetyFilter::All)),
                    choice("filter-safe", "Safe", safety(SafetyFilter::Safe)),
                    choice("filter-review", "Review", safety(SafetyFilter::Review)),
                ],
            ))
            .child(segmented(
                "age-filter",
                "Age",
                [
                    choice("age-any", "Any age", age(AgeFilter::Any)),
                    choice("age-week", "7+ days", age(AgeFilter::Week)),
                    choice("age-month", "30+ days", age(AgeFilter::Month)),
                ],
            ))
    }

    /// The folders added to the project search.
    fn folders(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let moving = self.mode == CleanupMode::Moving;
        let rows: Vec<_> = self
            .prefs
            .project_roots()
            .iter()
            .enumerate()
            .map(|(idx, folder)| {
                let remove = folder.clone();
                let shown = folder.display().to_string();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id(("root", idx))
                            .test_support()
                            .role(Role::Label)
                            .aria_label(shown.clone())
                            .min_w_0()
                            .truncate()
                            .text_color(cx.theme().muted_foreground)
                            .child(shown),
                    )
                    .child(
                        Button::new(("remove-root", idx))
                            .link()
                            .compact()
                            .xsmall()
                            .label("Remove")
                            .disabled(moving)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_folder(&remove, cx);
                            })),
                    )
            })
            .collect();

        div()
            .id("project-folders")
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(2.0))
            .max_h(px(110.0))
            .overflow_y_scroll()
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(cx.theme().border)
            .text_size(px(12.0))
            .children(rows)
            .child(
                div().flex().child(
                    Button::new("add-folder")
                        .link()
                        .compact()
                        .xsmall()
                        .label("Add folder…")
                        .disabled(moving)
                        .on_click(cx.listener(|this, _, _, cx| this.add_folders(cx))),
                ),
            )
    }

    fn row(&self, idx: usize, item: &DevItem, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (moved, move_error) = {
            let scan = self.scan.read(cx);
            (
                scan.is_moved(&item.id),
                scan.move_error(&item.id).map(str::to_string),
            )
        };
        let selectable = item.safety.selectable() && !moved;
        let checked = selectable && self.selected.contains(&item.id);
        let checkbox_disabled =
            !selectable || matches!(self.mode, CleanupMode::Moving | CleanupMode::Confirm);
        let expanded = self.expanded.as_deref() == Some(item.id.as_str());
        let os = Os::current();

        let (pill_bg, pill_fg) = match item.safety {
            DevSafety::Safe => {
                let (bg, fg) = palette(cx).safe;
                (rgb(bg).into(), rgb(fg).into())
            }
            DevSafety::Review => {
                let (bg, fg) = palette(cx).review;
                (rgb(bg).into(), rgb(fg).into())
            }
            DevSafety::Command | DevSafety::InUse | DevSafety::Keep => {
                (cx.theme().muted, cx.theme().muted_foreground)
            }
        };

        let subtitle = if moved {
            div()
                .truncate()
                .text_size(px(11.5))
                .text_color(rgb(palette(cx).moved))
                .child(format!("✓ Moved to {}", os.trash_name()))
        } else if let Some(err) = move_error {
            // Wraps, so the whole reason shows without opening the row.
            div().text_size(px(11.5)).child(row_error(idx, err, cx))
        } else {
            div()
                .truncate()
                .text_size(px(11.5))
                .text_color(cx.theme().muted_foreground)
                .child(item.subtitle.clone())
        };

        let allocated = item
            .allocated_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "–".into());
        let reclaimable_label = if selectable {
            match item.reclaimable {
                ReclaimableSize::AtLeast(n) => Some(format!("frees {}+", format_bytes(n))),
                ReclaimableSize::UpTo(n) => Some(format!("up to {}", format_bytes(n))),
                ReclaimableSize::Measuring if self.scan.read(cx).scanning() => {
                    Some("measuring…".into())
                }
                ReclaimableSize::Measuring => Some("size unknown".into()),
                ReclaimableSize::NotApplicable => None,
            }
        } else {
            None
        };

        let checkbox = {
            let id = item.id.clone();
            let outline = rgb(palette(cx).outline);
            div()
                .id(("select", idx))
                .test_support()
                .role(Role::CheckBox)
                .aria_label(format!("Select {}", item.title))
                .aria_toggled(if checked {
                    Toggled::True
                } else {
                    Toggled::False
                })
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .w(px(16.0))
                .h(px(16.0))
                .rounded(px(4.0))
                .border_1()
                .map(|el| {
                    if checked {
                        el.bg(rgb(BLUE)).border_color(rgb(BLUE)).child(
                            Icon::from(AppIcon::Check)
                                .size(px(11.0))
                                .text_color(gpui_kit::white()),
                        )
                    } else {
                        el.border_color(outline)
                    }
                })
                .when(checkbox_disabled, |el| el.opacity(0.4))
                .when(!checkbox_disabled, |el| {
                    el.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_select(id.clone(), cx);
                        }))
                })
        };

        let expand_area = {
            let id = item.id.clone();
            div()
                .id(("expand", idx))
                .test_support()
                .role(Role::Button)
                .aria_expanded(expanded)
                .aria_label(item.title.clone())
                .flex_1()
                .min_w_0()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_expand(id.clone(), cx);
                }))
                .child(
                    div()
                        .truncate()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(item.title.clone()),
                )
                .child(subtitle)
        };

        let drawer = expanded.then(|| self.drawer(idx, item, cx));

        div()
            .id(("dev-row", idx))
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(cx.theme().table_row_border)
            .when(moved, |el| el.opacity(0.8))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .child(checkbox)
                    .child(expand_area)
                    .child(
                        div()
                            .flex_none()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(pill_bg)
                            .text_color(pill_fg)
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(item.safety.label()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(108.0))
                            .text_right()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(allocated),
                            )
                            .children(reclaimable_label.map(|label| {
                                div()
                                    .text_size(px(10.5))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(label)
                            })),
                    ),
            )
            .children(drawer)
    }

    fn drawer(
        &self,
        idx: usize,
        item: &DevItem,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let os = Os::current();
        let copied = self.copied_id.as_deref() == Some(item.id.as_str());
        let copy_button = item.command.clone().map(|cmd| {
            let id = item.id.clone();
            let label = if copied {
                "Copied".to_string()
            } else {
                format!("Copy “{cmd}”")
            };
            small(("copy-cmd", idx))
                .outline()
                .border_color(rgb(palette(cx).outline))
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.copy_command(id.clone(), cmd.clone(), cx);
                }))
        });
        let reveal_button = item.path.clone().map(|path| {
            small(("reveal", idx))
                .outline()
                .border_color(rgb(palette(cx).outline))
                .icon(Icon::from(AppIcon::Reveal))
                .label(format!("Show in {}", os.file_manager()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.reveal(path.clone(), cx);
                }))
        });
        let ask_ai_button = item.path.clone().map(|path| {
            let prompt = format!(
                "What is `{path}` ({}), what created it, and is it safe to clean up?",
                item.title
            );
            small(("ask-ai", idx))
                .outline()
                .border_color(rgb(palette(cx).outline))
                .icon(Icon::from(AppIcon::Sparkles))
                .label("Ask AI")
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(DeveloperEvent::AskAi {
                        prompt: prompt.clone(),
                    });
                }))
        });
        let has_actions =
            copy_button.is_some() || reveal_button.is_some() || ask_ai_button.is_some();

        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pl(px(40.0))
            .pr(px(12.0))
            .pb(px(10.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(palette(cx).reason))
                    .child(item.explanation.clone()),
            )
            .children(item.path.clone().map(|path| {
                div()
                    .text_size(px(11.0))
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(rgb(GREY))
                    .child(path)
            }))
            .when(has_actions, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.0))
                        .pt(px(2.0))
                        .children(copy_button)
                        .children(reveal_button)
                        .children(ask_ai_button),
                )
            })
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let trash_name = Os::current().trash_name();
        let (selected_count, review_count, estimate) = {
            let selected_items = self.selected_in_group(cx);
            let mut estimate = Estimate::default();
            let mut review_count = 0;
            for item in &selected_items {
                estimate.add(item.reclaimable);
                review_count += usize::from(item.safety == DevSafety::Review);
            }
            (selected_items.len(), review_count, estimate)
        };
        let summary = estimate.summary(self.scan.read(cx).scanning());

        let base = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .min_h(px(52.0))
            .px(px(12.0))
            .py(px(9.0))
            .border_t_1();

        match self.mode {
            CleanupMode::Confirm => {
                let (bg, border) = palette(cx).confirm;
                let detail = if review_count > 0 {
                    format!(
                        "{review_count} marked Review. You can put them back until you empty the \
                         {trash_name}."
                    )
                } else {
                    format!("You can put them back until you empty the {trash_name}.")
                };
                base.bg(rgb(bg))
                    .border_color(rgb(border))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(palette(cx).delete))
                                    .child(format!(
                                        "Move {} to the {trash_name}?",
                                        count_label(selected_count)
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(detail),
                            )
                            .child(reminder_line(cx))
                            .child(estimate_line(summary, cx)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("cancel-trash")
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| this.cancel_trash(cx))),
                            )
                            .child(
                                filled(Button::new("confirm-trash").small(), RED, 0xd70015, cx)
                                    .label(format!("Move to {trash_name}"))
                                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                        if event.click_count() > 1 {
                                            return;
                                        }
                                        this.confirm_trash(cx);
                                    })),
                            ),
                    )
            }
            CleanupMode::Moving => base.border_color(cx.theme().border).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(12.5))
                    .text_color(cx.theme().muted_foreground)
                    .child(Spinner::new().small().color(cx.theme().link))
                    .child(format!(
                        "Moving {} to the {trash_name}…",
                        count_label(selected_count)
                    )),
            ),
            CleanupMode::Done {
                moved,
                failed,
                freed,
            } => {
                let (headline, color) = if moved > 0 {
                    let mut text = format!("✓ Moved {} to {trash_name}", count_label(moved));
                    if failed > 0 {
                        text.push_str(&format!(" · {failed} could not be moved"));
                    }
                    (text, rgb(palette(cx).moved))
                } else if failed > 0 {
                    (
                        format!("{failed} could not be moved to {trash_name}"),
                        rgb(palette(cx).delete),
                    )
                } else {
                    ("No items moved".to_string(), rgb(GREY))
                };
                let subtitle = if moved > 0 {
                    freed.after_move(trash_name)
                } else {
                    "See the error on each item above.".to_string()
                };
                base.border_color(cx.theme().border).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(headline),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(cx.theme().muted_foreground)
                                .child(subtitle),
                        ),
                )
            }
            CleanupMode::Idle | CleanupMode::DockerDone { .. } => {
                if selected_count == 0 {
                    base.border_color(cx.theme().border).child(
                        div()
                            .text_size(px(12.5))
                            .text_color(cx.theme().muted_foreground)
                            .child("Select items to clean up"),
                    )
                } else {
                    base.border_color(cx.theme().border)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(format!("{} selected", count_label(selected_count))),
                                )
                                .child(estimate_line(summary, cx)),
                        )
                        .child(
                            filled(Button::new("ask-trash").small(), RED, 0xd70015, cx)
                                .label(format!("Move to {trash_name}…"))
                                .on_click(cx.listener(|this, _, _, cx| this.ask_trash(cx))),
                        )
                }
            }
        }
    }
}

fn small(id: impl Into<ElementId>) -> Button {
    Button::new(id).xsmall().h(px(24.0)).px(px(8.0))
}

fn reminder_line(cx: &App) -> impl IntoElement + use<> {
    div()
        .id("confirm-reminder")
        .test_support()
        .role(Role::Paragraph)
        .aria_label(disclaimer::REMINDER)
        .text_size(px(11.5))
        .text_color(cx.theme().muted_foreground)
        .child(disclaimer::REMINDER)
}

fn estimate_line(summary: String, cx: &App) -> impl IntoElement + use<> {
    div()
        .id("estimate")
        .test_support()
        .role(Role::Label)
        .aria_label(SharedString::from(summary.clone()))
        .text_size(px(11.5))
        .text_color(cx.theme().muted_foreground)
        .child(summary)
}

/// Why this row could not be removed.
fn row_error(idx: usize, error: String, cx: &App) -> impl IntoElement + use<> {
    div()
        .id(("row-error", idx))
        .test_support()
        .role(Role::Label)
        .aria_label(SharedString::from(error.clone()))
        .text_color(rgb(palette(cx).delete))
        .child(error)
}

fn count_label(count: usize) -> String {
    if count == 1 {
        "1 item".to_string()
    } else {
        format!("{count} items")
    }
}

impl Render for DeveloperView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel_content: AnyElement = if self.group == DevGroup::Docker {
            self.docker_panel(cx).into_any_element()
        } else {
            self.group_panel(cx).into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(self.heading(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .gap(px(12.0))
                    .child(self.rail(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .child(panel_content),
                    ),
            )
    }
}
