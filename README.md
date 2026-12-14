<p align="center">
  <img src="src-tauri/icons/128x128@2x.png" alt="Clipster logo" width="128"/>
</p>

<p align="center">
  <a href="https://github.com/eapolinario/clipster/releases/latest"><strong>Download the latest Windows installer</strong></a>
</p>

# Clipster

A searchable clipboard history manager for Windows.

Windows 11's built-in clipboard history (`Win+V`) has no search. Once an item
scrolls off, you have to hunt for it. Clipster keeps a persistent, searchable
history of copied text and images on your machine. Screenshots can also be
searched by the text inside them (on-device OCR) and by visual meaning (a local
CLIP model). Both image-search features are opt-in and run locally.

## Install and update

Download the x64 or arm64 installer from the repository's
[Releases](https://github.com/eapolinario/clipster/releases) page and run it.
Clipster installs per user with no administrator prompt. Launching Clipster
opens the window; closing the window hides it to the system tray. Press
`Ctrl+Shift+V` to show or hide it from any app.

If Windows SmartScreen warns about an unrecognized app, choose **More info**
and **Run anyway** to continue.

### Updating

Open Settings (the `⚙` button) and select **Check for updates**. Clipster reads
the latest release of `eapolinario/clipster` on GitHub using your own GitHub
sign-in: first the GitHub CLI (`gh auth token`), then Git Credential Manager
(`git credential fill`). Neither command opens an interactive sign-in window. If
neither has a token, run `gh auth login`.

The token is sent only to `api.github.com`. Clipster follows the installer
download redirect without the token and only to GitHub's release storage hosts.

If a newer version exists, select **Update and restart**. Clipster downloads the
installer for your CPU architecture (x64 or arm64) into `%TEMP%\clipster-update`,
verifies its size and SHA-256 digest against the digest GitHub publishes for
that asset, starts the installer with `/UPDATE /P /R`, and exits. The installer
replaces Clipster in place and restarts it without touching your history.

**Update and restart** appears only in installed copies (where `uninstall.exe`
sits next to `clipster.exe`). Development builds link to the release page
instead.

### Uninstalling

Uninstall from Windows **Settings > Apps**. Only a real uninstall asks whether
to delete `%APPDATA%\clipster`, and **No** is the default. Updating never runs
the old uninstaller and never deletes your data.

## Features

### Capture and paste

- Records text and images (screenshots and copied images saved as lossless PNG)
  via Windows clipboard change notifications, with no polling.
- De-duplicates clips by content hash; re-copying an existing clip moves it back
  to the top.
- Keeps up to 10,000 unpinned clips by default, plus pinned clips. Browse
  history or search results in batches of 200 with **Load more**.
- Preserves rich formatting (bold, links, tables) when pasting back; plain-text
  sources stay plain.
- Lists copied hyperlinks by their visible anchor text (for example,
  "Q3 Planning Notes") instead of a long URL, and makes that text searchable.
  Pasting still pastes the link address (and keeps the formatted link in
  rich-text apps).
- Single click selects a clip for the split-pane preview; double-click or
  `Enter` copies it, returns focus to the previous app, and pastes it
  automatically.
- Edit any text clip before pasting (`Ctrl+E`) without changing the original;
  the edited text is saved as a new clip.
- Skips clips flagged by password managers and other apps via Windows clipboard
  exclusion formats (`ExcludeClipboardContentFromMonitorProcessing` and
  `CanIncludeInClipboardHistory = 0`).

### Search and organization

- Instant search across text history, link display text, and optional on-device
  image indexes.
- Opt-in on-device OCR (`Windows.Media.Ocr`) to search screenshots by the words
  inside them.
- Opt-in local CLIP model (~600 MB one-time download) to search screenshots by
  visual meaning offline.
- Labels (tags) on text or image clips, filterable from the label bar or with
  `label:<name>` tokens.
- Pin frequent clips so they stay at the top and never age out; clear all
  unpinned history in one click with **Clear unpinned**.
- Recency and Frequency sort toggle at the top of the window, saved across
  restarts. Pinned clips stay first in both modes.

### Window and system integration

- Configurable global hotkey (default `Ctrl+Shift+V`) to summon Clipster from
  any app.
- Opens just below the text insertion point of the active app, flipping above
  when there is no room below, and falling back to the mouse pointer when an app
  reports no insertion point. Turn this off in Settings to center the window
  instead.
- Resizable clip list: drag the splitter, double-click it to reset to the
  default width, or focus it and use the arrow keys (`Shift` for larger steps,
  `Home`/`End`, `Enter` to reset). The width is saved across restarts.
- Runs in the system tray (closing the window hides it), allows only one running
  instance, and supports optional launch at Windows sign-in (starting hidden in
  the tray).
- In-app update check and in-place installer in Settings, plus an About dialog
  (`ⓘ` or the tray menu) with version info and a **Send feedback** link.
- Local SQLite storage encrypted at rest with AES-256-GCM and Windows DPAPI, on
  a Rust backend and native WebView2 (no bundled Chromium).

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Ctrl+Shift+V` | Show or hide Clipster (global, configurable in Settings) |
| `↑` / `↓` or click | Move selection and update the preview |
| `Enter` or double-click | Copy selected clip, hide Clipster, and paste into the previous app |
| `Ctrl+E` | Edit the selected text clip before pasting |
| `Ctrl+Enter` | Paste the edited text while the editor is open |
| `Ctrl+D` | Delete the selected clip |
| `Ctrl+P` | Pin or unpin the selected clip |
| `Esc` | Cancel editing, close an open dialog, or hide the window |

Windows reserves `Win+V`, so Clipster defaults to `Ctrl+Shift+V`. Change it in
Settings (`⚙`) if it clashes with another app (some editors bind `Ctrl+Shift+V`
to paste as plain text). Custom hotkeys must include `Ctrl`, `Alt`, or the
Windows key.

## Search

Search is not case-sensitive. Separate terms with spaces to find clips that
match every term, in any order. For copied links, a term can match the URL or
the link's display text. This display text is not a user label (tag).

Use double quotes to search for consecutive whole words in the given order. A
phrase must match within the clip text or within the link's display text; it
cannot cross between those fields. Punctuation and whitespace separate words, so
`"http plugin"` also matches `HTTP-plugin`, but not `http for the plugin` or
`xhttp pluginz`. If you omit a closing quote, the rest of the query is treated
as part of the phrase.

| Query | Matches |
| --- | --- |
| `http plugin` | Both terms, in any order; they can match different link fields |
| `"plugin docs"` | The consecutive words `plugin docs` |
| `http "plugin docs"` | The term `http` and the phrase `plugin docs` |
| `label:work` | Clips with the user label `work` |
| `label:"work stuff" "plugin docs"` | Clips with that user label and the phrase `plugin docs` |
| `label:work label:links` | Clips with both user labels |

User-label filters match the full label name, without case sensitivity.
Free-text search does not search user-label names. Multiple label filters
require all specified labels. Reopening Clipster clears the search box while
keeping active label filters. An empty search lists clips in the active sort
mode (Recency or Frequency), with pinned clips first.

Unquoted terms match substrings in clip text and link display text. With OCR
enabled, they match word prefixes in extracted image text. Quoted phrases match
consecutive words in OCR text too.

Semantic image search can add up to 8 images by meaning to unquoted searches,
even if they do not contain every term. It does not add results when the query
contains a quoted phrase or a `label:` filter.

## Sorting: Recency and Frequency

The toggle button at the top of the window switches between Recency (the
default) and Frequency. The chosen mode is saved across restarts, and pinned
clips stay first in both modes.

In Frequency mode:

- Each list row shows its paste count.
- Only pastes initiated through Clipster are counted, including edited pastes
  (counted against the new edited clip, not the source clip). Copying or
  previewing does not increase the count.
- A count records a paste request after the clipboard write succeeds, not
  confirmed delivery into the target app. Existing history captured before this
  feature starts at zero.
- After pinned clips, the most recently copied or pasted clip appears first.
- Remaining clips rank by `(paste count + 1) * recency weight`. The `+ 1` counts
  the copy itself, so a new clip with zero pastes still ranks by recency among
  the rest. The weight depends on the time since the last copy or paste: `4`
  within 1 hour, `2` within 1 day, `0.5` within 1 week, and `0.25` after 1 week.
  Equal scores fall back to recent order.
- Text, OCR, and label matches are sorted in Frequency order before the result
  limit is applied. Pinned semantic image matches stay first; within each pin
  group, semantic image matches follow text and OCR matches in semantic
  relevance order.
- Frequency mode does not pin clips or change history retention.

## Searchable screenshots

Two independent toggles in the footer turn image clips into searchable content.
Both are off by default, run locally on your machine, and backfill existing
images on a background worker thread.

### OCR

Uses Windows' built-in `Windows.Media.Ocr` engine to extract text from each
image clip into a local SQLite FTS5 index, making screenshots searchable by the
words inside them.

### Image search (semantic)

After a confirmation prompt, downloads OpenAI CLIP ViT-B/32 weights (~600 MB,
SHA-256 verified, resumable) and tokenizer once from Hugging Face and stores a
visual embedding per image. Searches embed the query with the same local model
and blend the closest images into unquoted results by meaning, even when the
query word never appears in the image. Only the one-time model download uses the
network; clipboard contents never leave your machine.

Disabling either toggle pauses indexing and hides its results while retaining
already-computed data on disk, so re-enabling does not re-download or re-index.

## Privacy and local data

### Encryption at rest

Clip text, link display text, rich HTML markup, thumbnails, and full-resolution
image files are encrypted on disk with AES-256-GCM. On first run, Clipster
generates a random 256-bit key and seals it to the current Windows user account
with Windows DPAPI (`clipster.key`).

This protects history from other Windows user accounts and from offline access
to copied files, backups, or mounted disks without that user's credentials. It
does not protect against other processes running as the same Windows user, since
any such process can call DPAPI to unseal `clipster.key`.

If an existing `clipster.key` cannot be unsealed after retries, Clipster renames
it aside as `clipster.key.unreadable-<timestamp>` instead of overwriting it, so
older clips stay recoverable if that file is restored.

Derived search indexes (extracted OCR text in SQLite FTS5 and CLIP embedding
vectors) are kept outside the encrypted payload so SQL search can query them.

### Clipboard exclusion and capture limits

Clipster skips clipboard changes flagged with
`ExcludeClipboardContentFromMonitorProcessing` or
`CanIncludeInClipboardHistory = 0`, matching `Win+V` so password managers and
sensitive content are not recorded.

Text clips longer than 100,000 characters and PNG images larger than 16 MB are
skipped. Rich HTML markup longer than 200,000 characters is dropped while
keeping the plain text.

### Local files

History and settings live in `%APPDATA%\clipster\` (override with the
`CLIPSTER_DATA_DIR` environment variable for portable runs or testing):

```text
%APPDATA%\clipster\
  clipster.db                       # encrypted clip text, thumbnails, metadata, labels, OCR index, embeddings
  clipster.key                      # DPAPI-sealed AES-256-GCM data key
  images\<hash>.png                 # encrypted full-resolution PNG image clips
  models\clip-vit-base-patch32\     # locally cached CLIP model (once Image search is enabled)
```

## Development

### Prerequisites

- Rust (pinned to `1.97.0` with `rustfmt` and `clippy` in `rust-toolchain.toml`)
- Visual Studio Build Tools with the "Desktop development with C++" workload
  (MSVC `cl.exe`/`link.exe` and Windows SDK, needed to compile bundled SQLite)
- WebView2 Runtime (preinstalled on Windows 11)
- Optional: Node.js, only to run the fast UI unit tests (`ui/tests/frecency.test.cjs`).
  Not needed to build or run Clipster.

### Build and run

The Rust crate lives in `src-tauri/`. From the repo root, `.\run.ps1` loads the
Visual Studio MSVC environment for your architecture automatically:

```powershell
.\run.ps1                  # debug build and launch
.\run.ps1 --release        # release build and launch
.\run.ps1 -Build           # debug build only
.\run.ps1 -Build --release # release build only
```

Inside a shell that already has the MSVC environment loaded (such as Developer
PowerShell for VS), you can use the root cargo aliases in `.cargo/config.toml`:

```powershell
cargo dev                  # debug build and launch
cargo app-test --lib       # run unit and encryption smoke tests
cargo app-build --release  # release build
```

Or run `cargo` directly inside `src-tauri/`. The release binary is written to
`src-tauri\target\release\clipster.exe`.

### Format, lint, and test

Formatting does not need the MSVC environment:

```powershell
.\run.ps1 -Fmt             # format Rust code in place
.\run.ps1 -Fmt --check     # verify formatting (same check as CI)
```

Fast UI tests use Node.js's built-in test runner with no package install:

```powershell
node --test ui\tests\frecency.test.cjs
```

Rust lint and fast unit tests (including on-disk DPAPI/AES restart tests) need
the MSVC environment on `PATH`:

```powershell
cargo clippy --manifest-path src-tauri\Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri\Cargo.toml --lib
```

Live end-to-end UI tests (`src-tauri/tests/ui_smoke.rs`) drive a real WebView2
window and the real OS clipboard against temporary `CLIPSTER_DATA_DIR` stores
and isolated WebView2 profiles. They require an interactive desktop and the MSVC
environment:

```powershell
# All live UI smoke tests (encryption, search reset, frecency, launch/autostart)
cargo test --manifest-path src-tauri\Cargo.toml --test ui_smoke -- --ignored --nocapture --test-threads=1

# Frecency subset only
cargo test --manifest-path src-tauri\Cargo.toml --test ui_smoke frecency -- --ignored --nocapture --test-threads=1
```

Manual history-capacity benchmark (`src-tauri/src/history_benchmark.rs`):

```powershell
cargo test --manifest-path src-tauri\Cargo.toml --release --lib history_benchmark -- --ignored --nocapture --test-threads=1
```

## Releases and installers

Clipster ships as native per-user Windows NSIS `.exe` installers, one per CPU
architecture (`bundle.targets` in `src-tauri/tauri.conf.json` is pinned to
`nsis`).

### Local installer builds (x64 and arm64)

One-time setup:

```powershell
cargo install tauri-cli --version "^2"
rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc
```

Build from the repo root with `.\run.ps1`, which loads the matching native or
cross MSVC environment automatically (on an x64 host, `-Target arm64`
cross-compiles via `vcvarsall.bat x64_arm64`, and `.cargo/config.toml` enables
`+fp16` on `aarch64-pc-windows-msvc` for `candle`'s ARM64 kernels):

```powershell
.\run.ps1 -Target x64
.\run.ps1 -Target arm64
```

Manual fallback from inside `src-tauri/`, in a shell where the matching
`vcvarsall.bat` target environment is loaded:

```powershell
cargo tauri build --target x86_64-pc-windows-msvc
cargo tauri build --target aarch64-pc-windows-msvc
```

Installers are written to `src-tauri\target\<triple>\release\bundle\nsis\`.

### In-place update flags and NSIS template

Running an installer over an existing Clipster installation always updates it in
place and keeps `%APPDATA%\clipster`. Supported command-line flags:

```powershell
.\clipster_<version>_x64-setup.exe                 # normal installer UI
.\clipster_<version>_x64-setup.exe /UPDATE /P /R   # progress window only, then restart Clipster
.\clipster_<version>_x64-setup.exe /UPDATE /S /R   # silent update, then restart Clipster
```

The installer stops `clipster.exe`, replaces it in place, and keeps shortcuts
and the sign-in launch setting without running the old uninstaller. `/R` starts
Clipster again after the update.

Maintainer note: `src-tauri\windows\installer.nsi` is a copy of the Tauri
`tauri-cli` `2.11.4` NSIS template with one change in `PageReinstall` so manual
installs also skip the "Uninstall before installing" step. When upgrading
`tauri-cli` (and `TAURI_CLI_VERSION` in `.github/workflows/release.yml`), copy
the new upstream template and reapply that change.

### Automated releases

`src-tauri/tauri.conf.json` has no `version` field; it falls back to
`src-tauri/Cargo.toml`, which is the single source of truth for the version used
in installer filenames and release tags. Use `.\release.ps1` to bump the
version, commit, and tag:

```powershell
.\release.ps1 -Version 0.6.1   # updates Cargo.toml + Cargo.lock, commits, tags v0.6.1
git push origin main
git push origin v0.6.1
```

Pushing a `v*` tag triggers `.github/workflows/release.yml` on GitHub-hosted
`windows-latest` runners. The workflow uses first-party `actions/*` steps: it
installs Rust with `rustup`, restores the shared Cargo download cache populated
by CI, downloads the pinned prebuilt `tauri-cli` (`2.11.4`) binary with SHA-256
verification, and runs `.\run.ps1 -Target` for both `x64` and `arm64`:

1. Verifies the pushed tag matches `src-tauri/Cargo.toml`.
2. Builds both installers and uploads them as workflow artifacts.
3. After both matrix legs succeed, the `publish` job creates the GitHub Release
   with both installers attached (via `gh`).

Run the `release` workflow manually (`workflow_dispatch`) for a dry run that
uploads the installers as artifacts without creating a release.

On pushes to `main` and pull requests, `.github/workflows/ci.yml` checks
formatting, runs the UI tests, runs Clippy with `-D warnings`, and runs
`cargo test --lib`. `.github/workflows/codeql.yml` runs CodeQL analysis for
Actions, JavaScript, and Rust.

## Architecture

### Tech stack

- [Tauri v2](https://tauri.app/) desktop shell using OS WebView2, with plugins
  for global shortcuts, autostart, single-instance guard, and opening external
  links
- Rust backend for clipboard monitoring, encryption, storage, search, indexing,
  window placement, hotkey, tray, and in-app updates
- [rusqlite](https://crates.io/crates/rusqlite) (bundled SQLite + FTS5) for
  storage and OCR text indexing
- [aes-gcm](https://crates.io/crates/aes-gcm) and Windows DPAPI (via
  [windows](https://crates.io/crates/windows)) for at-rest encryption
- [clipboard-master](https://crates.io/crates/clipboard-master) for
  event-driven clipboard change notifications and
  [arboard](https://crates.io/crates/arboard) for reading and writing text,
  HTML, and images
- [image](https://crates.io/crates/image) (PNG) and
  [sha2](https://crates.io/crates/sha2) for PNG encoding, thumbnailing,
  content-hash deduplication, and download verification
- [`Windows.Media.Ocr`](https://learn.microsoft.com/uwp/api/windows.media.ocr)
  (via `windows`) for opt-in on-device OCR
- [candle](https://crates.io/crates/candle-core) (pure-Rust ML) running CLIP
  ViT-B/32, with [tokenizers](https://crates.io/crates/tokenizers) for the text
  encoder and [ureq](https://crates.io/crates/ureq) for model downloads and
  GitHub release checks
- Static HTML/CSS/ES module frontend in `ui/` with vendored `@tauri-apps/api`
  modules (`withGlobalTauri: false` and a strict CSP; no Node.js or bundler at
  build time)

### How it works

A background thread subscribes to OS clipboard-change events
(`AddClipboardFormatListener` on Windows). New text clips (with optional rich
HTML and hyperlink display text) are encrypted and stored in SQLite; images are
encoded to lossless PNG, encrypted to disk under `images\<hash>.png`, and paired
with an encrypted thumbnail in the database. Content hashes deduplicate clips
and bump recency on re-copy, and the oldest unpinned clips are pruned once
history passes the retention cap.

The frontend invokes Tauri IPC commands defined in `src-tauri/src/commands.rs`
(registered in `src-tauri/src/lib.rs`) and refreshes on backend events
(`clips-changed`, `model-download-progress`, `update-progress`, `open-about`).
Labels are stored in `labels` and `clip_labels` tables. A background worker
(`indexer.rs`) drains pending OCR and CLIP embedding work off the database lock,
and a dedicated UI Automation worker (`caret.rs`) queries the active app's text
insertion point within a short time budget so opening the window never stalls.

### Project structure

```text
clipster/
├─ ui/                        # static frontend (HTML/CSS/ES modules)
│  ├─ index.html
│  ├─ style.css
│  ├─ app.js
│  ├─ vendor/tauri/           # vendored @tauri-apps/api and plugin-opener ESM files
│  └─ tests/frecency.test.cjs # Node.js UI tests for search and sort races
├─ src-tauri/
│  ├─ src/
│  │  ├─ main.rs              # binary entry point
│  │  ├─ lib.rs               # app setup: tray, hotkey, single-instance, data dir, IPC wiring
│  │  ├─ commands.rs          # Tauri IPC commands
│  │  ├─ db.rs                # SQLite schema, storage, search, frecency ranking, retention
│  │  ├─ crypto.rs            # AES-256-GCM at-rest encryption and Windows DPAPI key sealing
│  │  ├─ clipboard.rs         # event-driven clipboard monitor and exclusion format checks
│  │  ├─ richtext.rs          # hyperlink anchor-text extraction from CF_HTML
│  │  ├─ focus.rs             # tracks previous foreground window and simulates Ctrl+V paste
│  │  ├─ caret.rs             # active-app caret lookup (Win32 + UI Automation worker)
│  │  ├─ position.rs          # places window near caret/pointer or centered across DPIs
│  │  ├─ shortcut.rs          # global hotkey validation and registration swap
│  │  ├─ startup.rs           # Windows per-user sign-in autostart registration
│  │  ├─ indexer.rs           # background worker for OCR, CLIP embeddings, and model download
│  │  ├─ ocr.rs               # on-device OCR via Windows.Media.Ocr
│  │  ├─ embed.rs             # local CLIP image/text embeddings via candle
│  │  ├─ model.rs             # resumable, SHA-256-verified CLIP model download
│  │  ├─ updater.rs           # GitHub release check, verified download, in-place update
│  │  ├─ smoke.rs             # on-disk DPAPI/AES encryption restart smoke tests
│  │  └─ history_benchmark.rs # manual history-capacity benchmark (#[ignore])
│  ├─ tests/ui_smoke.rs       # live WebView2 end-to-end tests (#[ignore])
│  ├─ capabilities/           # Tauri permission scopes
│  ├─ windows/hooks.nsh       # NSIS post-uninstall prompt for %APPDATA%\clipster
│  ├─ windows/installer.nsi   # customized Tauri NSIS template for in-place updates
│  └─ tauri.conf.json         # window, CSP, and NSIS bundle config
├─ .github/workflows/         # CI, release, and CodeQL workflows
├─ .cargo/config.toml         # root cargo aliases and ARM64 +fp16 rustflags
├─ run.ps1                    # MSVC env loader for build, run, fmt, and installer builds
├─ release.ps1                # version bump, commit, and annotated tag helper
└─ rust-toolchain.toml        # pins Rust 1.97.0 + rustfmt and clippy
```

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

Team roles:

- Committers and reviewers: [Eduardo Apolinario (@eapolinario)](https://github.com/eapolinario)
- Approvers: [Eduardo Apolinario (@eapolinario)](https://github.com/eapolinario)

Privacy policy:

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

Clipboard contents (text, images, thumbnails, OCR text, and embeddings) are stored locally in `%APPDATA%\clipster` and never leave the device. Network requests happen only when triggered by the user:

- Enabling **Image search** in the footer downloads the CLIP ViT-B/32 model files once from [Hugging Face](https://huggingface.co/openai/clip-vit-base-patch32) ([Hugging Face Privacy Policy](https://huggingface.co/privacy)).
- Selecting **Check for updates** or **Update and restart** in Settings queries [GitHub](https://github.com/eapolinario/clipster/releases) for release metadata and downloads the installer. Selecting **Send feedback** in the About dialog opens GitHub Issues in the default browser ([GitHub General Privacy Statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement)).

## License

Licensed under the [MIT License](LICENSE).
