//! Every file of a commit's diff in one scroll, for the side-by-side History
//! layout.
//!
//! Side by side, a row of details above the diff would leave both the file
//! list and the diff short. Instead the diff side is one scroll: the commit's
//! details, then every changed file as a list, then each file as a section
//! with its own header. The list scrolls away as the diffs are read; the bar
//! above the scroll names the file in view and steps between files. Sections
//! fetch their diff when they come near the viewport, like the stacked
//! working-tree pane, and a long one shows its first rows with the rest behind
//! "show more".
//!
//! The stream belongs to one commit (or one selected range) with one set of
//! diff options; a change of either starts it over at the top.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, ElementId, FontWeight, IntoElement, ListAlignment, ListOffset,
    ListState, ParentElement, Styled, div, list, px,
};
use gpui_component::scroll::Scrollbar;
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use lamina_core::diff::GapAction;
use lamina_core::session::{DiffOptions, DiffRequest, DiffTicket, DiffView, RepositorySession};
use lamina_core::{FileChange, FileStat, Oid};

use super::RepoView;
use super::uncommitted_diff::{DEFAULT_ROW_CAP, ROW_CAP_STEP, capped_slice};
use crate::diff_view::{self, DiffColors, DiffContext, DiffStyle, GapHandler, Row as DiffRow};
use crate::style::{self, Design};
use crate::ui::{self, BadgeTone, ButtonSize};

/// Sections past the one being drawn that are fetched ahead, so scrolling
/// reaches diffs that are already there.
const LOOKAHEAD_SECTIONS: usize = 2;
/// The height an unmeasured section is assumed to take.
const ESTIMATED_SECTION_HEIGHT: f32 = 180.0;
const STREAM_OVERDRAW: f32 = 400.0;
/// The list items before the first section: the details, then the files.
const LEAD_ITEMS: usize = 2;
const FILES_ITEM: usize = 1;
/// Files the list at the top draws; past these the bar's arrows reach the
/// rest, so a huge commit does not lay out thousands of rows per frame.
const MAX_LISTED_FILES: usize = 400;

/// What the stream shows the diff of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSource {
    Commit(Oid),
    /// A multi-selection, compared at the pair its summary names.
    Range {
        base: Option<Oid>,
        head: Oid,
    },
}

impl StreamSource {
    fn request(self, change: &FileChange) -> DiffRequest {
        match self {
            Self::Commit(commit) => DiffRequest::Commit {
                commit,
                path: change.path.clone(),
            },
            Self::Range { base, head } => DiffRequest::Compare {
                base,
                head,
                old_path: change.old_path.clone(),
                path: change.path.clone(),
            },
        }
    }
}

/// One file's section.
#[derive(Clone)]
struct Section {
    change: FileChange,
    collapsed: bool,
    outcome: Option<Result<Arc<DiffView>, String>>,
    context: DiffContext,
    rows: Rc<Vec<DiffRow>>,
    visible_cap: usize,
}

/// Generated files whose diff is noise for a reader; they start collapsed.
fn collapsed_by_default(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.ends_with(".lock")
        || matches!(
            name,
            "package-lock.json" | "pnpm-lock.yaml" | "go.sum" | "flake.lock"
        )
}

/// State of the commit diff stream.
pub(crate) struct CommitStream {
    source: Option<StreamSource>,
    files: Option<Arc<Vec<FileChange>>>,
    options: DiffOptions,
    sections: Vec<Section>,
    list: ListState,
    in_flight: HashMap<DiffTicket, usize>,
    /// Sections the last frame drew, waiting to be fetched once the frame is
    /// over; a list item cannot reach the session while it is being drawn.
    pending: Rc<RefCell<Vec<usize>>>,
    defer_scheduled: Rc<Cell<bool>>,
    /// Per section, whether its height is final: the diff (or its failure) is
    /// in, or the section is folded. A jump past sections still waiting would
    /// otherwise be pulled back, as their short placeholders end the list
    /// early.
    settled: Rc<RefCell<Vec<bool>>>,
}

impl Default for CommitStream {
    fn default() -> Self {
        let list = ListState::new(LEAD_ITEMS, ListAlignment::Top, px(STREAM_OVERDRAW));
        let settled: Rc<RefCell<Vec<bool>>> = Rc::default();
        let ready = Rc::clone(&settled);
        list.set_item_measurement_readiness(move |item, _cx| {
            item.checked_sub(LEAD_ITEMS)
                .is_none_or(|index| ready.borrow().get(index).copied().unwrap_or(true))
        });
        Self {
            source: None,
            files: None,
            options: DiffOptions::default(),
            sections: Vec::new(),
            list,
            in_flight: HashMap::new(),
            pending: Rc::new(RefCell::new(Vec::new())),
            defer_scheduled: Rc::new(Cell::new(false)),
            settled,
        }
    }
}

impl CommitStream {
    /// Starts over for another commit, file list or set of options, and keeps
    /// everything when none of them changed. Says whether it started over.
    fn sync(
        &mut self,
        source: StreamSource,
        files: &Arc<Vec<FileChange>>,
        options: DiffOptions,
        zoom: f32,
        session: &dyn RepositorySession,
    ) -> bool {
        let same_files = self
            .files
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, files));
        if self.source == Some(source) && same_files && self.options == options {
            return false;
        }
        self.cancel_all(Some(session));
        self.source = Some(source);
        self.files = Some(Arc::clone(files));
        self.options = options;
        self.sections = files
            .iter()
            .map(|change| Section {
                change: change.clone(),
                collapsed: collapsed_by_default(&change.path),
                outcome: None,
                context: DiffContext::default(),
                rows: Rc::new(Vec::new()),
                visible_cap: DEFAULT_ROW_CAP,
            })
            .collect();
        self.refresh_settled();
        self.list.reset_with_uniform_height(
            LEAD_ITEMS + self.sections.len(),
            px(ESTIMATED_SECTION_HEIGHT * zoom),
        );
        true
    }

    fn cancel_all(&mut self, session: Option<&dyn RepositorySession>) {
        if let Some(session) = session {
            for ticket in self.in_flight.keys().copied() {
                session.cancel_diff(ticket);
            }
        }
        self.in_flight.clear();
        self.pending.borrow_mut().clear();
        self.defer_scheduled.set(false);
    }

    /// Forgets the stream, so the next sync rebuilds it.
    pub(crate) fn clear(&mut self, session: Option<&dyn RepositorySession>) {
        self.cancel_all(session);
        self.source = None;
        self.files = None;
        self.sections.clear();
        self.refresh_settled();
        self.list.reset(LEAD_ITEMS);
    }

    fn needs_fetch(&self, index: usize) -> bool {
        self.sections.get(index).is_some_and(|section| {
            !section.collapsed
                && section.outcome.is_none()
                && !self.in_flight.values().any(|&pending| pending == index)
        })
    }

    fn flush_requests(&mut self, session: &dyn RepositorySession) {
        let indices: Vec<usize> = self.pending.borrow_mut().drain(..).collect();
        let Some(source) = self.source else {
            return;
        };
        for base in indices {
            let end = (base + 1 + LOOKAHEAD_SECTIONS).min(self.sections.len());
            for index in base..end {
                if !self.needs_fetch(index) {
                    continue;
                }
                let request = source.request(&self.sections[index].change);
                let ticket = session.request_diff_with(request, self.options);
                self.in_flight.insert(ticket, index);
            }
        }
    }

    fn accept(&mut self, ticket: DiffTicket, outcome: Result<Arc<DiffView>, String>) -> bool {
        let Some(index) = self.in_flight.remove(&ticket) else {
            return false;
        };
        let Some(section) = self.sections.get_mut(index) else {
            return true;
        };
        section.context = DiffContext::default();
        section.rows = Rc::new(match &outcome {
            Ok(view) => section.context.rows(view),
            Err(_) => Vec::new(),
        });
        section.outcome = Some(outcome);
        self.splice(index);
        true
    }

    fn toggle_collapsed(&mut self, index: usize) {
        if let Some(section) = self.sections.get_mut(index) {
            section.collapsed = !section.collapsed;
            self.splice(index);
        }
    }

    fn expand_gap(&mut self, index: usize, gap: usize, action: GapAction) -> bool {
        let Some(section) = self.sections.get_mut(index) else {
            return false;
        };
        let Some(Ok(view)) = section.outcome.clone() else {
            return false;
        };
        let old_len = section.rows.len();
        let changed = section.context.expand(gap, action, &view);
        if changed {
            let rows = section.context.rows(&view);
            let added = rows.len().saturating_sub(old_len);
            section.rows = Rc::new(rows);
            if section.visible_cap != usize::MAX {
                section.visible_cap = section.visible_cap.saturating_add(added);
            }
        }
        if changed || section.context.notice().is_some() {
            self.splice(index);
            return true;
        }
        false
    }

    fn reveal_rows(&mut self, index: usize, all: bool) {
        if let Some(section) = self.sections.get_mut(index) {
            section.visible_cap = if all {
                usize::MAX
            } else {
                section.visible_cap.saturating_add(ROW_CAP_STEP)
            };
            self.splice(index);
        }
    }

    fn refresh_settled(&self) {
        *self.settled.borrow_mut() = self
            .sections
            .iter()
            .map(|section| section.collapsed || section.outcome.is_some())
            .collect();
    }

    /// Has the list measure a section again after its content changed.
    fn splice(&self, index: usize) {
        if let (Some(section), Some(settled)) = (
            self.sections.get(index),
            self.settled.borrow_mut().get_mut(index),
        ) {
            *settled = section.collapsed || section.outcome.is_some();
        }
        let item = LEAD_ITEMS + index;
        self.list.splice(item..item + 1, 1);
    }

    fn scroll_to(&self, index: usize) {
        if index < self.sections.len() {
            self.scroll_to_item(LEAD_ITEMS + index);
        }
    }

    fn scroll_to_item(&self, item_ix: usize) {
        self.list.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.0),
        });
    }

    /// The section at the top of the viewport; none while the details or the
    /// file list are still there.
    fn current(&self) -> Option<usize> {
        let index = self
            .list
            .logical_scroll_top()
            .item_ix
            .checked_sub(LEAD_ITEMS)?;
        (index < self.sections.len()).then_some(index)
    }

    /// The section `delta` files away from the one in view. From the top,
    /// "next" is the first file.
    fn step(&self, delta: isize) -> Option<usize> {
        let last = self.sections.len().checked_sub(1)?;
        match self.current() {
            None if delta > 0 => Some(0),
            None => None,
            Some(current) => {
                let target = current.checked_add_signed(delta)?.min(last);
                (target != current).then_some(target)
            }
        }
    }
}

impl RepoView {
    /// Whether the diff pane runs through every file instead of showing the
    /// one picked in the file list.
    pub(super) fn commit_stream_active(&self, cx: &App) -> bool {
        self.details_stacked(cx)
            && !self.uncommitted_selected
            && !self.tree.is_open()
            && self.harness.fake.is_none()
    }

    /// Brings the stream to the files on screen and scrolls it to `index`,
    /// which is what picking a file means while the stream is shown.
    pub(super) fn show_in_commit_stream(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let source = match self.selection_diff.range() {
            Some((base, head)) => StreamSource::Range { base, head },
            None => match self.selection_commit {
                Some(commit) => StreamSource::Commit(commit),
                None => return false,
            },
        };
        let (Some(session), Some(files)) = (self.session.as_ref(), self.files.as_ref()) else {
            return false;
        };
        let options = super::history_diff_options(cx);
        let zoom = crate::settings::Settings::get(cx).appearance.zoom();
        // A new stream opens at its details: the file picked with the commit is
        // only the default, and jumping past the files to it would hide them.
        if !self
            .commit_stream
            .sync(source, files, options, zoom, session.as_ref())
        {
            self.commit_stream.scroll_to(index);
        }
        self.diff_options = options;
        self.selected_file = Some(index);
        self.notify_if_active(cx);
        true
    }

    fn flush_commit_stream_requests(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        self.commit_stream.flush_requests(session.as_ref());
        cx.notify();
    }

    pub(super) fn commit_stream_diff_ready(
        &mut self,
        ticket: DiffTicket,
        view: &Arc<DiffView>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.commit_stream.accept(ticket, Ok(Arc::clone(view))) {
            return false;
        }
        self.notify_if_active(cx);
        true
    }

    pub(super) fn commit_stream_diff_failed(
        &mut self,
        ticket: DiffTicket,
        error: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.commit_stream.accept(ticket, Err(error.to_owned())) {
            return false;
        }
        self.notify_if_active(cx);
        true
    }

    /// Moves the stream to the previous or next file.
    fn step_commit_stream(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(index) = self.commit_stream.step(delta) {
            self.commit_stream.scroll_to(index);
            self.selected_file = Some(index);
            self.notify_if_active(cx);
        }
    }

    fn scroll_commit_stream_to_files(&mut self, cx: &mut Context<Self>) {
        self.commit_stream.scroll_to_item(FILES_ITEM);
        self.notify_if_active(cx);
    }

    /// Whether the sections are of the files on screen; between a new commit
    /// and its first sync they still hold the last one's.
    fn commit_stream_current(&self) -> bool {
        match (&self.commit_stream.files, &self.files) {
            (Some(stream), Some(files)) => Arc::ptr_eq(stream, files),
            _ => false,
        }
    }

    fn toggle_commit_stream_section(&mut self, index: usize, cx: &mut Context<Self>) {
        self.commit_stream.toggle_collapsed(index);
        self.notify_if_active(cx);
    }

    fn expand_commit_stream_gap(
        &mut self,
        index: usize,
        gap: usize,
        action: GapAction,
        cx: &mut Context<Self>,
    ) {
        if self.commit_stream.expand_gap(index, gap, action) {
            self.notify_if_active(cx);
        }
    }

    fn reveal_commit_stream_rows(&mut self, index: usize, all: bool, cx: &mut Context<Self>) {
        self.commit_stream.reveal_rows(index, all);
        self.notify_if_active(cx);
    }

    /// The bar above the stream: the file in view and the arrows between
    /// files, or how many files changed while the top is in view, then the
    /// view toggles.
    pub(super) fn commit_stream_header(&self, design: &Design, cx: &App) -> AnyElement {
        let live = self.commit_stream_current();
        let count = if live {
            self.commit_stream.sections.len()
        } else {
            0
        };
        let current = live.then(|| self.commit_stream.current()).flatten();
        let maximized = self.details_maximized(cx);
        let entity = self.entity();

        let label = match current.and_then(|index| self.commit_stream.sections.get(index)) {
            Some(section) => {
                let (name, dir) = style::path_parts(&section.change.path);
                let files_entity = entity.clone();
                div()
                    .id("stream-current-file")
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .px_1()
                    .rounded(design.px(4.0))
                    .cursor_pointer()
                    .hover(|row| row.bg(design.field))
                    .tooltip(|window, cx| {
                        Tooltip::new(t!("diff.stream.file_list").to_string()).build(window, cx)
                    })
                    .on_click(move |_, _window, cx| {
                        files_entity.update(cx, |this, cx| this.scroll_commit_stream_to_files(cx));
                    })
                    .child(ui::change_badge(section.change.kind, design))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(design.px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .child(name.to_owned()),
                    )
                    .when_some(dir, |row, dir| {
                        row.child(ui::file_directory(dir, 160.0, design))
                    })
                    .into_any_element()
            }
            None => div()
                .truncate()
                .text_color(design.muted)
                .child(if count == 0 {
                    String::new()
                } else {
                    t!("diff.header.changed", count = count).to_string()
                })
                .into_any_element(),
        };

        let mut bar = div()
            .flex()
            .items_center()
            .gap_2()
            .h(design.px(36.0))
            .flex_none()
            .px_3p5()
            .bg(design.chrome)
            .border_b_1()
            .border_color(design.border)
            .text_size(design.px(11.0))
            .child(div().flex().flex_1().min_w_0().child(label));
        if count > 0 {
            let position = match current {
                Some(index) => format!("{} / {count}", index + 1),
                None => String::new(),
            };
            let previous_entity = entity.clone();
            let next_entity = entity.clone();
            bar = bar
                .child(div().flex_none().text_color(design.muted).child(position))
                .child(
                    ui::icon_button("stream-previous-file", IconName::ChevronUp)
                        .size(ButtonSize::Tiny)
                        .ghost()
                        .disabled(current.is_none_or(|index| index == 0))
                        .tooltip(t!("diff.stream.previous_file").to_string())
                        .on_click(move |_event, _window, cx| {
                            previous_entity.update(cx, |this, cx| this.step_commit_stream(-1, cx));
                        }),
                )
                .child(
                    ui::icon_button("stream-next-file", IconName::ChevronDown)
                        .size(ButtonSize::Tiny)
                        .ghost()
                        .disabled(current.is_some_and(|index| index + 1 >= count))
                        .tooltip(t!("diff.stream.next_file").to_string())
                        .on_click(move |_event, _window, cx| {
                            next_entity.update(cx, |this, cx| this.step_commit_stream(1, cx));
                        }),
                );
        }
        bar.child(diff_view::wrap_toggle("stream-toggle-wrap-lines", cx))
            .child(
                ui::icon_button(
                    "stream-toggle-details-maximized",
                    if maximized {
                        IconName::Minimize
                    } else {
                        IconName::Maximize
                    },
                )
                .size(ButtonSize::Tiny)
                .ghost()
                .tooltip(t!("action.toggle_details_maximized").to_string())
                .on_click(move |_event, _window, cx| {
                    entity.update(cx, |this, cx| this.toggle_details_maximized(cx));
                }),
            )
            .into_any_element()
    }

    /// The details, the file list and every file's section in one
    /// virtualized scroll.
    pub(super) fn commit_stream_body(&self, design: &Design, cx: &mut App) -> AnyElement {
        let colors = DiffColors::from_design(design);
        let diff_style = DiffStyle::from_settings(cx, &design.mono);
        let render_design = design.clone();
        let entity = self.entity();
        let sections: Rc<[Section]> = if self.commit_stream_current() {
            Rc::from(self.commit_stream.sections.as_slice())
        } else {
            Rc::from(Vec::new())
        };
        let fetch: Rc<[bool]> = (0..sections.len())
            .map(|index| self.commit_stream.needs_fetch(index))
            .collect();
        let counts = self.file_counts();
        let pending = Rc::clone(&self.commit_stream.pending);
        let defer_scheduled = Rc::clone(&self.commit_stream.defer_scheduled);
        let list_state = self.commit_stream.list.clone();

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                list(list_state.clone(), move |item, window, cx| {
                    if item < LEAD_ITEMS {
                        // The details and the files are the view's own; they
                        // are read when the list lays them out.
                        let this = entity.read(cx);
                        return div()
                            .w_full()
                            .min_w_0()
                            .child(if item == 0 {
                                this.details_head(&render_design)
                            } else {
                                this.stream_file_list(&render_design, cx)
                            })
                            .into_any_element();
                    }
                    let index = item - LEAD_ITEMS;
                    let Some(section) = sections.get(index) else {
                        return div().into_any_element();
                    };
                    let end = (index + 1 + LOOKAHEAD_SECTIONS).min(fetch.len());
                    if fetch[index..end].iter().any(|&wanted| wanted) {
                        pending.borrow_mut().push(index);
                        if !defer_scheduled.replace(true) {
                            let defer_entity = entity.clone();
                            let flag = Rc::clone(&defer_scheduled);
                            window.defer(cx, move |_window, cx| {
                                flag.set(false);
                                defer_entity.update(cx, |this, cx| {
                                    this.flush_commit_stream_requests(cx);
                                });
                            });
                        }
                    }
                    let stat = counts
                        .as_ref()
                        .and_then(|counts| counts.get(index))
                        .and_then(Option::as_ref);
                    render_section(
                        index,
                        section,
                        stat,
                        &render_design,
                        &colors,
                        &diff_style,
                        entity.clone(),
                    )
                })
                .size_full(),
            )
            .child(Scrollbar::vertical(&list_state).id("commit-stream-list"))
            .into_any_element()
    }

    /// Every changed file under the details; a click scrolls to its section.
    fn stream_file_list(&self, design: &Design, cx: &App) -> AnyElement {
        let mut column = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .pb_2()
            .border_b_1()
            .border_color(design.border);
        if let Some(status) = self.files_status() {
            return column.child(status.render(design)).into_any_element();
        }
        let Some(files) = &self.files else {
            return column.into_any_element();
        };
        let counts = self.file_counts();
        let entity = self.entity();
        column = column.child(self.files_summary(design, false, cx));
        for (index, change) in files.iter().enumerate().take(MAX_LISTED_FILES) {
            let (name, dir) = style::path_parts(&change.path);
            let click_entity = entity.clone();
            let row = ui::list_row(("stream-file", index), ui::RowState::NORMAL, design)
                .pl_3p5()
                .pr(design.px(18.0))
                .cursor_pointer()
                .child(ui::change_badge(change.kind, design))
                .child(div().flex_1().min_w_0().truncate().child(name.to_owned()))
                .when_some(dir, |row, dir| {
                    row.child(ui::file_directory(dir, 160.0, design))
                })
                .when_some(
                    counts
                        .as_ref()
                        .and_then(|counts| counts.get(index))
                        .and_then(Option::as_ref),
                    |row, stat| row.child(super::details::file_stat_label(stat, design)),
                )
                .on_click(move |_, _window, cx| {
                    click_entity.update(cx, |this, cx| this.select_file(index, cx));
                });
            column = column.child(ui::path_tooltip(row, change.path.clone()));
        }
        if files.len() > MAX_LISTED_FILES {
            column = column.child(note(
                t!(
                    "diff.stream.more_files",
                    count = files.len() - MAX_LISTED_FILES
                )
                .to_string(),
                design.muted,
                design,
            ));
        }
        column.into_any_element()
    }
}

fn note(text: String, color: gpui::Hsla, design: &Design) -> AnyElement {
    div()
        .px_3()
        .py_2()
        .text_size(design.px(12.0))
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn render_section(
    index: usize,
    section: &Section,
    stat: Option<&FileStat>,
    design: &Design,
    colors: &DiffColors,
    diff_style: &DiffStyle,
    entity: gpui::Entity<RepoView>,
) -> AnyElement {
    let (name, dir) = style::path_parts(&section.change.path);
    let view = section
        .outcome
        .as_ref()
        .and_then(|outcome| outcome.as_ref().ok());
    let encoding = view.and_then(|view| style::encoding_label(view));
    let toggle_entity = entity.clone();

    let header = div()
        .id(ElementId::named_usize("commit-stream-header", index))
        .flex()
        .items_center()
        .gap(design.px(8.0))
        .min_h(design.px(34.0))
        .pl_3()
        // The overlay scrollbar runs down the right edge; the counts stay
        // clear of its thumb.
        .pr(design.px(18.0))
        .py_1p5()
        .bg(design.panel)
        .border_t_1()
        .border_b_1()
        .border_color(design.border)
        .text_size(design.px(12.0))
        .cursor_pointer()
        .child(
            gpui_component::Icon::new(if section.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .size(design.px(12.0))
            .text_color(design.muted),
        )
        .child(ui::change_badge(section.change.kind, design))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(name.to_owned()),
                )
                .when_some(dir, |row, dir| {
                    row.child(
                        div()
                            .ml_2()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_start()
                            .text_size(design.px(11.5))
                            .text_color(design.muted)
                            .child(dir.to_owned()),
                    )
                }),
        )
        .when_some(encoding, |row, label| {
            row.child(ui::status_badge(label, BadgeTone::Neutral, design))
        })
        .when_some(stat, |row, stat| {
            row.child(super::details::file_stat_label(stat, design))
        })
        .on_click(move |_, _window, cx| {
            toggle_entity.update(cx, |this, cx| this.toggle_commit_stream_section(index, cx));
        });

    let body = if section.collapsed {
        None
    } else {
        Some(match &section.outcome {
            None => note(
                t!("worktree.computing_diff").to_string(),
                design.muted,
                design,
            ),
            Some(Err(error)) => note(error.clone(), design.remove_text, design),
            Some(Ok(view)) => {
                section_rows(index, section, view, design, colors, diff_style, entity)
            }
        })
    };

    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .pb_3()
        .child(header)
        .children(body)
        .into_any_element()
}

fn section_rows(
    index: usize,
    section: &Section,
    view: &Arc<DiffView>,
    design: &Design,
    colors: &DiffColors,
    diff_style: &DiffStyle,
    entity: gpui::Entity<RepoView>,
) -> AnyElement {
    let mut container = div().flex().flex_col().w_full().overflow_hidden();
    if let Some(notice) = section.context.notice() {
        container = container.child(ui::banner(ui::BannerKind::Warning, notice, design));
    }
    if let Some(summary) = view.lfs.clone() {
        container = container.child(ui::lfs_card(summary, design));
    }
    if view.diff.binary {
        return container
            .child(note(
                t!("worktree.binary_file").to_string(),
                design.muted,
                design,
            ))
            .into_any_element();
    }
    if section.rows.is_empty() {
        if view.lfs.is_none() {
            container = container.child(note(
                t!("worktree.no_text_changes").to_string(),
                design.muted,
                design,
            ));
        }
        return container.into_any_element();
    }
    let (visible, hidden) = capped_slice(&section.rows, section.visible_cap);
    let gap_entity = entity.clone();
    let on_gap: GapHandler = Rc::new(move |gap, action, _window, cx| {
        gap_entity.update(cx, |this, cx| {
            this.expand_commit_stream_gap(index, gap, action, cx);
        });
    });
    container = container.children(diff_view::render_stacked_rows(
        index,
        visible,
        Some(view),
        colors,
        diff_style,
        Some(&on_gap),
    ));
    if hidden > 0 {
        let more = hidden.min(ROW_CAP_STEP);
        container = container.child(diff_view::hidden_lines_bar(
            index,
            hidden,
            t!("history.uncommitted.show_more_lines", count = more).to_string(),
            t!("history.uncommitted.show_all_lines").to_string(),
            colors,
            diff_style,
            move |mode, _, cx| {
                let all = matches!(mode, diff_view::CapReveal::All);
                entity.update(cx, |this, cx| {
                    this.reveal_commit_stream_rows(index, all, cx)
                });
            },
        ));
    }
    container.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_view::Launch;
    use crate::settings::{HistoryLayout, Settings};
    use gpui::{QuitMode, TestAppContext, VisualTestContext};

    fn wait_until(
        view: &gpui::Entity<RepoView>,
        cx: &mut VisualTestContext,
        what: &str,
        done: impl Fn(&RepoView) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !view.read_with(cx, |view, _| done(view)) {
            assert!(
                std::time::Instant::now() < deadline,
                "{what} did not arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(100));
            cx.run_until_parked();
        }
    }

    /// Side by side, a commit's files become the stream's sections, and
    /// picking a file jumps to its section instead of loading one diff.
    #[gpui::test]
    fn the_side_by_side_layout_streams_every_file(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_quit_mode(QuitMode::Explicit);
            gpui_component::init(cx);
            let mut settings = Settings::default();
            settings.layout.history_layout = HistoryLayout::SideBySide;
            cx.set_global(settings);
            crate::actions::bind(cx);
        });
        let repo = lamina_core::test_support::TestRepo::new();
        repo.write("base.txt", "base\n");
        repo.commit("base");
        // Enough sections that the stream is taller than the pane and a jump
        // has somewhere to scroll to.
        repo.write("Cargo.lock", "lock\n");
        for index in 0..49 {
            repo.write(&format!("file{index:02}.txt"), "text\n");
        }
        repo.commit("fifty files");

        let window = cx.add_window(|window, cx| {
            RepoView::new(Launch::open_quiet(repo.path(), None), window, cx)
        });
        let view = window.root(cx).expect("the window's root view");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        wait_until(&view, &mut cx, "the history", |view| {
            view.commit_count() == 2
        });
        cx.update(|_, cx| view.update(cx, |view, cx| view.select(Some(0), cx)));
        wait_until(&view, &mut cx, "the stream", |view| {
            view.commit_stream.sections.len() == 50
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(&cx, |view, _| {
            assert_eq!(
                view.commit_stream.current(),
                None,
                "a new stream opens at the details and the file list"
            );
        });

        let collapsed = view.read_with(&cx, |view, _| {
            view.commit_stream
                .sections
                .iter()
                .map(|section| (section.change.path.clone(), section.collapsed))
                .collect::<Vec<_>>()
        });
        assert!(
            collapsed.contains(&("Cargo.lock".to_owned(), true)),
            "the lock file starts folded: {collapsed:?}"
        );

        cx.update(|_, cx| view.update(cx, |view, cx| view.select_file(20, cx)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(&cx, |view, _| {
            assert_eq!(view.selected_file, Some(20));
            assert_eq!(view.commit_stream.current(), Some(20));
            assert!(
                view.diff.view().is_none(),
                "the stream replaces the one-file diff"
            );
        });

        cx.update(|_, cx| view.update(cx, |view, cx| view.step_commit_stream(1, cx)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(&cx, |view, _| {
            assert_eq!(view.commit_stream.current(), Some(21), "the bar's arrow");
            assert_eq!(view.selected_file, Some(21));
        });

        // Near the end, the sections past the target are still placeholders
        // too short to fill the pane; the jump holds until their diffs come.
        cx.update(|_, cx| view.update(cx, |view, cx| view.select_file(47, cx)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(&cx, |view, _| {
            assert_eq!(view.commit_stream.current(), Some(47));
        });
    }

    #[test]
    fn lock_files_start_collapsed() {
        for path in [
            "Cargo.lock",
            "web/package-lock.json",
            "pnpm-lock.yaml",
            "flake.lock",
            "go.sum",
        ] {
            assert!(collapsed_by_default(path), "{path}");
        }
        for path in ["src/lock.rs", "locks/readme.md", "Cargo.toml"] {
            assert!(!collapsed_by_default(path), "{path}");
        }
    }
}
