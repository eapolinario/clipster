<p align="center">
  <img src="src-tauri/icons/128x128@2x.png" alt="Clipster logo" width="128"/>
</p>

# Clipster

A fast, **searchable** clipboard history manager for Windows — a better Win+V.

Windows 11's built-in clipboard history (`Win+V`) is great, but it has no search:
once an item scrolls off, you're stuck hunting for it. Clipster keeps a
persistent, **full-text-searchable** history of everything you copy, so you can
find that snippet you grabbed an hour ago in a couple of keystrokes.

Clipster stores both **text** and **images**. Text is fully searchable, and
screenshots can be made searchable too — by the **text inside them** (on-device
OCR) and by their **visual meaning** (a local CLIP model). Both image-search
features are opt-in and run entirely on your machine.

## Features

- 🔎 **Instant search** over your entire text clipboard history
- 🖼️ **Images too** — screenshots and copied images are captured as lossless PNG
- 👁️ **Split-pane preview** — browse clips on the left, see the full text or
  image on the right
- 🖱️ **Double-click to paste** — double-clicking a clip (or selecting it and
  pressing `Enter`) copies it, hands focus back to the app you were using, and
  pastes it there automatically — just like `Win+V`. A single click only selects
  a clip so you can preview it before committing.
- 👁️‍🗨️ **Searchable screenshots (OCR)** — opt-in, on-device text extraction
  (`Windows.Media.Ocr`) so you can find an image by the words inside it
- 🧠 **Semantic image search** — opt-in; a local **CLIP** model (one-time
  ~600 MB download) lets you find screenshots by meaning. Runs fully offline —
  clipboard contents never leave your machine
- 🏷️ **Labels** — tag any clip (text or image) and filter by label, including a
  `label:<name>` search token
- 🔗 **Readable links** — copying a hyperlink lists it by the words you saw
  ("Q3 Planning Notes") instead of a long URL, and makes it searchable by them.
  Pasting still gives you the address
- 🎨 **Formatting is preserved** — rich content (bold, links, tables) pastes back
  the way you copied it, like `Win+V`; plain-text sources stay plain
- 📌 **Pin** frequently used snippets so they never age out
- **Recency / Frequency toggle** at the top of the window. Recency is the default.
  Frequency ranks clips by paste count and time since the last copy or paste, and shows
  the paste count on each list row. Pinned clips stay first in both modes, and
  the selected mode is saved across restarts.
- ⌨️ **Configurable global hotkey** (default `Ctrl+Shift+V`) to summon the window from anywhere
- ✍️ **Opens where you are typing** — the window appears just below the text
  insertion point of the app you were in, like `Win+V`, and flips above it when
  there is no room below. Apps that report no insertion point fall back to the
  mouse pointer. Turn it off in Settings to center it on the screen instead
- ↔️ **Resizable clip list** — drag the splitter (or focus it and use the arrow
  keys) to widen the list for long URLs; the width is remembered
- 🖱️ **System tray** icon; closing the window hides to tray instead of quitting
- 🚀 **Launch at system startup** — optional per-user Windows sign-in launch,
  starting quietly in the tray
- 💾 **Persistent** across restarts (local SQLite database)
- **10,000-item history** by default, plus pinned items. Select **Load more**
  to browse history or search results in batches of 200
- 🧹 **Clear history** with one click (pinned items are kept)
- ✏️ **Edit text before paste** while the original clip stays unchanged; the
  changed value becomes a new history entry
- 🔄 **Check for updates** in Settings — finds the latest GitHub release with
  your own GitHub sign-in, and **Update and restart** installs it in place and
  keeps your history (see [Updating Clipster](#updating-clipster))
- 🪶 Tiny and fast: Rust backend + native WebView2 (no bundled Chromium)

## Search

Search is not case-sensitive. Separate terms with spaces to find clips that
match **every term**, in any order. For copied links, a term can match the URL
or the link's display text. This display text is not a user label (tag).

Use **double quotes** to search for consecutive whole words in the given order.
A phrase must match within the clip text or within the link's display text; it
cannot cross between those fields. Punctuation and whitespace separate words,
so `"http plugin"` also matches `HTTP-plugin`, but not `http for the plugin`
or `xhttp pluginz`.

| Query | Matches |
| --- | --- |
| `http plugin` | Both terms, in any order; they can match different link fields |
| `"plugin docs"` | The consecutive words `plugin docs` |
| `http "plugin docs"` | The term `http` and the phrase `plugin docs` |
| `label:work` | Clips with the user label `work` |
| `label:"work stuff" "plugin docs"` | Clips with that user label and the phrase `plugin docs` |
| `label:work label:links` | Clips with both user labels |

User-label filters match the **full label name**, without case sensitivity.
Free-text search does not search user-label names. Multiple label filters
require all specified labels. An empty search shows recent clips, with pinned
clips first.

Unquoted terms match substrings in clip text and link display text. With OCR
enabled, they match word prefixes in extracted image text. Quoted phrases match
consecutive words in OCR text too. If you omit a closing quote, the rest of the
query is treated as part of the phrase.

Semantic image search can add images by meaning to unquoted searches, even if
they do not contain every term. It does not add results when the query contains
a quoted phrase or a `label:` filter.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Ctrl+Shift+V` | Show/hide Clipster (global, configurable in Settings) |
| `↑` / `↓` / click | Move selection (updates the preview) |
| `Enter` / double-click | Copy selected clip, hide Clipster, and paste it into the app you were using — like `Win+V` |
| `Ctrl+E` | Edit the selected text clip before paste |
| `Ctrl+Enter` | Paste the changed text while the editor is open |
| `Ctrl+D` | Delete selected clip |
| `Ctrl+P` | Pin / unpin selected clip |
| `Esc` | Cancel editing, or hide the window when the editor is closed |

> `Win+V` is reserved by Windows, so Clipster defaults to `Ctrl+Shift+V`. You can
> change it anytime in **Settings** (the ⚙ button) — handy if it clashes with
> another app (some editors bind `Ctrl+Shift+V` to "paste as plain text").

## Tech stack

- **[Tauri v2](https://tauri.app/)** — desktop shell using the OS WebView2
- **Rust** backend: clipboard monitoring, storage, search, hotkey, tray
- **[rusqlite](https://crates.io/crates/rusqlite)** (bundled SQLite) for storage
- **[clipboard-master](https://crates.io/crates/clipboard-master)** for
  event-driven clipboard change notifications (no polling)
- **[arboard](https://crates.io/crates/arboard)** for reading/writing clipboard
  text and images
- **[image](https://crates.io/crates/image)** (PNG) + **[sha2](https://crates.io/crates/sha2)**
  for encoding, thumbnailing, and content-hash dedupe of image clips
- **[`Windows.Media.Ocr`](https://learn.microsoft.com/uwp/api/windows.media.ocr)**
  (via the [windows](https://crates.io/crates/windows) crate) for opt-in,
  on-device OCR of image clips
- **[candle](https://crates.io/crates/candle-core)** (pure-Rust ML) running
  **CLIP** (ViT-B/32) for opt-in semantic image search, with
  [tokenizers](https://crates.io/crates/tokenizers) for the text encoder and
  [ureq](https://crates.io/crates/ureq) for the one-time model download
- Frontend: plain HTML/CSS/JS (no Node.js / bundler required)

## How it works

A background thread subscribes to OS clipboard-change events
(`AddClipboardFormatListener` on Windows). New **text** is de-duplicated and
stored in a local SQLite database; **images** are encoded to lossless PNG, with
the full image written to disk and a small thumbnail kept in the database for
fast list rendering. Clips are de-duplicated by content hash, and re-copying an
existing clip just bumps its recency. The oldest unpinned clips are pruned once
the history passes a soft cap (pinned clips are exempt).

Frequency mode counts pastes made through Clipster, including edited pastes
(counted against the changed value, not the source). Copying or previewing a
clip does not increase its paste count. A count records a paste request after
the clipboard write succeeds, not confirmed delivery into the target app.
Counts start at zero for existing
history because earlier paste counts were not stored. Ranking puts the most recent
copy or paste first, after pinned clips. The other clips use (paste count
+ 1) multiplied by a recency weight. The `+ 1` counts the copy itself, so a
new clip with no pastes still ranks by recency among the rest. The weight depends on the last
copy or paste: 4 within one hour, 2 within one day, 0.5 within one week, and
0.25 after one week. Equal scores use the usual recent order.
This mode also sorts text, OCR, and label matches before the result limit is
applied. Pinned semantic image matches also stay first. Within each pin group,
semantic image matches keep their relevance order after text and OCR matches.
Frequency mode does not pin clips or change history retention.

The frontend calls Rust commands (`search_clips`, `paste_clip`,
`paste_edited_clip`, `get_clip_image`, `toggle_pin`, `delete_clip`,
`clear_unpinned`, the label commands
`add_label` / `remove_label` / `list_labels` / `rename_label` / `delete_label`,
and the opt-in indexing controls `get_settings` / `set_ocr_enabled` /
`ocr_pending_count` / `set_embeddings_enabled` / `embedding_status`, plus the
Windows sign-in controls `get_launch_at_startup` / `set_launch_at_startup`,
the window-placement toggle `set_window_at_cursor`, and the updater commands
`check_for_update` / `install_update`) over
Tauri's IPC and refreshes whenever the backend emits a `clips-changed` event.
**Labels** are stored in separate `labels` / `clip_labels` tables; the search
box understands `label:<name>` tokens (use quotes for names with spaces, e.g.
`label:"work stuff"`) which compose with free-text search.

### Making screenshots searchable (opt-in, on-device)

Two independent toggles in the UI turn image clips into searchable content. Both
are **off by default**, run **entirely on your machine**, and are handled by a
background indexer thread that lazily backfills existing images:

- **OCR** (`Windows.Media.Ocr`): extracts text from each image into a full-text
  index, so a screenshot is findable by the words inside it.
- **Image search** (semantic): downloads a local **CLIP** model once
  (~600 MB, with a progress indicator) and stores a visual embedding per image.
  Searches embed the query with the same model and blend the closest images into
  the results by meaning — even when the matching word never appears in the
  image.

Disabling either toggle hides its results and pauses indexing but **retains**
already-computed data, so re-enabling is instant (no re-download or
re-indexing). Uninstalling offers to delete this data. Updating never deletes it.

Your history lives at:

```
%APPDATA%\clipster\
  clipster.db                       # text + image metadata, thumbnails, OCR text, embeddings
  images\<hash>.png                 # full-resolution image clips
  models\clip-vit-base-patch32\     # the locally cached CLIP model (once Image search is enabled)
```

## Prerequisites

- **Rust** (stable; this repo pins the toolchain via `rust-toolchain.toml`)
- **MSVC build tools** + **Windows SDK** (for compiling bundled SQLite)
- **WebView2 Runtime** (preinstalled on Windows 11)

No Node.js is required — the UI is static and embedded at build time.

## Build & run

The Rust crate lives in `src-tauri/` (standard Tauri layout), and the bundled
SQLite build needs the MSVC toolchain (`cl.exe`/`link.exe`) on `PATH`. The
easiest way on Windows is the **root launcher**, which loads the Visual Studio
environment for your architecture automatically and runs the app:

```powershell
# from the repo root
.\run.ps1                 # debug build + launch
.\run.ps1 --release       # release build + launch
.\run.ps1 -Build          # debug build only (no launch)
.\run.ps1 -Build --release # release build only (no launch)
```

If you are already in a shell with the MSVC environment loaded (e.g. a
"Developer PowerShell for VS"), you can drive cargo from the root via the
aliases in `.cargo/config.toml`:

```powershell
cargo dev                  # run
cargo app-test --lib       # run the storage/search unit tests
cargo app-build --release  # release build
```

Or build the conventional way from inside the crate:

```powershell
cd src-tauri
cargo run            # debug build + launch
cargo test --lib     # run the storage/search unit tests
cargo build --release
```

Fast UI tests use Node.js's built-in test runner, with no package install:

```powershell
node --test ui\tests\frecency.test.cjs
```

The live frecency tests need an interactive desktop, the real clipboard, and
the MSVC environment. They use temporary databases and isolated WebView2 profiles:

```powershell
cargo test --manifest-path src-tauri\Cargo.toml --test ui_smoke frecency -- --ignored --nocapture --test-threads=1
```

The release binary is produced at
`src-tauri\target\release\clipster.exe`, and installers under
`src-tauri\target\release\bundle\`.

> Outside of `.\run.ps1`, you must build from a shell where the MSVC environment
> is loaded (e.g. run `vcvarsall.bat` for your architecture first) so
> `cl.exe`/`link.exe` are on `PATH`.

## Shipping installers (amd64 & arm64)

Clipster ships as native Windows NSIS `.exe` installers, one per CPU
architecture. `bundle.targets` in `tauri.conf.json` is pinned to `nsis`.

### Build a specific architecture locally

Recommended: build from the repo root with `.\run.ps1`, which loads the right
native/cross MSVC environment automatically before invoking Tauri:

```powershell
.\run.ps1 -Target x64
.\run.ps1 -Target arm64
```

On an x64 host, `.\run.ps1 -Target arm64` cross-compiles via
`vcvarsall.bat x64_arm64`. The manual fallback is below if you need to run the
Tauri command yourself.

Each manual build must run inside the MSVC environment for the **matching
target** architecture (`vcvarsall.bat x64`, `vcvarsall.bat arm64`, or a
cross-target variant such as `vcvarsall.bat x64_arm64`) so the bundled SQLite
compiles correctly.

```powershell
cargo install tauri-cli --version "^2"   # one-time
rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc

cd src-tauri
# amd64 — from a shell where vcvarsall.bat x64 was sourced
cargo tauri build --target x86_64-pc-windows-msvc
# arm64 — from a shell where vcvarsall.bat arm64 was sourced, or cross-compiled
# from x64 via vcvarsall.bat x64_arm64
cargo tauri build --target aarch64-pc-windows-msvc
```

Installers land under
`src-tauri\target\<triple>\release\bundle\nsis\`.

### In-place updates

Clipster installs per user (`installMode: currentUser`), so an update needs no
administrator prompt. An installer that finds an existing Clipster install
always updates it in place and keeps the clipboard history. It does not ask
about your data. This is true for a manual install and for an unattended
update:

```powershell
.\clipster_<version>_x64-setup.exe                 # normal installer UI
.\clipster_<version>_x64-setup.exe /UPDATE /P /R   # progress window only, then restart Clipster
.\clipster_<version>_x64-setup.exe /UPDATE /S /R   # no window
```

The installer stops `clipster.exe`, replaces it in the current install folder,
and keeps shortcuts and the sign-in launch setting. It does **not** run the old
uninstaller, so `%APPDATA%\clipster` is not touched. `/R` starts Clipster again
after the update. Only a real uninstall (Settings → Apps) asks to delete the
data, and **No** is the default.

To keep this behavior, `src-tauri\windows\installer.nsi` is a copy of the
Tauri 2.11.4 NSIS template with one change: it skips the "Uninstall before
installing" page. When you upgrade `tauri-cli`, copy the new upstream template
and apply that change again.

### Updating Clipster

Open **Settings** (⚙) and select **Check for updates**. Clipster reads the
latest release of `eapolinario/clipster` on GitHub using your GitHub sign-in:
first the GitHub CLI
(`gh auth token`), then the Git Credential Manager (`git credential fill`).
Neither one ever opens a sign-in window. If neither has a sign-in, run
`gh auth login`. The token goes only to `api.github.com`. Clipster follows the
download redirect itself, without the token, and only to GitHub's storage
hosts.

If a newer version exists, select **Update and restart**. Clipster downloads
the installer for your processor (x64 or arm64) into
`%TEMP%\clipster-update`. It runs the installer only if the size and SHA-256
match the digest that GitHub publishes for that release file. The installers
are not code-signed, so this check is the trust rule. Then Clipster starts the
installer with `/UPDATE /P /R` and quits. The installer replaces Clipster in
place and starts it again. Your history is kept: the "clear on exit" privacy
setting (`set_clear_on_exit`) does not apply to this exit.

**Update and restart** is available only in a copy that the installer put on
the computer (with `uninstall.exe` next to `clipster.exe`). A development build
shows the release page instead.

### Automated releases

`.github/workflows/release.yml` runs both matrix legs on GitHub-hosted
`windows-latest` runners. One x64 image can build *both* installers: the arm64
leg cross-compiles via `run.ps1 -Target arm64` (`vcvarsall x64_arm64`), the
same path documented above for local builds. The workflow uses first-party
`actions/*` steps: it installs Rust with `rustup`, caches cargo state with
`actions/cache`, and downloads the prebuilt `tauri-cli` binary on each run.

`tauri.conf.json` has no `"version"` of its own — it falls back to
`src-tauri/Cargo.toml`, which is the single source of truth for the version
used in installer filenames and the release tag. Use `.\release.ps1` to bump
it, commit, and tag in one step:

```powershell
.\release.ps1 -Version 0.0.2   # bumps Cargo.toml + Cargo.lock, commits, tags v0.0.2
git push origin main
git push origin v0.0.2
```

Pushing the tag runs the workflow, which:

1. Verifies the tag matches `Cargo.toml`'s version (fails fast otherwise).
2. Builds each architecture's installers and uploads them as workflow
   artifacts.
3. Once **both** matrix legs succeed, a final `publish` job downloads those
   artifacts and creates the GitHub Release for the tag with the installers
   attached (via the `gh` CLI).

Run the workflow manually (Actions tab → "release" → Run workflow) for a dry
run that uploads the bundles as artifacts without touching a release.

## Project structure

```
Clipster/
├─ ui/                  # static frontend (HTML/CSS/JS)
│  ├─ index.html
│  ├─ style.css
│  └─ app.js
├─ src-tauri/
│  ├─ src/
│  │  ├─ lib.rs         # app setup: tray, hotkey, window, command wiring, data-dir migration
│  │  ├─ db.rs          # SQLite storage + search (text, OCR, embeddings) (+ unit tests)
│  │  ├─ clipboard.rs   # event-driven clipboard monitor
│  │  ├─ commands.rs    # Tauri IPC commands
│  │  ├─ focus.rs       # remembers the app to paste back into, and pastes
│  │  ├─ caret.rs       # finds that app's text insertion point (Win32 + UI Automation)
│  │  ├─ position.rs    # where the window opens: next to the caret, or centered
│  │  ├─ indexer.rs     # background worker: OCR + embedding backfill, model download
│  │  ├─ ocr.rs         # on-device OCR via Windows.Media.Ocr
│  │  ├─ embed.rs       # local CLIP image/text embedding (candle)
│  │  ├─ model.rs       # one-time CLIP model download (resumable)
│  │  └─ updater.rs     # "Check for updates": GitHub release check, verified download, in-place install
│  ├─ capabilities/     # Tauri permission scopes
│  ├─ windows/hooks.nsh # NSIS uninstall hook (offers to delete user data)
│  ├─ windows/installer.nsi # Tauri NSIS template; updates in place, never uninstalls first
│  └─ tauri.conf.json   # window / bundle configuration
└─ rust-toolchain.toml  # pins the Rust toolchain to stable
```

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

Team roles:

- Committers and reviewers: [Eduardo Apolinario (@eapolinario)](https://github.com/eapolinario)
- Approvers: [Eduardo Apolinario (@eapolinario)](https://github.com/eapolinario)

Privacy policy:

This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.

Clipboard contents (text, images, thumbnails, OCR text, and embeddings) are stored locally in `%APPDATA%\clipster` and never leave the device. Network requests happen only when triggered by the user:

- Enabling **Image search** in Settings downloads the CLIP ViT-B/32 model files once from [Hugging Face](https://huggingface.co/openai/clip-vit-base-patch32) ([Hugging Face Privacy Policy](https://huggingface.co/privacy)).
- Selecting **Check for updates** or **Update and restart** in Settings queries [GitHub](https://github.com/eapolinario/clipster/releases) for release metadata and downloads the installer. Selecting **Send feedback** in the About dialog opens GitHub Issues in the default browser ([GitHub General Privacy Statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement)).

## License

Licensed under the [MIT License](LICENSE).
