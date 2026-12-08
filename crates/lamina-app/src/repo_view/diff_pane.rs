//! The diff half of the history view: the details column beside it, the diff
//! header and the rows or message below it.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Axis, FontWeight, Hsla, IntoElement, ParentElement, Styled, div, px, relative,
};
use gpui_component::Selectable as _;
use gpui_kit_assets::IconName;
use lamina_core::session::{DiffView, Operation};

use super::RepoView;
use crate::diff_view::{self, DiffColors, Row as DiffRow};
use crate::style::{self, Design};
use crate::ui::{self, ButtonSize, split_handle};
use crate::worktree_panel::MainMode;

/// The file list's share of the details row above the diff in the
/// side-by-side layout; the message takes the rest.
const STACKED_FILES_SHARE: f32 = 0.5;

impl RepoView {
    pub(super) fn diff_pane(&self, design: &Design, cx: &mut App) -> AnyElement {
        // Blame replaces the whole pane: it needs the width the details column
        // would take for its annotations.
        if self.blame.is_open() {
            return self.blame_pane(design, cx);
        }

        let rows = if self.harness.fake.is_some() {
            self.selected
                .and_then(|index| {
                    self.harness
                        .fake_diffs
                        .get(index % self.harness.fake_diffs.len().max(1))
                })
                .map_or_else(|| Rc::new(Vec::new()), Rc::clone)
        } else {
            Rc::clone(&self.diff_rows)
        };

        // The column keeps its share of the area as the window changes; the
        // splitter only rewrites the share. Stacked, it sits above the diff
        // and the share is of the height.
        let stacked = self.details_stacked(cx);
        let mut left = div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .min_h_0()
            .min_w_0()
            .border_color(design.border)
            .bg(design.panel);
        left = if stacked {
            let left = left.w_full().border_b_1();
            match self.details_column_height(cx) {
                Some(height) => left.h(px(height)),
                None => left.flex_basis(relative(super::split::details_height_fraction(cx))),
            }
        } else {
            let left = left.border_r_1();
            match self.details_column_width(cx) {
                Some(width) => left.w(px(width)),
                // Nothing has been laid out yet: the basis is the same share, so
                // the first frame uses the same proportions as the measured ones.
                None => left.flex_basis(relative(super::split::files_fraction(cx))),
            }
        };
        // The stream carries the details and the files at its top, so the
        // diff gets the whole pane instead of sharing it with a short row.
        if self.commit_stream_active(cx) {
            return self.commit_stream_pane(design, cx);
        }
        let head = self.details_head(design);
        let files = if self.uncommitted_selected && self.mode != MainMode::Reflog {
            Vec::new()
        } else if self.selection.is_multi() && self.files.is_none() {
            // Until the range's file list arrives there is nothing to show;
            // the diff side says what it is waiting for.
            Vec::new()
        } else {
            vec![
                self.files_summary(design, true, cx).into_any_element(),
                self.file_list(design, cx).into_any_element(),
            ]
        };
        left = if stacked && !files.is_empty() {
            // Above the diff the column is wide and short: the message and
            // the files sit side by side, so a long message cannot push the
            // files out of sight.
            left.child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .overflow_hidden()
                            .border_r_1()
                            .border_color(design.border)
                            .child(head),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_none()
                            .w(relative(STACKED_FILES_SHARE))
                            .min_w_0()
                            .min_h_0()
                            .children(files),
                    ),
            )
        } else {
            left.child(head).children(files)
        };

        let drag_entity = self.entity();
        let reset_entity = drag_entity.clone();
        left = left.child(if stacked {
            let extent = self.splits.details_stack.clone();
            split_handle(
                "details-stack-split-handle",
                Axis::Vertical,
                move |event, _window, cx| {
                    let Some(area) = extent.get() else {
                        return;
                    };
                    let fraction = area.fraction_at(event.event.position.y);
                    drag_entity.update(cx, |this, cx| {
                        this.set_details_height_fraction(fraction, area.size(), cx);
                    });
                },
                move |_event, _window, cx| {
                    reset_entity.update(cx, |this, cx| this.reset_details_height_fraction(cx));
                },
            )
            .into_any_element()
        } else {
            let extent = self.splits.details.clone();
            split_handle(
                "details-split-handle",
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
            )
            .into_any_element()
        });

        let right =
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(if self.tree.is_open() {
                    self.tree_pane(design, cx)
                } else if self.mode != MainMode::Reflog && self.uncommitted_selected {
                    self.uncommitted_diff_pane(design, cx)
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(self.diff_header(design, rows.len(), cx))
                        .child(if self.harness.fake.is_some() {
                            self.diff_rows_list(rows, None, design, cx)
                        } else {
                            self.real_diff_body(design, cx)
                        })
                        .into_any_element()
                });

        let measured_cell = if stacked {
            self.splits.details_stack.clone()
        } else {
            self.splits.details.clone()
        };
        let axis = if stacked {
            Axis::Vertical
        } else {
            Axis::Horizontal
        };
        let measured_height = self.details_height.clone();
        div()
            .flex()
            .flex_col()
            .w_full()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(design.background)
            .when(!self.details_maximized(cx), |pane| {
                // The strip above and the list's own border already separate
                // the details when they fill the view.
                pane.border_t_1().border_color(design.border)
            })
            .child(
                div()
                    .flex()
                    .when(stacked, |row| row.flex_col())
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .on_children_prepainted(move |bounds: Vec<gpui::Bounds<gpui::Pixels>>, _, _| {
                        if let Some(area) = super::split::measure(&bounds, axis) {
                            measured_cell.set(Some(area));
                        }
                        // The first child is the details column; its height
                        // bounds how far the commit message may expand.
                        if let Some(details) = bounds.first() {
                            measured_height.set(Some(f32::from(details.size.height)));
                        }
                    })
                    .child(left)
                    .child(right),
            )
            .into_any_element()
    }

    /// What sits above the files: the commit, the reflog entry, the range
    /// summary or the uncommitted changes, whichever is on screen.
    pub(super) fn details_head(&self, design: &Design) -> AnyElement {
        if self.mode == MainMode::Reflog {
            // The reflog row is the commit on screen: the history selection is
            // left where it was, so its details must not stand in.
            self.reflog_details(design)
        } else if self.uncommitted_selected {
            self.uncommitted_details_column(design).into_any_element()
        } else if self.selection.is_multi() {
            self.commit_selection_summary(design)
        } else {
            let source = self.source();
            let commit = self
                .selected
                .and_then(|index| source.as_ref().and_then(|source| source.commit(index)));
            self.commit_details(commit, design)
        }
    }

    /// The side-by-side diff side while it runs through every file: the
    /// stream's bar and the one scroll holding the details, the files and
    /// their diffs.
    fn commit_stream_pane(&self, design: &Design, cx: &mut App) -> AnyElement {
        let measured_height = self.details_height.clone();
        div()
            .flex()
            .flex_col()
            .w_full()
            .h_full()
            .min_h_0()
            .min_w_0()
            .bg(design.background)
            .border_t_1()
            .border_color(design.border)
            .on_children_prepainted(move |bounds: Vec<gpui::Bounds<gpui::Pixels>>, _, _| {
                // The expanded message is bounded by the pane it scrolls in.
                if let Some(body) = bounds.last() {
                    measured_height.set(Some(f32::from(body.size.height)));
                }
            })
            .child(self.commit_stream_header(design, cx))
            .child(self.commit_stream_body(design, cx))
            .into_any_element()
    }

    fn diff_header(&self, design: &Design, row_count: usize, cx: &App) -> AnyElement {
        let (path, kind) = match (&self.harness.fake, &self.files, self.selected_file) {
            _ if self.harness.fake.is_some() => (t!("history.synthetic_diff").to_string(), None),
            (_, Some(files), Some(index)) => match files.get(index) {
                Some(change) => (change.path.clone(), Some(change.kind)),
                None => (t!("compare.no_file_selected").to_string(), None),
            },
            _ => (t!("compare.no_file_selected").to_string(), None),
        };
        let (name, dir) = style::path_parts(&path);
        let right = match self.harness.fake {
            Some(_) => t!(
                &crate::i18n::count_key("diff.header.rows", row_count),
                count = row_count
            )
            .to_string(),
            None => match self.files.as_ref().map_or(0, |files| files.len()) {
                0 => String::new(),
                files => t!("diff.header.changed", count = files).to_string(),
            },
        };

        div()
            .flex()
            .items_center()
            .gap(design.px(10.0))
            .h(design.px(40.0))
            .flex_none()
            .px_3p5()
            .bg(design.background)
            .border_b_1()
            .border_color(design.border)
            .text_size(design.px(12.0))
            .child(match kind {
                Some(kind) => crate::ui::change_badge(kind, design),
                None => div().into_any_element(),
            })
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
            .when_some(
                self.diff
                    .view()
                    .and_then(|view| style::encoding_label(view)),
                |header, label| {
                    header.child(ui::status_badge(label, ui::BadgeTone::Neutral, design))
                },
            )
            .child(
                div()
                    .flex_none()
                    .text_size(design.px(11.0))
                    .text_color(design.muted)
                    .child(right),
            )
            .child(
                if self.harness.fake.is_none()
                    && self.diff.view().is_some_and(|view| !view.diff.binary)
                {
                    let active = self.diff_context.is_whole_file();
                    let entity = self.entity();
                    ui::button("toggle-whole-file", t!("history.whole_file").to_string())
                        .size(ButtonSize::Tiny)
                        .ghost()
                        .selected(active)
                        .tooltip(if active {
                            t!("worktree.show_only_changes").to_string()
                        } else {
                            t!("worktree.show_every_line").to_string()
                        })
                        .on_click(move |_event, _window, cx| {
                            entity.update(cx, |this, cx| this.toggle_whole_file(cx));
                        })
                        .into_any_element()
                } else {
                    div().into_any_element()
                },
            )
            .when(
                self.harness.fake.is_none()
                    && self.diff.view().is_some_and(|view| !view.diff.binary),
                |header| header.child(crate::diff_view::wrap_toggle("toggle-wrap-lines", cx)),
            )
            .child(
                self.diff
                    .view()
                    .and_then(|view| {
                        crate::image_diff::svg_toggle(&self.image_diff, view, self.entity())
                    })
                    .unwrap_or_else(|| div().into_any_element()),
            )
            .child({
                let maximized = self.details_maximized(cx);
                let entity = self.entity();
                ui::icon_button(
                    "toggle-details-maximized",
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
                })
            })
            .into_any_element()
    }

    fn real_diff_body(&self, design: &Design, cx: &mut App) -> AnyElement {
        if let Some(status) = self.files_status() {
            return status.render(design);
        }
        self.diff_content(design, cx)
    }

    /// Why there are no files to diff yet, or none at all.
    pub(super) fn files_status(&self) -> Option<FilesStatus> {
        if let Some(error) = &self.files_error {
            return Some(FilesStatus::Error(error.clone()));
        }
        if self.selection.is_multi() {
            if let Some(error) = self.selection_diff.error() {
                return Some(FilesStatus::Error(error.to_owned()));
            }
            if self.selection_diff.plan().is_none() {
                return Some(FilesStatus::Loading(
                    t!("details.reading_range").to_string(),
                ));
            }
        }
        let Some(files) = &self.files else {
            return Some(FilesStatus::Loading(if self.selection.is_multi() {
                t!("details.comparing_range").to_string()
            } else {
                t!("details.reading_files").to_string()
            }));
        };
        if files.is_empty() {
            return Some(FilesStatus::Empty(if self.selection.is_multi() {
                t!("details.no_range_changes").to_string()
            } else {
                t!("details.no_commit_changes").to_string()
            }));
        }
        None
    }

    fn diff_content(&self, design: &Design, cx: &mut App) -> AnyElement {
        if let Some(error) = &self.diff_error {
            return message(error, design.remove_text, design);
        }
        let Some(view) = self.diff.view().cloned() else {
            return loading(t!("worktree.computing_diff").as_ref(), design);
        };
        if let Some(image) =
            crate::image_diff::body(&self.image_diff, &view, design, self.entity(), cx)
        {
            return image;
        }
        if let Some(summary) = view.lfs.clone() {
            return self.lfs_diff(summary, view, design, cx);
        }
        if view.diff.binary {
            return message(t!("worktree.binary_file").as_ref(), design.muted, design);
        }
        if self.diff_rows.is_empty() {
            return message(
                t!("worktree.no_text_changes").as_ref(),
                design.muted,
                design,
            );
        }
        let list = self.diff_rows_list(Rc::clone(&self.diff_rows), Some(view), design, cx);
        match self.diff_context.notice() {
            Some(notice) => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(crate::ui::banner(
                    crate::ui::BannerKind::Warning,
                    notice,
                    design,
                ))
                .child(list)
                .into_any_element(),
            None => list,
        }
    }

    /// The LFS card above the real-content diff, or above a notice that the
    /// object is not local.
    fn lfs_diff(
        &self,
        summary: lamina_core::lfs::LfsDiffSummary,
        view: std::sync::Arc<DiffView>,
        design: &Design,
        cx: &mut App,
    ) -> AnyElement {
        let missing = summary.old.as_ref().is_some_and(|side| !side.present)
            || summary.new.as_ref().is_some_and(|side| !side.present);
        let mut card = ui::lfs_card(summary, design);
        if missing && let Some(path) = self.selected_file_path() {
            let entity = self.entity();
            let download = ui::button("lfs-download", t!("worktree.download").to_string())
                .size(ButtonSize::Tiny);
            card = card.action(download.on_click(move |_, window, cx| {
                let path = path.clone();
                entity.update(cx, |this, cx| {
                    this.run_operation(
                        Operation::LfsPull { path },
                        t!("worktree.download_lfs").to_string(),
                        window,
                        cx,
                    );
                });
            }));
        }
        let body = if !self.diff_rows.is_empty() {
            self.diff_rows_list(Rc::clone(&self.diff_rows), Some(view), design, cx)
        } else if view.diff.binary {
            message(t!("worktree.binary_file").as_ref(), design.muted, design)
        } else if missing {
            message(t!("worktree.not_downloaded").as_ref(), design.muted, design)
        } else {
            message(
                t!("worktree.no_text_changes").as_ref(),
                design.muted,
                design,
            )
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(card)
            .child(body)
            .into_any_element()
    }

    fn selected_file_path(&self) -> Option<String> {
        let files = self.files.as_ref()?;
        let index = self.selected_file?;
        files.get(index).map(|change| change.path.clone())
    }

    fn diff_rows_list(
        &self,
        rows: Rc<Vec<DiffRow>>,
        view: Option<std::sync::Arc<DiffView>>,
        design: &Design,
        cx: &mut App,
    ) -> AnyElement {
        diff_view::diff_list(
            diff_view::DiffList {
                id: "diff",
                rows,
                view,
                colors: DiffColors::from_design(design),
                mono: design.mono.clone(),
                scroll: &self.diff_scroll,
                on_gap: self.gap_handler(),
            },
            cx,
        )
    }
}

/// What the diff side shows in place of files it does not have.
pub(super) enum FilesStatus {
    Loading(String),
    Error(String),
    Empty(String),
}

impl FilesStatus {
    pub(super) fn render(&self, design: &Design) -> AnyElement {
        match self {
            Self::Loading(text) => loading(text, design),
            Self::Error(text) => message(text, design.remove_text, design),
            Self::Empty(text) => message(text, design.muted, design),
        }
    }
}

fn message(text: &str, color: Hsla, design: &Design) -> AnyElement {
    crate::ui::message(text, color, design).into_any_element()
}

/// A pane that is waiting for a diff: a spinner and a short label rather than
/// a blank area, which is what a big diff would otherwise show for a while.
fn loading(text: &str, design: &Design) -> AnyElement {
    crate::ui::loading_state(text.to_string(), design).into_any_element()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lamina_core::diff::FileDiff;
    use lamina_core::encoding::TextEncoding;
    use lamina_core::session::{DiffRequest, DiffView};

    use crate::style::encoding_label;

    fn view(old: TextEncoding, new: TextEncoding) -> DiffView {
        DiffView {
            request: DiffRequest::Staged {
                path: "設定.txt".into(),
            },
            diff: FileDiff::default(),
            old_highlights: Arc::new(Vec::new()),
            new_highlights: Arc::new(Vec::new()),
            lfs: None,
            old_text: Arc::from(""),
            new_text: Arc::from(""),
            old_encoding: old,
            new_encoding: new,
            gaps: Arc::from(Vec::new()),
            image: None,
        }
    }

    #[test]
    fn the_encoding_label_appears_only_for_non_utf8_text() {
        assert_eq!(
            encoding_label(&view(TextEncoding::UTF_8, TextEncoding::UTF_8)),
            None
        );
        let shift_jis = TextEncoding::from_label("Shift_JIS").unwrap();
        assert_eq!(
            encoding_label(&view(TextEncoding::UTF_8, shift_jis)),
            Some("Shift_JIS")
        );
        assert_eq!(
            encoding_label(&view(shift_jis, TextEncoding::UTF_8)),
            Some("Shift_JIS"),
            "a file converted from Shift_JIS still names the old encoding"
        );
    }
}
