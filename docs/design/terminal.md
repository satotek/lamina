# Embedded terminal design (`lamina-term` / terminal panel)

This document explains the design of Lamina's embedded terminal feature. It covers the structure and constraints of the backend VT emulation and PTY management crate `crates/lamina-term`, and of the panel and grid rendering components on the `crates/lamina-app` side that handle UI integration. For the higher-level architecture and the core layer, see the [design document index](README.md), [architecture overview](architecture.md), and [core design](core.md).

---

## 1. Background on library selection (`libghostty-vt` + `portable-pty`)

Lamina is a lightweight, fast cross-platform git client. It provides a per-tab embedded terminal so that git hook checks and helper commands can be run without leaving the repository or worktree. The criteria for selecting the VT parser and PTY abstraction, and the design decisions behind them, are as follows.

### 1.1 Why we use `libghostty-vt`

- **Stable C ABI (1.0 series)**: Terminal state (`Terminal`), render diff (`RenderState`), key and mouse encoders (`KeyEncoder` / `MouseEncoder`), and text formatting (`Formatter`) are provided stably as an opaque handle-based C ABI (`crates/lamina-term/src/sys.rs`).
- **High-quality VT emulation and encoding**: Unicode width calculation and grapheme handling, SGR attributes and RGB/palette colors, the alternate screen buffer, DEC modes (bracketed paste 2004, focus reporting 1004, alternate scroll 1007, DECCKM, etc.), and encoding that supports the extended keyboard protocol and `modifyOtherKeys` can all be delegated consistently to the library.
- **Standard support for dirty tracking**: Row- and cell-level dirty flags and a row iterator are provided, so snapshot generation can rebuild only the changed rows and keep the amount of copying to the UI thread small.
- **Permissive license**: Along with `portable-pty`, `libghostty-vt` can be included without conflicting with Lamina's workspace license (`MIT OR Apache-2.0`).

### 1.2 Crate separation and a thin internal FFI

- **GPUI-independent design**: `crates/lamina-term/Cargo.toml` has only `portable-pty` (`0.9`) and, on Unix only, `libc` (`0.2`) as runtime dependencies; `gpui` / `gpui-platform` are limited to `[dev-dependencies]` for running benchmarks and windowed samples. This allows the VT/PTY logic to be unit-tested headlessly as a pure Rust library.
- **Why we do not use an external `-sys` crate**: The minimal `extern "C"` declarations, constants, and opaque type wrappers are placed directly in `crates/lamina-term/src/sys.rs`. Keeping them one-to-one with the header definitions pinned by the crate means the build does not depend on a binding generator toolchain and ABI mismatches are prevented.

---

## 2. Build system and static linking (`crates/lamina-term/build.rs`)

`crates/lamina-term` is designed to build `libghostty-vt` in as a static library at build time rather than relying on an external system library. All of the core logic is implemented in `crates/lamina-term/build.rs`.

### 2.1 Pinned sources and dependencies, and the Zig toolchain

- **Pinned versions and checksums**: `LIBGHOSTTY_VT_VERSION = "1.0.1"` and `REQUIRED_ZIG_VERSION = "0.17.1"` are fixed, and the build script verifies the SHA-256 hashes (`SRC_SHA256`, `DEPS_SHA256`) of the source tarball (`libghostty-vt-1.0.1.tar.gz`) and the Zig package cache tarball (`libghostty-vt-1.0.1-deps.tar.gz`).
- **Zig version check**: At the start of the build it enforces that the output of `zig version` (the path can be overridden with the `ZIG` environment variable) matches `0.17.1` exactly, preventing build breakage caused by toolchain differences.

### 2.2 Download, build, and cache layers

1. **Choosing the cache root**: It creates `ghostty-vt-cache/` under `CARGO_TARGET_DIR` (when unset, the target directory found by walking up from `OUT_DIR`).
   - `downloads/`: Storage for tarballs fetched with `curl` (`curl.exe` on Windows). If the same file already exists, its SHA-256 is verified and it is fetched again only when corrupted.
   - `prebuilt/1.0.1-<optimize>-<target>/`: Stores the built static library (`libghostty-vt.a` or `ghostty-vt-static.lib`) for each combination of `<optimize>` (`LIBGHOSTTY_VT_OPTIMIZE`, default `ReleaseFast`) and compile target.
2. **Atomic cache placement**: The build assembles everything in a temporary directory `<prebuilt_dir>.<pid>.part` and then commits it with `fs::rename`, so parallel or interrupted builds do not leave a half-written cache behind. It also records `<version>:<optimize>:<target>` in `OUT_DIR/ghostty-vt-build.stamp` to decide whether a re-copy into `OUT_DIR` is needed.
3. **Isolating the Zig cache**: When running `zig build`, it pins `ZIG_GLOBAL_CACHE_DIR` and `ZIG_LOCAL_CACHE_DIR` to temporary directories under `OUT_DIR` and builds offline with `-Demit-lib-vt --prefix <OUT_DIR>/ghostty-vt-prefix --system <zig_deps> -Doptimize=<optimize> -Dcpu=baseline` (`-Dtarget=...` is added for cross-compilation). This avoids contention with the system global Zig cache and cache inconsistency.

### 2.3 Environment variables for offline builds and packagers

| Environment variable | Purpose |
|---|---|
| `LIBGHOSTTY_VT_LIB_DIR` | Specifies the directory containing a prebuilt static library. When set, download and the Zig build are skipped entirely (for Nix and offline packaging) |
| `LIBGHOSTTY_VT_SOURCE_DIR` | Specifies an already-extracted source tree directly |
| `LIBGHOSTTY_VT_ZIG_SYSTEM_DIR` | Specifies an already-extracted `--system` dependency package directory directly |
| `LIBGHOSTTY_VT_OPTIMIZE` | Overrides the Zig `-Doptimize` mode (default `ReleaseFast`) |
| `ZIG` | Overrides the path of the `zig` binary to use |

### 2.4 Static linking per platform

- **Unix (macOS / Linux)**: Emits `cargo:rustc-link-lib=static=ghostty-vt` (`libghostty-vt.a`).
- **Windows (MSVC, etc.)**: Emits `cargo:rustc-link-lib=static=ghostty-vt-static` (`ghostty-vt-static.lib`) and additionally links `dylib=ntdll` and `dylib=kernel32`, which the Zig standard library requires.

---

## 3. `lamina-term` architecture (`crates/lamina-term/src/`)

The public facade of `crates/lamina-term` is `TerminalSession` (`crates/lamina-term/src/terminal.rs`). The UI thread can treat it as a fully thread-safe handle, while the internal `libghostty-vt` handles are confined to a single dedicated thread.

```mermaid
flowchart LR
    subgraph UI["UI Thread (lamina-app / TerminalPanel)"]
        TS["TerminalSession handle"]
        SnapRead["Arc / RwLock TerminalSnapshot"]
    end

    subgraph VT["lamina-term-vt Thread"]
        Actor["Actor Loop (batch recv up to 64)"]
        Core["TerminalCore (!Send / !Sync)"]
        State["Cached Grid / Selection / Mouse"]
    end

    subgraph PTY["lamina-term-pty-read Thread"]
        Reader["16 KiB Read Loop"]
    end

    OS["Child Shell Process (PTY)"]

    TS -- "ActorCmd (mpsc)" --> Actor
    TS -- "RPC Query (sync_channel 1)" --> Actor
    Actor -- "SnapshotChanged / TitleChanged / Bell / ChildExited" --> UI
    Actor -- "Publish Snapshot" --> SnapRead
    Actor --> Core
    Actor <--> State
    Core -- "WritePty -> writer.write_all" --> OS
    OS -- "PTY Output" --> Reader
    Reader -- "ActorCmd::PtyBytes / PtyEof" --> Actor
```

### 3.1 Thread model and ownership boundaries

- **`TerminalCore` `!Send` / `!Sync` constraint**: Because `libghostty-vt` C objects are not thread-safe, `TerminalCore` (`crates/lamina-term/src/terminal.rs`) holds `PhantomData<*const ()>` and implements neither `Send` nor `Sync`. `TerminalSession::spawn` / `spawn_with_callback` start the `lamina-term-vt` thread, and `TerminalCore` is created, owned, and destroyed inside that thread.
- **PTY reader thread (`lamina-term-pty-read`)**: Opens a PTY pair with `portable_pty::native_pty_system()` and starts the login shell (`$SHELL` / `%COMSPEC%` via `CommandBuilder::new_default_prog`, or the specified `shell` / `shell_args`) with `TERM=xterm-256color` and `COLORTERM=truecolor`. It then keeps reading `master.try_clone_reader()` with a 16 KiB buffer, and sends `ActorCmd::PtyBytes`, or `ActorCmd::PtyEof` on EOF, to `lamina-term-vt` over an `mpsc::channel`.
- **Coalescing through batch draining**: `lamina-term-vt` waits for one command with `cmd_rx.recv()`, then pulls up to 64 queued follow-up commands (`MAX_BATCH = 64`) with `try_recv()` and processes them in order. When output is heavy, it does not rebuild the snapshot and redraw the UI for every 16 KiB chunk; instead it consolidates the work into a single snapshot update at the end of each batch.
- **Synchronous RPC channel**: For queries that need a return value, such as reading scrollback rows (`read_scrollback_rows`) or fetching the selected text (`selected_text`), it sends an `ActorCmd` carrying a response channel from `mpsc::sync_channel(1)` and waits for the reply.

### 3.2 `TerminalCore` configuration and C callbacks

`TerminalCore::configure` sets the following at startup (`crates/lamina-term/src/terminal.rs`).

- **Basic options**: `TerminfoName = "xterm-256color"`, scrollback limit `4 MiB` (`max_bytes`) or 10,000 rows (`DEFAULT_SCROLLBACK_LIMIT`), and `TrackLastCell = true` (which suppresses duplicate mouse coordinate events).
- **Windows ConPTY workaround**: Under `#[cfg(windows)]` it sets `ResizePullScrollback = false`, preventing rows from drifting when ConPTY's re-wrapping and `libghostty-vt`'s scrollback pull-back both take effect.
- **Pinned callback state**: Allocated on the heap at a fixed address as `Box<CallbackState>` and passed to `libghostty-vt` as the `Userdata` pointer. Only the following three callbacks are registered.
  1. `WritePty`: Appends the response byte sequences for DSR (`CSI 6 n`) and DA queries to the `pending_pty_writes` buffer.
  2. `TitleChanged`: Reads the current window title string and sets the `pending_title` flag.
  3. `Bell`: Sets the `pending_bell` flag when a BEL (`\x07`) is received.

### 3.3 Snapshot model and dirty tracking (`crates/lamina-term/src/snapshot.rs`)

The state the UI reads is an immutable snapshot, `TerminalSnapshot`, shared as `Arc<RwLock<TerminalSnapshot>>`.

- **Data structures**:
  - `cols`, `rows`: Grid dimensions.
  - `cells: Vec<CellSnapshot>`: A flat row-major array (`row * cols + col`). Each cell has `text: SharedCellText` (a small string type that holds about 1-2 code points without heap allocation), `fg` / `bg` (`Rgb`), `bold` / `italic` / `underline` / `strikethrough` / `dim` / `inverse` / `invisible`, and `width: CellWidth` (`Narrow`, `Wide`, `SpacerTail`, `SpacerHead`).
  - `cursor: CursorSnapshot`: `col`, `row`, `visible`, `style` (`Block`, `Bar`, `Underline`, `HollowBlock`), `blinking`, `has_wide_tail`, `color`, `password_input`.
  - `scrollbar: ScrollbarSnapshot`: `total_rows`, `viewport_offset`, `viewport_len`.
  - `selection: Option<SelectionSnapshot>`: The selection range of each row, clipped to the viewport range, and `is_rectangle`.
  - `alt_screen`, `title`, `exited`, `exit_code`.
- **Incremental construction (`build_snapshot`)**:
  1. Calls `ghostty_render_state_update` to reflect the latest terminal state into the render state.
  2. Skips the rebuild if `GhosttyRenderStateDirty` is `False` and neither the theme nor the selection needs a forced update.
  3. When rebuilding, it first syncs the theme, cursor, and scrollbar, then uses `ghostty_render_state_row_iterator_next_dirty` to scan **only the changed rows** and overwrite the corresponding row slices of `cached_grid`, which the actor holds.
  4. After the scan it resets the dirty state with `ghostty_render_state_clean`.
  5. It compares the result against the previously published `last_published` and, only when something actually changed, updates the `Arc<RwLock<_>>` and emits `TerminalEvent::SnapshotChanged`.

### 3.4 Selection model (`crates/lamina-term/src/selection.rs`)

- **Coordinate system (`BufferPoint`)**: Adds the snapshot-time `ScrollbarSnapshot::viewport_offset` to convert a viewport coordinate `(col, row)` into a buffer-absolute row index, and stores that. This way, even if new output scrolls the view while a selection is in progress, the selection start and end points follow logical rows rather than their on-screen appearance.
- **Character, word, and line selection**: Supports drag range selection, word-boundary expansion on double-click (`select_word`), and logical-line selection on triple-click (`select_line`). Getting the selected text (`selected_text`) calls `ghostty_formatter_format_buf` with the unwrap and trailing-whitespace-trim options, so automatically wrapped rows are copied naturally as a single line of text.

### 3.5 Key, mouse, paste, and focus encoding

- **Key input (`crates/lamina-term/src/keys.rs`)**: Passes `KeyInput` (`TermKey`, `Modifiers`, `KeyAction`, UTF-8 text, etc.) to `ghostty_key_event` + `ghostty_key_encoder`, generates an escape sequence according to the terminal's current modes (DECCKM, extended keyboard protocol flags, `modifyOtherKeys`, etc.), and writes it to the PTY.
- **Mouse input (`crates/lamina-term/src/mouse.rs`)**: Tracks the button state while pressed and limits synchronization of terminal modes to `MouseEncoder` to the moments it is needed, preventing the `TrackLastCell` state from being reset unnecessarily. When the wheel is used while the application has not enabled mouse reporting, the event is routed to local scrolling: on the normal screen it emits `ScrollAction::Delta`, and on the alternate screen with DEC 1007 enabled it sends `ArrowUp` / `ArrowDown` sequences up to `MAX_WHEEL_STEPS_PER_EVENT = 64` times per event.
- **Paste and focus (`crates/lamina-term/src/terminal.rs`)**: `encode_paste` checks DEC 2004 (bracketed paste mode) and, when it is enabled, wraps the text in `\x1b[200~` ... `\x1b[201~` and neutralizes unsafe escape characters according to `libghostty-vt`'s sanitization rules. `encode_focus` sends `\x1b[I` / `\x1b[O` only when DEC 1004 is enabled.

### 3.6 Process lifecycle and `Drop` behavior

- **Normal exit (`PtyEof`)**: When the reader thread detects EOF because the shell exited, it sends `ActorCmd::PtyEof`. The actor tries `reap_child_after_eof` within a 200 ms window to obtain the exit code and emits `TerminalEvent::ChildExited`.
- **Session teardown (`TerminalSession::drop`)**: Sends `ActorCmd::Shutdown`, then `join()`s both `actor_thread` and `reader_thread`. On the actor side, `terminate_and_reap` terminates the child and its whole process group with `child.kill()` (on Unix, additionally `libc::kill(-pgid, SIGHUP)` followed by `SIGKILL`) and completes `child.wait()`, then drops `writer` and `master` so that the reader thread's blocking `read()` is reliably unblocked.
- **`TerminalCore::drop`**: Clears all registered callback functions and `Userdata` with `ghostty_terminal_set` before releasing the `Formatter`, `MouseEncoder`, `KeyEncoder`, `RenderState`, and `Terminal` handles, so that a C callback cannot cause a use-after-free during teardown.

### 3.7 Sequence from key input to rendering

```mermaid
sequenceDiagram
    participant User as "User / GPUI Window"
    participant Panel as "TerminalPanel (UI)"
    participant Actor as "lamina-term-vt Thread"
    participant PTY as "PTY / Child Shell"
    participant Grid as "TerminalGrid (Paint)"

    User->>Panel: "KeyDown (on_key_down / IME commit)"
    Panel->>Actor: "ActorCmd::Key(KeyInput)"
    Actor->>Actor: "KeyEncoder -> VT bytes"
    Actor->>PTY: "writer.write_all(bytes)"
    PTY-->>Actor: "lamina-term-pty-read: ActorCmd::PtyBytes"
    Actor->>Actor: "ghostty_terminal_vt_write (batch up to 64)"
    Actor->>Actor: "build_snapshot (dirty rows -> cached_grid)"
    Actor-->>Panel: "TerminalEvent::SnapshotChanged -> cx.notify()"
    Panel->>Grid: "prepaint / paint reads Arc<RwLock<TerminalSnapshot>>"
    Grid-->>User: "Draw cells, cursor, selection, IME preedit"
```

---

## 4. Integration with `lamina-app` (`terminal_panel/` and `ui/terminal_grid.rs`)

### 4.1 Cargo feature and placement in `RepoView`

- **Feature flag (`crates/lamina-app/Cargo.toml`)**: Defined as `terminal = ["dep:lamina-term"]` and included in `default = ["terminal"]`. When built with `--no-default-features`, the terminal panel code is cleanly excluded by `#[cfg(feature = "terminal")]`, so the application itself compiles without `lamina-term` or the Zig build.
- **Per-tab placement (`crates/lamina-app/src/repo_view.rs`)**: The `RepoView` of each repository/worktree tab holds `terminal: Option<Entity<TerminalPanel>>`, `terminal_open: bool`, and `terminal_top_fraction: f32` (initial value `DEFAULT_TERMINAL_TOP_FRACTION = 0.68`).
  - When `ToggleTerminal` (`` ctrl-` ``; the action is defined in `crates/lamina-app/src/actions.rs` / `crates/lamina-app/src/terminal_panel/mod.rs`) runs, the panel is created lazily on first use with the working directory (`work_dir`, or `git_dir` for a bare repository) as the root, and is shown in a vertically resizable split at the bottom.
  - Closing the panel (`terminal_open = false`) leaves the session itself alive, so reopening returns to the same shell session and command history.
  - When a tab is closed or the repository is switched (`detach_session`), or when the panel is destroyed, the `TerminalSession` is moved to a background thread and destroyed there (`drop_in_background`), so waiting for the process to exit does not block the UI thread.

### 4.2 `TerminalPanel` settings integration and event bridge

`crates/lamina-app/src/terminal_panel/mod.rs` bridges `lamina-term` and GPUI through the following mechanisms.

- **Shell setting (`settings.tools.embedded_shell`)**: Splits the `Settings::tools.embedded_shell` string into a command and an argument array with `external_tools::split_command` and passes them to `TerminalOptions`. When it is empty, the OS default shell is used.
- **Live settings and appearance updates**: Subscribes to `observe_global::<Settings>` and `window.observe_window_appearance`, and immediately re-syncs `TerminalTheme` and the font metrics when the terminal font family or size, or the light/dark theme, changes.
- **Event bridge**: The callback of `TerminalSession::spawn_with_callback` pushes events into an async channel, and a UI task started with `cx.spawn` receives them and calls `cx.notify()` or updates the title and error display.

### 4.3 Key path and the `NoAction` override

The root element of `TerminalPanel` sets `.key_context("TerminalPanel Input")` (`crates/lamina-app/src/terminal_panel/mod.rs`).

- **Protection through the `Input` context**: `Input` is specified explicitly so that single-character shortcuts assigned globally or to `RepoView && !Input` (`f`, `b`, `j`, `k`, etc.) do not steal terminal input.
- **Key pass-through with `NoAction`**: For the `"TerminalPanel"` context, `terminal_panel::bind` registers `NoAction` for keys that tend to conflict with parent-layer navigation and dialog shortcuts. Specifically, it suppresses `escape`, `enter`, `up`, `down`, `shift-up`, `shift-down`, `pageup`, `pagedown`, `home`, `end`, `alt-left`, and, on non-macOS, `ctrl-f`, `ctrl-b`, `ctrl-shift-b`, `ctrl-shift-s`, `ctrl-alt-f`, `ctrl-alt-l`, `ctrl-alt-p`, `ctrl-enter`, so that key events are not consumed by actions and reliably reach the PTY through `on_key_down`.

### 4.4 IME and clipboard operations

- **IME (`EntityInputHandler` / `ElementInputHandler`)**: `TerminalPanel` implements GPUI's `EntityInputHandler`, and `TerminalGrid` registers it with `window.handle_input` during `prepaint`. `ime_cursor_bounds` reports the pixel rectangle of the current cursor position to the OS so that the candidate window appears at the right coordinates, and the string being composed (`marked_text`) is drawn as an inline underlined overlay on top of the cursor position. `on_key_down` also detects `is_ime_key` (`Process`, `KanjiMode`, `Eisu`, `Kana`, `Henkan`, `Muhenkan`, etc.) to prevent the raw strings of IME control keys from being sent to the PTY by mistake.
- **Clipboard and character fallback**:
  - On macOS, `Cmd+C` (copy) / `Cmd+V` (paste that takes bracketed paste into account) / `Cmd+K` (clear the screen by sending `\x0c`) are the standard shortcuts; on other OSes they are `Ctrl+Shift+C` / `Ctrl+Shift+V`.
  - Even for a character key that has no `TermKey` mapping, if the `ctrl` and `platform` modifiers are off, `ks.key_char` is forwarded to the PTY as text input unchanged.

### 4.5 Grid rendering (`crates/lamina-app/src/ui/terminal_grid.rs`)

`TerminalGrid` is implemented as a custom GPUI `Element` and is responsible for text drawing and scrollbar integration.

1. **Measuring cell size (`measure_cell_size`)**: Shapes `"M"` with the monospace font (plus the user-configured CJK fallback chain) to determine the glyph width and line height. During `prepaint` it computes the column and row counts from the drawing area (`Bounds`) with `grid_dimensions_for_bounds`, and requests a resize from the session when they change.
2. **Scrollbar integration (`TerminalScrollbarHandle`)**: Converts `ScrollbarSnapshot` (`total_rows`, `viewport_offset`, `viewport_len`) into an interface equivalent to GPUI's `ScrollHandle` and combines it with the `WithScrollbar` wrapper, providing drag and wheel scrolling that is consistent with other panes.
3. **Six-pass drawing pipeline (`paint`)**:
   - **Pass 1 (background)**: Merges spans of cells whose background differs from the default background into contiguous spans within a row to reduce the number of `paint_quad` calls.
   - **Pass 2 (selection)**: Reads `SelectionSnapshot` and draws a translucent highlight, widening the column range so that a wide-character pair (`Wide` and the immediately following `SpacerTail`) is not clipped when only one side of the pair is included.
   - **Pass 3 (cursor background)**: For a `Block` cursor, fills the cursor cell, and precomputes a contrast color against the background (`contrasting_cursor_fg`) so that the text on top remains readable.
   - **Pass 4 (text shaping)**: Joins narrow (`CellWidth::Narrow`) cells with matching styles into the longest possible string runs and shapes and draws them in one go (runs are split at two or more consecutive unstyled spaces to reduce drawing cost). `CellWidth::Wide` cells, on the other hand, are **drawn individually, one character at a time, with an explicit X coordinate (`col * cell_width`)**. This prevents later columns from drifting due to small advance-width differences in CJK monospace fallback fonts.
   - **Pass 5 (non-Block cursor, unfocused)**: Draws the cursor outline for `Bar`, `Underline`, and `HollowBlock` (always a hollow outline when unfocused).
   - **Pass 6 (IME preedit)**: Draws the composing `marked_text` and its underline over the cursor position.
4. **Theme and contrast guarantees (`terminal_theme`)**: Generates the foreground, background, and cursor colors and the 16-color ANSI palette for the light and dark modes of `Design`. A unit test (`terminal_theme_is_readable_in_both_light_and_dark`) automatically verifies the contrast ratio in both light and dark.

---

## 5. Known limitations and unimplemented features

The known limitations and unimplemented items, based on the current implementation (`crates/lamina-term` and `crates/lamina-app/src/terminal_panel/mod.rs`, `ui/terminal_grid.rs`), are as follows.

- **URL and file path link detection and click opening**: Parsing OSC 8 hyperlinks and regex-based link hover and click-to-open on output text are not implemented.
- **Scrollback buffer search UI**: A row retrieval API exists through `read_scrollback_rows`, but there is no incremental search bar or highlight UI in the terminal panel.
- **Split panes and multiple terminal tabs within a panel**: Each `RepoView` can hold only one `TerminalPanel` (`Option<Entity<TerminalPanel>>`), and the configuration is one `TerminalSession` per `TerminalPanel`. Pane splitting and terminal-specific tabs are not implemented.
- **OSC 52 clipboard sequences**: The callbacks registered in `TerminalCore::configure` are only `WritePty`, `TitleChanged`, and `Bell`, so clipboard reads and writes through OSC 52 escape sequences are not supported.
- **Cursor blink animation**: `CursorSnapshot` provides a `blinking` field, but `TerminalGrid::paint` has no timer driving the blink yet, so the cursor is shown statically.
- **Verification coverage on Windows**: Windows/ConPTY-specific code exists, such as the static link configuration in `crates/lamina-term/build.rs` (`ghostty-vt-static.lib`, `ntdll`, `kernel32`), shell startup via `COMSPEC`, and `ResizePullScrollback = false`. However, many integration tests in `lamina-term` and `terminal_panel` are `#[cfg(not(windows))]`, so interactive testing on real hardware is more limited than on macOS and Linux.
