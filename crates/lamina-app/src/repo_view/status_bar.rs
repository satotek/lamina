//! The status bar: what runs now, the last git command and the last error.

use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Task, div, px,
};
use gpui_component::tooltip::Tooltip;
use lamina_core::HeadInfo;
use lamina_core::UpstreamInfo;
use lamina_core::git_cli::CommandRecord;

use std::time::{Duration, Instant, SystemTime};

use super::RepoView;
use crate::style::Design;

/// How long the bar keeps a message before treating it as stale. Long enough
/// to read a path or an error, short enough that a message about an old
/// failure does not look like the outcome of the last action.
pub(super) const STATUS_MESSAGE_TTL: Duration = Duration::from_secs(30);

const AGE_SECOND: Duration = Duration::from_secs(1);
const AGE_MINUTE: Duration = Duration::from_secs(60);
const AGE_HOUR: Duration = Duration::from_secs(3600);
const AGE_DAY: Duration = Duration::from_secs(86400);

/// The bucket an idle command's age is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Age {
    /// The command finished less than a second ago.
    JustNow,
    Seconds(u64),
    Minutes(u64),
    Hours(u64),
    Days(u64),
}

/// The bucket `elapsed` belongs to. Seconds keep the bar readable while a
/// command is fresh without asking the reader to convert milliseconds.
pub(super) fn age_of(elapsed: Duration) -> Age {
    let seconds = elapsed.as_secs();
    match seconds {
        0 => Age::JustNow,
        1..=59 => Age::Seconds(seconds),
        60..=3599 => Age::Minutes(seconds / 60),
        3600..=86399 => Age::Hours(seconds / 3600),
        _ => Age::Days(seconds / 86400),
    }
}

/// How long the drawn age stays true, so the wake loop fires once per second
/// while the age is in seconds and once per bucket after that. Waking on the
/// boundary instead of polling keeps an idle window from repainting for a
/// label that has not changed.
pub(super) fn age_refresh(elapsed: Duration) -> Duration {
    let unit = match age_of(elapsed) {
        Age::JustNow | Age::Seconds(_) => AGE_SECOND,
        Age::Minutes(_) => AGE_MINUTE,
        Age::Hours(_) => AGE_HOUR,
        Age::Days(_) => AGE_DAY,
    };
    unit - Duration::from_nanos((elapsed.as_nanos() % unit.as_nanos()) as u64)
}

/// The localized text for a bucket.
pub(super) fn age_label(age: Age) -> String {
    match age {
        Age::JustNow => t!("status.age.now").to_string(),
        Age::Seconds(count) => t!("status.age.seconds", count = count).to_string(),
        Age::Minutes(count) => t!("status.age.minutes", count = count).to_string(),
        Age::Hours(count) => t!("status.age.hours", count = count).to_string(),
        Age::Days(count) => t!("status.age.days", count = count).to_string(),
    }
}

/// `git <subcommand>`, short enough for one status line. Flags and paths would
/// crowd the bar; the tooltip keeps them.
pub(super) fn command_summary(args: &[String]) -> String {
    match args.first() {
        Some(subcommand) => format!("git {subcommand}"),
        None => "git".to_owned(),
    }
}

/// `git <args> · 12.3 ms`, with a non-zero exit code kept visible. The idle
/// line shows [`command_summary`]; this is its tooltip.
fn command_line(record: &CommandRecord) -> String {
    let mut line = String::from("git");
    for arg in &record.args {
        line.push(' ');
        line.push_str(arg);
    }
    if let Some(code) = record.exit_code
        && code != 0
    {
        line.push_str(&format!(" (exit {code})"));
    }
    let ms = record.duration.as_secs_f64() * 1000.0;
    format!("{line} · {ms:.1} ms")
}

/// The last finished command the user asked for, built from the record the
/// session already publishes to the command log. The idle line needs only the
/// summary, outcome and finish time, so it does not read the log back.
pub(super) struct LastCommand {
    summary: String,
    /// Full argv with duration, for the tooltip.
    detail: String,
    failed: bool,
    /// When the command finished, not when it started: an age measured from
    /// the start would read older than the result the reader just saw.
    at: SystemTime,
}

impl LastCommand {
    /// `None` for a capability probe such as `git lfs version`: it fails
    /// whenever the optional tool is missing, and that must not read like a
    /// failure the user caused.
    pub(super) fn from_record(record: &CommandRecord) -> Option<Self> {
        if record.internal {
            return None;
        }
        Some(Self {
            summary: command_summary(&record.args),
            detail: command_line(record),
            failed: record.exit_code != Some(0),
            at: record.started_at + record.duration,
        })
    }
}

/// `develop ↑2 ↓5` for a branch with counts, just the name when it is level
/// with its upstream, and nothing to compare against when the upstream is
/// absent or was deleted. A detached HEAD is handled by the caller.
pub(super) fn branch_label(name: &str, upstream: Option<&UpstreamInfo>) -> Option<String> {
    let upstream = upstream?;
    if upstream.gone {
        return None;
    }
    let mut label = name.to_owned();
    if let (Some(ahead), Some(behind)) = (upstream.ahead, upstream.behind) {
        if ahead > 0 {
            label.push(' ');
            label.push_str(&t!("branch.upstream.ahead", count = ahead));
        }
        if behind > 0 {
            label.push(' ');
            label.push_str(&t!("branch.upstream.behind", count = behind));
        }
    }
    Some(label)
}

/// Whether the message first shown at `shown` has outlived the bar's window.
pub(super) fn status_message_expired(shown: Option<Instant>, now: Instant) -> bool {
    shown.is_some_and(|shown| now.saturating_duration_since(shown) >= STATUS_MESSAGE_TTL)
}

/// What a new observation of the status line found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// The same message is still fresh.
    Fresh,
    /// The message changed, so its time starts now.
    Changed,
    /// The message stayed too long and the caller must drop it.
    Expired,
}

/// The one status message on screen and when it appeared.
///
/// The bar has a single slot, and several actions only write an error or a
/// note without clearing the other. Tracking the text here means every path
/// that leaves a message behind is covered: a later message resets the clock,
/// and a message nothing replaces is retired on its own.
#[derive(Default)]
pub(super) struct StatusClock {
    shown: Option<(String, Instant)>,
    /// The command whose age the idle line draws, with the wake loop that
    /// keeps it current. The finish time is the key, so a newer command drops
    /// the old loop instead of letting two timers race.
    age: Option<(SystemTime, Task<()>)>,
}

impl StatusClock {
    pub(super) fn observe(&mut self, text: &str, now: Instant) -> Seen {
        match &self.shown {
            Some((shown, at)) if shown == text => {
                if status_message_expired(Some(*at), now) {
                    self.shown = None;
                    Seen::Expired
                } else {
                    Seen::Fresh
                }
            }
            _ => {
                self.shown = Some((text.to_owned(), now));
                Seen::Changed
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.shown = None;
    }
}

impl RepoView {
    /// Retires a status message once it has been visible long enough, and
    /// schedules the repaint that makes the retirement visible. Runs from
    /// every frame so a message set by a less central action is covered too.
    pub(super) fn observe_status(&mut self, cx: &mut Context<Self>) {
        self.observe_message(cx);
        self.observe_command_age(cx);
    }

    fn observe_message(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self
            .status_error
            .clone()
            .or_else(|| self.status_note.clone())
        else {
            self.status_clock.clear();
            return;
        };
        match self.status_clock.observe(&text, Instant::now()) {
            Seen::Expired => {
                self.status_error = None;
                self.status_note = None;
                cx.notify();
            }
            Seen::Changed => {
                // Nothing else repaints when a message nobody replaces goes
                // stale, so one timer per new message wakes the view.
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(STATUS_MESSAGE_TTL).await;
                    this.update(cx, |this, cx| this.observe_status(cx)).ok();
                })
                .detach();
            }
            Seen::Fresh => {}
        }
    }

    /// Wakes the view when the idle line's relative time changes. The loop is
    /// keyed by the command's finish time: a newer command replaces it, and no
    /// timer runs when there is nothing to age.
    fn observe_command_age(&mut self, cx: &mut Context<Self>) {
        let at = self.last_command.as_ref().map(|command| command.at);
        if self.status_clock.age.as_ref().map(|(at, _)| *at) == at {
            return;
        }
        self.status_clock.age = None;
        let Some(at) = at else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            loop {
                let elapsed = SystemTime::now().duration_since(at).unwrap_or_default();
                cx.background_executor().timer(age_refresh(elapsed)).await;
                let alive = this
                    .update(cx, |this, cx| {
                        if !this
                            .last_command
                            .as_ref()
                            .is_some_and(|command| command.at == at)
                        {
                            return false;
                        }
                        // An inactive tab is not on screen; its age is
                        // recomputed from the wall clock when it comes back.
                        if this.active {
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        });
        self.status_clock.age = Some((at, task));
    }

    /// Drops the current message. A new action replaces whatever an earlier
    /// one left, so a success never leaves an old failure on screen.
    pub(super) fn clear_status(&mut self) {
        self.status_error = None;
        self.status_note = None;
        self.status_clock.clear();
    }

    /// The status line when nothing else is reporting. An unwatched remote
    /// helper cannot see edits made outside the app, so the line says that a
    /// refresh is required instead of claiming the tab is watching.
    pub(super) fn idle_status(&self) -> String {
        if self
            .session
            .as_ref()
            .is_some_and(|session| !session.watches_filesystem())
        {
            t!("status.remote_unwatched").to_string()
        } else {
            t!("status.watching").to_string()
        }
    }

    /// The current branch and its tracking counts, read from the snapshot the
    /// view already holds. No repository read is started for the status line.
    fn branch_idle_label(&self) -> Option<String> {
        let snapshot = self.session.as_ref()?.snapshot();
        let HeadInfo::Branch { short_name, .. } = snapshot.head.as_ref()? else {
            return None;
        };
        branch_label(short_name, snapshot.upstreams.get(short_name))
    }

    /// What the bar says when no command is running: the last command with
    /// its outcome and age, or the branch before anything has run. A message
    /// or error is drawn in its own slot on the right.
    fn idle_segment(&self, design: &Design) -> Option<AnyElement> {
        if let Some(command) = &self.last_command {
            let age = age_label(age_of(
                SystemTime::now()
                    .duration_since(command.at)
                    .unwrap_or_default(),
            ));
            let failed = command.failed;
            let text_color = if failed {
                design.remove_text
            } else {
                design.muted
            };
            let mark_color = if failed {
                design.remove_text
            } else {
                design.add_text
            };
            let mark = if failed {
                t!("status.command_failure").to_string()
            } else {
                t!("status.command_success").to_string()
            };
            let detail = command.detail.clone();
            let summary = lamina_core::text::truncate_width(&command.summary, 48);
            let width = design.px(520.0);
            return Some(
                div()
                    .id("status-last-command")
                    .flex()
                    .items_center()
                    .gap(design.px(5.0))
                    .flex_none()
                    .min_w_0()
                    .font_family(design.mono.clone())
                    .text_color(text_color)
                    .child(div().truncate().child(summary))
                    .child(div().text_color(mark_color).child(mark))
                    .child(div().truncate().child(age))
                    .tooltip(move |window, cx| {
                        let detail = detail.clone();
                        Tooltip::element(move |_, _| div().max_w(width).child(detail.clone()))
                            .build(window, cx)
                    })
                    .into_any_element(),
            );
        }
        let label = self.branch_idle_label()?;
        let label = lamina_core::text::truncate_width(&label, 60);
        Some(
            div()
                .flex_none()
                .min_w_0()
                .truncate()
                .font_family(design.mono.clone())
                .text_color(design.muted)
                .child(label)
                .into_any_element(),
        )
    }

    pub(super) fn status_bar(&self, design: &Design) -> AnyElement {
        let error = self.status_error.clone();
        let note = self.status_note.clone();
        // The activity segment names what is running; the idle segment follows
        // it with the last command, whose tooltip carries the actual argv
        // because that is what users ask for when a command is slow.
        let activity = self.activity.status(Instant::now());
        let operation = self.remote_status(design);

        let mut leading = div()
            .flex()
            .items_center()
            .gap(design.px(10.0))
            .flex_1()
            .min_w_0();
        // Shown immediately, not after the activity delay. A fetch never gets
        // an activity label, so this button is the way to stop it.
        if self.can_cancel_running_operation() {
            let entity = self.entity();
            leading = leading.child(
                crate::ui::button("status-cancel", t!("common.cancel").to_string())
                    .ghost()
                    .size(crate::ui::ButtonSize::Tiny)
                    .tooltip(t!("action.cancel_running_operation").to_string())
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |view, cx| {
                            view.cancel_running_operation(cx);
                        });
                    }),
            );
        }
        if let Some(activity) = activity {
            leading = leading
                .child(crate::ui::spinner("status-activity", design, 11.0))
                .child(
                    div()
                        .flex_none()
                        .text_color(design.accent)
                        .child(activity.label),
                );
            if let Some(elapsed) = activity.elapsed {
                leading = leading.child(div().flex_none().text_color(design.muted).child(elapsed));
            }
        } else {
            leading = leading.child(
                div()
                    .flex_none()
                    .w(design.px(7.0))
                    .h(design.px(7.0))
                    .rounded_full()
                    .bg(design.add_text),
            );
        }
        if let Some(idle) = self.idle_segment(design) {
            leading = leading.child(idle);
        }

        let mut bar = div()
            .flex()
            .items_center()
            .justify_between()
            .h(design.px(26.0))
            .flex_none()
            .px_3()
            .gap(design.px(10.0))
            .bg(design.chrome)
            .border_t_1()
            .border_color(design.border)
            .text_size(px(design.small()))
            .child(leading);
        // Only while a fetch, pull or push runs: the bar otherwise keeps its
        // command log and last-error slots.
        if let Some(operation) = operation {
            bar = bar.child(operation);
        }
        if let Some(quality) = self.connection_quality() {
            let slow = quality.slow;
            let mut chip = div()
                .id("status-rtt")
                .flex_none()
                .text_color(if slow {
                    design.remove_text
                } else {
                    design.remote_text
                })
                .child(quality.label);
            if slow {
                let tip = t!("status.ssh_slow_tooltip").to_string();
                chip = chip.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
            }
            bar = bar.child(chip);
        }
        let is_error = error.is_some();
        let message = error.or(note);
        // A git error rarely fits the bar; the tooltip carries the whole text
        // so the advice at its end ("commit or stash …") stays readable.
        let mut slot = div()
            .id("status-message")
            .max_w(design.px(720.0))
            .truncate()
            .text_color(if is_error {
                design.remove_text
            } else {
                design.muted
            });
        if let Some(full) = message.clone() {
            // The bar sits at the window's bottom right, so an unbounded
            // tooltip would run off the window; a fixed width wraps instead.
            let width = design.px(520.0);
            slot = slot.tooltip(move |window, cx| {
                let full = full.clone();
                Tooltip::element(move |_, _| div().max_w(width).child(full.clone()))
                    .build(window, cx)
            });
        }
        bar.child(slot.child(message.unwrap_or_else(|| self.idle_status())))
            .into_any_element()
    }
}

#[cfg(test)]
mod status_clock_tests {
    use super::{STATUS_MESSAGE_TTL, Seen, StatusClock, status_message_expired};
    use std::time::{Duration, Instant};

    #[test]
    fn a_status_message_expires_after_its_window() {
        let now = Instant::now();
        assert!(!status_message_expired(None, now));
        assert!(!status_message_expired(
            Some(now),
            now + STATUS_MESSAGE_TTL - Duration::from_secs(1)
        ));
        assert!(status_message_expired(Some(now), now + STATUS_MESSAGE_TTL));
    }

    #[test]
    fn a_replaced_message_gets_a_fresh_window() {
        let start = Instant::now();
        let mut clock = StatusClock::default();

        assert_eq!(clock.observe("first failure", start), Seen::Changed);
        assert_eq!(
            clock.observe("first failure", start + Duration::from_secs(5)),
            Seen::Fresh
        );

        // A later action leaves a new message: it must not inherit the age of
        // the message it replaced.
        assert_eq!(
            clock.observe("done", start + STATUS_MESSAGE_TTL),
            Seen::Changed
        );
        assert_eq!(
            clock.observe("done", start + STATUS_MESSAGE_TTL + Duration::from_secs(1)),
            Seen::Fresh
        );
        assert_eq!(
            clock.observe("done", start + STATUS_MESSAGE_TTL * 2),
            Seen::Expired
        );
        // Once expired, the same text seen again starts over.
        assert_eq!(
            clock.observe("done", start + STATUS_MESSAGE_TTL * 2),
            Seen::Changed
        );
    }
}

#[cfg(test)]
mod idle_content_tests {
    use super::{Age, LastCommand, age_of, age_refresh, branch_label, command_summary};
    use lamina_core::UpstreamInfo;
    use lamina_core::git_cli::CommandRecord;
    use std::time::{Duration, SystemTime};

    fn record(args: &[&str], exit_code: Option<i32>, internal: bool) -> CommandRecord {
        CommandRecord {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            started_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            duration: Duration::from_millis(12),
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            internal,
        }
    }

    fn upstream(name: &str, ahead: Option<u32>, behind: Option<u32>) -> UpstreamInfo {
        UpstreamInfo {
            name: name.to_owned(),
            ahead,
            behind,
            gone: false,
        }
    }

    #[test]
    fn a_summary_keeps_only_the_subcommand() {
        assert_eq!(
            command_summary(&["status".into(), "--porcelain=v2".into()]),
            "git status"
        );
        assert_eq!(
            command_summary(&["fetch".into(), "--prune".into(), "origin".into()]),
            "git fetch"
        );
        assert_eq!(command_summary(&[]), "git");
    }

    #[test]
    fn the_last_command_carries_its_outcome_and_finish_time() {
        let command = LastCommand::from_record(&record(&["push"], Some(0), false))
            .expect("a user command is shown");
        assert_eq!(command.summary, "git push");
        assert_eq!(command.detail, "git push · 12.0 ms");
        assert!(!command.failed);
        assert_eq!(
            command.at,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000) + Duration::from_millis(12)
        );

        let failed = LastCommand::from_record(&record(&["push"], Some(128), false))
            .expect("a failed user command is still shown");
        assert!(failed.failed);
        assert_eq!(failed.detail, "git push (exit 128) · 12.0 ms");

        // A killed process has no exit code and is a failure too.
        let killed = LastCommand::from_record(&record(&["push"], None, false))
            .expect("a killed user command is still shown");
        assert!(killed.failed);
    }

    #[test]
    fn a_capability_probe_never_becomes_the_last_command() {
        assert!(LastCommand::from_record(&record(&["lfs", "version"], Some(1), true)).is_none());

        // The same argv from the user (a custom command, say) still shows.
        let asked = LastCommand::from_record(&record(&["lfs", "version"], Some(1), false))
            .expect("a user command is shown");
        assert_eq!(asked.summary, "git lfs");
        assert!(asked.failed);
    }

    #[test]
    fn an_age_walks_from_seconds_to_days() {
        assert_eq!(age_of(Duration::from_millis(400)), Age::JustNow);
        assert_eq!(age_of(Duration::from_secs(3)), Age::Seconds(3));
        assert_eq!(age_of(Duration::from_secs(59)), Age::Seconds(59));
        assert_eq!(age_of(Duration::from_secs(60)), Age::Minutes(1));
        assert_eq!(age_of(Duration::from_secs(90)), Age::Minutes(1));
        assert_eq!(age_of(Duration::from_secs(3600)), Age::Hours(1));
        assert_eq!(age_of(Duration::from_secs(86_400)), Age::Days(1));
        assert_eq!(age_of(Duration::from_secs(86_400 * 3 + 5)), Age::Days(3));
    }

    #[test]
    fn the_wake_lands_on_the_next_boundary() {
        assert_eq!(
            age_refresh(Duration::from_millis(400)),
            Duration::from_millis(600)
        );
        // Seconds tick once a second, so a label at 3.5 s wakes in 0.5 s.
        assert_eq!(
            age_refresh(Duration::from_millis(3_500)),
            Duration::from_millis(500)
        );
        // Minutes change every minute; 90 s is halfway to the next one.
        assert_eq!(
            age_refresh(Duration::from_secs(90)),
            Duration::from_secs(30)
        );
        // Hours and days need no repaint until their own boundary.
        assert_eq!(
            age_refresh(Duration::from_secs(3600 + 1800)),
            Duration::from_secs(1800)
        );
        assert_eq!(
            age_refresh(Duration::from_secs(86_400 * 2 + 3600)),
            Duration::from_secs(86_400 - 3600)
        );
    }

    #[test]
    fn a_branch_shows_only_the_sides_that_differ() {
        assert_eq!(
            branch_label(
                "develop",
                Some(&upstream("origin/develop", Some(2), Some(5)))
            )
            .as_deref(),
            Some("develop ↑2 ↓5")
        );
        assert_eq!(
            branch_label("main", Some(&upstream("origin/main", Some(3), Some(0)))).as_deref(),
            Some("main ↑3")
        );
        assert_eq!(
            branch_label("main", Some(&upstream("origin/main", Some(0), Some(4)))).as_deref(),
            Some("main ↓4")
        );
        assert_eq!(
            branch_label("main", Some(&upstream("origin/main", Some(0), Some(0)))).as_deref(),
            Some("main"),
            "a branch level with its upstream needs no counts"
        );
        assert_eq!(
            branch_label("main", Some(&upstream("origin/main", None, None))).as_deref(),
            Some("main"),
            "unknown counts leave only the name"
        );
        assert_eq!(
            branch_label("main", None),
            None,
            "no upstream means nothing"
        );
        let mut gone = upstream("origin/main", Some(0), Some(0));
        gone.gone = true;
        assert_eq!(branch_label("main", Some(&gone)), None);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use gpui::{QuitMode, VisualTestContext};
    use lamina_core::session::{Operation, SessionEvent};
    use lamina_core::test_support::TestRepo;

    use super::RepoView;
    use crate::repo_view::Launch;

    fn prepare(cx: &mut gpui::App) {
        cx.set_quit_mode(QuitMode::Explicit);
        gpui_component::init(cx);
        cx.set_global(crate::settings::Settings::default());
        crate::actions::bind(cx);
    }

    fn sh_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    /// A pre-commit hook that sleeps, so cancel has a live git child to kill.
    fn install_slow_hook(repo: &TestRepo) -> std::path::PathBuf {
        let hooks = repo.path().join(".git/hooks");
        std::fs::create_dir_all(&hooks).expect("hooks dir");
        let marker = repo.path().join(".git/hook-started");
        let script = format!(
            "#!/bin/sh\ntouch {}\nsleep 30\n",
            sh_quote(&marker.display().to_string())
        );
        let hook = hooks.join("pre-commit");
        std::fs::write(&hook, script).expect("write hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("hook mode");
        repo.git(&["config", "core.hooksPath", &hooks.display().to_string()]);
        marker
    }

    #[gpui::test]
    fn cancelling_a_commit_reaches_the_session_and_clears_the_status(
        cx: &mut gpui::TestAppContext,
    ) {
        // The session's worker threads wake the test scheduler from outside it.
        cx.dispatcher.allow_parking();
        cx.update(prepare);

        let repo = TestRepo::new();
        repo.git(&["config", "user.name", "Lamina Test"]);
        repo.git(&["config", "user.email", "lamina@example.invalid"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.write("README.md", "one\n");
        let first = repo.commit("initial");
        let marker = install_slow_hook(&repo);
        repo.write("README.md", "two\n");
        repo.git(&["add", "README.md"]);

        let window = cx.add_window(|window, cx| {
            RepoView::new(Launch::open_with(repo.path(), None), window, cx)
        });
        let view = window.root(cx).expect("the window's root view");
        let mut vcx = VisualTestContext::from_window(window.into(), cx);

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < deadline, "the history did not load");
            std::thread::sleep(Duration::from_millis(20));
            vcx.run_until_parked();
            if view.read_with(&vcx, |view, _| view.commit_count()) >= 1 {
                break;
            }
        }

        vcx.update(|window, cx| {
            view.update(cx, |view, cx| {
                let started = view.run_operation(
                    Operation::Commit {
                        message: "should not land".into(),
                        amend: false,
                    },
                    "Commit",
                    window,
                    cx,
                );
                assert!(started.is_some(), "the commit did not start");
                assert!(
                    view.can_cancel_running_operation(),
                    "cancel must be offered before the activity delay"
                );
            });
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        while !marker.exists() {
            assert!(
                Instant::now() < deadline,
                "the pre-commit hook did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
            vcx.run_until_parked();
        }

        vcx.update(|_window, cx| {
            view.update(cx, |view, cx| {
                let running = view
                    .session
                    .as_ref()
                    .and_then(|session| session.snapshot().busy)
                    .expect("the commit is running");
                assert!(view.cancel_running_operation(cx));
                // The session's start event can reach the view after the
                // cancel on a busy machine. It must not wipe the note.
                view.on_event(SessionEvent::OperationStarted { id: running }, cx);
                assert!(
                    view.activity.is_empty(),
                    "cancel left the activity segment in place"
                );
                assert!(!view.remote.is_running());
                assert_eq!(view.status_error, None);
                assert_eq!(
                    view.status_note.as_deref(),
                    Some(t!("status.cancelled").as_ref())
                );
            });
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            std::thread::sleep(Duration::from_millis(20));
            vcx.run_until_parked();
            // `is_busy` stays true until OperationFinished, which is the event
            // that would paint a red error if cancel were treated as a failure.
            let settled = view.read_with(&vcx, |view, _| {
                !view.is_busy() && view.status_error.is_none()
            });
            if settled {
                assert_eq!(repo.head(), first, "the cancelled commit must not land");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cancel did not finish; head {} first {first}",
                repo.head()
            );
        }

        view.read_with(&vcx, |view, _| {
            let snapshot = view.session.as_ref().expect("session").snapshot();
            assert!(snapshot.busy.is_none());
            assert!(
                snapshot.head.is_some(),
                "the tab can still read the repository"
            );
            assert_eq!(view.status_error, None, "cancel must not paint a red error");
            assert_eq!(
                view.status_note.as_deref(),
                Some(t!("status.cancelled").as_ref())
            );
            assert!(!view.can_cancel_running_operation());
        });
        assert_eq!(repo.head(), first, "the cancelled commit must not land");
    }
}
