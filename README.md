# Unison

**One archive of skills and system prompts, every AI CLI in sync.**

Unison is a small macOS app (Tauri) that keeps the **skills** and the **system prompt** of your AI command-line tools aligned: Claude Code, Antigravity, OpenCode and Codex. You keep a single archive, flip a switch, and Unison writes — or removes — the right files in each provider's own folders.

English · [Italiano](README.it.md) · [Website](https://gregogalante.github.io/unison/)

## Features

- **Skill archive** — create, edit and delete skills. Enabling a skill deploys it to every connected provider; disabling it removes it everywhere.
- **System prompts** — keep several, activate exactly one. Unison writes it into a managed block of `CLAUDE.md`, `GEMINI.md` and `AGENTS.md` and leaves the rest of those files alone.
- **Sync button** — aligns every provider with the archive and shows what differs before you press it.
- **Per-provider control** — see the skills actually visible to each provider, override the global choice, switch a skill off on one provider, import local skills into the archive or delete them.
- **Import from GitHub** — paste a repository (or a folder inside it), pick the skills, edit them, and check for upstream updates later. Local edits are never overwritten without a backup.
- **Git backup** — optionally save the whole archive to a Git repository; every change is committed and pushed automatically, so you can restore it or share it across Macs.
- **English and Italian**, light, dark or automatic theme.

## Install

Download the latest DMG from the [Releases](https://github.com/gregogalante/unison/releases/latest) page:

| Mac | File |
| --- | --- |
| Apple silicon (M1 and later) | `Unison_<version>_arm64.dmg` |
| Intel | `Unison_<version>_x64.dmg` |

Drag **Unison** to *Applications*.

The app is signed ad hoc (no paid Apple Developer certificate), so macOS Gatekeeper will complain the first time. Either right-click the app and choose **Open**, or run:

```sh
xattr -dr com.apple.quarantine /Applications/Unison.app
```

## Where Unison writes

| Provider | Skills | System prompt |
| --- | --- | --- |
| Claude Code | `~/.claude/skills` | `~/.claude/CLAUDE.md` |
| Antigravity | `~/.gemini/config/skills` | `~/.gemini/GEMINI.md` |
| OpenCode | `~/.agents/skills` | `~/.config/opencode/AGENTS.md` |
| Codex | `~/.agents/skills` | `~/.codex/AGENTS.md` |

A provider is considered present when its configuration folder exists in your home directory. OpenCode and Codex share `~/.agents/skills`; Unison handles the overlap.

## How it works

- Skills deployed by Unison contain a `.unison` marker file. Unison only ever deletes or overwrites folders carrying that marker; a skill of yours with the same name is reported as a **conflict** and left alone until you decide.
- The system prompt lives between `<!-- UNISON:BEGIN … -->` and `<!-- UNISON:END -->` at the top of each prompt file.
- Anything Unison modifies or deletes outside its own archive is copied to `backups/` first.
- "Switch off on this provider" uses each tool's own settings: `skillOverrides` in Claude Code's `settings.json`, a `skill` deny rule in `opencode.json`, a managed `[[skills.config]]` block in Codex's `config.toml`, and plugin flags in Antigravity's `config.json`.

The archive lives in `~/Library/Application Support/Unison/` (`skills/`, `prompts.json`, `state.json`, `settings.json`, `backups/`).

## Git backup

Open **Settings → Git backup**, enter a repository address (SSH or HTTPS, **a private repository is recommended**) and connect. Authentication is whatever your Mac's `git` already uses (SSH key or keychain); Unison never stores credentials and refuses addresses that contain them. If both sides already hold data you choose which one wins; whatever is replaced is backed up first.

## Privacy

Everything stays on your Mac. Unison makes no network requests of its own: the only network traffic is `git` talking to GitHub when you import a skill or enable the Git backup.

## Development

Requirements: macOS, Rust (stable), `cargo install tauri-cli --version "^2" --locked`.

```sh
cd src-tauri
cargo tauri dev            # run the app
cargo test --locked        # end-to-end tests against a temporary home
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
./../scripts/bundle-macos.sh   # build Unison.app and install it to ~/Applications
```

The frontend is a single file, `ui/index.html`, with no build step. See [AGENTS.md](AGENTS.md) for the architecture and [docs/releasing.md](docs/releasing.md) for releases.

## License

[MIT](LICENSE)
