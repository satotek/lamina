//! The app's own list of open windows, and the decision to quit from it.
//!
//! GPUI's `QuitMode::LastWindowClosed` asks whether its window list is empty,
//! but `App::update_window` takes the window being updated out of that list for
//! the duration of the update. A window closed from inside another window's
//! update therefore leaves the list looking empty while other windows are still
//! open, and the app quits with all of them. This list only changes when a
//! window opens or a close is reported, so a nested update cannot make it lie.

use std::collections::HashSet;

use gpui::{App, Entity, Global, QuitMode, Render, Window, WindowHandle, WindowId, WindowOptions};

/// The windows Lamina opened and has not seen closed yet.
#[derive(Default)]
pub(crate) struct OpenWindows {
    ids: HashSet<WindowId>,
    /// Windows requested through [`open`] that GPUI has not created yet. They
    /// count as open: moving the last tab into a new window closes the old one
    /// before the new one exists, and that must not end the app.
    pending: usize,
}

impl Global for OpenWindows {}

/// Starts tracking windows. Call once at startup, before the first window.
pub(crate) fn init(cx: &mut App) {
    cx.set_global(OpenWindows::default());
    // Every platform leaves the decision to `on_window_closed` below. macOS
    // keeps running after its last window so the dock can reopen one.
    cx.set_quit_mode(QuitMode::Explicit);
    cx.on_window_closed(|cx, closed| {
        let Some(remaining) = forget(closed, cx) else {
            return;
        };
        log::debug!("window {closed:?} closed; {remaining} still open");
        if should_quit(remaining) {
            cx.quit();
        }
    })
    .detach();
}

/// Opens a window, tracks it, and hands its handle to `opened`.
///
/// GPUI creates the window on a later turn of the foreground loop, so
/// `opened` runs then, not before this returns. A window that fails to open is
/// logged under `what`, never counts, and reaches `opened` as `None`; if it was
/// the only one the app had, the app ends as it would after closing its last
/// window.
pub(crate) fn open<V: 'static + Render>(
    what: &'static str,
    options: WindowOptions,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
    opened: impl FnOnce(Option<WindowHandle<V>>, &mut App) + 'static,
    cx: &mut App,
) {
    with_windows(cx, |windows| windows.pending += 1);
    let task = cx.open_window(options, build);
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            with_windows(cx, |windows| windows.pending -= 1);
            match result {
                Ok(handle) => {
                    track(handle.window_id(), cx);
                    opened(Some(handle), cx);
                }
                Err(error) => {
                    log::warn!("cannot open {what}: {error}");
                    opened(None, cx);
                    if with_windows(cx, |windows| should_quit(windows.open())) == Some(true) {
                        cx.quit();
                    }
                }
            }
        });
    })
    .detach();
}

/// Adds a window the app opened to the list. A window whose `open_window` call
/// failed never reaches this and so never counts.
pub(crate) fn track(window: WindowId, cx: &mut App) {
    with_windows(cx, |windows| windows.ids.insert(window));
}

impl OpenWindows {
    /// The windows that keep the app alive: created ones and requested ones.
    fn open(&self) -> usize {
        self.ids.len() + self.pending
    }
}

/// Drops one closed window from the list and returns how many remain, or
/// `None` when the window was never tracked.
fn forget(closed: WindowId, cx: &mut App) -> Option<usize> {
    with_windows(cx, |windows| {
        if !windows.ids.remove(&closed) {
            return None;
        }
        Some(windows.open())
    })
    .flatten()
}

/// Whether the app should end now that `remaining` of its windows are open.
///
/// macOS stays alive without windows: the dock reopens one through the reopen
/// handler in `main`. Elsewhere the last window ends the session, as it did
/// when GPUI made the decision itself.
fn should_quit(remaining: usize) -> bool {
    cfg!(not(target_os = "macos")) && remaining == 0
}

/// Runs `f` against the list, or does nothing before [`init`] created it. A
/// window opened in that state (a test that builds one view directly) simply
/// goes untracked instead of panicking.
fn with_windows<R>(cx: &mut App, f: impl FnOnce(&mut OpenWindows) -> R) -> Option<R> {
    if !cx.has_global::<OpenWindows>() {
        return None;
    }
    Some(f(cx.global_mut::<OpenWindows>()))
}

/// Waits for a window a test asked `App::open_window` for. GPUI creates it on
/// a later turn of the foreground loop, which a synchronous test only reaches
/// by blocking on the task.
#[cfg(test)]
pub(crate) trait Opened<V> {
    fn opened(self, cx: &gpui::TestAppContext) -> gpui::Result<WindowHandle<V>>;
}

#[cfg(test)]
impl<V: 'static> Opened<V> for gpui::Task<gpui::Result<WindowHandle<V>>> {
    fn opened(self, cx: &gpui::TestAppContext) -> gpui::Result<WindowHandle<V>> {
        cx.foreground_executor().block_test(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AnyWindowHandle, AppContext as _, Empty, TestAppContext};

    fn open(cx: &mut TestAppContext) -> AnyWindowHandle {
        cx.update(|cx| cx.open_window(Default::default(), |_, cx| cx.new(|_| Empty)))
            .opened(cx)
            .expect("open a test window")
            .into()
    }

    fn count(cx: &App) -> usize {
        cx.global::<OpenWindows>().ids.len()
    }

    /// Reproduces the report: a secondary window closed while another window
    /// was being updated ended the whole process on X11. GPUI's own window
    /// list is empty at that point, because it holds the updated window aside.
    #[gpui::test]
    fn closing_a_window_inside_another_windows_update_does_not_quit(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init(cx);
        });
        let kept = open(cx);
        let closing = open(cx);
        cx.update(|cx| {
            track(kept.window_id(), cx);
            track(closing.window_id(), cx);
        });

        cx.update(|cx| {
            kept.update(cx, |_, _, cx| {
                assert_eq!(count(cx), 2);
                closing
                    .update(cx, |_, window, _| window.remove_window())
                    .expect("close the second window");
                // The window the close was nested in is still open, so the
                // remaining count has to say so rather than "nothing left".
                assert_eq!(count(cx), 1);
                assert!(!should_quit(count(cx)));
            })
            .expect("update the still-open window");
        });

        assert_eq!(cx.windows().len(), 1, "the other window has to survive");
        cx.update(|cx| assert_eq!(count(cx), 1));
    }

    #[gpui::test]
    fn closing_the_last_window_quits_only_off_macos(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init(cx);
        });
        let only = open(cx);
        cx.update(|cx| track(only.window_id(), cx));
        cx.update(|cx| {
            only.update(cx, |_, window, _| window.remove_window())
                .expect("close the window");
            assert_eq!(count(cx), 0);
        });
        assert_eq!(should_quit(0), !cfg!(target_os = "macos"));
        assert!(!should_quit(1));
    }

    /// GPUI creates a window on a later turn, so a tab moved into a new window
    /// closes its old window first. The requested window has to keep the app
    /// alive until it exists, and then count once it does.
    #[gpui::test]
    fn a_requested_window_keeps_the_app_alive_until_it_opens(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init(cx);
        });
        let old = open(cx);
        cx.update(|cx| track(old.window_id(), cx));

        cx.update(|cx| {
            super::open(
                "a test window",
                Default::default(),
                |_, cx| cx.new(|_| Empty),
                |handle, _| assert!(handle.is_some(), "the window opens"),
                cx,
            );
            assert_eq!(forget(old.window_id(), cx), Some(1));
            assert!(!should_quit(1));
        });

        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(count(cx), 1, "the new window is tracked once it exists");
            assert_eq!(cx.global::<OpenWindows>().pending, 0);
        });
    }

    /// A window whose `open_window` failed never reaches `track`, and neither
    /// does anything else the app did not open: closing it changes nothing.
    #[gpui::test]
    fn an_untracked_window_does_not_change_the_count(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            init(cx);
        });
        let tracked = open(cx);
        let untracked = open(cx);
        cx.update(|cx| track(tracked.window_id(), cx));
        cx.update(|cx| {
            untracked
                .update(cx, |_, window, _| window.remove_window())
                .expect("close the untracked window");
            assert_eq!(count(cx), 1);
        });
    }
}
