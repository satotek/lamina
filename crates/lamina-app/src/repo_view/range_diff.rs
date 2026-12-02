//! Commit-by-commit range-diff view: compares an old and new commit range
//! sharing a common base, showing paired/unpaired commits beside the diff of
//! their patches (or a commit's own patch for added/removed/unchanged entries).
//!
//! Range-diff calculation and per-entry patch diffing run off the UI thread on
//! GPUI's background executor. Monotonic epochs discard stale replies if the
//! user selects another entry, re-opens the view, or closes it while a task is
//! in flight.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Axis, Context, Entity, FontWeight, IntoElement, ParentElement, Styled, Task,
    UniformListScrollHandle, Window, div, px, relative, uniform_list,
};
use gpui_component::ActiveTheme as _;
use gpui_kit_assets::IconName;
use lamina_core::diff::{DiffLine, DiffOptions, LineKind};
use lamina_core::range_diff::{
    self, CommitPatchFile, CommitRange, RangeDiff, RangeDiffEntry, ResolvedBase,
};
use lamina_core::repo::Repo;
use lamina_core::{HeadInfo, Oid, ReflogEntry};

use super::split::{self, files_fraction};
use super::{RepoView, history_diff_options};
use crate::data;
use crate::diff_view::{self, DiffColors, Row as DiffRow};
use crate::scrollbar::WithScrollbar as _;
use crate::style::Design;
use crate::ui::{self, BadgeTone, ButtonSize, split_handle};
use crate::worktree_panel::MainMode;

/// Resolved inputs for opening a range-diff view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RangeDiffTarget {
    pub(crate) old_tip: Oid,
    pub(crate) new_tip: Oid,
    pub(crate) old_label: String,
    pub(crate) new_label: String,
    pub(crate) base: ResolvedBase,
}

/// State of the range-diff view while open.
pub(crate) struct RangeDiffView {
    /// The main mode that was active when this view opened, so switching tabs
    /// in the rail discards it while closing returns to where the user came
    /// from (History or Reflog).
    pub(crate) origin_mode: MainMode,
    target: RangeDiffTarget,
    repo_path: PathBuf,
    epoch: u64,
    detail_epoch: u64,
    _load_task: Option<Task<()>>,
    _detail_task: Option<Task<()>>,
    result: Option<Arc<RangeDiff>>,
    entries: Rc<Vec<RangeDiffEntry>>,
    error: Option<String>,
    selected: Option<usize>,
    diff_loading: bool,
    diff_rows: Rc<Vec<DiffRow>>,
    diff_error: Option<String>,
    list_scroll: UniformListScrollHandle,
    diff_scroll: UniformListScrollHandle,
}

impl RangeDiffView {
    fn new(origin_mode: MainMode, target: RangeDiffTarget, repo_path: PathBuf) -> Self {
        Self {
            origin_mode,
            target,
            repo_path,
            epoch: 0,
            detail_epoch: 0,
            _load_task: None,
            _detail_task: None,
            result: None,
            entries: Rc::new(Vec::new()),
            error: None,
            selected: None,
            diff_loading: false,
            diff_rows: Rc::new(Vec::new()),
            diff_error: None,
            list_scroll: UniformListScrollHandle::default(),
            diff_scroll: UniformListScrollHandle::default(),
        }
    }

    fn selected_entry(&self) -> Option<&RangeDiffEntry> {
        self.selected.and_then(|index| self.entries.get(index))
    }
}

// ---------------------------------------------------------------------------
// Menu availability rules (pure, testable without a window).
// ---------------------------------------------------------------------------

/// Why "Compare with previous position (range-diff)" is unavailable, or `None`
/// when it can run.
pub(crate) fn branch_previous_blocked(
    repo_open: bool,
    local_repo: bool,
    busy: bool,
    tip: Option<Oid>,
    previous: Option<Oid>,
    base: Option<&ResolvedBase>,
) -> Option<String> {
    if !repo_open {
        return Some(t!("compare.no_repository").to_string());
    }
    if !local_repo {
        return Some(t!("remote_repo.unavailable").to_string());
    }
    if busy {
        return Some(t!("compare.busy").to_string());
    }
    if tip.is_none() {
        return Some(t!("compare.no_commit").to_string());
    }
    if previous.is_none() {
        return Some(t!("range_diff.reason.no_previous").to_string());
    }
    if base.is_none() {
        return Some(t!("range_diff.reason.no_base").to_string());
    }
    None
}

/// Why "Range-diff against current" is unavailable on a reflog row, or `None`
/// when it can run.
pub(crate) fn reflog_against_current_blocked(
    repo_open: bool,
    local_repo: bool,
    current: Option<Oid>,
    old_tip: Option<Oid>,
    base: Option<&ResolvedBase>,
) -> Option<String> {
    if !repo_open {
        return Some(t!("compare.no_repository").to_string());
    }
    if !local_repo {
        return Some(t!("remote_repo.unavailable").to_string());
    }
    if current.is_none() {
        return Some(t!("compare.no_commit").to_string());
    }
    if old_tip.is_none() {
        return Some(t!("range_diff.reason.no_previous").to_string());
    }
    if base.is_none() {
        return Some(t!("range_diff.reason.no_base").to_string());
    }
    None
}

/// Picks the old tip for a reflog entry compared against `current`.
///
/// Older rows represent their `new_id` commit; the newest row already sits at
/// `current`, so it compares from its `old_id` (the position before that
/// action). Returns `None` when no distinct prior commit exists.
pub(crate) fn reflog_old_tip(entry: &ReflogEntry, current: Oid) -> Option<Oid> {
    if !entry.new_id.is_null() && entry.new_id != current {
        Some(entry.new_id)
    } else if !entry.old_id.is_null() && entry.old_id != current {
        Some(entry.old_id)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// RepoView integration.
// ---------------------------------------------------------------------------

impl RepoView {
    /// Resolves the target or disabled reason for a local branch's
    /// "Compare with previous position (range-diff)" menu entry.
    pub(crate) fn branch_range_diff_plan(
        &self,
        branch: &str,
        busy: bool,
    ) -> (Option<RangeDiffTarget>, Option<String>) {
        let Some(session) = self.session.as_ref() else {
            return (
                None,
                branch_previous_blocked(false, false, busy, None, None, None),
            );
        };
        let location = session.location();
        let Some(local_path) = location.local_path() else {
            return (
                None,
                branch_previous_blocked(true, false, busy, None, None, None),
            );
        };
        if busy {
            return (
                None,
                branch_previous_blocked(true, true, true, None, None, None),
            );
        }
        let tip = self.compare_branch_tip(branch);
        let Some(tip_oid) = tip else {
            return (
                None,
                branch_previous_blocked(true, true, false, None, None, None),
            );
        };
        let Ok(repo) = Repo::open(local_path) else {
            return (
                None,
                branch_previous_blocked(true, true, false, Some(tip_oid), None, None),
            );
        };
        let previous = range_diff::previous_branch_tip(&repo, branch)
            .ok()
            .flatten();
        let base = if previous.is_some() {
            range_diff::resolve_base(&repo, Some(branch), tip_oid)
                .ok()
                .flatten()
        } else {
            None
        };
        let blocked =
            branch_previous_blocked(true, true, false, Some(tip_oid), previous, base.as_ref());
        match (blocked, previous, base) {
            (None, Some(old_tip), Some(base)) => (
                Some(RangeDiffTarget {
                    old_tip,
                    new_tip: tip_oid,
                    old_label: format!("{branch}@{{1}}"),
                    new_label: branch.to_owned(),
                    base,
                }),
                None,
            ),
            (reason, _, _) => (None, reason),
        }
    }

    /// Resolves the target or disabled reason for a reflog row's
    /// "Range-diff against current" menu entry.
    pub(crate) fn reflog_range_diff_plan(
        &self,
        entry: &ReflogEntry,
    ) -> (Option<RangeDiffTarget>, Option<String>) {
        let Some(session) = self.session.as_ref() else {
            return (
                None,
                reflog_against_current_blocked(false, false, None, None, None),
            );
        };
        let location = session.location();
        let Some(local_path) = location.local_path() else {
            return (
                None,
                reflog_against_current_blocked(true, false, None, None, None),
            );
        };

        let (branch, current, new_label) = if entry.reference == "HEAD" {
            let head_branch = match session.snapshot().head.as_ref() {
                Some(HeadInfo::Branch { short_name, .. }) => Some(short_name.clone()),
                _ => None,
            };
            let label = head_branch.clone().unwrap_or_else(|| "HEAD".to_owned());
            (head_branch, self.compare_head(), label)
        } else {
            (
                Some(entry.reference.clone()),
                self.compare_branch_tip(&entry.reference),
                entry.reference.clone(),
            )
        };

        let Some(current_oid) = current else {
            return (
                None,
                reflog_against_current_blocked(true, true, None, None, None),
            );
        };
        let old_tip = reflog_old_tip(entry, current_oid);
        let Some(old_oid) = old_tip else {
            return (
                None,
                reflog_against_current_blocked(true, true, Some(current_oid), None, None),
            );
        };

        let Ok(repo) = Repo::open(local_path) else {
            return (
                None,
                reflog_against_current_blocked(true, true, Some(current_oid), Some(old_oid), None),
            );
        };
        let base = range_diff::resolve_base(&repo, branch.as_deref(), current_oid)
            .ok()
            .flatten();
        let blocked = reflog_against_current_blocked(
            true,
            true,
            Some(current_oid),
            Some(old_oid),
            base.as_ref(),
        );
        match (blocked, base) {
            (None, Some(base)) => (
                Some(RangeDiffTarget {
                    old_tip: old_oid,
                    new_tip: current_oid,
                    old_label: data::short_oid(old_oid),
                    new_label,
                    base,
                }),
                None,
            ),
            (reason, _) => (None, reason),
        }
    }

    /// Opens the range-diff view for `target` and starts computing entries off
    /// the UI thread.
    pub(crate) fn open_range_diff(
        &mut self,
        target: RangeDiffTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo_path) = self
            .session
            .as_ref()
            .and_then(|session| session.location().local_path().map(PathBuf::from))
        else {
            return;
        };
        self.discard_file_history();
        self.discard_compare();
        let origin_mode = self.mode;
        self.range_diff = Some(RangeDiffView::new(origin_mode, target, repo_path));
        self.start_range_diff(cx);
        self.focus_root(window, cx);
        self.notify_if_active(cx);
    }

    /// Closes the range-diff view and returns focus to the underlying view.
    pub(crate) fn close_range_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.range_diff.is_none() {
            return;
        }
        self.range_diff = None;
        self.focus_root(window, cx);
        self.notify_if_active(cx);
    }

    /// Drops the range-diff view and cancels any background tasks when another
    /// main view takes over.
    pub(crate) fn discard_range_diff(&mut self) {
        self.range_diff = None;
    }

    /// Up/Down while the range-diff view is open: walks its commit entries.
    pub(crate) fn step_range_diff_entry(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(rd) = self.range_diff.as_ref() else {
            return;
        };
        let count = rd.entries.len();
        if count == 0 {
            return;
        }
        let position = rd.selected.map_or(0, |index| {
            (index as isize + delta).clamp(0, count as isize - 1) as usize
        });
        rd.list_scroll
            .scroll_to_item(position, gpui::ScrollStrategy::Center);
        self.select_range_diff_entry(position, cx);
    }

    fn start_range_diff(&mut self, cx: &mut Context<Self>) {
        let Some(rd) = self.range_diff.as_mut() else {
            return;
        };
        rd.epoch = rd.epoch.wrapping_add(1);
        let epoch = rd.epoch;
        let repo_path = rd.repo_path.clone();
        let old_range = CommitRange::new(rd.target.base.oid, rd.target.old_tip);
        let new_range = CommitRange::new(rd.target.base.oid, rd.target.new_tip);

        rd.result = None;
        rd.entries = Rc::new(Vec::new());
        rd.error = None;
        rd.selected = None;
        rd.diff_loading = false;
        rd.diff_rows = Rc::new(Vec::new());
        rd.diff_error = None;
        rd._detail_task = None;

        let task = cx.spawn(async move |this, cx| {
            let computed = cx
                .background_executor()
                .spawn(async move {
                    let repo = Repo::open(&repo_path)?;
                    range_diff::compute(&repo, old_range, new_range).map(Arc::new)
                })
                .await
                .map_err(|error| error.to_string());

            let _ = this.update(cx, |this, cx| {
                let Some(rd) = this.range_diff.as_mut() else {
                    return;
                };
                if rd.epoch != epoch {
                    return;
                }
                match computed {
                    Ok(diff) => {
                        let first = (!diff.entries.is_empty()).then_some(0);
                        rd.entries = Rc::new(diff.entries.clone());
                        rd.result = Some(diff);
                        rd.error = None;
                        rd.selected = first;
                        if first.is_some() {
                            this.request_range_diff_detail(cx);
                        }
                    }
                    Err(error) => {
                        rd.result = None;
                        rd.entries = Rc::new(Vec::new());
                        rd.error = Some(error);
                    }
                }
                this.notify_if_active(cx);
            });
        });

        if let Some(rd) = self.range_diff.as_mut() {
            rd._load_task = Some(task);
        }
    }

    fn select_range_diff_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(rd) = self.range_diff.as_mut() else {
            return;
        };
        if index >= rd.entries.len() {
            return;
        }
        if rd.selected == Some(index) && (!rd.diff_loading && rd.diff_error.is_none()) {
            return;
        }
        rd.selected = Some(index);
        self.request_range_diff_detail(cx);
    }

    /// Lazily computes the selected entry's diff (diff of two patches for
    /// `Modified`, or the commit's own patch for `Added`/`Removed`/`Unchanged`)
    /// off the UI thread.
    pub(super) fn request_range_diff_detail(&mut self, cx: &mut Context<Self>) {
        let options = history_diff_options(cx);
        let Some(rd) = self.range_diff.as_mut() else {
            return;
        };
        let Some(entry) = rd.selected_entry().cloned() else {
            rd.diff_loading = false;
            rd.diff_rows = Rc::new(Vec::new());
            rd.diff_error = None;
            rd._detail_task = None;
            self.notify_if_active(cx);
            return;
        };
        let Some(result) = rd.result.clone() else {
            return;
        };

        rd.detail_epoch = rd.detail_epoch.wrapping_add(1);
        let epoch = rd.epoch;
        let detail_epoch = rd.detail_epoch;
        let repo_path = rd.repo_path.clone();

        rd.diff_loading = true;
        rd.diff_rows = Rc::new(Vec::new());
        rd.diff_error = None;

        let task = cx.spawn(async move |this, cx| {
            let computed = cx
                .background_executor()
                .spawn(async move { compute_entry_rows(&repo_path, &result, &entry, &options) })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Some(rd) = this.range_diff.as_mut() else {
                    return;
                };
                if rd.epoch != epoch || rd.detail_epoch != detail_epoch {
                    return;
                }
                rd.diff_loading = false;
                match computed {
                    Ok(rows) => {
                        rd.diff_rows = Rc::new(rows);
                        rd.diff_error = None;
                    }
                    Err(error) => {
                        rd.diff_rows = Rc::new(Vec::new());
                        rd.diff_error = Some(error);
                    }
                }
                this.notify_if_active(cx);
            });
        });

        if let Some(rd) = self.range_diff.as_mut() {
            rd._detail_task = Some(task);
        }
        self.notify_if_active(cx);
    }

    /// Renders the range-diff view filling the main content area.
    pub(crate) fn range_diff_view(
        &self,
        entity: Entity<Self>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(rd) = self.range_diff.as_ref() else {
            return div().into_any_element();
        };
        let design = Design::new(cx.theme(), crate::settings::Settings::get(cx));
        let diff_colors = DiffColors::from_design(&design);

        let header = self.range_diff_header(rd, entity.clone(), &design);
        let list = self.range_diff_entry_list(rd, entity.clone(), &design);
        let diff = self.range_diff_detail_pane(rd, &design, &diff_colors, cx);

        let mut left = div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .min_h_0()
            .min_w_0()
            .border_r_1()
            .border_color(design.border)
            .bg(design.panel);
        left = match self.details_column_width(cx) {
            Some(width) => left.w(px(width)),
            None => left.flex_basis(relative(files_fraction(cx))),
        };
        left = left.child(list);

        let drag_entity = entity.clone();
        let reset_entity = entity;
        let extent = self.splits.details.clone();
        left = left.child(split_handle(
            "range-diff-split-handle",
            Axis::Horizontal,
            move |event, _window, cx| {
                let Some(area) = extent.get() else {
                    return;
                };
                let fraction = area.fraction_at(event.event.position.x);
                drag_entity.update(cx, |this, cx| {
                    this.set_files_fraction(fraction, area.size(), cx);
                });
            },
            move |_event, _window, cx| {
                reset_entity.update(cx, |this, cx| this.reset_files_fraction(cx));
            },
        ));

        let measured_cell = self.splits.details.clone();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .bg(design.background)
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .on_children_prepainted(move |bounds: Vec<gpui::Bounds<gpui::Pixels>>, _, _| {
                        if let Some(area) = split::measure(&bounds, Axis::Horizontal) {
                            measured_cell.set(Some(area));
                        }
                    })
                    .child(left)
                    .child(diff),
            )
            .into_any_element()
    }

    fn range_diff_header(
        &self,
        rd: &RangeDiffView,
        entity: Entity<Self>,
        design: &Design,
    ) -> AnyElement {
        let close = {
            let entity = entity.clone();
            ui::icon_button("range-diff-close", IconName::Close)
                .size(ButtonSize::Tiny)
                .ghost()
                .tooltip(t!("range_diff.close_tooltip").to_string())
                .on_click(move |_, window, cx| {
                    entity.update(cx, |this, cx| this.close_range_diff(window, cx));
                })
        };

        let render_side = |label: &str, oid: Oid| {
            let short = data::short_oid(oid);
            let mut block = div().flex().items_center().gap_1().min_w_0().child(
                div()
                    .flex_none()
                    .max_w(design.px(160.0))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(label.to_owned()),
            );
            if label != short {
                block = block.child(
                    div()
                        .flex_none()
                        .font_family(design.mono.clone())
                        .text_size(design.px(10.5))
                        .text_color(design.muted)
                        .child(short),
                );
            }
            block.into_any_element()
        };

        let base_label = t!(
            "range_diff.base_badge",
            reference = rd.target.base.source_ref,
            oid = data::short_oid(rd.target.base.oid)
        )
        .to_string();
        let base_badge = ui::status_badge(base_label, BadgeTone::Neutral, design);

        let counts = range_diff_summary_counts(rd, design);

        div()
            .flex()
            .items_center()
            .gap_2()
            .h(design.px(40.0))
            .flex_none()
            .px_3()
            .bg(design.chrome)
            .border_b_1()
            .border_color(design.border)
            .child(close)
            .child(
                div()
                    .flex_none()
                    .text_size(design.px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("range_diff.title").to_string()),
            )
            .child(render_side(&rd.target.old_label, rd.target.old_tip))
            .child(div().flex_none().text_color(design.muted).child("→"))
            .child(render_side(&rd.target.new_label, rd.target.new_tip))
            .child(base_badge)
            .child(div().flex_1())
            .children(counts)
            .into_any_element()
    }

    fn range_diff_entry_list(
        &self,
        rd: &RangeDiffView,
        entity: Entity<Self>,
        design: &Design,
    ) -> AnyElement {
        if let Some(error) = &rd.error {
            return ui::message(error.clone(), design.remove_text, design).into_any_element();
        }
        if rd.result.is_none() {
            return ui::loading_state(t!("range_diff.computing").to_string(), design)
                .into_any_element();
        }
        if rd.entries.is_empty() {
            return ui::empty_state(t!("range_diff.no_commits").to_string(), design)
                .into_any_element();
        }

        let entries = Rc::clone(&rd.entries);
        let selected = rd.selected;
        let list_design = design.clone();
        let count = entries.len();
        uniform_list("range-diff-entries", count, move |range, _window, _cx| {
            range
                .map(|index| {
                    let entity = entity.clone();
                    let entry = &entries[index];
                    let row = ui::list_row(
                        ("range-diff-entry", index),
                        ui::RowState::NORMAL.selected(selected == Some(index)),
                        &list_design,
                    )
                    .gap_2()
                    .px_3()
                    .child(ui::status_badge(
                        entry.marker(),
                        entry_tone(entry),
                        &list_design,
                    ))
                    .child(
                        div()
                            .flex_none()
                            .font_family(list_design.mono.clone())
                            .text_size(list_design.px(10.5))
                            .text_color(list_design.muted)
                            .child(entry_ids_label(entry)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(entry.subject().to_owned()),
                    );
                    row.cursor_pointer()
                        .on_click(move |_event, _window, cx| {
                            entity.update(cx, |this, cx| this.select_range_diff_entry(index, cx));
                        })
                        .into_any_element()
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&rd.list_scroll)
        .with_scrollbar(&rd.list_scroll)
        .flex_1()
        .min_h_0()
        .into_any_element()
    }

    fn range_diff_detail_pane(
        &self,
        rd: &RangeDiffView,
        design: &Design,
        diff_colors: &DiffColors,
        cx: &mut App,
    ) -> AnyElement {
        let (title, badge) = match rd.selected_entry() {
            Some(entry) => (
                format!("{}  {}", entry_ids_label(entry), entry.subject()),
                Some(ui::status_badge(
                    entry_kind_label(entry),
                    entry_tone(entry),
                    design,
                )),
            ),
            None => (t!("range_diff.no_entry_selected").to_string(), None),
        };

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .h(design.px(36.0))
            .flex_none()
            .px_3p5()
            .bg(design.chrome)
            .border_b_1()
            .border_color(design.border)
            .text_size(design.px(11.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .children(badge)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(design.mono.clone())
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(!rd.diff_rows.is_empty(), |row| {
                        row.child(crate::diff_view::wrap_toggle(
                            "range-diff-toggle-wrap-lines",
                            cx,
                        ))
                    }),
            );

        let body = if let Some(error) = &rd.diff_error {
            ui::message(error.clone(), design.remove_text, design).into_any_element()
        } else if rd.selected.is_none() {
            ui::message(
                t!("range_diff.select_entry").to_string(),
                design.muted,
                design,
            )
            .into_any_element()
        } else if rd.diff_loading {
            ui::loading_state(t!("worktree.computing_diff").to_string(), design).into_any_element()
        } else if rd.diff_rows.is_empty() {
            ui::message(
                t!("range_diff.no_patch_changes").to_string(),
                design.muted,
                design,
            )
            .into_any_element()
        } else {
            diff_view::diff_list(
                diff_view::DiffList {
                    id: "range-diff-diff",
                    rows: Rc::clone(&rd.diff_rows),
                    view: None,
                    colors: *diff_colors,
                    mono: design.mono.clone(),
                    scroll: &rd.diff_scroll,
                    on_gap: None,
                },
                cx,
            )
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(header)
            .child(body)
            .into_any_element()
    }
}

fn compute_entry_rows(
    repo_path: &Path,
    range_diff: &RangeDiff,
    entry: &RangeDiffEntry,
    options: &DiffOptions,
) -> Result<Vec<DiffRow>, String> {
    match entry {
        RangeDiffEntry::Modified { old, new } => {
            let files = range_diff
                .patch_diff_files(old.id, new.id, options)
                .ok_or_else(|| "commit patch not found".to_owned())?;
            Ok(commit_patch_rows(&files))
        }
        RangeDiffEntry::Unchanged { new, .. } | RangeDiffEntry::Added { new } => {
            let repo = Repo::open(repo_path).map_err(|error| error.to_string())?;
            let files = range_diff::commit_patch_files(&repo, new.id, options)
                .map_err(|error| error.to_string())?;
            Ok(commit_patch_rows(&files))
        }
        RangeDiffEntry::Removed { old } => {
            let repo = Repo::open(repo_path).map_err(|error| error.to_string())?;
            let files = range_diff::commit_patch_files(&repo, old.id, options)
                .map_err(|error| error.to_string())?;
            Ok(commit_patch_rows(&files))
        }
    }
}

fn commit_patch_rows(files: &[CommitPatchFile]) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    for file in files {
        for header in &file.header_lines {
            rows.push(DiffRow::Context(DiffLine {
                kind: LineKind::Context,
                old_lineno: None,
                new_lineno: None,
                content: header.clone(),
                no_newline_at_eof: false,
                emphasis: Vec::new(),
            }));
        }
        rows.extend(diff_view::flatten(&file.diff));
    }
    rows
}

fn entry_tone(entry: &RangeDiffEntry) -> BadgeTone {
    match entry {
        RangeDiffEntry::Unchanged { .. } => BadgeTone::Neutral,
        RangeDiffEntry::Modified { .. } => BadgeTone::Warning,
        RangeDiffEntry::Removed { .. } => BadgeTone::Danger,
        RangeDiffEntry::Added { .. } => BadgeTone::Accent,
    }
}

fn entry_kind_label(entry: &RangeDiffEntry) -> String {
    match entry {
        RangeDiffEntry::Unchanged { .. } => t!("range_diff.kind.unchanged").to_string(),
        RangeDiffEntry::Modified { .. } => t!("range_diff.kind.modified").to_string(),
        RangeDiffEntry::Removed { .. } => t!("range_diff.kind.removed").to_string(),
        RangeDiffEntry::Added { .. } => t!("range_diff.kind.added").to_string(),
    }
}

fn entry_ids_label(entry: &RangeDiffEntry) -> String {
    match entry {
        RangeDiffEntry::Unchanged { old, new } | RangeDiffEntry::Modified { old, new } => {
            format!("{} → {}", old.short_id, new.short_id)
        }
        RangeDiffEntry::Removed { old } => format!("{} → —", old.short_id),
        RangeDiffEntry::Added { new } => format!("— → {}", new.short_id),
    }
}

fn range_diff_summary_counts(rd: &RangeDiffView, design: &Design) -> Option<AnyElement> {
    let result = rd.result.as_ref()?;
    let mut modified = 0usize;
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut unchanged = 0usize;
    for entry in &result.entries {
        match entry {
            RangeDiffEntry::Unchanged { .. } => unchanged += 1,
            RangeDiffEntry::Modified { .. } => modified += 1,
            RangeDiffEntry::Removed { .. } => removed += 1,
            RangeDiffEntry::Added { .. } => added += 1,
        }
    }

    let mut row = div()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .text_size(design.px(11.0))
        .text_color(design.muted);
    if modified > 0 {
        row = row.child(
            div()
                .text_color(design.tag_text)
                .child(t!("range_diff.count.modified", count = modified).to_string()),
        );
    }
    if added > 0 {
        row = row.child(
            div()
                .text_color(design.add_text)
                .child(t!("range_diff.count.added", count = added).to_string()),
        );
    }
    if removed > 0 {
        row = row.child(
            div()
                .text_color(design.remove_text)
                .child(t!("range_diff.count.removed", count = removed).to_string()),
        );
    }
    if unchanged > 0 {
        row = row.child(t!("range_diff.count.unchanged", count = unchanged).to_string());
    }
    Some(row.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::bind;
    use crate::repo_view::Launch;
    use crate::settings::Settings;
    use gpui::{QuitMode, TestAppContext, VisualTestContext};
    use lamina_core::ReflogKind;

    fn oid(byte: u8) -> Oid {
        let mut bytes = [0u8; 20];
        bytes[19] = byte;
        Oid::from(bytes)
    }

    fn base() -> ResolvedBase {
        ResolvedBase {
            oid: oid(1),
            source_ref: "main".to_owned(),
            from_upstream: false,
        }
    }

    #[test]
    fn branch_previous_blocked_reports_each_unavailable_reason() {
        let b = base();
        assert_eq!(
            branch_previous_blocked(false, true, false, Some(oid(2)), Some(oid(1)), Some(&b)),
            Some(t!("compare.no_repository").to_string())
        );
        assert_eq!(
            branch_previous_blocked(true, false, false, Some(oid(2)), Some(oid(1)), Some(&b)),
            Some(t!("remote_repo.unavailable").to_string())
        );
        assert_eq!(
            branch_previous_blocked(true, true, true, Some(oid(2)), Some(oid(1)), Some(&b)),
            Some(t!("compare.busy").to_string())
        );
        assert_eq!(
            branch_previous_blocked(true, true, false, None, Some(oid(1)), Some(&b)),
            Some(t!("compare.no_commit").to_string())
        );
        assert_eq!(
            branch_previous_blocked(true, true, false, Some(oid(2)), None, Some(&b)),
            Some(t!("range_diff.reason.no_previous").to_string())
        );
        assert_eq!(
            branch_previous_blocked(true, true, false, Some(oid(2)), Some(oid(1)), None),
            Some(t!("range_diff.reason.no_base").to_string())
        );
        assert_eq!(
            branch_previous_blocked(true, true, false, Some(oid(2)), Some(oid(1)), Some(&b)),
            None
        );
    }

    #[test]
    fn reflog_against_current_blocked_reports_each_unavailable_reason() {
        let b = base();
        assert_eq!(
            reflog_against_current_blocked(false, true, Some(oid(2)), Some(oid(1)), Some(&b)),
            Some(t!("compare.no_repository").to_string())
        );
        assert_eq!(
            reflog_against_current_blocked(true, false, Some(oid(2)), Some(oid(1)), Some(&b)),
            Some(t!("remote_repo.unavailable").to_string())
        );
        assert_eq!(
            reflog_against_current_blocked(true, true, None, Some(oid(1)), Some(&b)),
            Some(t!("compare.no_commit").to_string())
        );
        assert_eq!(
            reflog_against_current_blocked(true, true, Some(oid(2)), None, Some(&b)),
            Some(t!("range_diff.reason.no_previous").to_string())
        );
        assert_eq!(
            reflog_against_current_blocked(true, true, Some(oid(2)), Some(oid(1)), None),
            Some(t!("range_diff.reason.no_base").to_string())
        );
        assert_eq!(
            reflog_against_current_blocked(true, true, Some(oid(2)), Some(oid(1)), Some(&b)),
            None
        );
    }

    #[test]
    fn reflog_old_tip_uses_new_id_for_older_rows_and_old_id_for_current_row() {
        let current = oid(3);
        let older_entry = ReflogEntry {
            reference: "HEAD".to_owned(),
            old_id: oid(1),
            new_id: oid(2),
            committer_name: "Test".to_owned(),
            committer_email: "test@example.invalid".to_owned(),
            time: 0,
            message: "commit: prev".to_owned(),
            kind: ReflogKind::Commit,
        };
        assert_eq!(reflog_old_tip(&older_entry, current), Some(oid(2)));

        let newest_entry = ReflogEntry {
            old_id: oid(2),
            new_id: current,
            ..older_entry.clone()
        };
        assert_eq!(reflog_old_tip(&newest_entry, current), Some(oid(2)));

        let initial_entry = ReflogEntry {
            old_id: Oid::from([0u8; 20]),
            new_id: current,
            ..older_entry
        };
        assert_eq!(reflog_old_tip(&initial_entry, current), None);
    }

    #[gpui::test]
    fn escape_closes_the_range_diff_view(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_quit_mode(QuitMode::Explicit);
            gpui_component::init(cx);
            cx.set_global(Settings::default());
            bind(cx);
            crate::search::bind(cx);
        });
        let window = cx.add_window(|window, cx| RepoView::new(Launch::fake(8), window, cx));
        let view = window.root(cx).expect("the window's root view");
        view.update(cx, |view, _| {
            view.range_diff = Some(RangeDiffView::new(
                MainMode::History,
                RangeDiffTarget {
                    old_tip: oid(2),
                    new_tip: oid(3),
                    old_label: "feature@{1}".to_owned(),
                    new_label: "feature".to_owned(),
                    base: base(),
                },
                PathBuf::new(),
            ));
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            view.update(cx, |view, cx| view.focus_root(window, cx));
        });
        cx.simulate_keystrokes("escape");
        assert!(
            view.read_with(&cx, |view, _| view.range_diff.is_none()),
            "escape must close the range-diff view"
        );
    }
}
