// Shared tab-state seam.
//
// These low-level reads and render primitives sit *below* both tabs.js
// (tab orchestration: open/close/switch, edit lifecycle wiring) and
// editor.js (CodeMirror lifecycle). Both used to reach across to each
// other for them, which made the two modules mutually dependent. Hoisting
// the shared contract here — the active-tab accessor, the pure dirty/
// preview predicates, content mount, status helpers, and zoom — gives both
// a single neutral source, so editor.js no longer reaches into tabs.js for
// them (it keeps only the irreducible chrome calls: syncToolbar /
// renderTabBar / rerender).
//
// This module imports only from state.js (no tabs.js / editor.js / outline.js),
// so it has no module-load side effects of its own and is safe to import
// from either side of the old cycle.

import {
  convertFileSrc,
  tabs, state,
  ZOOM_MIN, ZOOM_MAX,
  supportsHighlights, matchHighlight, currentHighlight,
  contentEl, previewPane, editorPane,
  statusText, statusIndicator,
  zoomLabel, btnZoomIn, btnZoomOut,
} from "./state.ts";

// ── Active tab ─────────────────────────────────────────────────────────────
export function activeTab() {
  return tabs.find(t => t.id === state.activeTabId) ?? null;
}

// ── Pure predicates (no DOM / editor view needed) ────────────────────────────
// A tab is dirty while its buffer differs from the last-saved disk content —
// including after exiting edit mode without saving, so the unsaved edits keep
// their dirty dot, close prompt, and reload/watcher protection in read mode.
export function isDirty(tab) {
  if (!tab) return false;
  return (tab.raw ?? '') !== (tab.savedRaw ?? '');
}

// Suppress fs-changed handling for a short window after save — our own
// write triggers the watcher, which would otherwise round-trip and wipe
// the tab's raw buffer back to disk content. (Lives here, not in the
// lazily-loaded editor.ts, because the folder watcher consults it in
// read mode too.)
//
// Per-path timestamps, not one shared last-save slot: with a single slot,
// saving file B immediately after A made A's own watcher echo look like a
// foreign change (path mismatch) — reloading a clean editing tab A for
// nothing and dropping its CM state/undo history.
const SAVE_SUPPRESS_MS = 1500;
const saveTimestamps = new Map();
export function noteSave(path) {
  if (path) saveTimestamps.set(path, Date.now());
}
export function saveRecentlyFor(path) {
  if (!path) return false;
  const at = saveTimestamps.get(path);
  if (at === undefined) return false;
  if (Date.now() - at >= SAVE_SUPPRESS_MS) {
    saveTimestamps.delete(path);
    return false;
  }
  return true;
}

// layout.css shows one pane at a time at this width; 'split' is editor-only.
export const singlePaneMQ = window.matchMedia('(max-width: 640px)');

// Edit mode draws the document rendered (the default) rather than as source
// beside a preview. One app-wide choice, kept in config.
export function isRenderedEditing() {
  return state.config?.editor_rendered !== false;
}

// Whether the live preview pane is currently visible — drives the outline
// button's edit-mode aria-pressed / tooltip in syncToolbar(). Rendered
// editing has no preview pane.
export function isPreviewVisible() {
  const tab = activeTab();
  if (!tab?.editing || isRenderedEditing()) return false;
  const mode = tab.splitMode || 'split';
  return singlePaneMQ.matches ? mode === 'preview' : mode !== 'editor';
}

// ── Image hydration ───────────────────────────────────────────────────────
// Promote the renderer's image placeholders to live sources for a freshly
// mounted container. Two kinds need work:
//   • Local images arrive as `<img data-oxide-src="/abs/path"
//     data-oxide-v="<mtime>">`; the webview can't load a raw filesystem
//     path, so rewrite it to an asset:// URL. The mtime rides along as a
//     query string (the asset protocol ignores it) so a reload after the
//     image changed on disk isn't served the cached bitmap, while an
//     untouched file maps to the same URL every time.
//   • Remote images (http(s)/protocol-relative) arrive as inert
//     `<img class="md-remote-image" data-oxide-remote-src="https://…">` with
//     NO live `src` — so an untrusted document can't phone home to an
//     arbitrary host on open (an IP-leak / tracking-pixel vector). They're
//     promoted to a real `src` only when the user has enabled remote images.
// `data:` images already carry a real `src` from the renderer and need
// nothing here. Shared by renderContent, the editor preview, and print so the
// gating stays consistent across all three mount paths.
export function hydrateImages(root) {
  if (!root) return;
  for (const img of root.querySelectorAll('img[data-oxide-src]')) {
    const v = img.dataset.oxideV;
    img.src = convertFileSrc(img.dataset.oxideSrc) + (v ? `?v=${v}` : '');
  }
  if (state.config?.load_remote_images) {
    for (const img of root.querySelectorAll('img[data-oxide-remote-src]')) {
      img.src = img.dataset.oxideRemoteSrc;
      img.classList.remove('md-remote-image');
    }
  }
}

// ── Content mount ────────────────────────────────────────────────────────────
export function renderContent(html) {
  // Any existing search highlights point to about-to-be-detached text nodes.
  // Drop them so the registry doesn't hold refs to orphaned ranges.
  if (state.searchRanges.length || (supportsHighlights && currentHighlight.size)) {
    state.searchRanges = [];
    state.searchCurrent = -1;
    if (supportsHighlights) {
      matchHighlight.clear();
      currentHighlight.clear();
    }
  }
  contentEl.innerHTML = html;
  hydrateImages(contentEl);
}

// ── Status indicator ─────────────────────────────────────────────────────────
export function setLoading() {
  statusText.textContent = 'Loading';
  statusIndicator.classList.remove('hidden');
  statusIndicator.classList.add('status-loading');
}

function setReady() {
  statusText.textContent = 'Ready';
  statusIndicator.classList.remove('hidden', 'status-loading');
}

export function clearStatus() {
  if (tabs.length === 0) {
    statusIndicator.classList.add('hidden');
    statusIndicator.classList.remove('status-loading');
  } else {
    setReady();
  }
}

// ── Zoom ─────────────────────────────────────────────────────────────────────
export function applyZoom(zoom) {
  const tab = activeTab();
  const fontSize = `calc(var(--font-size) * ${zoom.toFixed(2)})`;
  contentEl.style.fontSize = fontSize;
  // Mirror the zoom on the live preview *and* the editor pane so Ctrl+/−
  // affect both and the editor's text size matches the preview's. The CM6
  // theme sets `font-size: inherit`, so the pane's size cascades into it.
  if (previewPane) previewPane.style.fontSize = fontSize;
  if (editorPane) editorPane.style.fontSize = fontSize;
  const readingWidth = `${Math.round((state.config?.reading_width ?? 800) * zoom)}px`;
  // The rendered editor keeps the reading column (editor.css reads this);
  // the source editor takes the full width.
  editorPane?.style.setProperty('--reading-width', readingWidth);
  contentEl.style.maxWidth = tab?.editing ? 'none' : readingWidth;
  zoomLabel.textContent = Math.round(zoom * 100) + '%';
  (btnZoomOut as HTMLButtonElement).disabled = zoom <= ZOOM_MIN;
  (btnZoomIn as HTMLButtonElement).disabled  = zoom >= ZOOM_MAX;
}

// ── Status bar: saved / unsaved indicator ────────────────────────────────
// Repainted by syncToolbar() and by the editor's doc-change listener, so it
// tracks every dirty transition the Save button does.
const statusSaved = document.getElementById('status-saved');
const statusSavedText = document.getElementById('status-saved-text');
export function updateSaveStatus() {
  const tab = activeTab();
  statusSaved.classList.toggle('hidden', !tab);
  if (!tab) return;
  const kind = !tab.path ? 'new' : isDirty(tab) ? 'unsaved' : 'saved';
  if (statusSaved.dataset.state === kind) return; // aria-live: only announce transitions
  statusSaved.dataset.state = kind;
  statusSavedText.textContent =
    kind === 'new' ? 'Not saved yet' : kind === 'unsaved' ? 'Unsaved changes' : 'Saved';
}
