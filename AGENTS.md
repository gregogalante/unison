# AGENTS.md

Guidance for AI coding agents working on Unison.

## What this is

A macOS-only Tauri 2 app. A Rust backend (`src-tauri/src/engine.rs`) owns all logic; the frontend is one static file (`ui/index.html`, no bundler, no framework) that talks to the backend through a single command: `invoke("api", {path, body})`.

## Layout

- `src-tauri/src/main.rs` — registers the async `api` command (runs `engine::api` in `spawn_blocking`).
- `src-tauri/src/engine.rs` — dispatcher `api(path, body) -> Result<Value, String>`, providers table `PROVIDERS`, archive/state handling, sync planning, provider views, GitHub import, Git backup, settings. Tests at the bottom (they share `UNISON_HOME`, so each takes the `TEST` lock).
- `src-tauri/src/engine/` — `items.rs` (commands, subagents, MCP servers: format translation, plan, sync), `backup.rs` (create, list, restore), `headroom.rs` (optional external plugin).
- `ui/index.html` — all UI, CSS and JS. Source strings are Italian; `i18n` translates to English at runtime (see below).
- `site/` — static landing page (EN at `/`, IT at `/it/`), deployed by `.github/workflows/pages.yml`.
- `.github/workflows/` — `tests.yml`, `release.yml`, `pages.yml`.

## Conventions

- Never touch a provider file Unison does not own: skill folders need the `.unison` marker, prompts live in a `UNISON:BEGIN/END` block. Commands, subagents and MCP entries have no marker: ownership is the fingerprint in `local.json` (`deployed`). Copy to `backups/` before overwriting or deleting anything.
- State-changing API routes return the full state (`full_state`) so the UI can re-render from one object. Mutating routes also trigger the Git autosave in `api()`.
- Slow network routes (`/api/gh/scan`, `/api/gh/check`) run before the global `LOCK`.
- Validate everything that comes from the UI: slugs (`valid_slug`), relative paths (`rel_ok`), GitHub URLs (`parse_gh`), Git remotes (`valid_remote`). Never accept credentials in URLs.
- MCP env/header values live only in `mcp-secrets.json` (0600, git-ignored) and never reach the UI. Machine-specific state goes in `local.json`, not `state.json`.
- Read provider files with `read_opt` before rewriting them: an unreadable file is an error, not an empty one.
- Do not print or log secrets from users' config files.
- Tests must use `UNISON_HOME` / a temporary home; never touch the real home directory.

## i18n

The UI strings in `ui/index.html` are written in Italian and translated at runtime by `tx()` using the `EN` dictionary (exact strings) and `RX` (regular expressions for strings with numbers or names). Backend error messages are Italian too and go through the same dictionary. When you add or change a user-visible string, add the English version to `EN`/`RX`. Commit messages written by Unison into the user's backup repository are English.

## Checks before a PR

```sh
cd src-tauri
cargo fmt --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

The toolchain may be older than Tauri's latest MSRV; `Cargo.lock` is committed, build with `--locked`.
