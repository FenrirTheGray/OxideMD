import {
  invoke, isPathInside,
  tabs, expandedFolders, state,
  contentScroll,
  pickerBackdrop, pickerLoader,
  sidebarEl, sidebarDivider, sidebarFolderName, sidebarTreeEl,
  sidebarFilterEl, sidebarFilterToggle, sidebarFilterInput, sidebarFilterClearBtn,
  sidebarExpandAllBtn, sidebarCollapseAllBtn,
  hasActiveOverlay,
} from "../core/state.ts";
import { activeTab, loadFile, applyActiveTab } from "./tabs.ts";
import { saveRecentlyFor, isDirty } from "../core/tab-state.ts";
import { closeSearch } from "../features/search.ts";
import { debounce } from "../lib/timing.ts";
import { updateProjectSearchAvailability, closeProjectSearch } from "../features/search-project.ts";

const SVG_TWISTY = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polyline points="9 6 15 12 9 18"/></svg>';
const SVG_FOLDER = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h6a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>';
const SVG_FILE   = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>';

// Whenever the set of interesting paths changes (tab opened/closed or a
// folder picked/closed), push the new set to the Rust-side watcher. The
// backend replaces the previous watcher in one step, so this is safe to
// call on every mutation.
export function syncWatcher() {
  const paths = new Set();
  for (const t of tabs) if (t.path) paths.add(t.path);
  if (state.currentFolder?.root) paths.add(state.currentFolder.root);
  invoke('watch_paths', { paths: [...paths] }).catch(() => {});
}

const pendingFsChanges = new Set();
const scheduleFsFlush = debounce(flushFsChanges, 200);
export function handleFsChange(path) {
  pendingFsChanges.add(path);
  scheduleFsFlush();
}

async function flushFsChanges() {
  const paths = [...pendingFsChanges];
  pendingFsChanges.clear();

  let folderDirty = false;
  const folderRoot = state.currentFolder?.root ?? null;

  for (const p of paths) {
    const tab = tabs.find(t => t.path === p);
    if (tab) {
      // Don't clobber the tab while the user is actively editing it or
      // while it carries unsaved edits (exited edit mode dirty), and don't
      // round-trip our own save through the watcher (the save itself
      // already updated the tab; the inbound fs-changed event is just its
      // echo).
      if (tab.editing || isDirty(tab) || saveRecentlyFor(p)) {
        // still fall through to check folder tree refresh
      } else {
        try {
          const result = await invoke('open_file', { path: p });
          // The round-trip takes time: the user may have entered edit mode,
          // started typing, saved, or closed the tab while the file was
          // being read. Re-check before applying — a stale read must not
          // clobber a live buffer.
          if (tabs.includes(tab) && !tab.editing && !isDirty(tab) && !saveRecentlyFor(p)) {
            tab.html = result.html;
            tab.title = result.title;
            tab.raw = result.raw ?? '';
            tab.savedRaw = tab.raw;
            // Baseline for the save-time overwrite guard: the hash of
            // exactly the bytes this result reflects.
            if (result.sha256) tab.diskHash = result.sha256;
            tab.editorState = undefined; // external change — drop stale CM state
            // Repaint everything derived from the content (outline, counts,
            // search, title), keeping the reader where they were. Skipped if
            // the user entered edit mode during the await: leave their editor be.
            if (tab.id === state.activeTabId && !tab.editing) {
              tab.scrollTop = contentScroll.scrollTop;
              applyActiveTab();
            }
          }
        } catch { /* file vanished; leave tab as-is */ }
      }
    }
    if (folderRoot && isPathInside(p, folderRoot)) folderDirty = true;
  }

  if (folderDirty && folderRoot) {
    try {
      const tree = await invoke('read_folder_tree', { path: folderRoot });
      state.currentFolder = tree;
      renderFolderTree();
    } catch { /* folder gone */ }
  }
}

export async function openFolder() {
  // The in-document search bar is an inline (non-modal) affordance, but it
  // counts as an "active overlay". Dismiss it so a primary file action isn't
  // silently blocked by it — real modals (settings/confirm/error/picker)
  // still gate below.
  closeSearch();
  if (hasActiveOverlay()) return;
  state.filePickerOpen = true;
  pickerBackdrop.classList.remove('hidden');
  let path = null;
  try {
    path = await invoke('pick_folder');
  } catch {}
  if (path) {
    // Dialog has closed; show the loader while Rust scans the folder
    // and while renderFolderTree blocks the main thread.
    pickerLoader.classList.remove('hidden');
    await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
    try {
      const tree = await invoke('read_folder_tree', { path });
      setFolder(tree);
    } catch {}
  }
  pickerLoader.classList.add('hidden');
  pickerBackdrop.classList.add('hidden');
  state.filePickerOpen = false;
}

export function setFolder(tree) {
  state.currentFolder = tree;
  expandedFolders.clear();
  resetFilter();
  sidebarFolderName.textContent = tree.name || tree.root;
  sidebarFolderName.title = tree.root;
  sidebarEl.classList.remove('hidden');
  // A freshly opened folder should reveal its tree, even in narrow
  // (drawer) mode where the sidebar would otherwise be collapsed.
  sidebarEl.classList.remove('collapsed');
  syncCollapseButton();
  renderFolderTree();
  updateProjectSearchAvailability();
  syncWatcher();
}

function resetFilter() {
  state.treeFilter = '';
  if (sidebarFilterInput) (sidebarFilterInput as HTMLInputElement).value = '';
  if (sidebarFilterClearBtn) sidebarFilterClearBtn.classList.add('hidden');
  // Collapse filter mode back to the plain tree (used when opening/closing
  // a folder). Kept here so the toggle state can't drift from the panel.
  filterMode = false;
  if (sidebarFilterEl) sidebarFilterEl.classList.add('hidden');
  if (sidebarFilterToggle) {
    sidebarFilterToggle.classList.remove('active');
    sidebarFilterToggle.setAttribute('aria-pressed', 'false');
  }
}

// ── Filter-by-name mode ───────────────────────────────────────────────
// The name filter is one of the sidebar's two mutually-exclusive search
// modes (the other is the project-wide content search in
// search-project.js). Each lives behind a header toggle; opening one
// closes the other so the tree never shows two search affordances at once.
let filterMode = false;
export function openFilterMode() {
  filterMode = true;
  closeProjectSearch(); // mutual exclusion with content search
  if (sidebarFilterEl) sidebarFilterEl.classList.remove('hidden');
  if (sidebarFilterToggle) {
    sidebarFilterToggle.classList.add('active');
    sidebarFilterToggle.setAttribute('aria-pressed', 'true');
  }
  if (sidebarFilterInput) {
    (sidebarFilterInput as HTMLInputElement).focus();
    (sidebarFilterInput as HTMLInputElement).select();
  }
}
export function closeFilterMode() {
  filterMode = false;
  // Hiding the input while it holds focus would drop focus on <body>.
  if (sidebarFilterEl?.contains(document.activeElement)) sidebarFilterToggle?.focus();
  if (sidebarFilterEl) sidebarFilterEl.classList.add('hidden');
  if (sidebarFilterToggle) {
    sidebarFilterToggle.classList.remove('active');
    sidebarFilterToggle.setAttribute('aria-pressed', 'false');
  }
  clearTreeFilter();
}
export function toggleFilterMode() {
  if (!state.currentFolder) return;
  if (filterMode) closeFilterMode();
  else openFilterMode();
}

export function setTreeFilter(query) {
  const next = (query || '').trim();
  if (next === state.treeFilter) return;
  state.treeFilter = next;
  if (sidebarFilterClearBtn) sidebarFilterClearBtn.classList.toggle('hidden', next === '');
  renderFolderTree();
}

export function clearTreeFilter() {
  if (!state.treeFilter && !(sidebarFilterInput && (sidebarFilterInput as HTMLInputElement).value)) return;
  resetFilter();
  renderFolderTree();
}

// Filter the tree entries by name (case-insensitive substring). Only names
// that actually match survive: a file is kept when its own name matches; a
// folder is kept when its name matches OR it has a kept descendant. A
// matching folder does NOT pull in its non-matching children — it only
// carries through descendants that match in their own right (e.g. filtering
// "styl" surfaces a `style-mod` folder and any `*style*` files, but not the
// unrelated README.md files that happen to live inside it).
function filterEntries(entries, query) {
  const q = query.toLowerCase();
  const walk = (node) => {
    const selfMatch = node.name.toLowerCase().includes(q);
    if (!node.isDir) return selfMatch ? node : null;
    const kept = [];
    for (const child of node.children || []) {
      const r = walk(child);
      if (r) kept.push(r);
    }
    if (selfMatch || kept.length) return { ...node, children: kept };
    return null;
  };
  const out = [];
  for (const n of entries) {
    const r = walk(n);
    if (r) out.push(r);
  }
  return out;
}

function collectDirPaths(entries, out) {
  for (const entry of entries || []) {
    if (!entry.isDir) continue;
    out.add(entry.path);
    collectDirPaths(entry.children, out);
  }
}

export function expandAllFolders() {
  if (!state.currentFolder) return;
  collectDirPaths(state.currentFolder.entries, expandedFolders);
  renderFolderTree();
}

export function collapseAllFolders() {
  if (!state.currentFolder) return;
  expandedFolders.clear();
  renderFolderTree();
}

export function closeFolder() {
  state.currentFolder = null;
  expandedFolders.clear();
  resetFilter();
  closeProjectSearch();
  sidebarTreeEl.innerHTML = '';
  sidebarFolderName.textContent = '';
  sidebarFolderName.title = '';
  sidebarEl.classList.add('hidden');
  updateProjectSearchAvailability();
  syncWatcher();
}

export function renderFolderTree() {
  // A watcher refresh can rebuild the tree mid-keyboard-navigation; put
  // focus back on the same row afterwards.
  const focusedPath = (document.activeElement?.closest('.tree-node') as HTMLElement)?.dataset.path;
  sidebarTreeEl.innerHTML = '';
  if (!state.currentFolder) return;

  const allEntries = state.currentFolder.entries;
  // Expand/collapse-all are no-ops on a flat folder; hiding them gives
  // the folder name its width back in the crowded header.
  const hasDirs = (allEntries || []).some((e) => e.isDir);
  sidebarExpandAllBtn?.classList.toggle('hidden', !hasDirs);
  sidebarCollapseAllBtn?.classList.toggle('hidden', !hasDirs);
  if (!allEntries || allEntries.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'tree-empty';
    empty.textContent = 'No Markdown files in this folder.';
    sidebarTreeEl.appendChild(empty);
    return;
  }

  const filter = state.treeFilter;
  const hasFilter = filter.length > 0;
  const entries = hasFilter ? filterEntries(allEntries, filter) : allEntries;

  if (hasFilter && entries.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'tree-empty';
    empty.textContent = 'No files match the filter.';
    sidebarTreeEl.appendChild(empty);
    return;
  }

  const opts = { forceExpand: hasFilter, highlight: hasFilter ? filter : '' };
  for (const entry of entries) {
    sidebarTreeEl.appendChild(buildTreeNode(entry, opts));
  }
  if (state.currentFolder.truncated && !hasFilter) {
    const hint = document.createElement('div');
    hint.className = 'tree-truncated';
    hint.textContent = 'Folder too large — scan stopped, some files may be missing.';
    sidebarTreeEl.appendChild(hint);
  }
  if (!hasFilter) highlightActiveTreeItem();
  // Roving tabindex: set the active row (or first) as the focus entry point
  const active = sidebarTreeEl.querySelector('.tree-row.active');
  const first = sidebarTreeEl.querySelector('.tree-row');
  const entry = active || first;
  if (entry) (entry as HTMLElement).tabIndex = 0;
  if (focusedPath) {
    const node = sidebarTreeEl.querySelector(`.tree-node[data-path="${CSS.escape(focusedPath)}"]`);
    focusTreeRow(node?.querySelector(':scope > .tree-row') ?? entry);
  }
}

function buildTreeNode(node: any, opts: any = {}, depth = 0) {
  const forceExpand = !!opts.forceExpand;
  const highlight = opts.highlight || '';

  const wrap = document.createElement('div');
  wrap.className = 'tree-node' + (node.isDir ? ' tree-dir' : ' tree-file');
  wrap.dataset.path = node.path;
  const expanded = node.isDir && (forceExpand || expandedFolders.has(node.path));
  if (expanded) wrap.classList.add('expanded');

  const row = document.createElement('div');
  row.className = 'tree-row';
  row.setAttribute('role', 'treeitem');
  row.tabIndex = -1;
  if (node.isDir) {
    row.setAttribute('aria-expanded', expanded ? 'true' : 'false');
  }
  row.title = node.path;
  // Indent the row itself (not .tree-children) so the hover/active
  // background spans the sidebar's full width at every depth.
  row.style.paddingLeft = `${4 + depth * 12}px`;

  const twisty = document.createElement('span');
  twisty.className = 'tree-twisty' + (node.isDir ? '' : ' empty');
  twisty.innerHTML = node.isDir ? SVG_TWISTY : '';
  row.appendChild(twisty);

  const icon = document.createElement('span');
  icon.className = 'tree-icon';
  icon.innerHTML = node.isDir ? SVG_FOLDER : SVG_FILE;
  row.appendChild(icon);

  const label = document.createElement('span');
  label.className = 'tree-label';
  if (highlight) renderHighlightedLabel(label, node.name, highlight);
  else label.textContent = node.name;
  row.appendChild(label);

  wrap.appendChild(row);

  if (node.isDir) {
    const children = document.createElement('div');
    children.className = 'tree-children';
    for (const child of node.children || []) {
      children.appendChild(buildTreeNode(child, opts, depth + 1));
    }
    wrap.appendChild(children);

    row.addEventListener('click', () => {
      const isExpanded = wrap.classList.toggle('expanded');
      if (isExpanded) expandedFolders.add(node.path);
      else expandedFolders.delete(node.path);
      row.setAttribute('aria-expanded', isExpanded ? 'true' : 'false');
    });
  } else {
    row.addEventListener('click', () => {
      // The clicked row is by definition already visible, so don't let the
      // subsequent highlightActiveTreeItem() jump the tree to "reveal" it.
      suppressTreeScroll = true;
      loadFile(node.path);
      // In the wide layout the sidebar only collapses via its own button.
      // As a drawer it covers the document, so a pick slides it away.
      if (document.body.classList.contains('narrow')) collapseSidebarDrawer();
    });
  }

  return wrap;
}

// ── Sidebar collapsed state ─────────────────────────────────────────
// `.collapsed` keeps the folder open (distinct from `.hidden`, which
// means no folder is open) but hides the tree: in the wide layout the
// sidebar shrinks to a rail holding only the collapse button; in narrow
// mode (body.narrow, set by window-size.ts) the sidebar floats over the
// content as a drawer and `.collapsed` slides it away. Callers that only
// want the drawer behavior must check `body.narrow` themselves.
export function collapseSidebarDrawer() {
  sidebarEl.classList.add('collapsed');
  syncCollapseButton();
}
export function toggleSidebarDrawer() {
  sidebarEl.classList.toggle('collapsed');
  syncCollapseButton();
}

// In the wide layout `.collapsed` shrinks the sidebar to a rail holding
// only this button (layout.css); in the drawer layout it slides the
// drawer away. Same class, same button.
const sidebarCollapseBtn = document.getElementById('sidebar-collapse');
export function syncCollapseButton() {
  const collapsed = sidebarEl.classList.contains('collapsed');
  sidebarCollapseBtn.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
  sidebarCollapseBtn.title = collapsed ? 'Expand sidebar' : 'Collapse sidebar';
  sidebarCollapseBtn.setAttribute('aria-label', sidebarCollapseBtn.title);
}
sidebarCollapseBtn.addEventListener('click', toggleSidebarDrawer);

function renderHighlightedLabel(label, text, query) {
  const q = query.toLowerCase();
  const lower = text.toLowerCase();
  let idx = lower.indexOf(q);
  if (idx === -1) { label.textContent = text; return; }
  label.textContent = '';
  let pos = 0;
  while (idx !== -1) {
    if (idx > pos) label.appendChild(document.createTextNode(text.slice(pos, idx)));
    const mark = document.createElement('mark');
    mark.className = 'tree-match';
    mark.textContent = text.slice(idx, idx + q.length);
    label.appendChild(mark);
    pos = idx + q.length;
    idx = lower.indexOf(q, pos);
  }
  if (pos < text.length) label.appendChild(document.createTextNode(text.slice(pos)));
}

function visibleTreeRows() {
  return Array.from(sidebarTreeEl.querySelectorAll('.tree-row')).filter(r => (r as HTMLElement).offsetParent !== null);
}

function focusTreeRow(row) {
  if (!row) return;
  sidebarTreeEl.querySelectorAll('.tree-row[tabindex="0"]').forEach(r => { (r as HTMLElement).tabIndex = -1; });
  row.tabIndex = 0;
  row.focus();
  row.scrollIntoView({ block: 'nearest' });
}

sidebarTreeEl.addEventListener('focusin', (e) => {
  const row = (e.target as HTMLElement).closest('.tree-row') as HTMLElement;
  if (!row) return;
  sidebarTreeEl.querySelectorAll('.tree-row[tabindex="0"]').forEach(r => {
    if (r !== row) (r as HTMLElement).tabIndex = -1;
  });
  row.tabIndex = 0;
});

sidebarTreeEl.addEventListener('keydown', (e) => {
  const row = (e.target as HTMLElement).closest('.tree-row') as HTMLElement;
  if (!row || !sidebarTreeEl.contains(row)) return;

  const rows = visibleTreeRows();
  const idx = rows.indexOf(row);
  if (idx === -1) return;

  const wrap = row.parentElement; // .tree-node
  const isDir = wrap.classList.contains('tree-dir');
  const isExpanded = wrap.classList.contains('expanded');

  if (e.key === 'ArrowDown') {
    e.preventDefault();
    if (idx < rows.length - 1) focusTreeRow(rows[idx + 1]);
  } else if (e.key === 'ArrowUp') {
    e.preventDefault();
    if (idx > 0) focusTreeRow(rows[idx - 1]);
  } else if (e.key === 'Home') {
    e.preventDefault();
    if (rows.length) focusTreeRow(rows[0]);
  } else if (e.key === 'End') {
    e.preventDefault();
    if (rows.length) focusTreeRow(rows[rows.length - 1]);
  } else if (e.key === 'ArrowRight') {
    e.preventDefault();
    if (isDir && !isExpanded) {
      row.click();
    } else if (isDir && isExpanded) {
      const nextRow = rows[idx + 1];
      if (nextRow && wrap.contains(nextRow)) focusTreeRow(nextRow);
    }
  } else if (e.key === 'ArrowLeft') {
    e.preventDefault();
    if (isDir && isExpanded) {
      row.click();
    } else {
      // Move focus to parent folder
      const parentWrap = wrap.parentElement?.closest('.tree-node');
      const parentRow = parentWrap?.querySelector(':scope > .tree-row');
      if (parentRow) focusTreeRow(parentRow);
    }
  } else if (e.key === 'Enter' || e.key === ' ') {
    e.preventDefault();
    row.click();
  }
});

// Set right before a sidebar file-row click triggers loadFile(): the row
// is already on screen, so the highlight pass that follows should not
// scroll the tree to "reveal" it. Consumed (and reset) on the next call.
let suppressTreeScroll = false;

export function highlightActiveTreeItem() {
  if (!state.currentFolder) return;
  const tab = activeTab();
  const activePath = tab?.path || '';
  sidebarTreeEl.querySelectorAll('.tree-row').forEach(r => r.classList.remove('active'));
  if (!activePath) return;
  const node = sidebarTreeEl.querySelector(`.tree-file[data-path="${CSS.escape(activePath)}"]`);
  if (!node) return;
  node.querySelector('.tree-row')?.classList.add('active');
  // Expand ancestor folders so the active item is visible.
  let parent = node.parentElement;
  while (parent && parent !== sidebarTreeEl) {
    if (parent.classList.contains('tree-children')) {
      const folderNode = parent.parentElement;
      if (folderNode?.classList.contains('tree-dir')) {
        folderNode.classList.add('expanded');
        if (folderNode.dataset.path) expandedFolders.add(folderNode.dataset.path);
      }
    }
    parent = parent.parentElement;
  }
  if (suppressTreeScroll) {
    suppressTreeScroll = false;
  } else {
    node.querySelector('.tree-row')?.scrollIntoView({ block: 'nearest' });
  }
}

// ── Sidebar divider ────────────────────────────────────────────────────
// Drag to resize the file tree; width is clamped and persisted to config
// on pointer release. Keyboard users get arrow-key nudging + Home/End.
const SIDEBAR_MIN = 180;
// At most 40% of the window. layout.css applies the same cap to the docked
// width, so a saved width stays in bounds when the window shrinks.
const sidebarMax = () => Math.max(SIDEBAR_MIN, Math.floor(window.innerWidth * 0.4));

function setSidebarWidth(px) {
  const max = sidebarMax();
  const w = Math.max(SIDEBAR_MIN, Math.min(max, Math.round(px)));
  document.body.style.setProperty('--sidebar-width', `${w}px`);
  sidebarDivider.setAttribute('aria-valuemax', String(max));
  sidebarDivider.setAttribute('aria-valuenow', String(w));
  return w;
}

let sidebarDragPointerId = null;
let sidebarContainerLeft = 0;
const saveSidebarConfig = debounce(() => {
  invoke('save_config_cmd', { config: state.config }).catch(() => {});
}, 150);

function persistSidebarWidth(width) {
  if (!state.config) return;
  state.config.sidebar_width = width;
  saveSidebarConfig();
}

sidebarDivider.addEventListener('pointerdown', (e) => {
  e.preventDefault();
  sidebarDragPointerId = e.pointerId;
  const container = document.getElementById('main-container');
  sidebarContainerLeft = container.getBoundingClientRect().left;
  sidebarDivider.classList.add('dragging');
  document.body.classList.add('resizing-sidebar');
  try { sidebarDivider.setPointerCapture(e.pointerId); } catch {}
});

sidebarDivider.addEventListener('pointermove', (e) => {
  if (sidebarDragPointerId !== e.pointerId) return;
  setSidebarWidth(e.clientX - sidebarContainerLeft);
});

function endSidebarDrag(e) {
  if (sidebarDragPointerId !== e.pointerId) return;
  sidebarDragPointerId = null;
  sidebarDivider.classList.remove('dragging');
  document.body.classList.remove('resizing-sidebar');
  try { sidebarDivider.releasePointerCapture(e.pointerId); } catch {}
  persistSidebarWidth(sidebarEl.offsetWidth);
}
sidebarDivider.addEventListener('pointerup', endSidebarDrag);
sidebarDivider.addEventListener('pointercancel', endSidebarDrag);

// Double-click fits the widest name, wider or narrower. scrollWidth never
// reports less than the box, so spare room only shows once the tree is
// squeezed to nothing for the read.
sidebarDivider.addEventListener('dblclick', (e) => {
  e.preventDefault();
  if (!visibleTreeRows().length) return;
  const room = sidebarTreeEl.clientWidth;
  sidebarTreeEl.style.width = '0';
  const need = sidebarTreeEl.scrollWidth;
  sidebarTreeEl.style.width = '';
  if (need === room) return;
  persistSidebarWidth(setSidebarWidth(sidebarEl.offsetWidth + need - room));
});

sidebarDivider.addEventListener('keydown', (e) => {
  // The width on screen: CSS may be showing less than the saved width.
  const cur = sidebarEl.offsetWidth;
  let next = cur;
  if (e.key === 'ArrowLeft')       next = cur - 10;
  else if (e.key === 'ArrowRight') next = cur + 10;
  else if (e.key === 'Home')       next = SIDEBAR_MIN;
  else if (e.key === 'End')        next = sidebarMax();
  else return;
  e.preventDefault();
  const applied = setSidebarWidth(next);
  persistSidebarWidth(applied);
});
