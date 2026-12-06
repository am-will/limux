# Ghostty Fork And Patch Ledger

Ghostty is the only forked dependency in Limux. All Rust crates resolve from
crates.io through `Cargo.toml` and `Cargo.lock`.

## Fork Topology

```text
ghostty-org/ghostty
  -> manaflow-ai/ghostty (main, cmux fork)
    -> bvolpato/ghostty (limux, Limux integration branch)
```

- `.gitmodules` points `ghostty/` at `https://github.com/bvolpato/ghostty.git`
  and tracks `branch = limux`.
- `bvolpato/ghostty:main` stays a clean fast-forward mirror of
  `manaflow-ai/ghostty:main`.
- `bvolpato/ghostty:limux` is the long-lived integration branch for Limux.
  Syncs from `manaflow-ai/ghostty:main` use merge commits rather than rebases
  so submodule pins stay stable and reachable.
- Existing upstream PRs (`manaflow-ai/ghostty#196` and
  `manaflow-ai/ghostty#73`) are kept open for reference without ongoing
  rebasing.

## Upstream `manaflow-ai/ghostty` APIs Used By Limux

Limux tracks `manaflow-ai/ghostty` rather than vanilla `ghostty-org/ghostty`
because `rust/limux-ghostty-sys/src/lib.rs` binds these six cmux C APIs from
`ghostty/include/ghostty.h`:

- `ghostty_config_serialize`
- `ghostty_config_load_string`
- `ghostty_surface_new_with_argv`
- `ghostty_surface_scrollbar` (`ghostty_surface_scrollbar_s`)
- `ghostty_surface_font_resolve_json`
- `ghostty_surface_read_screen_clipboard_text`

## Limux Patch Ledger

Current base from `manaflow-ai/ghostty:main`: `2c1a19d7e4`.
Inspect the exact fork delta at any time with:

```bash
git -C ghostty diff --stat manaflow/main..HEAD
```

| # | Area | Commits on `bvolpato/ghostty:limux` | Files | Purpose | Reference |
|---|---|---|---|---|---|
| 1 | GTK OpenGL embedded host, sync draw, and context guards | `ec9b2a0afe`, `a5bae43074`, `6fd31014f6`, `30497468db`, `600b904c8e` | `include/ghostty.h`, `src/apprt/embedded.zig`, `src/renderer/OpenGL.zig`, `src/renderer/Thread.zig`, `src/renderer/opengl/Frame.zig`, `src/font/face/coretext.zig`, `src/font/face/freetype.zig`, `pkg/macos/foundation/url.zig` | App-thread GTK `GLArea` rendering, `display_realized` lifecycle hook, synchronous draw callback guards, Linux-host vs callback-backed OpenGL context isolation, portable font query path. | [manaflow-ai/ghostty#196](https://github.com/manaflow-ai/ghostty/pull/196) |
| 2 | Host-resolved key input API | `b47aa453e6`, `ddabe542cd`, `ffc01873f7` | `include/ghostty.h`, `src/apprt/embedded.zig`, `src/input/key.zig` | Accept GTK host-resolved logical keys in embedded key events and ignore unknown host key values. | [manaflow-ai/ghostty#196](https://github.com/manaflow-ai/ghostty/pull/196) |
| 3 | FreeType font source paths and synthetic face cleanup | `1a89efa4d7`, `deff82217e` | `src/font/face/freetype.zig` | Preserve file-backed face paths across synthetic copies for Linux font queries and transfer synthetic face cleanup ownership safely. | [manaflow-ai/ghostty#196](https://github.com/manaflow-ai/ghostty/pull/196) |
| 4 | Surface shutdown deadlock fix | `a687fd69e1` | `src/App.zig`, `src/Surface.zig`, `src/apprt/surface.zig`, `src/datastruct/blocking_queue.zig`, `src/termio/stream_handler.zig` | Cancel blocking mailbox waits during surface teardown and deinitialize drained messages to prevent shutdown deadlocks. | [manaflow-ai/ghostty#196](https://github.com/manaflow-ai/ghostty/pull/196) |
| 5 | RenderState unmarked grapheme rebuild hardening | `9fb2c115c6` | `src/renderer/generic.zig`, `src/terminal/render.zig` | Prevent crashes when rebuilding `RenderState` rows containing unmarked grapheme clusters. | [manaflow-ai/ghostty#73](https://github.com/manaflow-ai/ghostty/pull/73) |
| 6 | Fractional scroll remainder and zero-delta render skip | `d46ef4ae86` | `src/Surface.zig` | Preserve fractional scroll remainders for high-resolution scrolling and skip redundant renders when the effective row delta is zero. | Fork-only |
| 7 | Embedded `async-backend` config support | `8d002aacaa` | `src/apprt/embedded.zig` | Honor Ghostty `async-backend` (`auto`, `io_uring`, `epoll`) during embedded app startup (Limux `#317`). | Fork-only (related upstream libxev work: [mitchellh/libxev#258](https://github.com/mitchellh/libxev/pull/258)) |

## Maintenance Workflow

### Adding A Limux Ghostty Fix

1. Commit the signed change directly on `bvolpato/ghostty:limux`.
2. Run formatting and targeted Zig tests in the Ghostty checkout using the
   Zig version pinned in `scripts/build-ghostty.sh` (currently `0.16.0`):

   ```bash
   zig fmt --check <changed-files>
   zig build test -Dapp-runtime=none -fno-sys=gtk4-layer-shell -Dtest-filter="<filter>"
   ```

3. Push `limux` to `bvolpato/ghostty`.
4. Update the `ghostty` submodule pin and the patch ledger table in this file
   in a Limux PR.

### Syncing From `manaflow-ai/ghostty:main`

Use merge commits instead of rebasing `limux`:

```bash
git -C ghostty fetch --multiple bvolpato manaflow
git -C ghostty checkout main
git -C ghostty merge --ff-only manaflow/main
git -C ghostty push bvolpato main

git -C ghostty checkout limux
git -C ghostty merge manaflow/main
```

After resolving any merge conflicts:

1. Remove any patch row from the ledger above whose change landed upstream.
2. Update the base commit SHA recorded above.
3. Verify `ghostty/include/ghostty.h` against `rust/limux-ghostty-sys/src/lib.rs`,
   including C struct layout assertions.
4. If upstream Ghostty changed its Zig requirement, update `scripts/build-ghostty.sh`,
   `scripts/check-ghostty.sh`, packaging scripts, and GitHub workflows.
5. Push `bvolpato/ghostty:limux`, bump the `ghostty` submodule pointer in Limux,
   and validate:

   ```bash
   ./scripts/build-ghostty.sh
   ./scripts/check.sh
   ```
