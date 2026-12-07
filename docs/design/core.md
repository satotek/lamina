# `lamina-core` module design

`crates/lamina-core` is Lamina's UI-independent core library (`crates/lamina-core/src/lib.rs`). It does not depend on an external async runtime; it is built around standard-library threads and channels. Reads are separated into `gix` (`repo/`) and writes into the external `git` CLI (`git_cli/`), and `session/` arbitrates between them and serves the UI immutable snapshots.

---

## 1. Shared types and error type (`types.rs`, `error.rs`)

### Responsibility
Provides the data model passed between the UI and the core modules (`crates/lamina-core/src/types.rs`) and the unified error type (`crates/lamina-core/src/error.rs`).

### Main types
- `Oid`: a re-export of `gix::ObjectId`.
- `CommitInfo`: a lightweight owned type for the commit list (`id`, `parents`, `summary`, `author_name`, `author_email`, `author_time`, `committer_time`, `shallow_boundary`).
- `RefKind` / `RefInfo` / `HeadInfo`: branches, tags, and HEAD state (`Branch { short_name, target }` or `Detached { target }`). On an unborn branch, `target` is `None`.
- `ChangeKind` / `FileChange` / `WorktreeStatus`: diff and staging state (split into `staged` and `unstaged`).
- `TreeEntryKind` / `TreeEntry`: entry representation for the tree browser (`File`, `Directory`, `Symlink`, `Submodule`).
- `StashInfo` / `ReflogKind` / `ReflogEntry` / `RemoteInfo` / `UpstreamInfo` / `RepoState` / `ConflictEntry` / `CommitStat`.
- `Error` / `Result<T, E = Error>`: `Io`, `Gix`, `GitCommand`, `NotARepository`, `Other`.

### Design decisions and constraints
- `ReflogKind::parse` classifies the boilerplate prefixes Git itself generates (`"commit (amend)"`, `"checkout: moving from "`, `"rebase (finish)"`, etc.) by literal match, and anything that does not match falls through to `ReflogKind::Other` and is shown as the raw message (to avoid misclassification by guessing).
- `Error` has no per-feature variants; only `GitCommand` keeps the arguments, exit code, and `stderr` in structured form.

---

## 2. Repository read layer (`repo/`)

`crates/lamina-core/src/repo/` starts from `Repo` (`repo/mod.rs`), which holds a `gix::ThreadSafeRepository`, and splits read functionality across submodules. `Repo` is cheap to `Clone` and can be shared across threads; it shares a `CommitDiffCache` (`Arc<Mutex<CommitDiffCache>>`) so that commit line statistics (`stat.rs`) and the changed-file list do not walk the tree twice.

| Submodule | Responsibility / main types and functions | Algorithmic and performance choices and constraints |
| --- | --- | --- |
| `repo/mod.rs` | `Repo::open`, `workdir`, `git_dir`, `working_tree_encoding` | Reads `working-tree-encoding` from `.gitattributes` with `attributes_only`. Falls back to `None` for bare repositories without an index |
| `repo/log.rs`<br>`repo/log/walk.rs`<br>`repo/log/path.rs` | `CommitWalk`, `walk_commits_with`, `walk_commits_from_refs_with`, `PathWalk`, `Shallow` | Because `gix`'s standard topological walk does not return the first entry until the walk has finished, a custom incremental walk (`walk.rs`) is implemented. The commit-graph generation number limits the leading in-degree path, so it yields from the newest commit immediately while preserving `--date-order` (`DateKey`: `(committer_time, Reverse<insertion_order>, node)`). Internal namespaces such as `refs/notes/` and `refs/bisect/` are excluded so that lanes do not proliferate. `shallow_commits()` detects the boundary and attaches `shallow_boundary` |
| `repo/commit_graph.rs` | `CommitGraphAdvice`, `CommitGraphFacts`, `CommitGraphThresholds` | Decides `Missing` / `Stale` from the walk preparation time (default `DEFAULT_MIN_WALK = 500ms`) and the number of uncovered commits (`DEFAULT_MIN_COMMITS = 50_000`, `STALE_FRACTION = 5`), and only shows the UI a suggestion to run `git commit-graph write` (it never writes automatically) |
| `repo/bloom.rs` | `CommitGraphBloom`, `BloomKeys` | Reads the `BIDX` / `BDAT` chunks (changed-path Bloom filter) directly, which `gix-commitgraph` does not support. Paths are tested with Murmur3 (`SEED0`, `SEED1`); for non-ASCII paths, truncated paths (`0xff`), missing data, and non-v1 layers it falls to the safe side (`true` = might have changed) and falls back to a tree comparison |
| `repo/history.rs` | `PathHistory`, `PathHistoryEntries` | Combines `PathWalk` (`log/path.rs`) with `CommitGraphBloom` to follow the history of a specific path or directory. `PathWalk` does not keep the whole reachable graph, only in-degree counters, and when a commit-graph exists it refers to them through the dense `u32` `Position` to keep memory use down |
| `repo/renames.rs` | `renames::apply` (rename detection over a tree change list) | Implemented so that the single tree walk of `CommitDiffCache` is shared between the line-count tally and the file list. Besides immediate pairing of identical blob IDs, it limits comparisons in large merges with a prepared blob cache, pre-filtering by size ratio and multiset intersection of line hashes, early exit once the maximum score is settled, and prior removal of common leading/trailing lines |
| `repo/blame.rs` | `Blame`, `BlameCommit`, `BlameHunk`, `Repo::blame_with` | A hybrid of `gix-blame` and `git blame --incremental` (`git_cli/blame.rs`). Because `gix-blame` cannot be cancelled midway, cannot stop at shallow boundaries, and is slow on deep history, it switches to the `git` CLI on any of: **shallow clone**, **blob size > `GIX_MAX_BLOB_BYTES` (64 KiB)**, **first-parent depth > `GIX_MAX_DEPTH` (256)** (it also handles LFS pointer resolution) |
| `repo/content_search.rs` | `ContentSearchQuery`, `ContentSearchMode` (`-S` / `-G`), `ContentSearchProgress` | Walks tree diffs against the first parent in `PathWalk` order and searches for string and regex matches. Supports cancellation checks and progress reporting |
| `repo/status.rs` | `Repo::status`, `Repo::status_incremental` | Splits `TreeIndex` (`staged`) and `IndexWorktree` (`unstaged`) with `gix`'s `status()`. Conflicted entries are removed from the `staged` side and unified into `unstaged`'s `Conflicted` so they are not shown twice. When the number of changed paths is <= `MAX_INCREMENTAL_PATHS` (1000) and the set does not include `.gitignore` / `.gitattributes` / `.gitmodules` or the repository root, only the changed paths are recomputed and merged into the previous result |
| `repo/conflicts.rs`<br>`repo/in_progress.rs` | `RepoState`, `ConflictEntry`, `InProgressDetails`, `RebaseOnto` | Reads state such as `MERGE_HEAD`, `rebase-merge`, `rebase-apply`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `BISECT_LOG`, and `AM`, the commit in progress, and the rebase target, and resolves `ConflictStyle` from the merge configuration |
| `repo/compare.rs`<br>`repo/range.rs` | `Comparison`, `CompareMode` (`TwoDot` / `ThreeDot`), `SelectionRange`, `plan_selection_range` | Compares the trees of any two commits (`ThreeDot` starts from `merge_base`), computes the number of commits ahead and behind, and plans the comparison for a multi-commit selection (adjacent, non-contiguous, and how the start point is interpreted) |
| `repo/config.rs` | `GitConfig`, `ConfigEntry`, `ConfigLayer`, `ConfigOrigin`, `WELL_KNOWN_KEYS`, `validate_key_name` | Reads the effective configuration, including local, global, system, and `includeIf`, together with the defining file path, line number, and conditional include information (it never writes anything) |
| `repo/stat.rs` | `CommitStat`, `CommitDiffCache` | Tallies added and removed lines between a commit and its first parent (or the empty tree). Binary files and LFS pointers are excluded from line counting |
| `repo/tree.rs` | Tree entry listing and blob reading | Directory listing and size retrieval at a commit (including LFS pointer detection) |
| `repo/message.rs` | Commit and merge message reading | Reads the full commit message and `MERGE_MSG` and similar |
| `repo/reflog.rs` | `ReflogEntry` | Reads the reflog of `HEAD` and of each local branch in newest-first order with an upper bound |
| `repo/remotes.rs`<br>`repo/upstream.rs` | `RemoteInfo`, `UpstreamInfo`, `UpstreamTarget` | Computes the remote configuration list and each local branch's tracking branch and ahead/behind counts |
| `repo/submodules.rs`<br>`repo/worktrees.rs` | `SubmoduleInfo`, `SubmoduleStatus`, `WorktreeInfo` | Retrieves submodule state and the linked worktree list |
| `repo/lfs.rs` | LFS resolution inside the repository | Resolves an `LfsPointer` from `common_dir` and a blob |
| `repo/signature.rs` | `CommitSignature`, `SignatureFormat`, `SignatureValidity`, `classify_signature_armor` | Uses `gix` to quickly determine the `gpgsig` / `gpgsig-sha256` commit header and the armored block kind (GPG / SSH / X.509). Verification itself is done by `git_cli/signature.rs` |

---

## 3. `git` CLI execution layer (`git_cli/`)

`crates/lamina-core/src/git_cli/` centers on the `Git` handle (`git_cli/mod.rs`) and invokes the external `git` binary (minimum requirement `MIN_GIT_VERSION = (2, 30, 0)`: `--pathspec-from-file`, `restore --staged`, and `switch` are needed).

### Shared execution foundation (`git_cli/mod.rs`)
- **Fixed environment**: Always injects `GIT_TERMINAL_PROMPT=0` and `LC_ALL=C`, and adds `GIT_OPTIONAL_LOCKS=0` to read-only helper commands to suppress `index` mtime updates from background runs (which would trigger unnecessary file watching).
- **Windows support**: `CREATE_NO_WINDOW` (`0x0800_0000`) prevents console window flicker, and when the number of target paths exceeds `MAX_INLINE_PATHSPECS` (64) or the total byte length exceeds `MAX_INLINE_PATHSPEC_BYTES` (8 KiB) it switches to `--pathspec-from-file=- --pathspec-file-nul` to stay under the 32 KiB command-line limit.
- **Safety**: `checked_ref` rejects strings that start with `-`, preventing argument injection where a ref name is interpreted as a CLI option. When feeding `stdin`, it writes from a separate thread to avoid a deadlock caused by a blocked output pipe. `run_output_cancellable` calls `kill()` on the child process once the external cancel function returns `true`.

### Submodule list
- **`git_cli/ops.rs`**: stage and unstage (`add`, `restore --staged`, `rm`), discard (`restore`, `clean` — long path lists are split into chunks), `commit` (message passed through stdin with `-F -`), `checkout` / `switch`, branch create/delete/rename/upstream configuration, tag operations, stash create/apply/drop, `apply_commit`, and so on.
- **`git_cli/history.rs`**: `cherry-pick` (`CherryPickOutcome` distinguishes a conflict stop or an empty commit from the exit code and stderr), `revert`, `reset` (`--soft` / `--mixed` / `--hard`), and conflict-adjacent operations with `ContentHash` verification.
- **`git_cli/merge.rs`**: `merge`, continue and abort, and conflict resolution (`resolve_with_content` verifies that the target path is not a symlink pointing outside the worktree and not a path traversal, then checks for concurrent edits with `ContentHash` before running `git add`).
- **`git_cli/rebase.rs`**: interactive rebase planning (`RebaseStep`, `RebaseAction`: `Pick` / `Reword` / `Squash` / `Fixup` / `Drop` etc., `drop_commit`, `move_commit`, `reword_commit`, `squash_commit_into_parent`). It injects a temporary script or file copy into `GIT_SEQUENCE_EDITOR`, and `Reword` embeds `exec git commit --amend -F <file>` into the plan. It passes `--empty=stop` and rejects operations on a dirty worktree or involving merge commits up front.
- **`git_cli/manage.rs`**: add and remove remotes, change remote URLs, add/remove/move worktrees, submodule init/update, `git commit-graph write`.
- **`git_cli/clone.rs`**: `clone_repository`, `init_repository`. On Windows it strips the `\\?\` prefix that `canonicalize` returns, and supports progress streams and the askpass channel.
- **`git_cli/config.rs`**: configuration preview and apply through `ConfigPreview` / `ConfigChange` / `ConfigTarget` / `ConfigWrite`. A `FileStamp` holding the target file's timestamp and size aborts the apply if the file was edited externally between preview and apply, preventing a clobbering overwrite. Regex special characters in `--unset` are escaped in POSIX ERE form.
- **`git_cli/reflog.rs`**: reflog-based safe undo planning (`UndoPlan`, `UndoStep`, `SwitchTarget`). It uses `git reset --keep` and `git switch`, and refuses, for safety, operations that roll back commits already pushed to a remote or where paths would conflict with a dirty working tree.
- **`git_cli/progress.rs`**: `fetch_with_progress`, `fetch_unshallow_with_progress`, `pull_with_progress`, `push_with_progress`. It subscribes to stderr as a stream with `--progress` and extracts the progress percentage (`u8`) with `progress_percent`.
- **`git_cli/command_log.rs`**: `CommandLog` (ring buffer limit `MAX_LOG_ENTRIES = 500`) and `CommandRecord`. Output is capped at `MAX_CAPTURE_BYTES = 64 KiB` (truncated safely on UTF-8 character boundaries) to prevent memory growth, and subscriber callbacks are invoked after the Mutex lock is released to prevent deadlocks.
- **`git_cli/blame.rs` / `signature.rs` / `lfs.rs`**: CLI integration called from the read side.
  - `blame.rs`: starts `git blame --incremental` and reports chunks every `PROGRESS_BATCH_HUNKS = 500` hunks or `PROGRESS_BATCH_INTERVAL = 100ms`. It sets `core.quotepath=false`, unescapes C-style escaped paths, and merges adjacent hunks.
  - `signature.rs`: verifies only unverified commits in one batch with `git log --no-walk=unsorted --stdin -z`; when `%G? = N` is returned, if `repo/signature.rs` already knows the signature header it returns `SignatureValidity::CannotCheck` with a hint about the missing key (`gpg.ssh.allowedSignersFile` etc.).
  - `lfs.rs`: runs `git lfs version`, `git lfs locks --json`, and similar.

---

## 4. Session arbitration layer (`session/`)

`crates/lamina-core/src/session/` receives operations and requests from the UI, coordinates nine kinds of background threads (a ten-thread worker layout) and the file watcher, and publishes immutable `RepoSnapshot`s and `SessionEvent`s.

```mermaid
flowchart TD
    UI["lamina-app (UI thread)"]
    Sess["Session (API entry point / Shared)"]
    Watch["lamina-repo-watcher (RepoWatcher)"]
    Hist["lamina-session-history (history.rs)"]
    Stat["lamina-session-status (refresh.rs)"]
    Ops["lamina-session-operations (operations.rs)"]
    Diff["lamina-session-diff-0 / 1 (diffs.rs)"]
    Qry["lamina-session-queries (queries.rs)"]
    Blame["lamina-session-blame (blame.rs)"]
    CSearch["lamina-session-content-search (content_search.rs)"]
    Sig["lamina-session-signatures (signatures.rs)"]

    UI -- "reload / set_history_scope" --> Sess
    UI -- "run(Operation)" --> Ops
    UI -- "request_diff_with" --> Diff
    UI -- "search / compare / stat / reflog" --> Qry
    UI -- "request_blame" --> Blame
    UI -- "content_search_streaming" --> CSearch
    UI -- "request_commit_signatures" --> Sig

    Watch -- "Changes" --> Sess
    Sess -- "LoadCommand(generation)" --> Hist
    Sess -- "RefreshStatus" --> Stat
    Ops -- "synchronous refresh after completion + wait for ack" --> Stat
    Ops -- "reload when needed" --> Hist

    Hist & Stat & Ops & Diff & Qry & Blame & CSearch & Sig -- "SessionEvent (on_event)" --> UI
```

- **`session/mod.rs` & `publish.rs`**:
  - `Shared` holds `RwLock<Arc<RepoSnapshot>>` and `publish_lock: Mutex<()>`, and serializes history chunk updates, status updates, and `busy` switches so that a write from an old `generation` cannot overwrite a newer one. Events are always emitted outside the lock.
  - `CommitList` consists of `Arc<CommitChunk>` slices of `COMMIT_CHUNK = 4096` commits, and copies the tail chunk only when appending to a partial chunk.
- **`session/history.rs`**:
  - Only the first load publishes early with `FIRST_COMMIT_CHUNK = 200` commits; after that it publishes every `COMMIT_CHUNK = 4096`.
  - `commit_index` (`HashMap<Oid, usize>`), which maps a commit ID to a row number, is expensive to rebuild every time, so it is updated only at exponential intervals: at 0 entries, when reaching `16_384 * 4^k` entries, and when the walk finishes.
  - It measures the walk preparation time and emits `SessionEvent::CommitGraphSuggested` when a `CommitGraphAdvice` is available.
- **`session/refresh.rs`**:
  - Consecutive `RefreshStatus` requests in the queue are coalesced into one (`merge_paths`) before running. If a baseline exists, we are within `SAFETY_FULL_SCAN_INTERVAL` (30 seconds), and the path count is under the limit, it runs `Repo::status_incremental`; otherwise it runs a full scan. If the `config` flag is set, it also reloads `remotes` and `upstreams`.
- **`session/operations.rs`**:
  - Runs `Operation`s one at a time in series. While an operation runs it sets the `operation_active` flag and `snapshot.busy`, collects watcher events that arrive meanwhile in `PendingRefresh`, and flushes them after completion. After completion it waits up to `REFRESH_TIMEOUT` (60 seconds) for the completion `ack` of `status` (and `history` if needed), then clears `busy` and publishes `OperationFinished`. Progress notifications are throttled to `PROGRESS_INTERVAL` (50ms) while the last line is always delivered.
- **`session/diffs.rs`**:
  - Processes a shared queue with 2 threads (`DIFF_WORKERS = 2`). It computes image metadata diffs (`image.rs`), LFS pointer resolution (with a size limit for text diffs), `decode_for_display`, SVG previews, and text diffs (`diff/`). It first returns a `DiffReady` without syntax highlighting immediately, then re-sends the result with `LineHighlights` from `highlight/` to improve perceived responsiveness.
- **`session/queries.rs`, `blame.rs`, `content_search.rs`, `signatures.rs`**:
  - They handle search, path history (both the snapshot index and streaming), commit statistics, two-commit comparison, submodules and worktrees, in-progress details, reflog, blame, content search, and signature verification respectively. `QueryState` manages the set of cancelled issued `QueryTicket`s, and `signatures.rs` uses a single worker plus an epoch-numbered `SignatureCache` to prevent stale cache contamination after a reload.

---

## 5. Commit graph layout (`graph/mod.rs`)

`crates/lamina-core/src/graph/mod.rs` processes a commit sequence ordered topologically (newest commit first) one row at a time (`GraphLayout::push`) and builds the geometry `GraphRows` for rendering.

### Geometry model and storage optimization
- Each row (`GraphRow<'a>`) consists of the node position `(node_lane, node_color)`, the required width `width`, `passes: &[PassThrough]`, and `edges: &[Segment]`.
- A row is split into an upper and lower half (`Half::Top` / `Half::Bottom`). Instead of representing a vertical line that merely passes through as two `Segment`s per row (`Top` + `Bottom`, 16 bytes total), it is stored as a 4-byte `PassThrough { lane, color }`.
- All rows are packed into one flat `GraphRows` array (`rows: Vec<RowMeta>`, `passes: Vec<PassThrough>`, `edges: Vec<Segment>`), and a 2-way set-associative cache `pass_cache` (`4096` sets × 2 ways = 128 KiB) reuses and deduplicates `passes` slices identical to the previous row. This greatly reduces heap use when dozens of lanes run in parallel in a long history (the cache is released on `shrink_to_fit()`).

### Lane assignment algorithm (`GraphLayout::push`)

```mermaid
flowchart TD
    S1["1. Collect the lanes waiting for the current commit id from self.lanes, left to right (arriving)"]
    S2{"Any lane in arriving?"}
    S3a["Yes: take the leftmost lane first as node_lane / node_color"]
    S3b["Merge the other arriving lanes into first with Top segments and release them"]
    S3c["No (branch tip, etc.): reserve the leftmost free lane and assign a new color"]
    S4["2. Record the remaining active lanes as PassThrough"]
    S5["3. Process parents in order (skip duplicates and self-parents)"]
    S6{"First parent (first-parent)?"}
    S7a["Yes: inherit node_lane and node_color as is"]
    S7b{"Is another child already waiting for the same parent?"}
    S7c["Yes: merge into that existing lane (Bottom segment)"]
    S7d["No: assign the leftmost free lane and a new color"]
    S8["4. Sort segments and emit to GraphRows with max_lane + 1 as width"]

    S1 --> S2
    S2 -- "Yes" --> S3a --> S3b --> S4
    S2 -- "No" --> S3c --> S4
    S4 --> S5 --> S6
    S6 -- "Yes" --> S7a --> S5
    S6 -- "No" --> S7b
    S7b -- "Yes" --> S7c --> S5
    S7b -- "No" --> S7d --> S5
    S5 -- "done" --> S8
```

- **First-parent continuity**: The first parent of a merge or a normal commit always inherits `node_lane` and `node_color`, so the mainline stays a single vertical, single-color line.
- **Immediate reuse of freed lanes**: Right after `PassThrough` is collected in step 2 (still before parent lane assignment in step 3), lanes released by merges are free, so the second and later parents of the same commit can immediately reuse those free lanes, which keeps the graph from widening.
- **Palette rotation**: `PALETTE = 8` colors are rotated with `color_cursor` so adjacent lines stay distinguishable.
- **Scratch buffer reuse**: `GraphLayout` keeps `scratch_edges`, `scratch_passes`, `scratch_arriving`, and `scratch_parents` internally, keeping per-row Vec allocations at zero.
- **Constraints**: Because rows are committed in a streaming fashion, there is no global optimization such as reserving lanes ahead by looking at the distant future for a branch that merges later. `render_ascii` and `expanded_segments` are provided for tests and snapshot verification.

---

## 6. Diff and partial patch generation (`diff/`, `patch/`)

### `diff/` (`mod.rs`, `lines.rs`, `expand.rs`, `emphasis.rs`)
- **Raw byte comparison (`diff/mod.rs`, `diff/lines.rs`)**:
  `diff_bytes` does not decode text to UTF-8 first; it passes the raw byte sequence to `imara-diff` (`Algorithm::Histogram` + `postprocess_lines`). By including `\r\n` / `\n` inside tokens it detects line-ending differences accurately, while the display `content` (converted by `decode_for_display`) has the trailing newline removed. This lets diffs of files containing Shift_JIS and similar encodings be handled without corruption.
- **Gap expansion (`diff/expand.rs`)**:
  Elided regions between hunks are represented as `Gap` / `GapView`, and expanded in steps of `REVEAL_STEP = 20` lines or by expanding the whole file. To prevent memory blowup on huge files, expansion is disabled for files larger than `MAX_EXPAND_BYTES = 1 MiB`.
- **Word-level emphasis (`diff/emphasis.rs`)**:
  For consecutive `Removed` / `Added` pairs within a hunk it takes a secondary word/token-level `Histogram` diff and computes in-line highlight ranges. To avoid false emphasis and CPU cost on very long lines or complete rewrites, it uses `MAX_LINE_BYTES = 1000`, `MAX_CHANGED_SHARE = 0.6`, and `MIN_PAIRED_SIMILARITY = 0.5` for unequal sizes as thresholds, and skips emphasis outside those conditions.

### `patch/` (`mod.rs`)
- **Byte-preserving partial stage, unstage, and discard**:
  Using `RawFileDiff` / `BytePatchFile` / `LineSelection` / `PatchMode`, it assembles a unified diff patch containing only the selected hunks or lines (`build_patch_bytes`) and passes it to `git apply --cached` (or reverse apply / worktree discard).
- Because it cuts out the original byte sequence as is, partially staging a non-UTF-8 file such as Shift_JIS or EUC-JP does not rewrite the encoding to UTF-8.
- When only some lines are selected, depending on `PatchMode` (stage / unstage / discard) it "converts unselected removed lines into context lines" and "excludes unselected added lines", and further corrects each hunk's start line number (post-image coordinate) to match the preceding apply result.

---

## 7. 3-way merge analysis (`merge.rs`)

- **Responsibility**: Parses the three sides of a conflicted file (`base`, `ours`, `theirs`) and produces per-hunk resolution state plus preview and output bytes (`MergeAnalysis::analyze`).
- **Design decision**: Because `gix` does not directly return the base/ours/theirs line ranges of a conflict, it implements its own 3-way diff3 analysis with `imara-diff`.
- **Features and constraints**:
  - Supports `ConflictStyle` (`Merge`, `Diff3`, `ZealousDiff3`) and expands markers consistently with Git's `merge.conflictStyle` setting.
  - Writes back while preserving the original file's `LineEnding`, whether the file ends with a newline (`trailing_newline`), and the `TextEncoding` (it has a dedicated check so that UTF-16 NUL byte sequences are not misdetected as binary).
  - To avoid overwriting the user's changes from concurrent edits by an external editor, it keeps an FNV-1a-based `ContentHash` and verifies it before writing.

---

## 8. Syntax highlighting (`highlight/mod.rs`)

- **Responsibility**: Produces the per-line syntax highlighting `LineHighlights` for the diff view and the file view.
- **Implementation**:
  - Bundles `tree-sitter` (`0.27.2`) and grammars for 15 languages (Rust, JavaScript, TypeScript, TSX, Python, Go, JSON, TOML, YAML, CSS, HTML, Bash, C, C++, Markdown). Injection and locals queries are omitted to keep binary size, build time, and runtime cost down.
  - Capture names (for example `keyword.control.flow`) are mapped to `HighlightKind` by longest dot-boundary prefix match against the `CAPTURE_KINDS` table.
  - Tokens spanning multiple lines (block comments, multi-line string literals) are split into per-line spans at the line breaks.
  - `Highlighter` caches the per-language `HighlightConfiguration` internally (it is `Send`); for files larger than `MAX_SOURCE_BYTES = 2 MiB` or on parse errors it skips highlighting and falls back to plain text instead of panicking (the UI side also uses an additional 1 MiB limit for diff computation and similar).

---

## 9. Encoding and display width (`encoding.rs`, `text.rs`)

- **`encoding.rs`**: Provides `TextEncoding` (a `Copy` wrapper around `encoding_rs::Encoding`) and `decode_for_display`. The detection order is **BOM → strict UTF-8 → `working-tree-encoding` from `.gitattributes` (evaluated lazily only for non-UTF-8) → `chardetng` (`Iso2022JpDetection::Allow`, `Utf8Detection::Deny`)**. Invalid byte sequences during decoding are replaced with `U+FFFD`. `TextEncoding::encode` exists for writing back from the merge editor, and for UTF-16LE/BE, which `encoding_rs` cannot encode, it encodes them itself with a BOM.
- **`text.rs`**: Provides `display_width` and `truncate_width` using `unicode-width`. It truncates strings containing Japanese full-width characters, combining characters, and emoji accurately on a column-width basis.

---

## 10. Authentication bridge (`askpass.rs`)

- **Responsibility**: When `git` asks for a credential prompt during a remote operation launched from the GUI (`clone`, `fetch`, `pull`, `push`, etc.), ask the UI and return the answer without an interactive terminal.
- **Structure and security**:
  - `AskpassHost::start`: starts a temporary IPC server only for the duration of the command. On Unix-like systems it opens a Unix domain socket in a `0o700` temporary directory; on Windows it opens a TCP listener on `127.0.0.1:0`.
  - The helper process (`lamina --askpass <prompt>` → `helper_main`) receives `ENDPOINT_ENV` and the one-time token `TOKEN_ENV`, and forwards the prompt over the `lamina-askpass/1` protocol.
  - `is_secret` decides whether the display should be masked from the prompt string (`"password"`, `"passphrase"`, `"passwd"`, `"pin "`, `"secret"`, `"token"`).
  - To protect the wire protocol it sets length limits (`MAX_PROMPT_BYTES = 4096`, `MAX_ANSWER_BYTES = 8192`, `MAX_HEADER_BYTES = 512`) and I/O timeouts (`IO_TIMEOUT = 10s`, `HELPER_RESPONSE_TIMEOUT = 150s`); the `Answer` type that wraps the response zeroes its buffer on `Drop` and never records anything to disk or to `CommandLog`.

---

## 11. Forge integration (`forge/mod.rs`, `forge/gh.rs`)

- **Responsibility**: Provides listing, status checks, review state, and checkout of pull requests tied to branches (the `ForgeCli` trait and the `Gh` implementation).
- **Design choices and constraints**:
  - A single `gh pr list --state all --limit 100 --json ...` call fetches all branches at once, and JSON parsing is separated into a pure function so it can be tested without the network.
  - With `GH_PROMPT_DISABLED=1`, `TIMEOUT = 15s` (killed on timeout), and parallel drain threads for stdout/stderr, an unauthenticated or hung `gh` process does not tie up a worker thread.
  - For checkout it passes only the PR number (`gh pr checkout <number>`), not the branch name, which removes the risk of a branch name being interpreted as an option. There is a constraint that PRs beyond `LIST_LIMIT = 100` are not listed.

---

## 12. Utility and helper modules (`lfs.rs`, `tools.rs`, `image.rs`, `watch.rs`)

- **`lfs.rs`**: Provides `LfsPointer::parse`, which parses Git LFS pointer files (the spec format up to `MAX_POINTER_BYTES = 1024`); local object path resolution (`<common_dir>/lfs/objects/aa/bb/<hex>`); `resolve_diff`, which resolves both sides of a diff; and `parse_locks_json`, a parser for `git lfs locks --json` output.
- **`tools.rs`**: Detects external tools (`ghq`, `gh`), resolves clone destination paths (`ghq_destination`), and builds browser links from remote URLs (`GitHubRemote::parse`). To prevent host misidentification, allowed hosts are explicitly limited to `github.com` and the set of known hosts obtained from `gh auth status`.
- **`image.rs`**: Extracts pixel dimensions and format information (`ImageFormat`) from only the header bytes of PNG / GIF / JPEG / BMP / ICO / WebP / SVG (a lightweight implementation that does no pixel decoding, with a limit of `MAX_IMAGE_BYTES = 20 MiB`). SVG is treated as `ImageKind::Svg` and supports both text diff and preview display.
- **`watch.rs`**: `RepoWatcher` and `Changes`. It streams raw events from `notify::recommended_watcher` to a dedicated worker thread `lamina-repo-watcher` and aggregates bursts with three parameters: `LEADING_SETTLE` (30ms), `debounce` (150ms), and `MAX_LATENCY` (1s). For each batch it builds a `gix::Repository::excludes` stack to filter out events for `.gitignore`d files; when `MAX_PATHS = 1000` is exceeded, an overflow occurs, or ignore/attributes files change, it sets `rescan = true` and safely falls back to a full scan. On `Drop` it joins the worker and then destroys the platform backend on a separate thread to avoid a hang waiting for macOS FSEvents to stop.
