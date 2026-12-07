# GPUI UI layer design (`crates/lamina-app`)

This document describes the overall design of Lamina's desktop UI crate, `crates/lamina-app`. It covers the startup sequence, window and tab management, `RepoView` state and asynchronous data flow, the rendering strategy of each dedicated view, the shared UI kit, theming, keymaps, settings, internationalization and external integrations, and the headless verification methods. For the repository-wide structure and the core layer, see [design document index](README.md), [architecture overview](architecture.md) and [core design](core.md); for the embedded terminal, see [embedded terminal design](terminal.md).

---

## 1. Startup flow, window layout and tab management

### 1.1 Entry point and initialization order (`crates/lamina-app/src/main.rs`)

`main()` first calls `lamina_core::askpass::helper_main(...)`. When git has relaunched the binary as a credential helper, it does not start the UI or a GPUI application at all; it only answers through stdin or the prompt and exits immediately (askpass short-circuit).

On a normal launch it calls `env_logger::init()`, parses the command line with `debug_launch::parse_args()` (showing help and exiting for `--help`), and builds `gpui_platform::application().with_assets(assets::AppAssets)`. On macOS it registers reopening from a Dock click after all windows are closed with `app.on_reopen`, then initializes the following inside the `app.run` callback, in this order.

1. `gpui_component::init(cx)`: initialization of the `gpui-component` foundation and the default theme.
2. `settings::init(cx)` and `i18n::apply(cx)`: loading `settings.json`, registering the flush on quit, and applying the locale.
3. `tools::init(cx)` / `keymap::init(cx)` / `commands::init(cx)` / `workspace::init(cx)`: external tool detection, the `ACTIONS` registry and user keymap, custom commands, and `SessionRegistry` with the `on_app_quit` hook.
4. Action and default key binding registration for each module: `actions::bind` → `settings_view::bind` → `git_config_view::bind` → `worktree_panel::bind` → `branches::bind` → `branch_switcher::bind` → `conflicts::bind` → `remote::bind` → `search::bind` → `picker::bind` → `palette::bind` → (`#[cfg(feature = "terminal")]`) `terminal_panel::bind`. This registration order (`keymap::GROUP_ORDER`) decides precedence when the same key collides.
5. User overrides and watcher startup: `commands::bind_keys(cx)` and `keymap::apply_user(cx)` apply user definitions on top of the defaults, and `keymap::watch(cx)` and `commands::watch(cx)` start polling for external edits of `keymap.json` and `commands.json`.
6. Window creation: calls `open_start(start, debug, cx)` and opens either the command-line target, a saved session from `workspace::restored_windows(cx)`, the welcome screen (`Picker`), or the `--gallery` window. If keymap or custom command parse errors exist right after startup, it reports them to the window through `keymap::report_to_window(cx)` / `commands::report_to_window(cx)`.

### 1.2 Window, workspace and tabs (`workspace.rs`, `tabs.rs`)

GPUI's `gpui_component::Root` assumes a single root child element when a window is created, so `Workspace` (`crates/lamina-app/src/workspace.rs`) always sits directly under `Root` and swaps the inner `Content` enum (`Welcome(Entity<Picker>)` or `Tabs(TabDeck<RepoSlot>)`).

- **Tab management model (`crates/lamina-app/src/tabs.rs`)**:
  - `TabDeck<T>` is split out as a pure, GPUI-independent collection, so unit tests can cover adding a tab (`open`), selecting (`select`), jumping to 1..=9 (`jump`), cycling (`cycle`) and closing the last tab (`CloseOutcome::ClosedLast` and so on).
  - `SessionRegistry` tracks opening and closing of all windows and persistence to `session.json` (`SavedSession`, `SavedWindow`). It guards against an individual window closed during app quit (`quitting = true`) overwriting and erasing `session.json`.
- **Per-tab parent and child navigation (`NavigationStack`, `ParentRepo`)**:
  - The `RepoSlot` for each tab holds a `NavigationStack` in addition to the normalized path of the working directory (or the git dir of a bare repository).
  - Opening a submodule or a linked worktree in the current tab (`OpenDisposition::PushParent`) pushes the original repository onto the `parents` stack, so the back action in the title bar returns to it.
- **Suppressing inactive tabs and background teardown**:
  - Only the `RepoView` of `TabDeck::active()` is drawn in the window. A tab sent to the background stops its auto fetch timer and its `cx.notify()` redraws via `set_active(false)`, and keeps only the background file watcher (`Session`), which keeps switching instant. Snapshot updates received by such a tab are recorded in `pending_sync` / `pending_reveal_conflicts` and applied when it becomes active again.
  - When a tab closes or the repository switches, `RepoView::detach_session` cancels the event bridge and all in-flight query tickets, then hands the `Session` to `drop_session_in_background` (a `std::thread::spawn` named `lamina-session-drop`) for teardown. Because `Session::drop` calls `join()` on its worker threads, this is an essential design to avoid freezing the UI thread.

---

## 2. `RepoView` structure and asynchronous data flow (`repo_view.rs`, `repo_view/`)

### 2.1 Owned state and module split

`RepoView` (`crates/lamina-app/src/repo_view.rs`) is the main view for one repository (or for the synthetic data of `--fake`), split into submodules under `crates/lamina-app/src/repo_view/` by responsibility.

| Submodule / element | Responsibility |
|---|---|
| `repo_view.rs` | The `RepoView` itself, `Launch` initialization, event aggregation, `run_operation`, selection sync, `DebugLaunchRunner` |
| `repo_view/chrome.rs` | Overall layout assembly, menu bar and dialog wiring, error state display |
| `repo_view/title_bar.rs` | Custom title bar (repository name, `ParentRepo` back button, tab strip wiring, PR and search toggles) |
| `repo_view/status_bar.rs` | Status bar (`last_command` with its duration, `status_error` / `status_note`, frame metrics and so on) |
| `repo_view/sidebar.rs` | Branch, remote, tag, stash, submodule and worktree lists, context menus |
| `repo_view/commit_list.rs` | Virtualized commit list integrated with the graph column, `CommitRow` drawing, selection handling |
| `repo_view/commit_graph.rs` | Proposing to generate the `commit-graph` file (`commit_graph_offer`) and controlling its execution |
| `repo_view/diff_pane.rs` | Commit detail header, changed file list (`files`), diff pane, multi-selection diff (`selection_diff`), file comparison (`compare`) |
| `repo_view/in_progress.rs` | `InProgress` banner (detecting interrupted merge / rebase / cherry-pick / revert states, continue and abort, automatic jump to conflicts) |
| `repo_view/split.rs` | Scaling pane split ratios proportionally with window width and height through `SplitExtents`, and syncing the persisted values |
| `repo_view/tree_view.rs` | Tree browser at a given commit (`TreeBrowser`) |
| `repo_view/blame_view.rs` | Line-level annotation and heat map rendering (`BlameView`) |

The main mode of `RepoView` is held in `MainMode` (`History` / `Worktree` / `Compare`). It also holds the selected commit (`selected`, `selection: CommitSelection`), the file selection (`selected_file`), various asynchronous slots (`DiffSlot`, `ExtraLists`, `CommitStatSlot`, `SignatureTracker`, `SearchState`, `ReflogState`, `Remote`, `PullRequests`, `WorktreePanel`) and the `terminal` panel (`#[cfg(feature = "terminal")]`).

### 2.2 Snapshot delivery and operation lifecycle

`SessionEvent`s from the background threads of `lamina_core::session::Session` travel over an `mpsc::unbounded` channel to the `cx.spawn` task (`_bridge`) started by `RepoView::new_in_workspace_active`, which runs `RepoView::on_event` on the foreground executor.

```mermaid
flowchart TD
    UI["RepoView Action (run_operation)"] -->|"Operation + label"| Sess["lamina_core::Session::run"]
    Sess -->|"Returns OperationId"| Track["in_progress.submitted + branches.start"]
    Sess -->|"SessionEvent::OperationStarted(id)"| Bridge["mpsc::unbounded -> _bridge (cx.spawn)"]
    Sess -->|"SessionEvent::AskpassPrompt(id, prompt, secret)"| Ask["Modal askpass_prompt -> session.answer_askpass"]
    Sess -->|"SessionEvent::OperationProgress(id, text, %)"| Bridge
    Sess -->|"SessionEvent::SnapshotUpdated"| Bridge
    Sess -->|"SessionEvent::OperationFinished(id, err)"| Bridge

    Bridge -->|"on_event"| Dispatch{"Event Type"}
    Dispatch -->|"OperationStarted / Progress"| BusyUI["Remote banner / InProgress / Tab spinner"]
    Dispatch -->|"SnapshotUpdated"| Sync["sync_after_snapshot (active) or pending_sync (inactive)"]
    Dispatch -->|"OperationFinished"| Finish["Conflict auto-reveal / PR refresh / Force-retry / Status bar error or note"]
```

- **Preventing double runs and the busy state**: `RepoView::is_busy()` is decided by `branches.is_running()` or `session.snapshot().busy.is_some()`, and `run_operation` rejects operations while busy or in `--fake` mode. On start it issues an `OperationId` and ties it to `in_progress.submitted(id, kind)` and `branches.start(id, label, retry)`.
- **Completion (`OperationFinished`)**: the snapshot update just before an operation finishes already reflects the conflict count, so when `in_progress.finished(id, conflicts)` detects a conflict, the active tab immediately runs `reveal_conflicts` to move to resolving worktree conflicts (an inactive tab sets `pending_reveal_conflicts = true`). After a push finishes, `PullRequests::take_pending_push()` refetches the PR list without throttling, and recoverable errors such as refusing to delete an unmerged branch raise the `branches::offer_force` dialog.
- **Discarding stale responses with tickets and epochs**: diff fetching (`DiffSlot`'s `QueryTicket`), the commit file list (`files_epoch` / `worktree_lfs_epoch`), submodule and worktree lists (`ExtraLists`), and search, blame and reflog are all managed by tickets or monotonically increasing epoch numbers, so an old event that arrives late after a selection change or `detach_session` is dropped silently by `accept(ticket, ...)`.

### 2.3 Weak reference rules and leak prevention

`RepoView` keeps `entity: WeakEntity<RepoView>` and only calls `upgrade()` through `RepoView::entity()` when an element callback during rendering needs an `Entity<RepoView>` (`crates/lamina-app/src/repo_view.rs`). If an asynchronous task (`cx.spawn` and so on) or a dialog callback captured `Entity<RepoView>` (a strong reference) directly, the `RepoView` would not be released after the window closes and its `Session` workers would keep running, so everything goes through `WeakEntity`. The test `closing_a_window_releases_its_repo_view` checks this invariant automatically.

---

## 3. Component structure, rendering strategies and dedicated views

```mermaid
flowchart TB
    Root["gpui_component::Root"] --> WS["Workspace"]
    WS --> Welcome["Picker (Welcome Screen)"]
    WS --> Deck["TabDeck (RepoSlot -> Active RepoView)"]
    Deck --> TB["title_bar.rs (Tabs / Parent Back / Search / PR)"]
    Deck --> MainSplit["Main Vertical Split (terminal_top_fraction)"]
    MainSplit --> Body["MainMode Body"]
    Body --> Sidebar["sidebar.rs (Branches / Remotes / Tags / Worktrees)"]
    Body --> History["commit_list.rs + graph_canvas.rs"]
    Body --> Details["diff_pane.rs / diff_view.rs / image_diff.rs / tree_view.rs / blame_view.rs"]
    Body --> WT["WorktreePanel (file_list / commit_box / hunks)"]
    MainSplit --> Term["TerminalPanel + TerminalGrid (optional bottom split)"]
    Deck --> SB["status_bar.rs (last_command / errors / FrameMetrics)"]
    WS --> Overlay["Modals: CommandPalette / CloneDialog / MergeEditorWindow / SettingsView"]
```

### 3.1 Commit graph drawing (`crates/lamina-app/src/graph_canvas.rs`)

The graph drawn on the left of each commit history row is implemented as a GPUI `canvas` element (`GraphCell`).

- **Lane limit and color assignment**: the maximum number of lanes drawn at once is `MAX_LANES = 12`, and lane numbers map to palette colors from `Design::lane`.
- **Batched drawing**: solid segments, merge dots and node bodies are drawn as rectangles or rounded rectangles with `paint_quad`, while the branch and merge curves (`Edge`) group `PathBuilder` output by lane color, build Bézier curves and call `paint_path`, which reduces the number of path emissions.
- **Gradients and boundaries**: edges that start or end a fade are drawn as short polyline pieces with an alpha gradient or as a mask, and the boundary commit of a shallow clone gets a dedicated marker.

### 3.2 Virtualized lists and diff rendering (`commit_list.rs`, `diff_view.rs`, `scrollbar.rs`)

- **History list (`crates/lamina-app/src/repo_view/commit_list.rs`)**: every row has a fixed height, so it uses GPUI's `uniform_list` and creates no elements for rows outside the visible range, even with tens of thousands of commits.
- **Diff view (`crates/lamina-app/src/diff_view.rs`)**:
  - **Two virtualization engines**: when line wrapping is off (`wrap = false`) and rows have uniform height, it uses the fast `uniform_list`. When wrapping is on (`wrap = true`) row heights vary, so it uses `WrappedLists`, which keeps the left and right sides of the split view at the same height on the same row, together with the variable-height virtual list `gpui::list`, and caches `ListState`.
  - **Avoiding recomputation (`DiffStyle::fingerprint`)**: it computes a fingerprint from the font, row height, tab width, view mode (`Unified` / `Split`), wrapping settings, theme and so on, and does not discard the cached list measurements as long as the settings do not change.
  - **Expandable context (`DiffContext`)**: it inserts gap rows (`GapHandler`) that reveal the hidden context lines between hunks, either 20 lines above and below or all of them, and rebuilds the `DiffRow` sequence. Syntax highlighting and intra-line word diff highlighting are drawn as spans resolved during flattening.
- **Unified scrollbar (`crates/lamina-app/src/scrollbar.rs`)**: the `WithScrollbar` wrapper overlays `gpui-component`'s `Scrollbar` at the right edge, so the vertical scrollbar always feels and looks the same.

### 3.3 Image diff, merge editor and other views

- **Image diff (`crates/lamina-app/src/image_diff.rs`)**: it reads the image bytes of the old and new revisions and offers three modes, **Side-by-Side**, **Swipe** (comparison with a draggable boundary) and **OnionSkin** (translucent overlay), a scale of `1:1` or fit to the pane, and a toggle between SVG vector rendering and a diff of the source text. The checkerboard background is drawn per pixel.
- **3-way merge editor (`crates/lamina-app/src/merge_editor.rs`, `crates/lamina-app/src/conflicts.rs`)**:
  - It is a full-screen-class resolution editor opened as a separate window, with guards of a **1 MiB** text size limit and a **200** conflict block limit to keep the context load down.
  - The core model `MergeModel` (`merge_editor.rs`) holds each segment of the 3-way analysis (`lamina_core::merge::MergeAnalysis`) as a slot sequence; pressing the `Choice` for a conflict (`Ours`, `Theirs`, `OursThenTheirs`, `TheirsThenOurs`, `Base`) or a checkbox on a pane side (`Ticked`, representing `Side::A` / `Side::B`) replaces only the affected slots immediately. Manual edits in the result pane (`EditorState`, with a per-line change kind `LineMark`) also apply as line edits on the same slot sequence, so the unresolved counter and the "all resolved" check stay consistent with manual editing.
- **Worktree panel (`crates/lamina-app/src/worktree_panel/`)**: it consists of `WorktreePanel` (`mod.rs`), `file_list.rs` (Staged / Unstaged / Untracked / Conflicted classification and search), `hunks.rs` (partial staging and discarding by hunk or line) and `commit_box.rs` (commit message input, amend, templates and history, signing options), and it has a keyboard selection model (`Selection`) at the section, file and hunk level.
- **Tree / Blame / File History**: `repo_view/tree_view.rs` browses the file tree of any commit and handles source preview, copy and history jumps; `repo_view/blame_view.rs` consumes `BlameProgress` streaming and draws annotations with a line background heat map by commit age; `file_history.rs` manages a history list and diff pane scoped to a specific path, independently.
- **Proportional split (`repo_view/split.rs`) and frame metrics (`metrics.rs`)**: `SplitExtents` restores the sidebar width and commit list ratio from settings and clamps them while preserving the ratio when the window is resized. `FrameMetrics` (shown with `F12` or `--smoke`) collects recent frame times, the P95 and the dropped frame rate, and shows them in the status bar or an overlay.

---

## 4. The `crate::ui` kit and design system

### 4.1 Design approach of the `crate::ui` kit (`crates/lamina-app/src/ui/mod.rs`, `ui/gallery.rs`)

`crate::ui` is a thin adapter layer between `gpui-component` and the `Design` tokens. As a rule, feature modules (Feature Views) go through the `crate::ui` components and helpers instead of hardcoding colors, padding, borders and so on into raw `div()`s.

- **Main parts provided**:
  - Text, badges and keycaps: `ui::text`, `ui::muted`, `ui::mono`, `ui::badge`, `ui::keycap`
  - Buttons, toggles, segments and row elements: `ui::button`, `ui::icon_button`, `ui::segmented`, `ui::section_header`, `ui::list_row`
  - Modals, dialogs and splits: `ui::confirm`, `ui::askpass_prompt`, `ui::modal`, `ui::split` (`clamp_fraction` and so on)
  - Special elements: `ui::terminal_grid` (embedded terminal rendering)
- **Visual verification (`ui/gallery.rs`)**: launching with the `--gallery` flag opens a UI gallery window that lists buttons, badges, forms, dialogs, tone scales and so on, so you can check how components look, and whether their layout breaks, in both the light and dark themes without opening a real repository.

### 4.2 Theme, design tokens and fonts (`style.rs`, `component_theme.rs`, `assets.rs`)

- **Design tokens (`crates/lamina-app/src/style.rs`)**: the `Design` struct gathers the surface hierarchy (`surface`, `surface_raised`, `sidebar`, `hover`, `selected`), the text hierarchy, semantic colors (added, deleted, modified, warning, error), the 12 graph lane colors, and spacing, corner radii and font sizes. Unit tests verify the contrast ratio between foreground and background colors in both the light and dark themes.
- **Syncing with `gpui-component` (`crates/lamina-app/src/component_theme.rs`)**: `component_theme::sync` writes values from Lamina's own `Design` tokens back into the color slots of `gpui_component::Theme`, so library parts such as `Input`, `Dropdown`, `Dialog` and `SettingsPages` render in exactly the same tone as Lamina itself.
- **Assets and CJK fallbacks (`crates/lamina-app/src/assets.rs`)**: besides serving the embedded SVG icons through `AssetSource`, `font_fallbacks()` assembles proportional and monospace CJK fallback font lists for each OS (macOS / Windows / Linux) — `Hiragino Sans`, `Yu Gothic`, `Noto Sans CJK JP` and so on — and passes them to the `TextSystem`.

---

## 5. Actions, keymap, command palette and external tools

### 5.1 Actions and the keymap registry (`actions.rs`, `keymap.rs`)

- **Single registry (`ACTIONS`)**: action types are defined in `crates/lamina-app/src/actions.rs`, and the `ACTIONS: &[ActionSpec]` table in `crates/lamina-app/src/keymap.rs` manages the ID, `Group` (11 groups: `Actions`, `Settings`, `GitConfig`, `Worktree`, `Branches`, `BranchSwitcher`, `Conflicts`, `Remote`, `Search`, `Picker`, `Palette`), translation key, default key assignment (`secondary-` to abstract the platform modifier, `macos_only`, `deferred` for registering at the end of a group) and command palette placement (`PaletteSlot`) of every action in one place.
- **User overrides (`keymap.json`)**: `keymap.json` in the settings directory can specify an array of key strings per action ID, and `null` or an empty array (`Unbind`) disables the default shortcut. `keymap::watch` polls the file for changes and rebuilds the default bindings and reapplies user overrides (`apply_user`) without a restart. The settings view (`settings_view`) can also capture actual key presses in real time to change an assignment.

### 5.2 Command palette (`palette.rs`) and custom commands (`commands.rs`)

- **Command palette (`crates/lamina-app/src/palette.rs`)**: a modal opened with `Ctrl+Shift+P` (`Cmd+Shift+P`) or `F1`. It builds the candidate list dynamically from the `ACTIONS` table and the loaded custom commands, and keeps it in sync with the current context (repository actions are excluded on the welcome screen) and with the shortcut display that reflects the current `keymap.json`. Up to the 5 most recently run commands in the session (`MAX_RECENT = 5`) are listed first.
- **Custom commands (`crates/lamina-app/src/commands.rs`)**: users can define arbitrary commands in `commands.json` in the settings directory (hot reloaded by `commands::watch`). At run time the command is launched by building `argv` directly without going through a shell string, which prevents command injection while still supporting expansion of the placeholder variables `${repo}`, `${branch}`, `${commit}`, `${file}` and `${remote}`.

### 5.3 External tool integration (`external_tools.rs`, `tools.rs`)

`crates/lamina-app/src/external_tools.rs` and `crates/lamina-app/src/tools.rs` handle integration with editors, merge tools, an external shell, `ghq` and the `gh` CLI. They provide quote-aware command-line splitting with `split_command`, per-platform execution, `PATH` lookup and `ghq` root detection.

---

## 6. Settings persistence and the settings view (`settings.rs`, `settings_view/`)

- **Format and location (`crates/lamina-app/src/settings.rs`)**: the `Settings` global is stored as JSON (`settings.json`). The environment variable `LAMINA_CONFIG_DIR` takes precedence as the location; when it is unset, the standard settings directory of each OS is used (`~/Library/Application Support/Lamina`, `%APPDATA%\Lamina`, `$XDG_CONFIG_HOME/lamina`).
- **Debounced saves and live updates**: a UI change goes into the `Settings` global immediately through `settings::update` and applies from the next frame to every window subscribed with `cx.observe_global::<Settings>`. `SaveCoalescer` coalesces disk writes with a **300 ms** debounce (`SAVE_DEBOUNCE`), and `on_app_quit` flushes anything not yet written.
- **Settings sections (`Section::ALL`, 8 sections)**: `crates/lamina-app/src/settings_view/pages.rs` and `change.rs` render and validate the 8 pages `Appearance`, `Diff`, `History`, `Behaviour`, `Tools`, `Privacy`, `Keyboard` and `Commands`. The settings view (`crates/lamina-app/src/settings_view.rs`) opens as a separate window (`SettingsView`) and keeps only one instance active.

---

## 7. Internationalization (`i18n.rs`, `crates/lamina-app/locales/*.yml`)

- **Mechanism**: the `rust-i18n` crate is initialized at the crate root (`crates/lamina-app/src/main.rs`) and provides the `t!` translation macro from `crates/lamina-app/locales/en.yml` and `ja.yml` (`crates/lamina-app/src/i18n.rs`). The locale switches at startup (`i18n::apply`) and when the setting changes (`Language::System` / `En` / `Ja`).
- **Automatic language detection per OS (`detect_os_locale`)**:
  - **macOS**: reads the CoreFoundation `AppleLanguages` array.
  - **Windows**: determines the primary language ID with `GetUserDefaultUILanguage`.
  - **Linux / other Unix**: checks the environment variables in the order `LC_ALL`, then `LC_MESSAGES`, then `LANG`.
- **String addition rules and consistency tests**: unit tests in `i18n.rs` walk all locale YAML files and guarantee at test time that (1) the translation key sets match exactly between English and Japanese, (2) the `%{...}` placeholder sets match, and (3) the title translation key of every action in the `ACTIONS` registry exists.

---

## 8. GitHub integration, auto fetch, clone and recent history

- **GitHub PR integration (`github.rs`, `pull_requests.rs`)**: it fetches the pull requests linked to the repository and their CI check states through the `gh` CLI. `pull_requests.rs` throttles automatic refreshes to **60 seconds**, but refetches immediately after a push finishes (`RefreshCause::AfterPush`). PRs from forks are also matched against `head_owner` so they link to the branch correctly, and a local checkout can be done from `CheckoutDialog`.
- **Auto fetch (`autofetch.rs`)**: while a `RepoView` is active, a 5 second `TICK` loop checks whether `settings.behaviour.auto_fetch_minutes` has elapsed and whether `is_busy()`, and starts a background fetch when the conditions hold.
- **Clone dialog (`clone_dialog.rs`)**: it polls the progress channel every 50 ms to show progress, and asks for input in a modal through the askpass bridge when authentication is requested. On cancel it cleans up directories created along the way. When `ghq` is detected, it automatically suggests a location under the `ghq` root as the destination.
- **Recent history (`recent.rs`)**: it keeps up to 20 entries (`MAX_RECENT = 20`) in `recent.json`. Paths are normalized (`canonicalize`) on registration, and the Windows UNC prefix (`\\?\`) is stripped to prevent duplicate entries.

---

## 9. Debug launch, Fake/Gallery modes and headless UI tests

### 9.1 Debug launch flags (`crates/lamina-app/src/debug_launch.rs`, `fake.rs`)

A rich set of CLI flags reproduces specific UI states immediately from the command line, which makes visual inspection, benchmarks and screenshot capture easier.

| Flag | Purpose |
|---|---|
| `--fake` | Starts with the synthetic commit graph and diff data generated by `crates/lamina-app/src/fake.rs` (no real repository needed) |
| `--gallery` | Opens the component gallery window from `ui/gallery.rs` |
| `--select <rev[,rev...]>` | Waits for the given revisions (one or more) to load, then selects them automatically |
| `--tree <rev>` / `--tree-file <path>` | Opens the tree browser at the given commit and selects a specific file |
| `--blame <rev>:<path>` | Opens the blame view for the given commit and path automatically |
| `--worktree` | Switches to worktree mode on startup |
| `--dialog <name>` | Opens one of `create-branch`, `stash`, `add-worktree`, `create-tag`, `open-repository`, `settings`, `palette` |
| `--window-size <W>x<H>` | Sets the initial window size (the `LAMINA_SMOKE` environment variable also enables the frame metrics overlay) |

`DebugLaunchRunner` in `RepoView` (`crates/lamina-app/src/repo_view.rs`) advances revision resolution on every snapshot update and performs the selection and view opening once the commit appears in the history walk.

### 9.2 Headless UI test approach

The integration and UI tests of `crates/lamina-app` are designed to run without an OS window server, using `#[gpui::test]` and GPUI's `TestAppContext` / `VisualTestContext`.

- **`Launch::open_quiet`**: it creates the same `Session` and `RepoView` as a normal launch in the background while the test synchronizes and asserts, and it also verifies that closing the test window drops the `RepoView` (`closing_a_window_releases_its_repo_view`).
- **Separated pure state modules**: logic such as tab operations (`tabs.rs`), merge conflict slots (`merge_editor.rs`), diff flattening (`diff_view.rs`), keymap parsing (`keymap.rs`) and terminal grid coordinate computation (`ui/terminal_grid.rs`) is written as functions and structs independent of GPUI windows, and lightweight `#[test]`s cover the boundary cases.
