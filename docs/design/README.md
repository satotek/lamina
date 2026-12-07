# Lamina Design Documentation

Lamina is a lightweight, cross-platform Git client built with Rust and GPUI. Its design rests on three goals: stay fast on large repositories, preserve Git's exact behavior (hooks, signing, credential helpers, configuration, LFS and so on), and keep a clear split between a UI-independent core and the GPUI-based UI layer. This directory describes the architecture of the whole workspace and the module design of each crate.

| Document | Scope | Contents |
| --- | --- | --- |
| [architecture.md](architecture.md) | Overall architecture | Goals and non-goals, crate layout and dependency direction, the `gix`-for-reads / `git`-CLI-for-writes policy, threads and data flow, error design, test strategy, platform specifics |
| [core.md](core.md) | `lamina-core` | Per-module design: repository reads (`repo/`), `git` CLI execution (`git_cli/`), session coordination (`session/`), graph layout (`graph/`), diff, patch, merge, highlighting and more |
| [app.md](app.md) | `lamina-app` | The GPUI UI layer (view structure, virtualized lists, graph rendering, state management, keymap, command and settings UI) |
| [terminal.md](terminal.md) | `lamina-term` / terminal panel | `lamina-term` (a UI-independent terminal core built on `libghostty-vt` and `portable-pty`) and the embedded terminal panel |
