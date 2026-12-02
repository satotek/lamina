//! The commit message box: the message textarea, the length guides, the
//! co-author completion, the amend toggle, the commit button and the
//! merge-message prefill rules.

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, FontWeight, IntoElement, ParentElement, Styled, Window, div, px,
};
use gpui_component::input::{Enter, Escape, IndentInline, MoveDown, MoveUp, Textarea};
use lamina_core::HeadInfo;
use lamina_core::Oid;
use lamina_core::session::{RepoSnapshot, RepositorySession};

use super::coauthor;
use super::commit_text::{self, SubjectTone};
use super::{PendingKind, WorktreePanel};
use crate::repo_view::RepoView;
use crate::style::Design;

impl WorktreePanel {
    pub(super) fn commit_box(
        &self,
        entity: Entity<RepoView>,
        snapshot: &RepoSnapshot,
        cx: &mut Context<RepoView>,
        design: &Design,
    ) -> AnyElement {
        let Some(input) = self.message_input.clone() else {
            return div().into_any_element();
        };
        let message = self.message(cx);
        let staged = snapshot.status.staged.len();
        let enabled = commit_enabled(
            staged,
            self.amend,
            &message_for_commit(&message, &self.template_comments),
            snapshot.busy.is_some() || self.pending.is_some(),
        );
        let guide = commit_text::guide(&message, design.summary_hint as usize);
        let counter_color = match guide.subject_tone {
            SubjectTone::Normal => design.muted,
            SubjectTone::Warning => design.warning(),
            SubjectTone::Danger => design.danger(),
        };

        let amend_box = {
            let entity = entity.clone();
            let design = design.clone();
            let checked = self.amend;
            div()
                .id("amend-checkbox")
                .flex()
                .items_center()
                .gap_1()
                .flex_none()
                .cursor_pointer()
                .text_size(design.px(11.0))
                .text_color(design.text)
                .on_click(move |_, window, cx| {
                    entity.update(cx, |this, cx| this.toggle_amend(window, cx));
                })
                .child(
                    div()
                        .w(design.px(12.0))
                        .h(design.px(12.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(design.px(3.0))
                        .border_1()
                        .border_color(design.border)
                        .text_size(design.px(9.0))
                        .text_color(design.accent)
                        .child(if checked { "✓" } else { "" }),
                )
                .child(t!("worktree.amend").to_string())
        };

        let commit_button = {
            let entity = entity.clone();
            let committing = matches!(self.pending, Some((_, PendingKind::Commit)));
            crate::ui::button(
                "commit-button",
                if staged == 1 {
                    t!("worktree.commit.one", count = staged).to_string()
                } else {
                    t!("worktree.commit.other", count = staged).to_string()
                },
            )
            .size(crate::ui::ButtonSize::Medium)
            .disabled(!enabled)
            .loading(committing)
            .child(
                div()
                    .px(design.px(5.0))
                    .py(design.px(1.0))
                    .rounded(design.px(4.0))
                    .bg(design.on_accent.opacity(0.18))
                    .text_size(design.px(10.5))
                    .child(commit_key_label()),
            )
            .on_click(move |_, _, cx| {
                entity.update(cx, |this, cx| this.commit_worktree(cx));
            })
        };
        let history_button = {
            let entity = entity.clone();
            crate::ui::button("show-history", t!("worktree.history_button").to_string())
                .ghost()
                .on_click(move |_, window, cx| {
                    entity.update(cx, |this, cx| this.close_worktree(window, cx));
                })
        };

        let status = match (&self.error, &self.notice) {
            (Some(error), _) => div()
                .text_size(design.px(10.0))
                .text_color(design.danger())
                .child(error.clone())
                .into_any_element(),
            (None, Some(notice)) => div()
                .text_size(design.px(10.0))
                .text_color(design.success())
                .child(notice.clone())
                .into_any_element(),
            (None, None) => div()
                .text_size(design.px(10.0))
                .text_color(design.muted)
                .child(if snapshot.busy.is_some() {
                    t!("worktree.working").to_string()
                } else {
                    String::new()
                })
                .into_any_element(),
        };

        let long_body = long_body_hint(guide.long_body_lines);
        let second_line = guide
            .crowded_second_line
            .then(|| t!("worktree.commit.blank_second_line").to_string());
        let soft_limit = commit_text::SUBJECT_HINT;
        let counter = t!(
            "worktree.commit.subject_counter",
            length = guide.subject_chars,
            limit = soft_limit
        );
        let popup = self.coauthor_popup(&entity, design);

        let box_entity = entity.clone();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .gap_2()
            .p_3()
            .bg(design.chrome)
            .border_t_1()
            .border_color(design.border)
            .child(
                div()
                    .text_size(design.px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(design.muted)
                    .child(t!("worktree.commit_message").to_string()),
            )
            .child(
                Textarea::new(&input)
                    .h(design.px(84.0))
                    .w_full()
                    .text_size(px(design.code)),
            )
            .when_some(popup, |column, popup| column.child(popup))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(history_button)
                    .child(amend_box)
                    .when_some(long_body, |row, hint| {
                        row.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(design.px(10.0))
                                .text_color(design.warning())
                                .child(hint),
                        )
                    })
                    .when_some(second_line, |row, hint| {
                        row.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(design.px(10.0))
                                .text_color(design.muted)
                                .child(hint),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_size(design.px(11.0))
                            .text_color(counter_color)
                            .child(counter.to_string()),
                    )
                    .child(div().flex_1())
                    .child(commit_button),
            )
            .child(status)
            // The completion owns a few keys while it is open. Capture phase,
            // because the textarea handles these as its own actions.
            .capture_action::<MoveUp>({
                let entity = box_entity.clone();
                move |_: &MoveUp, _, cx| {
                    let handled =
                        entity.update(cx, |view, cx| view.worktree.move_coauthor_selection(-1, cx));
                    if handled {
                        cx.stop_propagation();
                    }
                }
            })
            .capture_action::<MoveDown>({
                let entity = box_entity.clone();
                move |_: &MoveDown, _, cx| {
                    let handled =
                        entity.update(cx, |view, cx| view.worktree.move_coauthor_selection(1, cx));
                    if handled {
                        cx.stop_propagation();
                    }
                }
            })
            .capture_action::<Enter>({
                let entity = box_entity.clone();
                move |action: &Enter, window, cx| {
                    if action.secondary || action.shift {
                        return;
                    }
                    if entity.update(cx, |view, cx| view.accept_coauthor(window, cx)) {
                        cx.stop_propagation();
                    }
                }
            })
            .capture_action::<IndentInline>({
                let entity = box_entity.clone();
                move |_: &IndentInline, window, cx| {
                    if entity.update(cx, |view, cx| view.accept_coauthor(window, cx)) {
                        cx.stop_propagation();
                    }
                }
            })
            .capture_action::<Escape>({
                let entity = box_entity;
                move |_: &Escape, _, cx| {
                    let handled = entity.update(cx, |view, cx| view.worktree.dismiss_coauthor(cx));
                    if handled {
                        cx.stop_propagation();
                    }
                }
            })
            .into_any_element()
    }

    /// The open co-author completion, as a compact list under the editor.
    ///
    /// The textarea has no completion provider of its own — only the code
    /// editor does — so the list is built from the shared list rows, and the
    /// commit box captures the few keys the completion needs while it is open.
    fn coauthor_popup(&self, entity: &Entity<RepoView>, design: &Design) -> Option<AnyElement> {
        let completion = self.coauthors.open()?;
        let mut list = div()
            .id("coauthor-completion")
            .flex()
            .flex_col()
            .gap(design.px(1.0))
            .p(design.px(3.0))
            .rounded(design.px(6.0))
            .bg(design.panel)
            .border_1()
            .border_color(design.border)
            .occlude();
        for (index, person) in completion.matches().iter().enumerate() {
            let mut row = crate::ui::list_row(
                ("coauthor-completion-row", index),
                crate::ui::RowState::NORMAL.selected(index == completion.selected()),
                design,
            )
            .h(design.px(24.0))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .px_2()
            .rounded(design.px(4.0))
            .text_size(px(design.small()))
            .text_color(design.text)
            .cursor_pointer()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(div().truncate().child(person.name.clone()))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(design.muted)
                            .child(format!("<{}>", person.email)),
                    ),
            );
            let entity = entity.clone();
            row = row.on_click(move |_, window, cx| {
                entity.update(cx, |view, cx| view.accept_coauthor_at(index, window, cx));
            });
            list = list.child(row);
        }
        Some(list.into_any_element())
    }

    /// Moves the completion highlight, if it is open.
    pub(super) fn move_coauthor_selection(
        &mut self,
        delta: isize,
        cx: &mut Context<RepoView>,
    ) -> bool {
        if !self.coauthors.is_open() {
            return false;
        }
        self.coauthors.move_selection(delta);
        cx.notify();
        true
    }

    pub(super) fn dismiss_coauthor(&mut self, cx: &mut Context<RepoView>) -> bool {
        if !self.coauthors.is_open() {
            return false;
        }
        self.coauthors.close();
        cx.notify();
        true
    }
}

impl RepoView {
    /// Recomputes the co-author completion from the message box's contents.
    ///
    /// Runs from the input's `Change` event, so it reads the value the edit
    /// produced and the cursor it left behind. The candidate list is taken from
    /// the history the view already published, once; a repository with no
    /// commits simply has nobody to suggest.
    pub(super) fn sync_coauthor_completion(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.worktree.message_input.clone() else {
            return;
        };
        let (message, cursor) = {
            let state = input.read(cx);
            (state.value().to_string(), state.cursor())
        };
        let Some(query) = coauthor::trailer_query(&message, cursor) else {
            self.worktree.coauthors.close();
            return;
        };
        if self.worktree.coauthors.people().is_empty() {
            let people = self
                .session
                .as_ref()
                .map(|session| session.snapshot())
                .map(|snapshot| {
                    let commits = &snapshot.commits;
                    coauthor::recent_authors(
                        (0..commits.len())
                            .filter_map(|index| commits.get(index).map(|(commit, _)| commit)),
                        coauthor::SCAN_COMMITS,
                    )
                })
                .unwrap_or_default();
            self.worktree.coauthors.set_people(people);
        }
        self.worktree.coauthors.offer(query);
    }

    /// Inserts the highlighted suggestion at the cursor.
    ///
    /// The replacement goes through the input's own edit path so the change is
    /// undoable and the textarea emits its `Change`, which recomputes (and
    /// closes) the completion from the new text.
    pub(super) fn accept_coauthor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((query, person)) = self.worktree.coauthors.selected() else {
            return false;
        };
        let Some(input) = self.worktree.message_input.clone() else {
            return false;
        };
        let label = person.label();
        self.worktree.coauthors.close();
        input.update(cx, |state, cx| {
            state.set_selected_range(query.start..query.end, cx);
            state.replace(label, window, cx);
        });
        cx.notify();
        true
    }

    /// [`accept_coauthor`](Self::accept_coauthor) for a click: the clicked row
    /// becomes the highlight before it is inserted.
    fn accept_coauthor_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.worktree.coauthors.select(index);
        self.accept_coauthor(window, cx);
    }
}

#[cfg(not(target_os = "macos"))]
fn commit_key_label() -> &'static str {
    "Ctrl ↵"
}

#[cfg(target_os = "macos")]
fn commit_key_label() -> &'static str {
    "⌘↵"
}

/// The hint for body lines over [`commit_text::BODY_LIMIT`], with the count
/// selecting the singular or plural message.
fn long_body_hint(lines: usize) -> Option<String> {
    let limit = commit_text::BODY_LIMIT;
    match lines {
        0 => None,
        1 => Some(t!("worktree.commit.long_body.one", limit = limit).to_string()),
        count => {
            let hint = t!(
                "worktree.commit.long_body.other",
                count = count,
                limit = limit
            );
            Some(hint.to_string())
        }
    }
}

/// Commit button rule: a message and something to commit, unless amending.
pub(super) fn commit_enabled(staged: usize, amend: bool, message: &str, busy: bool) -> bool {
    !busy && !message.trim().is_empty() && (amend || staged > 0)
}

pub(super) fn trim_message(message: &str) -> String {
    message.trim().to_owned()
}

/// The message the box would commit.
///
/// The template's comment lines are dropped here: the app commits with
/// `git commit -F -`, whose `whitespace` cleanup keeps `#` lines, while an
/// editor-based `git commit` uses `strip` and removes them. Only the lines the
/// template contributed are dropped, so a `#` line the person typed stays.
pub(super) fn message_for_commit(message: &str, template_comments: &[String]) -> String {
    trim_message(&commit_text::strip_template_comments(
        message,
        template_comments,
    ))
}

/// HEAD's full message, used to prefill the amend box.
///
/// A single object read through gix, so it stays on the UI thread instead of
/// adding a session round trip for every amend toggle. A remote tab reads it
/// in the background instead; see [`RepoView::toggle_amend`].
pub(super) fn previous_message(session: &dyn RepositorySession) -> Option<String> {
    let head = amend_head(session)?;
    session.reader().commit_message(head).ok()
}

/// The commit whose message an amend would start from.
pub(super) fn amend_head(session: &dyn RepositorySession) -> Option<Oid> {
    match session.snapshot().head.as_ref()? {
        HeadInfo::Branch {
            target: Some(target),
            ..
        } => Some(*target),
        HeadInfo::Detached { target } => Some(*target),
        HeadInfo::Branch { target: None, .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_needs_a_message_and_staged_work_unless_amending() {
        assert!(commit_enabled(1, false, "subject", false));
        assert!(!commit_enabled(1, false, "subject", true), "busy session");
        assert!(!commit_enabled(1, false, "  \n\t", false), "blank message");
        assert!(
            !commit_enabled(0, false, "subject", false),
            "nothing staged"
        );
        assert!(
            commit_enabled(0, true, "subject", false),
            "amend can rewrite a message without staged content"
        );
    }

    #[test]
    fn messages_are_trimmed_at_both_ends() {
        assert_eq!(trim_message("  subject\n\nbody  \n\n"), "subject\n\nbody");
        assert_eq!(trim_message("\n\n"), "");
    }

    #[test]
    fn a_template_comment_never_reaches_the_commit() {
        let comments = vec!["# Write your message here".to_owned()];
        assert_eq!(
            message_for_commit("subject\n\n# Write your message here\n\nbody\n", &comments),
            "subject\n\nbody"
        );
        assert_eq!(
            message_for_commit("subject\n\n# my own note\n", &comments),
            "subject\n\n# my own note"
        );
        assert_eq!(
            message_for_commit("# Write your message here\n", &comments),
            ""
        );
    }

    #[test]
    fn the_body_hint_counts_lines_and_picks_the_plural_message() {
        assert_eq!(long_body_hint(0), None);
        assert_eq!(
            long_body_hint(1).as_deref(),
            Some("1 body line is longer than 72 characters")
        );
        assert_eq!(
            long_body_hint(3).as_deref(),
            Some("3 body lines are longer than 72 characters")
        );
    }

    #[test]
    fn the_guide_steps_with_the_summary_setting() {
        let guide = commit_text::guide("subject", 72);
        assert_eq!(guide.subject_chars, 7);
        assert_eq!(guide.subject_tone, SubjectTone::Normal);
    }
}
