import { invoke } from "./vendor/tauri/core.js";
import { listen } from "./vendor/tauri/event.js";
import { getCurrentWindow } from "./vendor/tauri/window.js";
import { openUrl } from "./vendor/tauri/opener.js";

const appWindow = getCurrentWindow();

const searchEl = document.getElementById("search");
const sortToggleEl = document.getElementById("sort-toggle");
const sortErrorEl = document.getElementById("sort-error");
const listEl = document.getElementById("list");
const emptyEl = document.getElementById("empty");
const statusEl = document.getElementById("status");
const loadMoreEl = document.getElementById("load-more");
const historyErrorEl = document.getElementById("history-error");
const clearEl = document.getElementById("clear");
const editClipEl = document.getElementById("edit-clip");
const ocrToggleEl = document.getElementById("ocr-toggle");
const embedToggleEl = document.getElementById("embed-toggle");
const previewMetaEl = document.getElementById("preview-meta");
const previewBodyEl = document.getElementById("preview-body");
const labelBarEl = document.getElementById("label-bar");
const previewLabelsEl = document.getElementById("preview-labels");
const previewChipsEl = document.getElementById("preview-chips");
const labelInputEl = document.getElementById("label-input");
const labelOptionsEl = document.getElementById("label-options");
const aboutEl = document.getElementById("about");
const aboutOverlayEl = document.getElementById("about-overlay");
const aboutCloseEl = document.getElementById("about-close");
const aboutIconEl = document.getElementById("about-icon");
const aboutVersionEl = document.getElementById("about-version");
const aboutQuoteEl = document.getElementById("about-quote");
const aboutFeedbackEl = document.getElementById("about-feedback");
const settingsEl = document.getElementById("settings");
const settingsOverlayEl = document.getElementById("settings-overlay");
const settingsCloseEl = document.getElementById("settings-close");
const hotkeyCaptureEl = document.getElementById("hotkey-capture");
const hotkeyDisplayEl = document.getElementById("hotkey-display");
const hotkeyErrorEl = document.getElementById("hotkey-error");
const hotkeyResetEl = document.getElementById("hotkey-reset");
const hotkeySaveEl = document.getElementById("hotkey-save");
const launchAtStartupEl = document.getElementById("launch-at-startup");
const launchAtStartupErrorEl = document.getElementById(
  "launch-at-startup-error",
);
const openAtCursorEl = document.getElementById("open-at-cursor");
const openAtCursorErrorEl = document.getElementById("open-at-cursor-error");
const updateStatusEl = document.getElementById("update-status");
const updateCheckEl = document.getElementById("update-check");
const updateActionsEl = document.getElementById("update-actions");
const updateNotesEl = document.getElementById("update-notes");
const updateInstallEl = document.getElementById("update-install");
const updateErrorEl = document.getElementById("update-error");
const splitEl = document.querySelector("main.split");
const splitterEl = document.getElementById("splitter");

// Default global toggle hotkey, mirroring `shortcut::DEFAULT_SHORTCUT` in Rust.
// Shortcuts are accelerator strings whose key token is a KeyboardEvent.code.
const DEFAULT_SHORTCUT = "Control+Shift+KeyV";
const MAX_CLIP_LEN = 100000; // Mirrors `db::MAX_CLIP_LEN` in Rust.

let clips = [];
let selected = 0;
let debounce;
let frecencyEnabled = false;
let previewToken = 0; // guards against out-of-order async image loads
let searchToken = 0;
let loadedQuery = null;
let hasMore = false;
let loadingHistory = false;
let historyError = "";
let editing = null; // { clipId, original, text, pasting }

let allLabels = []; // [{id, name, color, count}] from list_labels
const activeLabels = new Set(); // label names currently filtering the list

function fmtTime(ms) {
  const s = Math.floor((Date.now() - ms) / 1000);
  if (s < 5) return "just now";
  if (s < 60) return `${s}s ago`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ago`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h}h ago`;
  const d = Math.floor(h / 24);
  if (d < 7) return `${d}d ago`;
  return new Date(ms).toLocaleDateString();
}

function fmtBytes(n) {
  if (n == null) return "";
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${Math.round(n / 1024)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

// Deterministic color per label name, so a label looks the same everywhere.
function labelColor(name) {
  let h = 0;
  for (let i = 0; i < name.length; i++) h = (h * 31 + name.charCodeAt(i)) >>> 0;
  return `hsl(${h % 360} 45% 45%)`;
}

function hasActive(name) {
  const lower = name.toLowerCase();
  return [...activeLabels].find((n) => n.toLowerCase() === lower);
}

// Build a label chip element. `label` is {id, name, color?, count?}.
function chip(label, { removable = false, active = false, onRemove, onClick } = {}) {
  const el = document.createElement("span");
  el.className = "chip" + (active ? " active" : "");
  el.style.setProperty("--chip", label.color || labelColor(label.name));
  const dot = document.createElement("span");
  dot.className = "chip-dot";
  const name = document.createElement("span");
  name.className = "chip-name";
  name.textContent = label.count != null ? `${label.name} ${label.count}` : label.name;
  el.append(dot, name);
  if (onClick) {
    el.classList.add("clickable");
    el.addEventListener("click", (e) => {
      e.stopPropagation();
      onClick();
    });
  }
  if (removable) {
    const x = document.createElement("button");
    x.className = "chip-x";
    x.textContent = "×";
    x.title = "Remove label";
    x.addEventListener("click", (e) => {
      e.stopPropagation();
      onRemove();
    });
    el.appendChild(x);
  }
  return el;
}

// Combine active label filters and the free-text box into one query string.
function effectiveQuery() {
  const labelTokens = [...activeLabels].map((n) => `label:"${n}"`).join(" ");
  const text = searchEl.value.trim();
  return `${labelTokens} ${text}`.trim();
}

function renderHistoryControls() {
  loadMoreEl.hidden = !hasMore && !historyError;
  loadMoreEl.disabled = loadingHistory;
  loadMoreEl.textContent = loadingHistory
    ? "Loading..."
    : historyError ? "Try again" : "Load more";
  historyErrorEl.hidden = !historyError;
  historyErrorEl.textContent = historyError;
  listEl.setAttribute("aria-busy", String(loadingHistory));
}

async function refresh() {
  const token = ++searchToken;
  const query = effectiveQuery();
  loadedQuery = null;
  hasMore = false;
  historyError = "";
  loadingHistory = true;
  renderHistoryControls();
  try {
    const page = await invoke("search_clips_page", { query, offset: 0 });
    if (token !== searchToken || query !== effectiveQuery()) return;
    clips = page.clips;
    hasMore = page.has_more;
    loadedQuery = query;
  } catch (e) {
    if (token !== searchToken || query !== effectiveQuery()) return;
    console.error("search failed", e);
    clips = [];
    historyError = "Could not load history. Try again.";
  } finally {
    if (token === searchToken) {
      loadingHistory = false;
      renderHistoryControls();
    }
  }
  if (token !== searchToken || query !== effectiveQuery()) return;
  if (selected >= clips.length) selected = Math.max(0, clips.length - 1);
  render();
}

async function loadMore() {
  if (loadingHistory || !hasMore || loadedQuery !== effectiveQuery()) return;
  const token = ++searchToken;
  const query = loadedQuery;
  const offset = clips.length;
  historyError = "";
  loadingHistory = true;
  renderHistoryControls();
  try {
    const page = await invoke("search_clips_page", { query, offset });
    if (token !== searchToken || query !== effectiveQuery()) return;
    clips.push(...page.clips);
    hasMore = page.has_more;
    render(offset);
  } catch (e) {
    if (token !== searchToken || query !== effectiveQuery()) return;
    console.error("load more failed", e);
    historyError = "Could not load more items. Try again.";
  } finally {
    if (token === searchToken) {
      loadingHistory = false;
      renderHistoryControls();
    }
  }
}

loadMoreEl.addEventListener("click", () => {
  if (loadedQuery !== effectiveQuery()) refresh();
  else loadMore();
});

function renderSortToggle() {
  sortToggleEl.textContent = frecencyEnabled ? "Frequency" : "Recency";
  sortToggleEl.setAttribute("aria-pressed", String(frecencyEnabled));
  sortToggleEl.title = frecencyEnabled
    ? "Sort by paste count and time since the last copy or paste. Select for recent clipboard use. Pinned clips stay first."
    : "Sort by recent clipboard use. Select to sort by paste count and time since the last paste. Pinned clips stay first.";
}

sortToggleEl.addEventListener("click", async () => {
  if (sortToggleEl.disabled) return;
  sortToggleEl.disabled = true;
  sortErrorEl.hidden = true;
  selected = 0;
  try {
    await invoke("set_frecency_enabled", { enabled: !frecencyEnabled });
    frecencyEnabled = !frecencyEnabled;
    renderSortToggle();
    await refresh();
  } catch (e) {
    console.error("change sort failed", e);
    sortErrorEl.textContent = "Cannot change the sort order. Try again.";
    sortErrorEl.hidden = false;
  } finally {
    sortToggleEl.disabled = false;
  }
});

async function loadLabels() {
  try {
    allLabels = await invoke("list_labels");
  } catch (e) {
    console.error("list labels failed", e);
    allLabels = [];
  }
  // Drop active filters whose label no longer exists.
  const names = new Set(allLabels.map((l) => l.name.toLowerCase()));
  for (const n of [...activeLabels]) if (!names.has(n.toLowerCase())) activeLabels.delete(n);
  renderLabelBar();
  renderLabelOptions();
}

async function refreshAll() {
  await loadLabels();
  await refresh();
}

function renderLabelBar() {
  labelBarEl.replaceChildren();
  if (allLabels.length === 0) {
    labelBarEl.hidden = true;
    return;
  }
  labelBarEl.hidden = false;

  allLabels.forEach((l) => {
    const active = !!hasActive(l.name);
    labelBarEl.appendChild(
      chip(l, {
        active,
        onClick: () => {
          const existing = hasActive(l.name);
          if (existing) activeLabels.delete(existing);
          else activeLabels.add(l.name);
          selected = 0;
          renderLabelBar();
          refresh();
        },
      })
    );
  });

  if (activeLabels.size) {
    const clearBtn = document.createElement("button");
    clearBtn.className = "label-bar-clear";
    clearBtn.textContent = "clear filters";
    clearBtn.addEventListener("click", () => {
      activeLabels.clear();
      selected = 0;
      renderLabelBar();
      refresh();
    });
    labelBarEl.appendChild(clearBtn);
  }
}

function renderLabelOptions() {
  labelOptionsEl.replaceChildren();
  allLabels.forEach((l) => {
    const opt = document.createElement("option");
    opt.value = l.name;
    labelOptionsEl.appendChild(opt);
  });
}

function render(appendFrom = 0) {
  if (appendFrom === 0) listEl.replaceChildren();

  if (clips.length === 0) {
    emptyEl.hidden = !!historyError;
    const filtering = searchEl.value.trim() || activeLabels.size;
    emptyEl.textContent = filtering
      ? "No clips match the current search/labels."
      : "Nothing here yet — copy some text or an image and it'll show up.";
    statusEl.textContent = "";
    updatePreview();
    return;
  }
  emptyEl.hidden = true;

  clips.slice(appendFrom).forEach((clip, index) => {
    const i = appendFrom + index;
    const isImage = clip.kind === "image";
    const li = document.createElement("li");
    li.className = "clip" + (isImage ? " image" : "") + (frecencyEnabled ? " frequency" : "") + (i === selected ? " selected" : "");

    const pin = document.createElement("button");
    pin.className = "icon pin" + (clip.pinned ? " active" : "");
    pin.title = clip.pinned ? "Unpin" : "Pin";
    pin.setAttribute("aria-label", pin.title);
    pin.setAttribute("aria-pressed", String(clip.pinned));
    const pinIcon = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    pinIcon.setAttribute("viewBox", "0 0 24 24");
    pinIcon.setAttribute("aria-hidden", "true");
    const pinHead = document.createElementNS("http://www.w3.org/2000/svg", "path");
    pinHead.setAttribute("d", "M8 3h8l-1 7 4 4v2H5v-2l4-4z");
    pinHead.setAttribute("fill", clip.pinned ? "currentColor" : "none");
    const pinPoint = document.createElementNS("http://www.w3.org/2000/svg", "path");
    pinPoint.setAttribute("d", "M12 16v6");
    pinIcon.append(pinHead, pinPoint);
    pin.appendChild(pinIcon);
    pin.addEventListener("click", (e) => {
      e.stopPropagation();
      togglePin(clip.id);
    });

    const content = document.createElement("div");
    content.className = "content";
    if (isImage) {
      const img = document.createElement("img");
      img.className = "thumb";
      img.src = clip.thumb; // data:image/png;base64,... (no HTML injection)
      img.alt = "image clip";
      img.loading = "lazy";
      const title = document.createElement("span");
      title.className = "title";
      title.textContent = `${clip.width}×${clip.height}`;
      content.append(img, title);
    } else {
      // A copied link shows the anchor text the user saw; everything else, and
      // any link whose label could not be recovered, shows its plain text.
      const label = clip.display_text ?? clip.content ?? "";
      content.textContent = label.replace(/\s+/g, " ").trim();
      if (clip.display_text) {
        content.classList.add("linked");
        content.title = clip.content ?? "";
      }
    }

    const rowChips = document.createElement("div");
    rowChips.className = "row-chips";
    clip.labels.forEach((l) => {
      rowChips.appendChild(
        chip(l, {
          onClick: () => {
            if (!hasActive(l.name)) activeLabels.add(l.name);
            selected = 0;
            renderLabelBar();
            refresh();
          },
        })
      );
    });

    const actions = document.createElement("div");
    actions.className = "actions";
    const del = document.createElement("button");
    del.className = "icon del";
    del.title = "Delete";
    del.textContent = "✕";
    del.addEventListener("click", (e) => {
      e.stopPropagation();
      remove(clip.id);
    });
    actions.appendChild(del);

    li.append(pin, content, rowChips);
    if (frecencyEnabled) {
      const pasteCount = document.createElement("span");
      pasteCount.className = "paste-count";
      pasteCount.textContent = `${clip.paste_count} time${clip.paste_count === 1 ? "" : "s"}`;
      pasteCount.title = "Paste requests made through Clipster";
      li.appendChild(pasteCount);
    }
    li.appendChild(actions);
    // A single click only selects the clip (updating the highlight and the
    // preview) without committing. Pasting — copy + hide + hand focus back to
    // the previous app + simulate Ctrl+V — is triggered by a double click or
    // by pressing Enter. Arrow keys also browse the preview without committing.
    li.addEventListener("click", () => {
      selectClip(i);
    });
    li.addEventListener("dblclick", (e) => {
      // Ignore double-clicks on interactive controls (pin, delete, label
      // chips) so they don't accidentally trigger a paste.
      if (e.target.closest("button, .chip") || editing) return;
      selected = i;
      pasteSelected();
    });
    listEl.appendChild(li);
  });

  statusEl.textContent = `${clips.length} item${clips.length === 1 ? "" : "s"}${hasMore ? " shown" : ""}`;
  const sel = listEl.children[selected];
  if (sel && appendFrom === 0) sel.scrollIntoView({ block: "nearest" });
  if (appendFrom === 0) updatePreview();
}

async function updatePreview() {
  const token = ++previewToken;
  const clip = clips[selected];
  if (editing && (!clip || clip.id !== editing.clipId || clip.kind !== "text")) {
    editing = null;
  }
  const isEditing = !!editing;

  previewBodyEl.replaceChildren();
  previewBodyEl.classList.toggle("editing", isEditing);
  editClipEl.hidden = !clip || clip.kind !== "text" || isEditing;
  updatePreviewLabels(clip);

  if (!clip) {
    previewMetaEl.textContent = "";
    const ph = document.createElement("div");
    ph.className = "preview-placeholder";
    ph.textContent = "Nothing to preview";
    previewBodyEl.appendChild(ph);
    return;
  }

  const pinned = clip.pinned ? " · pinned" : "";
  const pastes = clip.paste_count > 0
    ? ` · ${clip.paste_count} time${clip.paste_count === 1 ? "" : "s"}`
    : "";
  if (clip.kind === "image") {
    previewMetaEl.textContent = `Image · ${clip.width}×${clip.height} · ${fmtBytes(clip.byte_size)} · ${fmtTime(clip.last_used_at)}${pastes}${pinned}`;
    const img = document.createElement("img");
    img.alt = "image preview";
    previewBodyEl.appendChild(img);
    try {
      const url = await invoke("get_clip_image", { id: clip.id });
      if (token !== previewToken) return; // selection moved while loading
      if (url) img.src = url;
    } catch (e) {
      console.error("preview failed", e);
    }
  } else {
    const text = clip.content ?? "";
    // A copied link carries the words the user saw; show them as a heading and
    // keep the URL as the body, so it stays obvious what a paste will produce.
    const label = clip.display_text ?? null;
    const kind = label ? "Link" : clip.has_html ? "Rich text" : "Text";
    const editState = isEditing ? " · editing" : "";
    previewMetaEl.textContent = `${kind} · ${text.length} char${text.length === 1 ? "" : "s"} · ${fmtTime(clip.last_used_at)}${pastes}${pinned}${editState}`;
    if (isEditing) {
      renderEditor(clip);
    } else if (label) {
      // preview-body is a flex row, so keep the heading and the URL in one child.
      const wrap = document.createElement("div");
      wrap.className = "preview-link";
      const title = document.createElement("div");
      title.className = "preview-link-title";
      title.textContent = label;
      const pre = document.createElement("pre");
      pre.className = "preview-text";
      pre.textContent = text;
      wrap.append(title, pre);
      previewBodyEl.appendChild(wrap);
    } else {
      const pre = document.createElement("pre");
      pre.className = "preview-text";
      pre.textContent = text;
      previewBodyEl.appendChild(pre);
    }
  }
}

function renderEditor(clip) {
  const session = editing;
  if (!session || session.clipId !== clip.id) return;

  const shell = document.createElement("div");
  shell.className = "preview-editor-shell";

  const textarea = document.createElement("textarea");
  textarea.id = "clip-editor";
  textarea.className = "preview-editor";
  textarea.value = session.text;
  textarea.maxLength = MAX_CLIP_LEN;
  textarea.spellcheck = false;
  textarea.disabled = session.pasting;
  textarea.setAttribute("aria-label", "Edited clip text");

  const actions = document.createElement("div");
  actions.className = "preview-editor-actions";

  const hint = document.createElement("span");
  hint.className = "preview-editor-hint";
  hint.textContent = "Ctrl+Enter pastes · Esc cancels";

  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.className = "preview-editor-button";
  cancel.textContent = "Cancel";
  cancel.disabled = session.pasting;

  const paste = document.createElement("button");
  paste.type = "button";
  paste.className = "preview-editor-button primary";
  paste.textContent = session.pasting ? "Pasting…" : "Paste edited";

  const updatePasteState = () => {
    paste.disabled =
      session.pasting ||
      textarea.value === session.original ||
      !textarea.value.trim();
  };

  textarea.addEventListener("input", () => {
    if (editing !== session) return;
    session.text = textarea.value;
    updatePasteState();
  });
  textarea.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "Escape") {
      e.preventDefault();
      cancelEditing();
    } else if (e.key === "Enter" && e.ctrlKey) {
      e.preventDefault();
      pasteEditedClip();
    } else if (
      e.ctrlKey &&
      ["d", "e", "p"].includes(e.key.toLowerCase())
    ) {
      e.preventDefault();
    }
  });
  cancel.addEventListener("click", cancelEditing);
  paste.addEventListener("click", pasteEditedClip);

  actions.append(hint, cancel, paste);
  shell.append(textarea, actions);
  previewBodyEl.appendChild(shell);
  updatePasteState();

  if (!session.pasting) {
    requestAnimationFrame(() => {
      if (editing !== session) return;
      textarea.focus();
      textarea.setSelectionRange(textarea.value.length, textarea.value.length);
    });
  }
}

function startEditing() {
  const clip = clips[selected];
  if (!clip || clip.kind !== "text") return;
  const text = clip.content ?? "";
  editing = {
    clipId: clip.id,
    original: text,
    text,
    pasting: false,
  };
  updatePreview();
}

function cancelEditing() {
  if (!editing || editing.pasting) return;
  editing = null;
  updatePreview();
  searchEl.focus();
}

async function pasteEditedClip() {
  const session = editing;
  if (
    !session ||
    session.pasting ||
    session.text === session.original ||
    !session.text.trim()
  ) {
    return;
  }

  session.pasting = true;
  updatePreview();
  try {
    await invoke("paste_edited_clip", {
      id: session.clipId,
      text: session.text,
    });
    if (editing === session) {
      editing = null;
      updatePreview();
    }
  } catch (e) {
    console.error("edited paste failed", e);
    if (editing === session) {
      session.pasting = false;
      updatePreview();
    }
  }
}

editClipEl.addEventListener("click", startEditing);

function updatePreviewLabels(clip) {
  previewChipsEl.replaceChildren();
  if (!clip || editing?.clipId === clip.id) {
    previewLabelsEl.hidden = true;
    return;
  }
  previewLabelsEl.hidden = false;
  clip.labels.forEach((l) => {
    previewChipsEl.appendChild(
      chip(l, { removable: true, onRemove: () => removeLabel(clip.id, l.id) })
    );
  });
}

function move(delta) {
  if (clips.length === 0) return;
  selected = (selected + delta + clips.length) % clips.length;
  render();
}

// Selects a clip in place — moves the highlight, scrolls it into view, and
// refreshes the preview — without rebuilding the list. Keeping the clicked
// <li> in the DOM lets a following double-click land on the same element and
// fire reliably (a full re-render would swap the node out between clicks).
function selectClip(i) {
  if (editing && clips[i]?.id !== editing.clipId) editing = null;
  if (i === selected) return;
  const prev = listEl.children[selected];
  if (prev) prev.classList.remove("selected");
  selected = i;
  const cur = listEl.children[selected];
  if (cur) {
    cur.classList.add("selected");
    cur.scrollIntoView({ block: "nearest" });
  }
  updatePreview();
}

// Copies the clip to the clipboard and asks the backend to hide Clipster,
// restore focus to the previously active app, and simulate Ctrl+V there.
async function pasteSelected() {
  if (editing) return;
  const clip = clips[selected];
  if (!clip) return;
  try {
    await invoke("paste_clip", { id: clip.id });
  } catch (e) {
    console.error("paste failed", e);
  }
}

async function togglePin(id) {
  try {
    await invoke("toggle_pin", { id });
  } catch (e) {
    console.error("pin failed", e);
  }
}

async function remove(id) {
  try {
    await invoke("delete_clip", { id });
  } catch (e) {
    console.error("delete failed", e);
  }
}

async function addLabel(clipId, name) {
  try {
    await invoke("add_label", { clipId, name });
  } catch (e) {
    console.error("add label failed", e);
  }
}

async function removeLabel(clipId, labelId) {
  try {
    await invoke("remove_label", { clipId, labelId });
  } catch (e) {
    console.error("remove label failed", e);
  }
}

searchEl.addEventListener("input", () => {
  ++searchToken;
  hasMore = false;
  loadingHistory = false;
  historyError = "";
  renderHistoryControls();
  editing = null;
  selected = 0;
  clearTimeout(debounce);
  debounce = setTimeout(refresh, 100);
});

// Typing in the label input shouldn't drive list navigation; add on Enter.
labelInputEl.addEventListener("keydown", (e) => {
  if (e.key === "Escape") return; // let Escape hide the window
  if (e.ctrlKey && e.key.toLowerCase() === "e") return;
  e.stopPropagation();
  if (e.key === "Enter") {
    e.preventDefault();
    const clip = clips[selected];
    const name = labelInputEl.value.trim();
    if (clip && name) addLabel(clip.id, name);
    labelInputEl.value = "";
  }
});

document.addEventListener("keydown", (e) => {
  // While the settings dialog is open it behaves modally. When the hotkey
  // capture is armed, every keystroke is consumed to build the combination
  // (Obsidian-style); otherwise only Escape (which closes it) is handled and
  // all keys are kept away from list navigation below.
  if (settingsOpen()) {
    if (capturingHotkey) {
      e.preventDefault();
      e.stopPropagation();
      if (e.key === "Escape") {
        cancelCapture();
      } else if (isModifierCode(e.code)) {
        renderLiveCombo(e); // only modifiers held so far — show a live preview
      } else {
        finishCapture(buildAccelerator(e));
      }
      return;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      closeSettings();
    }
    return; // let Save/Reset buttons handle their own keys; skip list nav
  }
  // While the About dialog is open it behaves modally: swallow every key
  // except Escape (which closes it) and Tab (which cycles focus between the
  // dialog's own two controls, trapping focus inside).
  if (aboutOpen()) {
    if (e.key === "Escape") {
      e.preventDefault();
      closeAbout();
      return;
    }
    if (e.key === "Tab") {
      e.preventDefault();
      // Only two controls exist (close, feedback), so cycling between them
      // is direction-independent: Tab and Shift+Tab both just swap focus.
      (document.activeElement === aboutCloseEl
        ? aboutFeedbackEl
        : aboutCloseEl
      ).focus();
      return;
    }
    e.preventDefault();
    return;
  }
  if (editing) {
    if (e.key === "Escape") {
      e.preventDefault();
      cancelEditing();
    } else if (
      e.ctrlKey &&
      ["d", "e", "p"].includes(e.key.toLowerCase())
    ) {
      e.preventDefault();
    }
    return;
  }
  if (
    e.ctrlKey &&
    !e.altKey &&
    !e.shiftKey &&
    !e.metaKey &&
    e.key.toLowerCase() === "e"
  ) {
    e.preventDefault();
    startEditing();
    return;
  }
  if (e.target === loadMoreEl && (e.key === "Enter" || e.key === " ")) return;
  switch (e.key) {
    case "ArrowDown":
      e.preventDefault();
      move(1);
      break;
    case "ArrowUp":
      e.preventDefault();
      move(-1);
      break;
    case "Enter":
      e.preventDefault();
      pasteSelected();
      break;
    case "Escape":
      e.preventDefault();
      appWindow.hide();
      break;
    case "d":
    case "D":
      if (e.ctrlKey) {
        e.preventDefault();
        const clip = clips[selected];
        if (clip) remove(clip.id);
      }
      break;
    case "p":
    case "P":
      if (e.ctrlKey) {
        e.preventDefault();
        const clip = clips[selected];
        if (clip) togglePin(clip.id);
      }
      break;
  }
});

// ---- Resizable clip list ---------------------------------------------------
// The width lives in a CSS custom property so a drag only touches one style,
// and is persisted as `list_pane_width` once the drag settles.
//
// The lower bound mirrors MIN_LIST_PANE_WIDTH in Rust; the upper bound is
// whatever the current window can spare while leaving the preview usable, so
// neither pane can collapse and shrinking the window never strands the list.
const LIST_MIN_WIDTH = 220;
const PREVIEW_MIN_WIDTH = 280;
const LIST_KEY_STEP = 16;

let listWidth = 300;
let saveWidthTimer = null;

function maxListWidth() {
  const total = splitEl.clientWidth;
  const splitter = splitterEl.offsetWidth || 7;
  // On a very narrow window the floor wins: the list stays readable and the
  // preview takes what is left.
  return Math.max(LIST_MIN_WIDTH, total - PREVIEW_MIN_WIDTH - splitter);
}

function clampListWidth(width) {
  return Math.round(Math.min(Math.max(width, LIST_MIN_WIDTH), maxListWidth()));
}

function renderListWidth() {
  splitEl.style.setProperty("--list-width", `${listWidth}px`);
  splitterEl.setAttribute("aria-valuenow", String(listWidth));
  splitterEl.setAttribute("aria-valuemin", String(LIST_MIN_WIDTH));
  splitterEl.setAttribute("aria-valuemax", String(maxListWidth()));
  splitterEl.setAttribute("aria-valuetext", `${listWidth} pixels`);
}

function applyListWidth(width) {
  listWidth = clampListWidth(width);
  renderListWidth();
}

// Persist once the user stops moving, not on every pixel.
function saveListWidth() {
  if (saveWidthTimer) clearTimeout(saveWidthTimer);
  saveWidthTimer = setTimeout(async () => {
    saveWidthTimer = null;
    try {
      const kept = await invoke("set_list_pane_width", { width: listWidth });
      // The backend clamps to its own bounds; settle on what it stored.
      if (typeof kept === "number" && kept !== listWidth) applyListWidth(kept);
    } catch (e) {
      console.error("save list width failed", e);
    }
  }, 250);
}

splitterEl.addEventListener("pointerdown", (e) => {
  if (e.button !== 0) return;
  e.preventDefault();
  const startX = e.clientX;
  const startWidth = listWidth;
  splitterEl.setPointerCapture(e.pointerId);
  splitterEl.classList.add("dragging");
  splitEl.classList.add("resizing");

  const onMove = (ev) => applyListWidth(startWidth + (ev.clientX - startX));
  const onUp = (ev) => {
    splitterEl.releasePointerCapture(ev.pointerId);
    splitterEl.removeEventListener("pointermove", onMove);
    splitterEl.removeEventListener("pointerup", onUp);
    splitterEl.removeEventListener("pointercancel", onUp);
    splitterEl.classList.remove("dragging");
    splitEl.classList.remove("resizing");
    saveListWidth();
  };
  splitterEl.addEventListener("pointermove", onMove);
  splitterEl.addEventListener("pointerup", onUp);
  splitterEl.addEventListener("pointercancel", onUp);
});

// Double-click restores the default width, the usual splitter affordance.
splitterEl.addEventListener("dblclick", () => {
  applyListWidth(300);
  saveListWidth();
});

// Keyboard resizing, per the ARIA window-splitter pattern. These keys are
// consumed so they never reach list navigation below.
splitterEl.addEventListener("keydown", (e) => {
  const step = e.shiftKey ? LIST_KEY_STEP * 4 : LIST_KEY_STEP;
  let next = null;
  if (e.key === "ArrowLeft") next = listWidth - step;
  else if (e.key === "ArrowRight") next = listWidth + step;
  else if (e.key === "Home") next = LIST_MIN_WIDTH;
  else if (e.key === "End") next = maxListWidth();
  else if (e.key === "Enter") next = 300; // back to the default
  if (next === null) return;
  e.preventDefault();
  e.stopPropagation();
  applyListWidth(next);
  saveListWidth();
});

// A narrower window must not strand the list at a width that hides the preview.
window.addEventListener("resize", () => applyListWidth(listWidth));

// ---- About dialog ----------------------------------------------------------
// Opens a pre-filled "new issue" page for bug reports and feature requests.
// The webview's CSP blocks external navigation, so this goes through the
// opener plugin (see the `opener:allow-open-url` capability) to launch the
// user's default browser instead of navigating the app window.
const FEEDBACK_URL =
  "https://github.com/eapolinario/clipster/issues/new?template=feedback.yml";

// A quote by a famous computer scientist or mathematician, picked at random
// each time the dialog opens. [text, author] pairs.
const ABOUT_QUOTES = [
  ["Simplicity is prerequisite for reliability.", "Edsger W. Dijkstra"],
  ["Premature optimization is the root of all evil.", "Donald Knuth"],
  [
    "The most damaging phrase in the language is “We've always done it this way.”",
    "Grace Hopper",
  ],
  [
    "Beauty is the first test: there is no permanent place in the world for ugly mathematics.",
    "G. H. Hardy",
  ],
  [
    "Programs must be written for people to read, and only incidentally for machines to execute.",
    "Harold Abelson",
  ],
  ["The best way to predict the future is to invent it.", "Alan Kay"],
  ["The purpose of computing is insight, not numbers.", "Richard W. Hamming"],
  [
    "Testing shows the presence, not the absence, of bugs.",
    "Edsger W. Dijkstra",
  ],
  [
    "We can only see a short distance ahead, but we can see plenty there that needs to be done.",
    "Alan Turing",
  ],
  [
    "The Analytical Engine weaves algebraic patterns just as the Jacquard loom weaves flowers and leaves.",
    "Ada Lovelace",
  ],
  [
    "Beware of bugs in the above code; I have only proved it correct, not tried it.",
    "Donald Knuth",
  ],
  [
    "Adding manpower to a late software project makes it later.",
    "Fred Brooks",
  ],
  [
    "A distributed system is one in which the failure of a computer you didn't even know existed can render your own computer unusable.",
    "Leslie Lamport",
  ],
  [
    "There are two ways of constructing a software design: one way is to make it so simple that there are obviously no deficiencies, and the other way is to make it so complicated that there are no obvious deficiencies.",
    "C. A. R. Hoare",
  ],
  [
    "In mathematics you don't understand things. You just get used to them.",
    "John von Neumann",
  ],
  [
    "Mathematics is the art of giving the same name to different things.",
    "Henri Poincaré",
  ],
];

// Version + icon are fetched from the backend once and cached; the quote is
// re-rolled on every open.
let aboutLoaded = false;

function aboutOpen() {
  return !aboutOverlayEl.hidden;
}

async function openAbout() {
  if (!aboutLoaded) {
    try {
      const info = await invoke("about_info");
      aboutIconEl.src = info.icon;
      aboutVersionEl.textContent = `v${info.version}`;
      aboutLoaded = true;
    } catch (e) {
      console.error("about_info failed", e);
    }
  }
  const [text, author] =
    ABOUT_QUOTES[Math.floor(Math.random() * ABOUT_QUOTES.length)];
  aboutQuoteEl.replaceChildren(document.createTextNode(`“${text}”`));
  const cite = document.createElement("span");
  cite.className = "about-author";
  cite.textContent = `— ${author}`;
  aboutQuoteEl.appendChild(cite);
  aboutOverlayEl.hidden = false;
  aboutCloseEl.focus();
}

function closeAbout() {
  aboutOverlayEl.hidden = true;
  searchEl.focus();
}

aboutEl.addEventListener("click", openAbout);
aboutCloseEl.addEventListener("click", closeAbout);
aboutFeedbackEl.addEventListener("click", () => {
  openUrl(FEEDBACK_URL).catch((e) => console.error("openUrl failed", e));
});
aboutOverlayEl.addEventListener("click", (e) => {
  // Click on the backdrop (but not the card) closes the dialog.
  if (e.target === aboutOverlayEl) closeAbout();
});

// The tray "About Clipster" menu item shows the window and emits this event.
listen("open-about", () => openAbout());

// ---- Settings dialog: configurable global hotkey ---------------------------
// The shortcut is an accelerator string (e.g. "Control+Shift+KeyV") whose key
// token is a KeyboardEvent.code, matching what the Rust `shortcut` module
// parses and registers. `currentAccelerator` is the saved binding; the capture
// box edits `pendingAccelerator` until Save applies it.
let currentAccelerator = DEFAULT_SHORTCUT;
let pendingAccelerator = DEFAULT_SHORTCUT;
let capturingHotkey = false;
let launchAtStartupEnabled = false;
// Mirrors the `window_at_cursor` setting; the Rust default is "on".
let openAtCursorEnabled = true;

function settingsOpen() {
  return !settingsOverlayEl.hidden;
}

// Codes for keys that are *only* modifiers, so capture keeps waiting for a
// "real" key rather than committing on Ctrl/Shift/Alt/Win by themselves.
function isModifierCode(code) {
  return (
    code.startsWith("Control") ||
    code.startsWith("Shift") ||
    code.startsWith("Alt") ||
    code.startsWith("Meta") ||
    code.startsWith("OS")
  );
}

function isModifierName(token) {
  return ["Control", "Alt", "Shift", "Super", "Meta"].includes(token);
}

// Build an accelerator string from a keydown event: modifiers in a stable order
// followed by the physical key (KeyboardEvent.code).
function buildAccelerator(e) {
  const mods = [];
  if (e.ctrlKey) mods.push("Control");
  if (e.altKey) mods.push("Alt");
  if (e.shiftKey) mods.push("Shift");
  if (e.metaKey) mods.push("Super");
  return [...mods, e.code].join("+");
}

// A global hotkey needs a "hard" modifier (Ctrl/Alt/Win); Shift alone or a bare
// key would shadow ordinary typing everywhere. Mirrors the Rust-side guard.
function hasHardModifier(accelerator) {
  const parts = accelerator.split("+");
  return (
    parts.includes("Control") ||
    parts.includes("Alt") ||
    parts.includes("Super") ||
    parts.includes("Meta")
  );
}

function isValidAccelerator(accelerator) {
  const parts = accelerator.split("+");
  const key = parts[parts.length - 1];
  return (
    parts.length >= 2 &&
    !!key &&
    !isModifierName(key) &&
    hasHardModifier(accelerator)
  );
}

// Human-readable rendering, e.g. "Control+Shift+KeyV" -> "Ctrl + Shift + V".
function formatAccelerator(accelerator) {
  return accelerator.split("+").map(tokenLabel).join(" + ");
}

function tokenLabel(token) {
  switch (token) {
    case "Control":
      return "Ctrl";
    case "Alt":
      return "Alt";
    case "Shift":
      return "Shift";
    case "Super":
    case "Meta":
      return "Win";
    default:
      return keyLabel(token);
  }
}

function keyLabel(code) {
  if (code.startsWith("Key")) return code.slice(3);
  if (code.startsWith("Digit")) return code.slice(5);
  if (code.startsWith("Numpad")) return "Num " + code.slice(6);
  const map = {
    ArrowUp: "↑",
    ArrowDown: "↓",
    ArrowLeft: "←",
    ArrowRight: "→",
    Escape: "Esc",
    Enter: "Enter",
    Space: "Space",
    Tab: "Tab",
    Backspace: "Bksp",
    Delete: "Del",
    Insert: "Ins",
    Home: "Home",
    End: "End",
    PageUp: "PgUp",
    PageDown: "PgDn",
    Minus: "-",
    Equal: "=",
    Backslash: "\\",
    Slash: "/",
    Backquote: "`",
    BracketLeft: "[",
    BracketRight: "]",
    Semicolon: ";",
    Quote: "'",
    Comma: ",",
    Period: ".",
  };
  return map[code] || code;
}

function renderHotkey() {
  hotkeyCaptureEl.classList.toggle("is-capturing", capturingHotkey);
  hotkeyDisplayEl.textContent = capturingHotkey
    ? "Press keys…"
    : formatAccelerator(pendingAccelerator);
}

// Live preview while only modifier keys are held mid-capture.
function renderLiveCombo(e) {
  const parts = [];
  if (e.ctrlKey) parts.push("Ctrl");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  if (e.metaKey) parts.push("Win");
  hotkeyDisplayEl.textContent = parts.length
    ? parts.join(" + ") + " + …"
    : "Press keys…";
}

function startCapture() {
  capturingHotkey = true;
  hideHotkeyError();
  renderHotkey();
  hotkeyCaptureEl.focus();
}

function cancelCapture() {
  capturingHotkey = false;
  renderHotkey();
}

function finishCapture(accelerator) {
  capturingHotkey = false;
  pendingAccelerator = accelerator;
  renderHotkey();
  if (isValidAccelerator(accelerator)) {
    hideHotkeyError();
  } else {
    showHotkeyError("Include Ctrl, Alt, or the Windows key.");
  }
  updateSaveState();
}

function updateSaveState() {
  const changed = pendingAccelerator !== currentAccelerator;
  hotkeySaveEl.disabled = !(changed && isValidAccelerator(pendingAccelerator));
}

function showHotkeyError(message) {
  hotkeyErrorEl.textContent = message;
  hotkeyErrorEl.hidden = false;
}

function hideHotkeyError() {
  hotkeyErrorEl.hidden = true;
}

function renderLaunchAtStartup() {
  launchAtStartupEl.checked = launchAtStartupEnabled;
  launchAtStartupEl.setAttribute(
    "aria-checked",
    launchAtStartupEnabled ? "true" : "false",
  );
}

function showLaunchAtStartupError(error, fallback) {
  launchAtStartupErrorEl.textContent =
    typeof error === "string" && error ? error : fallback;
  launchAtStartupErrorEl.hidden = false;
}

function hideLaunchAtStartupError() {
  launchAtStartupErrorEl.hidden = true;
}

async function refreshLaunchAtStartup() {
  launchAtStartupEl.disabled = true;
  hideLaunchAtStartupError();
  try {
    launchAtStartupEnabled = !!(await invoke("get_launch_at_startup"));
  } catch (e) {
    showLaunchAtStartupError(
      e,
      "Couldn't read the Windows startup registration.",
    );
  } finally {
    renderLaunchAtStartup();
    launchAtStartupEl.disabled = false;
  }
}

async function toggleLaunchAtStartup() {
  const previous = launchAtStartupEnabled;
  const requested = launchAtStartupEl.checked;
  launchAtStartupEl.disabled = true;
  hideLaunchAtStartupError();

  try {
    launchAtStartupEnabled = !!(await invoke("set_launch_at_startup", {
      enabled: requested,
    }));
  } catch (e) {
    launchAtStartupEnabled = previous;
    try {
      launchAtStartupEnabled = !!(await invoke("get_launch_at_startup"));
    } catch {
      // Keep the last known state when Windows cannot be queried either.
    }
    showLaunchAtStartupError(
      e,
      `Couldn't ${requested ? "enable" : "disable"} launch at system startup.`,
    );
  } finally {
    renderLaunchAtStartup();
    launchAtStartupEl.disabled = false;
  }
}

function renderOpenAtCursor() {
  openAtCursorEl.checked = openAtCursorEnabled;
  openAtCursorEl.setAttribute(
    "aria-checked",
    openAtCursorEnabled ? "true" : "false",
  );
}

function showOpenAtCursorError(error, fallback) {
  openAtCursorErrorEl.textContent =
    typeof error === "string" && error ? error : fallback;
  openAtCursorErrorEl.hidden = false;
}

function hideOpenAtCursorError() {
  openAtCursorErrorEl.hidden = true;
}

async function refreshOpenAtCursor() {
  hideOpenAtCursorError();
  try {
    const settings = await invoke("get_settings");
    openAtCursorEnabled = !!settings.window_at_cursor;
  } catch (e) {
    showOpenAtCursorError(e, "Couldn't read the window position setting.");
  }
  renderOpenAtCursor();
}

async function toggleOpenAtCursor() {
  const previous = openAtCursorEnabled;
  const requested = openAtCursorEl.checked;
  openAtCursorEl.disabled = true;
  hideOpenAtCursorError();

  try {
    await invoke("set_window_at_cursor", { enabled: requested });
    openAtCursorEnabled = requested;
  } catch (e) {
    openAtCursorEnabled = previous;
    showOpenAtCursorError(e, "Couldn't save the window position setting.");
  } finally {
    renderOpenAtCursor();
    openAtCursorEl.disabled = false;
  }
}

async function openSettings() {
  try {
    currentAccelerator = await invoke("get_shortcut");
  } catch (e) {
    console.error("get_shortcut failed", e);
  }
  pendingAccelerator = currentAccelerator;
  capturingHotkey = false;
  hideHotkeyError();
  renderHotkey();
  updateSaveState();
  await refreshOpenAtCursor();
  await refreshLaunchAtStartup();
  await loadAppVersion();
  renderUpdate();
  settingsOverlayEl.hidden = false;
  hotkeyCaptureEl.focus();
}

function closeSettings() {
  capturingHotkey = false;
  settingsOverlayEl.hidden = true;
  searchEl.focus();
}

function resetHotkey() {
  capturingHotkey = false;
  pendingAccelerator = DEFAULT_SHORTCUT;
  hideHotkeyError();
  renderHotkey();
  updateSaveState();
}

async function saveHotkey() {
  if (!isValidAccelerator(pendingAccelerator)) {
    showHotkeyError("Include Ctrl, Alt, or the Windows key.");
    return;
  }
  try {
    currentAccelerator = await invoke("set_shortcut", {
      accelerator: pendingAccelerator,
    });
    pendingAccelerator = currentAccelerator;
    closeSettings();
  } catch (e) {
    showHotkeyError(typeof e === "string" ? e : "Couldn't set that shortcut.");
  }
}

settingsEl.addEventListener("click", openSettings);
settingsCloseEl.addEventListener("click", closeSettings);
settingsOverlayEl.addEventListener("click", (e) => {
  if (e.target === settingsOverlayEl) closeSettings();
});
hotkeyCaptureEl.addEventListener("click", () => {
  if (capturingHotkey) cancelCapture();
  else startCapture();
});
hotkeyResetEl.addEventListener("click", resetHotkey);
hotkeySaveEl.addEventListener("click", saveHotkey);
launchAtStartupEl.addEventListener("change", toggleLaunchAtStartup);
openAtCursorEl.addEventListener("change", toggleOpenAtCursor);

// ---- Settings: updates -------------------------------------------------------
// "Check for updates" reads the latest GitHub release with the user's own
// GitHub sign-in. "Update and restart" downloads and verifies the installer;
// then Clipster quits, and the installer replaces it and starts it again (see
// src-tauri/src/updater.rs). The last result is kept while Clipster runs.
let appVersion = "";
let updateCheck = null; // last `UpdateCheck` from the backend
let updateBusy = ""; // "", "checking", or "installing"

async function loadAppVersion() {
  if (appVersion) return;
  try {
    appVersion = (await invoke("about_info")).version;
  } catch (e) {
    console.error("about_info failed", e);
  }
}

function setUpdateStatus(text) {
  updateStatusEl.textContent = text;
}

function showUpdateError(error, fallback) {
  updateErrorEl.textContent =
    typeof error === "string" && error ? error : fallback;
  updateErrorEl.hidden = false;
}

function hideUpdateError() {
  updateErrorEl.hidden = true;
}

function renderUpdate() {
  const available = !!updateCheck?.update_available;
  updateCheckEl.disabled = !!updateBusy;
  updateCheckEl.textContent =
    updateBusy === "checking" ? "Checking…" : "Check for updates";
  updateActionsEl.hidden = !available;
  updateInstallEl.hidden = !(available && updateCheck.can_install);
  updateInstallEl.disabled = !!updateBusy;
  if (updateBusy) return; // the check or the install owns the status text
  if (!updateCheck) {
    setUpdateStatus(appVersion ? `You have version ${appVersion}.` : "");
  } else if (!available) {
    setUpdateStatus(
      `Clipster ${updateCheck.current_version} is the latest version.`,
    );
  } else {
    const found =
      `Clipster ${updateCheck.latest_version} is available. ` +
      `You have ${updateCheck.current_version}.`;
    setUpdateStatus(
      updateCheck.install_blocker
        ? `${found} ${updateCheck.install_blocker}`
        : found,
    );
  }
}

async function checkForUpdates() {
  if (updateBusy) return;
  updateBusy = "checking";
  hideUpdateError();
  setUpdateStatus("Asking GitHub for the latest version…");
  renderUpdate();
  try {
    updateCheck = await invoke("check_for_update");
  } catch (e) {
    showUpdateError(e, "Couldn't check for updates.");
  } finally {
    updateBusy = "";
    renderUpdate();
  }
}

async function installUpdate() {
  if (updateBusy || !updateCheck?.can_install) return;
  updateBusy = "installing";
  hideUpdateError();
  setUpdateStatus(`Downloading Clipster ${updateCheck.latest_version}…`);
  renderUpdate();
  try {
    // On success Clipster quits, and the installer starts the new version.
    await invoke("install_update");
  } catch (e) {
    updateBusy = "";
    showUpdateError(e, "Couldn't install the update.");
    renderUpdate();
  }
}

listen("update-progress", ({ payload }) => {
  if (updateBusy !== "installing") return;
  if (payload.phase === "install") {
    setUpdateStatus(
      "Installing the update. Clipster closes and then opens again by itself.",
    );
    return;
  }
  const percent = payload.total
    ? Math.floor((payload.downloaded / payload.total) * 100)
    : 0;
  setUpdateStatus(
    `Downloading Clipster ${updateCheck.latest_version}… ${percent}%`,
  );
});

updateCheckEl.addEventListener("click", checkForUpdates);
updateInstallEl.addEventListener("click", installUpdate);
updateNotesEl.addEventListener("click", () => {
  if (!updateCheck?.release_url) return;
  openUrl(updateCheck.release_url).catch((e) =>
    showUpdateError(e, "Couldn't open the release page."),
  );
});

let ocrEnabled = false;
let ocrPending = 0;

function renderOcrToggle() {
  if (ocrEnabled && ocrPending > 0) {
    ocrToggleEl.textContent = `OCR: indexing ${ocrPending}…`;
  } else {
    ocrToggleEl.textContent = `OCR: ${ocrEnabled ? "on" : "off"}`;
  }
  ocrToggleEl.classList.toggle("active", ocrEnabled);
  ocrToggleEl.classList.toggle("busy", ocrEnabled && ocrPending > 0);
  ocrToggleEl.setAttribute("aria-pressed", ocrEnabled ? "true" : "false");
}

async function refreshOcrPending() {
  try {
    ocrPending = ocrEnabled ? await invoke("ocr_pending_count") : 0;
  } catch (e) {
    console.error("ocr pending count failed", e);
    ocrPending = 0;
  }
  renderOcrToggle();
}

async function loadSettings() {
  try {
    const settings = await invoke("get_settings");
    ocrEnabled = !!settings.ocr_enabled;
    frecencyEnabled = !!settings.frecency_enabled;
    renderSortToggle();
    openAtCursorEnabled = !!settings.window_at_cursor;
    if (typeof settings.list_pane_width === "number") {
      applyListWidth(settings.list_pane_width);
    }
  } catch (e) {
    console.error("load settings failed", e);
  }
  try {
    currentAccelerator = await invoke("get_shortcut");
    pendingAccelerator = currentAccelerator;
  } catch (e) {
    console.error("get_shortcut failed", e);
  }
  renderOcrToggle();
  renderOpenAtCursor();
  refreshOcrPending();
  refreshEmbedStatus();
}

async function toggleOcr() {
  const next = !ocrEnabled;
  try {
    await invoke("set_ocr_enabled", { enabled: next });
    ocrEnabled = next;
  } catch (e) {
    console.error("toggle OCR failed", e);
  }
  renderOcrToggle();
  refreshOcrPending();
}

ocrToggleEl.addEventListener("click", toggleOcr);

// --- Semantic image search (opt-in CLIP embeddings) ----------------------

let embedEnabled = false;
let embedDownloading = false;
let embedPending = 0;
let embedDownloadPct = 0;

function renderEmbedToggle() {
  if (embedEnabled && embedDownloading) {
    embedToggleEl.textContent =
      embedDownloadPct > 0
        ? `Image search: downloading ${embedDownloadPct}%…`
        : "Image search: downloading model…";
  } else if (embedEnabled && embedPending > 0) {
    embedToggleEl.textContent = `Image search: indexing ${embedPending}…`;
  } else {
    embedToggleEl.textContent = `Image search: ${embedEnabled ? "on" : "off"}`;
  }
  embedToggleEl.classList.toggle("active", embedEnabled);
  embedToggleEl.classList.toggle(
    "busy",
    embedEnabled && (embedDownloading || embedPending > 0),
  );
  embedToggleEl.setAttribute("aria-pressed", embedEnabled ? "true" : "false");
}

function pct(downloaded, total) {
  if (!total) return 0;
  return Math.min(100, Math.floor((downloaded / total) * 100));
}

async function refreshEmbedStatus() {
  try {
    const status = await invoke("embedding_status");
    embedEnabled = !!status.enabled;
    embedDownloading = !!status.downloading;
    embedPending = status.pending || 0;
    if (embedDownloading) {
      embedDownloadPct = pct(status.downloaded_bytes, status.total_bytes);
    }
  } catch (e) {
    console.error("embedding status failed", e);
    embedEnabled = false;
    embedDownloading = false;
    embedPending = 0;
  }
  renderEmbedToggle();
}

// The backend streams the one-time model download progress; reflect it live so
// a slow (~600 MB) download never looks frozen.
listen("model-download-progress", ({ payload }) => {
  embedDownloadPct = pct(payload.downloaded, payload.total);
  embedDownloading = payload.downloaded < payload.total;
  renderEmbedToggle();
});

async function toggleEmbed() {
  const next = !embedEnabled;
  if (next) {
    let sizeMb = 600;
    try {
      const status = await invoke("embedding_status");
      if (status.download_mb) sizeMb = status.download_mb;
    } catch (e) {
      console.error("embedding status failed", e);
    }
    const ok = window.confirm(
      `Enable semantic image search?\n\n` +
        `This downloads a CLIP model (~${sizeMb} MB) once and then indexes ` +
        `your screenshots locally so you can find them by meaning. ` +
        `Everything runs on-device; only the model download uses the network.`,
    );
    if (!ok) return;
  }
  try {
    await invoke("set_embeddings_enabled", { enabled: next });
    embedEnabled = next;
  } catch (e) {
    console.error("toggle image search failed", e);
  }
  renderEmbedToggle();
  refreshEmbedStatus();
}

embedToggleEl.addEventListener("click", toggleEmbed);

clearEl.addEventListener("click", async () => {
  try {
    await invoke("clear_unpinned");
  } catch (e) {
    console.error("clear failed", e);
  }
});

// The backend emits this whenever the history changes (new copy, pin, label,
// or a batch of images finishing OCR), so refresh the list and the OCR hint.
listen("clips-changed", () => {
  refreshAll();
  refreshOcrPending();
  refreshEmbedStatus();
});

// Whenever the window is shown/focused, reset to a fresh search. Label
// filters are a separate, deliberate sticky-filter mechanism and are left
// as-is.
appWindow.onFocusChanged(({ payload: focused }) => {
  if (focused) {
    editing = null;
    searchEl.value = "";
    selected = 0;
    searchEl.focus();
    refreshAll();
  }
});

searchEl.focus();
renderListWidth();
loadSettings().then(refreshAll);
