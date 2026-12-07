# Lamina Overall Architecture

## 1. Goals and Non-goals

### Goals

- **Speed on large repositories**: We target histories on the order of hundreds of thousands of commits (200,000 commits as the benchmark target) and keep initial rendering and scrolling lightweight through chunked delivery of history walks and graph layout, changed-path Bloom filters and the commit-graph, incremental status updates, and virtualized lists (`uniform_list`) (`crates/lamina-core/src/session/mod.rs`, `crates/lamina-core/src/graph/mod.rs`, `crates/lamina-app/README.md`).
- **Native and lightweight**: As a native application written in Rust, Lamina uses GPU-accelerated rendering (GPUI) and keeps the core logic (`lamina-core` / `lamina-term`) independent of the UI toolkit and any async runtime, yielding low memory usage and low element-construction cost (`docs/building.md`, `crates/lamina-app/README.md`).
- **Preserving exact Git behavior**: We avoid distorting the behavior of user configuration, `.gitattributes`, hook scripts, credential helpers, GPG/SSH signing, Git LFS, etc. through a custom reimplementation, guaranteeing the exact same results as `git` in a terminal (`crates/lamina-core/src/lib.rs`, `crates/lamina-core/src/git_cli/mod.rs`).
- **Platform priority**: macOS and Windows are the primary targets, and Linux is supported on a best-effort basis. In CI (`.github/workflows/ci.yml`), `clippy` and the workspace-wide tests run on all three environments: `ubuntu-latest`, `macos-latest`, and `windows-latest`. Windows requires a native build for HLSL shader compilation via `fxc.exe`, and Linux provides a Nix development shell via `flake.nix` plus Wayland / X11 backend support (`docs/building.md`, `crates/lamina-app/Cargo.toml`).

### Non-goals

- **Custom Rust reimplementation of Git writes, signing, and authentication**: We do not reimplement commit creation, merge, rebase, remote communication, credential management, or signature verification. These are delegated to the external `git` binary (`MIN_GIT_VERSION = (2, 30, 0)`) (`crates/lamina-core/src/git_cli/mod.rs`).
- **Bundling `git` itself**: The `git` executable depends on the runtime environment (`PATH` or a user-configured path) and is not bundled with the application (`docs/building.md`, `crates/lamina-core/src/session/mod.rs`).
- **Coupling the core layer to the UI library**: `lamina-core` and `lamina-term` must not carry GPUI-specific types or UI state.

---

## 2. Crate Layout and Dependency Direction

The workspace (`Cargo.toml`) consists of three crates: `lamina-core`, `lamina-term`, and `lamina-app` (Rust Edition 2024).

```mermaid
flowchart LR
    app["lamina-app (GPUI UI / lamina binary)"]
    core["lamina-core (UI-independent Git core)"]
    term["lamina-term (UI-independent terminal core)"]
    gix["gitoxide gix (reads)"]
    gitcli["external git CLI (writes, some verification)"]
    pty["portable-pty / libghostty-vt"]
    gpui["gpui-pre / gpui-component"]

    app --> core
    app -. "feature terminal (enabled by default)" .-> term
    app --> gpui
    core --> gix
    core --> gitcli
    term --> pty
```

- **`crates/lamina-core`**: A UI-independent library that handles Git reads, command execution, session coordination, graph layout, diff computation, partial patch generation, 3-way merge analysis, tree-sitter highlighting, encoding detection, file watching, etc. (`crates/lamina-core/src/lib.rs`). It also has no dependency on an external async runtime (such as tokio); concurrency is built solely from `std::thread` and `std::sync::mpsc`.
- **`crates/lamina-term`**: A UI-independent embedded terminal core built on `libghostty-vt` and `portable-pty` (`crates/lamina-term/src/lib.rs`). The library itself does not depend on GPUI (only `examples/demo.rs` and `dev-dependencies` reference `gpui`, for exercising the core).
- **`crates/lamina-app`**: The GPUI application that provides the `lamina` binary (`crates/lamina-app/Cargo.toml`, `crates/lamina-app/src/main.rs`). It uses `gpui-pre` (`=0.3.12`), `gpui-pre-platform`, and `gpui-component` (`0.9.1`). The dependency on `lamina-term` is toggled by the `terminal` feature, which is enabled by default.

The dependency direction is always one-way, **`lamina-app` → `lamina-core` / `lamina-term`**, and `lamina-core` and `lamina-term` do not depend on each other.

---

## 3. Core Rule: Reads Use `gix`, Writes Use the `git` CLI

A core design principle throughout Lamina is the separation of responsibilities: **"read repositories with `gitoxide` (`gix`), and perform any write that changes repository state through the `git` CLI"** (`crates/lamina-core/src/lib.rs`, `crates/lamina-core/src/git_cli/mod.rs`).

### Why We Choose This Separation

1. **Zero process-spawn cost and cancellation control for read paths**: History walks, status scans, tree diffs, file content reads, blame, content search, etc. run in-process without process-spawn overhead, which allows cooperative cancellation via `AtomicBool` or generation numbers and fine-grained optimizations such as Bloom filters and incremental diffs.
2. **Full compatibility for write paths (correctness, hooks, config, authentication)**: Running staging, commit, rebase, merge, fetch/push, clone, etc. through the `git` CLI makes the following behave identically to a terminal:
   - User-configured hook scripts, such as `pre-commit` and `commit-msg`
   - GPG / SSH / X.509 signing via `user.signingkey`, `gpg.format`, and `commit.gpgsign`
   - `.git/config`, global configuration, and `credential.helper` (OS keychains and various credential helpers)
   - Configuration-driven features such as Git LFS filters and sparse-checkout

### Exceptions (Read Paths That Also Use the `git` CLI)

Some read-path features deliberately use the `git` CLI as well, due to `gix` capabilities, performance, or config inheritance.

- **Blame fallback** (`crates/lamina-core/src/repo/blame.rs`, `crates/lamina-core/src/git_cli/blame.rs`): `gix-blame` currently cannot be canceled mid-operation, cannot stop correctly at shallow-clone boundaries, and is slow on deep histories, so we fall back to `git blame --incremental` when any of the following holds: a **shallow repository**, the **target blob exceeds `GIX_MAX_BLOB_BYTES` (64 KiB)**, or the **first-parent depth exceeds `GIX_MAX_DEPTH` (256)**.
- **Signature verification** (`crates/lamina-core/src/repo/signature.rs`, `crates/lamina-core/src/git_cli/signature.rs`): We perform a fast first-pass check for signature presence (inspecting the `gpgsig` / `gpgsig-sha256` headers) with `gix`, and leave the actual cryptographic verification to `git log --no-walk=unsorted --stdin -z`. This applies the user's GPG keyring, `gpg.ssh.allowedSignersFile`, and X.509 trust store as-is.
- **Stash / Index / LFS / status helpers** (`crates/lamina-core/src/git_cli/ops.rs`, `merge.rs`, `lfs.rs`): Some operations (`stash_list`, `ls-files --stage -z` during conflicts, `lfs version` / `lfs locks --json`, etc.) use the `git` CLI.

### Consequences of Using the `git` CLI and Supporting Machinery

Delegating all writes to the `git` CLI means the GUI application needs the following three mechanisms.

1. **Askpass bridge (`crates/lamina-core/src/askpass.rs`)**:
   A GUI environment has no interactive stdin terminal, so the `Git` handle always sets `GIT_TERMINAL_PROMPT=0` to prevent hangs waiting for interactive input. To ask the user for network credentials that a configured `credential.helper` cannot resolve (HTTPS username and password, SSH passphrase, etc.), we start a temporary `AskpassHost` (a Unix domain socket, or loopback TCP plus a one-time token on Windows) only while running network commands, and point `GIT_ASKPASS` / `SSH_ASKPASS` at the `lamina` executable itself. `crates/lamina-app/src/main.rs` runs `lamina_core::askpass::helper_main` as its very first check, so it can return the credential answer on `stdout` without initializing the display server or any configuration files.
2. **Progress parsing (`crates/lamina-core/src/git_cli/progress.rs`, `crates/lamina-core/src/session/operations.rs`)**:
   The streaming variants of `fetch` / `pull` / `push` run with `--progress` and read stderr line by line (split on `\r` / `\n`) to extract percentages. To avoid flooding the UI, `Session` throttles notifications to `PROGRESS_INTERVAL` (50ms), while still always reporting the final line as an `OperationProgress`.
3. **Command log (`crates/lamina-core/src/git_cli/command_log.rs`)**:
   We record every `git` invocation made behind the GUI (arguments, start time, duration, exit code, and stdout/stderr up to `MAX_CAPTURE_BYTES` = 64 KiB) in a ring buffer `CommandLog` capped at `MAX_LOG_ENTRIES` = 500 entries, and deliver the records to the UI's command log panel via `SessionEvent::CommandLogged`. This makes CLI-based processing transparent and makes error investigation easier.

---

## 4. Thread Model and Data Flow

### How a Repository Is Opened and How Snapshots Are Delivered

The UI (`crates/lamina-app/src/repo_view.rs`) calls `Session::open_with` from `Launch::open` / `Launch::open_with`. `Session` (`crates/lamina-core/src/session/mod.rs`) validates the repository with `Repo::open`, builds a `Git` handle with the `git` binary path fixed at session start, starts several dedicated worker threads and a `RepoWatcher`, then immediately queues `session.reload()` and returns.

The UI obtains a snapshot through **`Session::snapshot()`** (cloning the `Arc` under the read lock of `RwLock<Arc<RepoSnapshot>>` inside `Shared`). `RepoSnapshot` is an immutable struct and carries a `generation` that increases monotonically with each update. `CommitList` is an append-only list held as `Vec<Arc<CommitChunk>>` in units of `COMMIT_CHUNK` (4096 entries); it reuses existing chunks on partial updates, so the clone cost on the UI side is very small.

Events produced by `Session` (`SessionEvent`) are passed from background threads to the `on_event` callback; on the `lamina-app` side they are forwarded to a GPUI foreground task through `futures::channel::mpsc::unbounded`, which updates view state and calls `cx.notify()`.

```mermaid
sequenceDiagram
    participant UI as "lamina-app (GPUI UI)"
    participant Sess as "Session (coordination)"
    participant Hist as "lamina-session-history"
    participant Stat as "lamina-session-status"
    participant Diff as "lamina-session-diff-0/1"

    UI->>Sess: Session::open_with(path, on_event)
    Sess->>Sess: Repo::open + build Git + start RepoWatcher
    Sess->>Hist: LoadCommand(generation)
    Sess->>Stat: RefreshStatus(config=true)
    Sess-->>UI: return Ok(Session) immediately

    par initial load
        Hist->>Hist: fetch refs / head / stashes / upstreams
        Hist->>Hist: walk_commits + GraphLayout computation
        Hist-->>Sess: publish first FIRST_COMMIT_CHUNK(200) entries
        Sess-->>UI: SessionEvent::SnapshotUpdated
        UI->>Sess: snapshot() → first paint
        Hist->>Hist: continue walking the rest in COMMIT_CHUNK(4096) batches
        Hist-->>Sess: publish subsequent chunks + complete=true when done
    and status read
        Stat->>Stat: status() + state() + conflicts()
        Stat-->>Sess: replace the status part of the snapshot
        Sess-->>UI: SessionEvent::SnapshotUpdated
    end

    UI->>Sess: request_diff_with(first selected commit)
    Sess->>Diff: DiffJob(DiffTicket)
    Diff-->>UI: DiffReady(immediate return without syntax highlighting)
    Diff-->>UI: DiffReady(resent with tree-sitter highlighting)
```

### File Watching and Incremental Updates

File-system watching is handled by `RepoWatcher` in `crates/lamina-core/src/watch.rs`. The `notify::recommended_watcher` callback only forwards to an unbounded channel so that it never blocks, and the dedicated `lamina-repo-watcher` thread performs debouncing (leading burst settle `LEADING_SETTLE` = 30ms, quiet wait `WATCH_DEBOUNCE` = 150ms, upper bound during a continuous stream `MAX_LATENCY` = 1s) and exclusion filtering based on `.gitignore` / `info/exclude` / global ignores. Note that in a normal repository with `.git` inside the worktree, recursive watching of the worktree also covers `.git`, and `git_dir` is watched separately only when `.git` is outside the worktree, as with a worktree in another directory or a submodule.

Watch events `Changes` are dispatched in `on_watch` in `session/mod.rs`.

- When `refs` or `head` changed: call `shared.reload()` (re-read both `history` and `status`) and invalidate the signature cache.
- When only `worktree` / `index` / `rescan` changed: send `RefreshStatus` to `lamina-session-status`. If an **operation (`Operation`) is running** at this point, the refresh is not run immediately; instead it is folded into `PendingRefresh`, held, and applied together after the operation finishes (`operations.rs`).
- The status refresh worker (`crates/lamina-core/src/session/refresh.rs`) runs the fast `Repo::status_incremental` over only the changed paths, but only when a previous baseline exists, the last full scan was within `SAFETY_FULL_SCAN_INTERVAL` (30 seconds), the number of changed paths is at most `MAX_INCREMENTAL_PATHS` (1000), and the changes do not include files inside `.git` or changes to `.gitignore`/`.gitattributes`. If any of these conditions is not met or the `rescan` flag is set, it falls back to a normal full scan.

```mermaid
sequenceDiagram
    participant FS as "OS file watching (notify)"
    participant Watch as "lamina-repo-watcher"
    participant Sess as "Session (on_watch)"
    participant Stat as "lamina-session-status"
    participant UI as "lamina-app (GPUI UI)"

    FS->>Watch: Raw Event (file save, etc.)
    Watch->>Watch: coalesce with LEADING_SETTLE(30ms) / DEBOUNCE(150ms)
    Watch->>Watch: apply .gitignore exclusions with the gix excludes stack
    Watch->>Sess: Changes(worktree=true, paths=[...])

    alt Operation running
        Sess->>Sess: hold and merge into PendingRefresh
    else normal case
        Sess->>Stat: RefreshStatus(paths=Some([...]))
        Stat->>Stat: coalesce subsequent queued requests
        alt baseline exists and within 30s and at most 1000 paths
            Stat->>Stat: Repo::status_incremental(paths)
        else full-scan conditions
            Stat->>Stat: Repo::status() + state() + conflicts()
        end
        Stat->>Sess: replace status under publish_lock, generation++
        Sess-->>UI: SessionEvent::SnapshotUpdated
        UI->>Sess: re-fetch snapshot(), repaint
    end
```

### Background Work, Serialization, and Cancellation

`Session` separates workers by role so that work of different kinds does not block each other (`crates/lamina-core/src/session/mod.rs`).

- **`lamina-session-history`**: History walking and graph computation. When a new `reload()` advances `generation`, an in-progress walk is canceled mid-walk by the `cancelled` closure (`!shared.is_current(generation)`).
- **`lamina-session-status`**: Worktree status and conflict updates. Coalesces multiple queued requests into one.
- **`lamina-session-operations`**: Handles every write operation, represented by the `Operation` enum. Operations **always run one at a time, serialized**, and a running operation exposes `snapshot.busy = Some(OperationId)`. On completion it requests a refresh of `status` (and `load` if needed), waits on the `ack` channel until the snapshot has been applied (timeout `REFRESH_TIMEOUT` = 60 seconds), and only then clears `busy` and sends `OperationFinished`. This prevents a race where the UI sees an operation finish while still showing stale state and triggers a second conflicting operation.
- **`lamina-session-diff-0` / `lamina-session-diff-1`** (`DIFF_WORKERS = 2`): Diff computation and syntax highlighting. Running two threads in parallel keeps a pinned, large diff from stalling diff computation for the active selection. Cancellation goes through `cancel_diff(DiffTicket)`.
- **`lamina-session-queries`**: Commit search, path history (including streaming), commit line statistics, two-commit comparison (`Compare` / `CompareFrom`), submodule and worktree lists, in-progress details, and reflog retrieval.
- **`lamina-session-blame`** / **`lamina-session-content-search`** / **`lamina-session-signatures`**: These do very heavy history scans and external CLI calls, so they get dedicated threads independent of `lamina-session-queries`. When a per-`QueryTicket` cancellation is issued, it is registered in the `QueryState` cancellation set and, in addition to stopping in-process loops, also calls `kill()` on the running `git` child process through `git_cli::Git::run_output_cancellable`. `signatures` is limited to a single worker to prevent a flood of `git` processes during fast scrolling, and keeps an epoch-numbered `SignatureCache`.

---

## 5. Error Handling Model

`Error`, defined in `crates/lamina-core/src/error.rs`, deliberately has only five coarse-grained variants.

```rust
pub enum Error {
    Io(#[from] std::io::Error),
    Gix(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    GitCommand {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    NotARepository(PathBuf),
    Other(String),
}
```

### Why There Are No Per-Feature Variants

- **Read errors (`Error::Gix` / `Error::Other`) need no branching**: The `gix` subcrates return many fine-grained error types, but the UI and `Session` almost never branch programmatically on the kind of read error for recovery; almost all of them are only shown to the user as a failure message or written to a log. Enumerating per-feature variants would add boilerplate, so we type-erase into a box with `Error::gix(...)` while keeping the cause message and source chain.
- **`GitCommand` keeps the failure structured**: For a failed `git` CLI write, we keep the three fields `args`, `code`, and `stderr` so that the caller can inspect the exit code and the contents of `stderr` and take a success-path branch (for example, tolerating a conflict stop in `finish_pull` in `git_cli/ops.rs`, detecting empty commits or conflicts during cherry-pick in `git_cli/history.rs`, `apply_commit`, etc.) or show a detailed error.

---

## 6. Testing Strategy

1. **Integration tests against real `git` using isolated temporary repositories (`crates/lamina-core/src/test_support.rs`)**:
   We do not fake Git behavior with mocks alone; the `TestRepo` helper initializes a real repository inside a `tempfile::TempDir`. To eliminate machine-specific environment differences entirely, we enforce the following.
   - Point `GIT_CONFIG_GLOBAL` at a dedicated `gitconfig` inside the temporary directory (`gpgsign = false`, `core.autocrlf = false`, `init.defaultBranch = main`, etc.)
   - Block system configuration with `GIT_CONFIG_NOSYSTEM=1`
   - Inject `GIT_AUTHOR_*` / `GIT_COMMITTER_*` and a fixed time `TIME = "1700000000 +0000"` so commit IDs are deterministic (reproducible)
   - Explicitly `env_remove` `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE` / `GIT_COMMON_DIR` / `GIT_OBJECT_DIRECTORY` so the test process is unaffected even when run under another git worktree (or hook environment)
   - Use `file://` local URLs for clone tests so they can run without a network
   - `crates/lamina-app/tests/askpass_bridge.rs` likewise starts `git credential fill` with an empty configuration and runs an end-to-end check using `CARGO_BIN_EXE_lamina` as `GIT_ASKPASS`.
2. **Graph layout snapshot tests (`crates/lamina-core/src/graph/tests.rs`)**:
   We expand the `GraphRows` produced by `GraphLayout::push` into text with three lines per commit (`Top` / `Middle` / `Bottom`) using the test-only ASCII renderer `render_ascii`, and use `insta::assert_snapshot!` to check for regressions in lane wiring, merges, octopus merges, and color assignment. We also assert geometric invariants such as `width == max_lane + 1`.
3. **Headless GPUI tests and a smoke benchmark (`crates/lamina-app`)**:
   We use the `gpui` `test-support` feature (`#[gpui::test]`, `TestAppContext`, `VisualTestContext`) to test keymap priority, IME input handlers, PTY events, dialog and action behavior, and entity-release leaks on window close, all headlessly and automatically (`crates/lamina-app/src/workspace.rs`, `repo_view.rs`, `keymap.rs`, `terminal_panel/mod.rs`, etc.). When a test opens a real `Session`, it uses `Launch::open_quiet` (`crates/lamina-app/src/repo_view.rs`) so that worker event notifications do not wake GPUI's deterministic `TestScheduler`.
   In addition, for manual and automated performance measurement, `lamina-app` provides `--fake [N]` (to generate synthetic commits) and `LAMINA_SMOKE=1` (to measure 300 frames of continuous scrolling) (`crates/lamina-app/README.md`).

---

## 7. Platform-Specific Considerations

- **Japanese text and non-UTF-8 encodings (`crates/lamina-core/src/encoding.rs`, `text.rs`, `diff/`, `patch/`)**:
   A design requirement is to display files that still use Shift_JIS / EUC-JP / ISO-2022-JP, or UTF-16 with a BOM — encodings still found in Japanese development settings — without mojibake, without silently re-encoding the original bytes to UTF-8 during partial staging or merging. `decode_for_display` checks in the order **BOM → strict UTF-8 detection → `working-tree-encoding` in `.gitattributes` → `chardetng` (`Iso2022JpDetection::Allow`, `Utf8Detection::Deny`)**, and decoding stays display-only. Diffs (`diff::diff_bytes`) and patch application (`patch::build_patch_bytes`) work on raw bytes, and display width calculation uses `unicode-width` (`text.rs`) to handle the width of full-width characters, combining characters, and emoji.
- **Per-OS Askpass IPC (`crates/lamina-core/src/askpass.rs`)**:
  - **macOS / Linux**: Open a Unix domain socket (`UnixListener` / `UnixStream`) inside a temporary directory created with permissions `0o700`.
  - **Windows**: Use a TCP listener on the loopback address `127.0.0.1:0` to avoid differences in AF_UNIX support across environments. To prevent unauthorized connections from other local processes, authentication with a randomly generated 128-bit one-time token (`TOKEN_ENV`) is mandatory, and the answer string is zeroed in memory when the `Answer` struct is dropped.
- **Windows-specific handling**:
  - **Suppressing console windows**: In `git_cli/mod.rs` (and `forge/gh.rs`, etc.), process creation sets the `CREATE_NO_WINDOW` (`0x0800_0000`) flag so that a console does not flash open for every background `git` call.
  - **Avoiding the command-line length limit**: To stay under the Windows process command-line limit (about 32 KiB), `git_cli` automatically switches to `--pathspec-from-file=- --pathspec-file-nul` when the number of target paths exceeds `MAX_INLINE_PATHSPECS` (64) or the total byte size exceeds `MAX_INLINE_PATHSPEC_BYTES` (8 KiB) (`crates/lamina-core/src/git_cli/mod.rs`, `merge.rs`).
  - **Removing the `\\?\` prefix**: Some `git` subcommands (`git clone`, etc.) do not accept the verbatim path `\\?\C:\...` returned by `std::fs::canonicalize`, so `git_cli/clone.rs` and other modules strip it during normalization.
  - **Build and runtime resources**: GPUI's DirectX/HLSL shader compilation requires `fxc.exe` from the MSVC / Windows SDK, so native builds are required, and `crates/lamina-app/Cargo.toml` embeds the executable icon with `winresource`. We recommend `core.longpaths true` for deep paths (`docs/building.md`).
- **macOS / Linux-specific behavior**:
  - **macOS**: The app stays resident after the last window closes, so `main.rs` registers `app.on_reopen` and reopens a window on a Dock click. Also, in `RepoWatcher`'s `Drop`, stopping the `notify` FSEvents backend can block for a few seconds waiting on the run loop, so we `join` the worker threads first and then drop the backend asynchronously on a separate thread (`crates/lamina-core/src/watch.rs`).
  - **Linux**: `gpui-platform` requires the `wayland` and `x11` features to be enabled explicitly (without them, windows are not created and startup is headless; `crates/lamina-app/Cargo.toml`, `crates/lamina-app/README.md`). `lamina-app` also passes a PNG icon to `window_options.icon` for X11 (`crates/lamina-app/src/main.rs`).
