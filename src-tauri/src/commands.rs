use crate::config::{
    Config, MD_EXTS_DEFAULT, add_recent_file, drafts_dir, fonts_dir, load_config, save_config,
    themes_dir,
};
use crate::markdown;
use base64::Engine;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::UpdaterExt;

/// Builds the `OpenResult` the frontend opens in a tab from a freshly
/// `canonicalize`d path and the file's text. Centralizes the steps every
/// file-producing command shares: strip the Windows `\\?\` verbatim
/// prefix, render the markdown against the file's own directory (so
/// relative images resolve), and derive the tab title. `raw` is both the
/// source rendered and the buffer handed back, with CRLF line breaks turned
/// into LF (see `to_lf`).
fn build_open_result(canonical: PathBuf, raw: String, sha256: String) -> OpenResult {
    let canonical = strip_windows_verbatim(canonical);
    let raw = to_lf(raw);
    let html = markdown::render(&raw, canonical.parent());
    let title = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("OxideMD")
        .to_string();
    OpenResult {
        html,
        title,
        path: canonical.to_string_lossy().into_owned(),
        raw,
        sha256,
    }
}

#[tauri::command]
pub async fn open_file(path: String) -> Result<OpenResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let raw = PathBuf::from(&path);
        // Read the bytes once and hash exactly what was read: the returned
        // `sha256` is the disk state this result reflects, so the frontend
        // never needs a second (racy) hash read to establish its baseline.
        let bytes = fs::read(&raw).map_err(|e| e.to_string())?;
        let sha = sha256_hex(&bytes);
        let content = String::from_utf8(bytes).map_err(|e| e.to_string())?;
        // Canonicalize so callers always receive the same path string for
        // the same file, regardless of how it was first referenced (tree
        // entry, link, drop, CLI). This is the dedup key for tabs.
        let canonical = fs::canonicalize(&raw).unwrap_or(raw);
        Ok(build_open_result(canonical, content, sha))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Re-renders `content` as HTML without touching disk. Used by the live
/// preview pane while the user types; `path` is only consulted to resolve
/// relative image references via its parent directory.
#[tauri::command]
pub async fn render_preview(content: String, path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        let base_dir = if path.is_empty() { None } else { p.parent() };
        Ok(markdown::render(&content, base_dir))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Writes `content` to `path` atomically: stream it into a temp file in the
/// *same* directory, `fsync`, then `rename` over the target. Same-dir keeps
/// the rename on one filesystem so it's a genuine atomic replace — a crash
/// mid-write can never leave a half-written (torn) file on disk, which for a
/// note editor is the user's source of truth. On Unix the target's existing
/// permission bits are copied onto the temp before persisting so an atomic
/// replace doesn't silently reset the file's mode.
fn atomic_write(path: &std::path::Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    // If the target is a symlink, write to what it points at: a rename over
    // a link path replaces the link itself — the old target keeps the old
    // content and the user's symlink setup is destroyed.
    let target = resolve_symlink_target(path);
    let dir = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    tmp.write_all(content.as_bytes())
        .map_err(|e| e.to_string())?;
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    if let Ok(meta) = fs::metadata(&target) {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(meta.permissions().mode()));
    }
    tmp.persist(&target).map_err(|e| e.to_string())?;
    // Durability: fsync the file but not the directory entry, and the rename
    // can still be lost on power failure, leaving the old content behind
    // despite a reported success. Best-effort — some platforms/FSes don't
    // support opening a directory for sync, and that must not fail a save.
    #[cfg(unix)]
    if let Ok(dir_file) = fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

/// `path` itself when it is not a symlink, else the file it resolves to
/// (falling back to `path` when resolution fails, e.g. a dangling link).
fn resolve_symlink_target(path: &std::path::Path) -> std::path::PathBuf {
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_symlink() => fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

/// SHA-256 of `bytes`, hex-encoded — the same representation `file_sha256`
/// returns, so the two are comparable.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// The frontend holds every buffer with LF line breaks, because CodeMirror
/// normalizes them; the file on disk keeps its own style. Without this, a
/// CRLF buffer never equals the editor's text, and saving rewrites every line.
fn to_lf(text: String) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

/// Whether every line break in `bytes` is CRLF. A mixed file is saved as LF.
fn is_crlf(bytes: &[u8]) -> bool {
    let lf = bytes.iter().filter(|&&b| b == b'\n').count();
    lf > 0 && bytes.windows(2).filter(|w| w == b"\r\n").count() == lf
}

/// `atomic_write` an LF `content`, as CRLF when the file it replaces is CRLF.
/// Returns the exact bytes persisted, so callers can hash what is now on
/// disk without a second read — a second read races external writers and can
/// poison the baseline that guards against clobbering them.
fn write_keeping_line_endings(path: &std::path::Path, content: &str) -> Result<Vec<u8>, String> {
    let crlf = fs::read(path).is_ok_and(|b| is_crlf(&b));
    let written = if crlf {
        content.replace('\n', "\r\n")
    } else {
        content.to_string()
    };
    atomic_write(path, &written)?;
    Ok(written.into_bytes())
}

#[tauri::command]
pub async fn save_file(path: String, content: String) -> Result<OpenResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let raw = PathBuf::from(&path);
        let content = to_lf(content);
        let written = write_keeping_line_endings(&raw, &content)?;
        let canonical = fs::canonicalize(&raw).unwrap_or(raw);
        Ok(build_open_result(canonical, content, sha256_hex(&written)))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Returns every CLI argument that looks like a file path to open
/// (everything after argv\[0\]). The OS may pass several .md files via
/// "Open with…", so we forward all of them.
#[tauri::command]
pub fn get_cli_files() -> Vec<String> {
    // args_os, not args: a non-UTF-8 argv entry makes `args()` panic and
    // would kill the whole command. A path that can't be represented as
    // UTF-8 can't cross the IPC boundary either, so it is skipped.
    std::env::args_os()
        .skip(1)
        .filter_map(|a| a.into_string().ok())
        .collect()
}

#[tauri::command]
pub async fn pick_file(app: tauri::AppHandle) -> Vec<String> {
    let Some(window) = app.get_webview_window("main") else {
        return Vec::new();
    };
    tauri::async_runtime::spawn_blocking(move || {
        let exts = md_extensions(&load_config());
        let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
        app.dialog()
            .file()
            .set_parent(&window)
            .add_filter("Markdown", &ext_refs)
            .add_filter("All Files", &["*"])
            .blocking_pick_files()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.to_string())
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Native open dialog for the image insert prompt, filtered to the types
/// `import_dropped_image` accepts. `None` when the user cancels.
#[tauri::command]
pub async fn pick_image(app: tauri::AppHandle) -> Option<String> {
    let window = app.get_webview_window("main")?;
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_parent(&window)
            .add_filter("Images", DROP_IMAGE_EXTS)
            .blocking_pick_file()
            .map(|p| p.to_string())
    })
    .await
    .ok()
    .flatten()
}

/// Save-as for an untitled (never-written) buffer: show the native save
/// dialog (optionally rooted at `dir`), write the current `content` to the
/// chosen path, and return it in the same shape as `open_file` so the
/// frontend can adopt the path. Returns `Ok(None)` if the user cancels the
/// dialog — the new-file flow defers the on-disk write until the user
/// explicitly saves.
#[tauri::command]
pub async fn save_new_file(
    app: tauri::AppHandle,
    dir: Option<String>,
    content: String,
) -> Result<Option<OpenResult>, String> {
    let window = app
        .get_webview_window("main")
        .ok_or("main window unavailable")?;
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let exts = md_extensions(&load_config());
        let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
        let mut builder = app
            .dialog()
            .file()
            .set_parent(&window)
            .add_filter("Markdown", &ext_refs)
            .set_file_name("untitled.md");
        if let Some(d) = dir.as_deref() {
            if !d.is_empty() {
                builder = builder.set_directory(d);
            }
        }
        builder.blocking_save_file().map(|p| p.to_string())
    })
    .await
    .map_err(|e| e.to_string())?;

    let chosen = match picked {
        Some(p) => p,
        None => return Ok(None),
    };

    tauri::async_runtime::spawn_blocking(move || {
        let exts = md_extensions(&load_config());
        let path = ensure_md_extension(PathBuf::from(&chosen), &exts);
        atomic_write(&path, &content)?;
        let canonical = fs::canonicalize(&path).unwrap_or(path);
        // atomic_write persists `content` verbatim (a save-as destination is
        // new, so no line-ending preservation applies) — hash those bytes.
        let sha = sha256_hex(content.as_bytes());
        Ok(Some(build_open_result(canonical, content, sha)))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Permanently delete a file or directory (recursively for directories).
/// Cross-platform via `std::fs`. The frontend gates this behind an
/// explicit confirmation, so by the time we're called the user has agreed
/// to a destructive, non-undoable removal. Returns an error string for the
/// frontend to surface if the path is missing or the OS refuses.
#[tauri::command]
pub async fn delete_path(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        let meta = fs::symlink_metadata(&p).map_err(|e| format!("{path}: {e}"))?;
        if meta.is_dir() {
            fs::remove_dir_all(&p).map_err(|e| format!("{path}: {e}"))
        } else {
            fs::remove_file(&p).map_err(|e| format!("{path}: {e}"))
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Rename a file or directory in place (same parent directory).
/// `new_name` is a bare filename component typed by the user into the
/// rename prompt. Returns the new full path so the frontend can retarget
/// open tabs.
#[tauri::command]
pub async fn rename_path(path: String, new_name: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if !is_safe_filename_component(&new_name) {
            return Err(format!("\"{new_name}\" is not a valid name"));
        }
        let p = PathBuf::from(&path);
        fs::symlink_metadata(&p).map_err(|e| format!("{path}: {e}"))?;
        let parent = p.parent().ok_or("path has no parent directory")?;
        let old_name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let target = parent.join(&new_name);
        // Refuse to clobber an existing entry — except a pure case change
        // of the same entry, which "exists" on case-insensitive filesystems.
        if target.exists() && !old_name.eq_ignore_ascii_case(&new_name) {
            return Err(format!("\"{new_name}\" already exists"));
        }
        fs::rename(&p, &target).map_err(|e| format!("{path}: {e}"))?;
        let canonical = fs::canonicalize(&target).unwrap_or(target);
        Ok(strip_windows_verbatim(canonical)
            .to_string_lossy()
            .into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Copy a file next to itself as "name copy.md", "name copy 2.md", ….
/// Files only — the tree menu doesn't offer duplicating folders. Returns
/// the new path so the frontend can open it.
#[tauri::command]
pub async fn duplicate_path(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        let meta = fs::symlink_metadata(&p).map_err(|e| format!("{path}: {e}"))?;
        if meta.is_dir() {
            return Err("only files can be duplicated".into());
        }
        let parent = p.parent().ok_or("path has no parent directory")?;
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let mut target = parent.join(format!("{stem} copy{ext}"));
        let mut n = 2;
        while target.exists() {
            if n > 1000 {
                return Err("could not find a free name for the copy".into());
            }
            target = parent.join(format!("{stem} copy {n}{ext}"));
            n += 1;
        }
        fs::copy(&p, &target).map_err(|e| format!("{path}: {e}"))?;
        let canonical = fs::canonicalize(&target).unwrap_or(target);
        Ok(strip_windows_verbatim(canonical)
            .to_string_lossy()
            .into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Create a subdirectory `name` inside `dir`. The filesystem watcher
/// refreshes the sidebar tree on its own.
#[tauri::command]
pub async fn create_folder(dir: String, name: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if !is_safe_filename_component(&name) {
            return Err(format!("\"{name}\" is not a valid name"));
        }
        let target = PathBuf::from(&dir).join(&name);
        if target.exists() {
            return Err(format!("\"{name}\" already exists"));
        }
        fs::create_dir(&target).map_err(|e| e.to_string())?;
        Ok(target.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Show `path` in the OS file manager: selected in Explorer/Finder;
/// on Linux there's no portable "select" verb, so open the containing
/// directory instead. Arguments are passed directly (no shell), so the
/// path can't be interpreted as anything but a path.
#[tauri::command]
pub async fn reveal_path(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        fs::symlink_metadata(&p).map_err(|e| format!("{path}: {e}"))?;
        #[cfg(target_os = "windows")]
        std::process::Command::new("explorer")
            .arg("/select,")
            .arg(&p)
            .spawn()
            .map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        std::process::Command::new("open")
            .arg("-R")
            .arg(&p)
            .spawn()
            .map_err(|e| e.to_string())?;
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let dir = if p.is_dir() {
                p.as_path()
            } else {
                p.parent().unwrap_or(p.as_path())
            };
            std::process::Command::new("xdg-open")
                .arg(dir)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
pub struct FolderTree {
    pub root: String,
    pub name: String,
    pub entries: Vec<TreeNode>,
    /// True if the scan hit the visited-entries safety cap and some
    /// files may have been missed. The sidebar uses this to warn the
    /// user so a monster folder doesn't silently look incomplete.
    pub truncated: bool,
}

// Single safety cap: the maximum number of raw filesystem entries we'll
// stat during the scan. Large enough to cover typical dev workspaces
// (including node_modules-heavy trees), small enough to refuse someone
// pointing at `~/` or `C:\`.
const WALK_MAX_VISITED: usize = 500_000;

#[derive(serde::Serialize)]
pub struct TreeNode {
    pub name: String,
    pub path: String,
    #[serde(rename = "isDir")]
    pub is_dir: bool,
    pub children: Vec<TreeNode>,
}

/// Resolves the effective list of Markdown extensions from a loaded
/// config, falling back to the canonical defaults when the config's
/// list is empty (older config files, or a field cleared by hand).
fn md_extensions(config: &Config) -> Vec<String> {
    if config.md_extensions.is_empty() {
        MD_EXTS_DEFAULT.iter().map(|e| e.to_string()).collect()
    } else {
        config.md_extensions.clone()
    }
}

fn is_md_file(path: &std::path::Path, exts: &[String]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| exts.contains(&e.to_lowercase()))
        .unwrap_or(false)
}

/// Normalizes a path chosen from the "new file" save dialog so it ends
/// with a markdown extension. If it already has a recognized markdown
/// extension it is left alone; otherwise `.md` is appended (covers a
/// bare name typed with no extension). A non-markdown extension is kept
/// and `.md` appended rather than replaced, so the user's intent is
/// never silently discarded.
fn ensure_md_extension(path: PathBuf, exts: &[String]) -> PathBuf {
    if is_md_file(&path, exts) {
        path
    } else {
        let mut s = path.into_os_string();
        s.push(".md");
        PathBuf::from(s)
    }
}

/// Descends into every non-hidden directory under `dir` and appends any
/// markdown file paths to `out`. No depth or per-directory cap — the
/// only guard is `visited`, which counts raw filesystem entries and
/// aborts the scan once it crosses `WALK_MAX_VISITED`.
fn collect_md_paths(
    dir: &std::path::Path,
    exts: &[String],
    out: &mut Vec<PathBuf>,
    visited: &mut usize,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    let read = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return,
    };
    for entry in read.flatten() {
        *visited += 1;
        if *visited >= WALK_MAX_VISITED {
            *truncated = true;
            return;
        }
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if name.starts_with('.') {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_dir() {
            collect_md_paths(&path, exts, out, visited, truncated);
            if *truncated {
                return;
            }
        } else if ft.is_file() && is_md_file(&path, exts) {
            out.push(path);
        }
    }
}

/// Reconstructs a folder/file tree from a flat list of markdown file
/// paths. All ancestor directories of any included file are synthesized;
/// directories with no markdown descendant never appear. Within each
/// level, folders sort before files and each group is alphabetical
/// (case-insensitive).
fn build_nodes(parent: &std::path::Path, files: &[PathBuf]) -> Vec<TreeNode> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut direct_files: Vec<(String, String)> = Vec::new();

    for f in files {
        let rel = match f.strip_prefix(parent) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let mut comps = rel.components();
        let first = match comps.next() {
            Some(c) => c.as_os_str().to_string_lossy().into_owned(),
            None => continue,
        };
        if comps.clone().next().is_none() {
            direct_files.push((first, f.to_string_lossy().into_owned()));
        } else {
            groups.entry(first).or_default().push(f.clone());
        }
    }

    let mut nodes: Vec<TreeNode> = Vec::new();
    for (name, group_paths) in groups {
        let subdir = parent.join(&name);
        let children = build_nodes(&subdir, &group_paths);
        if children.is_empty() {
            continue;
        }
        nodes.push(TreeNode {
            name,
            path: subdir.to_string_lossy().into_owned(),
            is_dir: true,
            children,
        });
    }
    for (name, full_path) in direct_files {
        nodes.push(TreeNode {
            name,
            path: full_path,
            is_dir: false,
            children: Vec::new(),
        });
    }
    nodes.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });
    nodes
}

fn build_folder_tree(root: &std::path::Path, exts: &[String]) -> FolderTree {
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| root.to_str().unwrap_or(""))
        .to_string();
    let mut md_paths: Vec<PathBuf> = Vec::new();
    let mut visited: usize = 0;
    let mut truncated = false;
    collect_md_paths(root, exts, &mut md_paths, &mut visited, &mut truncated);
    let entries = build_nodes(root, &md_paths);
    FolderTree {
        root: root.to_string_lossy().into_owned(),
        name,
        entries,
        truncated,
    }
}

// Returns just the picked path; the folder scan happens in a separate
// read_folder_tree call so the frontend can show a loading indicator
// between the OS dialog closing and the tree being ready.
#[tauri::command]
pub async fn pick_folder(app: tauri::AppHandle) -> Option<String> {
    let window = app.get_webview_window("main")?;
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_parent(&window)
            .blocking_pick_folder()
            .map(|p| p.to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub async fn read_folder_tree(path: String) -> Result<FolderTree, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // Canonicalize the root before walking so the tree's node paths line
        // up byte-for-byte with the canonical paths `open_file` hands back.
        // Without this, opening a folder reached through a symlink (or any
        // non-canonical form) would leave the active file un-highlighted in
        // the sidebar, because the tab's canonical path wouldn't match the
        // tree node's raw path. Falls back to the given path if the OS can't
        // resolve it (e.g. a permission quirk), which is no worse than before.
        let p = fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(&path));
        let p = strip_windows_verbatim(p);
        if !p.is_dir() {
            return Err(format!("Not a directory: {path}"));
        }
        // Load config once here, not per-entry inside the recursive walk.
        let exts = md_extensions(&load_config());
        Ok(build_folder_tree(&p, &exts))
    })
    .await
    .map_err(|e| e.to_string())?
}

// Per-line text is truncated to this many characters so a minified-JSON
// line inside a fenced code block can't bloat the result payload. The
// cut is on a char boundary (chars().take), never a byte index.
const SEARCH_MAX_LINE_LEN: usize = 200;
// Hard ceiling on total matches across every file — once crossed the
// scan stops so a query like "e" against a huge tree can't hang or
// produce a megabyte of results. `truncated` is surfaced to the UI.
const SEARCH_MAX_MATCHES: usize = 1000;

#[derive(serde::Serialize)]
pub struct SearchMatch {
    pub line_number: usize,
    pub line_text: String,
}

#[derive(serde::Serialize)]
pub struct SearchFileResult {
    pub path: String,
    pub name: String,
    pub matches: Vec<SearchMatch>,
}

#[derive(serde::Serialize)]
pub struct SearchResults {
    pub results: Vec<SearchFileResult>,
    /// Total number of matches across all files in `results`.
    pub total: usize,
    /// True if the scan stopped early — either the folder walk hit
    /// `WALK_MAX_VISITED` or the match count hit `SEARCH_MAX_MATCHES`.
    /// The sidebar uses this to warn the results may be incomplete.
    pub truncated: bool,
}

/// Truncates `line` to at most `max` characters, cutting on a char
/// boundary so multibyte UTF-8 is never split. Returns an owned String.
fn truncate_line(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        line.to_string()
    } else {
        line.chars().take(max).collect()
    }
}

/// Scans an iterator of lines for a case-insensitive plain-substring
/// match of `query_lower` (which the caller has already lowercased).
/// Pure string logic — no regex — and lazy in the input: it pulls one
/// line at a time and stops as soon as `remaining` matches are found, so
/// a caller streaming a huge file never has to hold the whole thing in
/// memory. Stops early once `remaining` matches have been collected.
fn scan_lines_iter<S, I>(
    lines: I,
    query_lower: &str,
    max_line_len: usize,
    remaining: usize,
) -> Vec<SearchMatch>
where
    S: AsRef<str>,
    I: IntoIterator<Item = S>,
{
    let mut out: Vec<SearchMatch> = Vec::new();
    if query_lower.is_empty() || remaining == 0 {
        return out;
    }
    for (i, line) in lines.into_iter().enumerate() {
        let line = line.as_ref();
        if line.to_lowercase().contains(query_lower) {
            out.push(SearchMatch {
                line_number: i + 1,
                line_text: truncate_line(line, max_line_len),
            });
            if out.len() >= remaining {
                break;
            }
        }
    }
    out
}

/// Convenience wrapper over [`scan_lines_iter`] for an in-memory string —
/// used by the unit tests, which exercise the match/truncate/cap logic
/// without a filesystem.
#[cfg(test)]
fn scan_lines(
    content: &str,
    query_lower: &str,
    max_line_len: usize,
    remaining: usize,
) -> Vec<SearchMatch> {
    scan_lines_iter(content.lines(), query_lower, max_line_len, remaining)
}

/// Recursively greps every Markdown file under `root` for `query`.
/// Case-insensitive plain substring match (no regex). Results are
/// grouped per file; files that fail to read are skipped rather than
/// aborting the whole search. Runs on a blocking thread like the other
/// IO-heavy commands here.
#[tauri::command]
pub async fn search_project(query: String, root: String) -> Result<SearchResults, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(SearchResults {
                results: Vec::new(),
                total: 0,
                truncated: false,
            });
        }
        let root_path = PathBuf::from(&root);
        if !root_path.is_dir() {
            return Err(format!("Not a directory: {root}"));
        }
        // Load config once, then reuse the existing folder walk so the
        // extension filter and the WALK_MAX_VISITED guard stay shared.
        let exts = md_extensions(&load_config());
        let mut md_paths: Vec<PathBuf> = Vec::new();
        let mut visited: usize = 0;
        let mut walk_truncated = false;
        collect_md_paths(
            &root_path,
            &exts,
            &mut md_paths,
            &mut visited,
            &mut walk_truncated,
        );
        md_paths.sort();

        let mut results: Vec<SearchFileResult> = Vec::new();
        let mut total: usize = 0;
        let mut truncated = walk_truncated;
        for path in md_paths {
            if total >= SEARCH_MAX_MATCHES {
                truncated = true;
                break;
            }
            let file = match fs::File::open(&path) {
                Ok(f) => f,
                Err(_) => continue, // unreadable file — skip, don't abort
            };
            // Stream the file one line at a time. `map_while(Result::ok)`
            // stops at the first read error (a mid-file IO error just ends
            // that file's scan) and `scan_lines_iter` pulls lazily, so a
            // multi-gigabyte file is never held in memory — only the
            // matched lines (already capped and truncated) are retained.
            let matches = scan_lines_iter(
                BufReader::new(file).lines().map_while(Result::ok),
                &needle,
                SEARCH_MAX_LINE_LEN,
                SEARCH_MAX_MATCHES - total,
            );
            if matches.is_empty() {
                continue;
            }
            total += matches.len();
            results.push(SearchFileResult {
                name: path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string(),
                path: path.to_string_lossy().into_owned(),
                matches,
            });
        }
        Ok(SearchResults {
            results,
            total,
            truncated,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn strip_windows_verbatim(p: PathBuf) -> PathBuf {
    if cfg!(windows) {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

/// Decodes an md link href into its path portion if the link should be
/// treated as a potential local .md target. Returns `None` for remote URLs,
/// fragment-only links, non-markdown extensions, or anything we won't
/// resolve locally. Pure function — no filesystem access.
fn md_href_to_decoded_path(href: &str, exts: &[String]) -> Option<String> {
    if href.is_empty() || href.starts_with('#') {
        return None;
    }
    let lower = href.to_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
        || lower.starts_with("//")
    {
        return None;
    }
    let mut target = href;
    if let Some(idx) = target.find('#') {
        target = &target[..idx];
    }
    if let Some(idx) = target.find('?') {
        target = &target[..idx];
    }
    if target.is_empty() {
        return None;
    }
    let decoded = percent_decode(target);
    if !is_md_file(std::path::Path::new(&decoded), exts) {
        return None;
    }
    Some(decoded)
}

/// Resolves a markdown link (`href`) against the file currently being viewed
/// (`base`, the absolute path of that file). Returns the absolute path of the
/// linked .md file when it exists locally; returns `None` for remote URLs,
/// non-markdown targets, or anything that can't be resolved.
#[tauri::command]
pub async fn resolve_md_path(base: String, href: String) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let exts = md_extensions(&load_config());
        let decoded = md_href_to_decoded_path(&href, &exts)?;
        let candidate = std::path::Path::new(&decoded);
        let resolved = if candidate.is_absolute() {
            PathBuf::from(&decoded)
        } else {
            let base_path = PathBuf::from(&base);
            let parent = base_path.parent()?;
            parent.join(&decoded)
        };
        let canonical = fs::canonicalize(&resolved).ok()?;
        let canonical = strip_windows_verbatim(canonical);
        Some(canonical.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub fn get_config() -> Config {
    load_config()
}

#[tauri::command]
pub fn get_default_config() -> Config {
    Config::default()
}

#[tauri::command]
pub fn save_config_cmd(config: Config) -> Result<(), String> {
    save_config(&config)?;
    // Mirror the line-break setting into the renderer's atomic so it
    // takes effect immediately (live preview, reopened files) without a
    // restart. Only after a successful save — a failed write shouldn't
    // leave the renderer reflecting an unpersisted setting.
    crate::markdown::PRESERVE_LINE_BREAKS.store(
        config.preserve_line_breaks,
        std::sync::atomic::Ordering::Relaxed,
    );
    Ok(())
}

#[derive(serde::Serialize)]
pub struct RecentFile {
    pub path: String,
    pub name: String,
    pub exists: bool,
}

fn build_recent_entries(paths: &[String]) -> Vec<RecentFile> {
    paths
        .iter()
        .map(|p| {
            let pb = std::path::Path::new(p);
            RecentFile {
                path: p.clone(),
                name: pb
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(p)
                    .to_string(),
                exists: pb.is_file(),
            }
        })
        .collect()
}

#[tauri::command]
pub fn list_recent_files() -> Vec<RecentFile> {
    build_recent_entries(&load_config().recent_files)
}

#[tauri::command]
pub fn mark_recent_file(path: String) -> Result<Vec<RecentFile>, String> {
    let mut cfg = load_config();
    add_recent_file(&mut cfg, &path);
    save_config(&cfg)?;
    Ok(build_recent_entries(&cfg.recent_files))
}

#[tauri::command]
pub fn forget_recent_file(path: String) -> Result<Vec<RecentFile>, String> {
    let mut cfg = load_config();
    cfg.recent_files.retain(|p| p != &path);
    save_config(&cfg)?;
    Ok(build_recent_entries(&cfg.recent_files))
}

#[tauri::command]
pub fn clear_recent_files() -> Result<(), String> {
    let mut cfg = load_config();
    cfg.recent_files.clear();
    save_config(&cfg)
}

/// SHA-256 of a file's bytes, hex-encoded. Used for draft conflict
/// detection — if the on-disk hash at draft-write time disagrees with
/// the on-disk hash at recovery time, the file changed externally and
/// the user is prompted before we replace disk content with the draft.
#[tauri::command]
pub async fn file_sha256(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = fs::read(&path).map_err(|e| e.to_string())?;
        Ok(sha256_hex(&bytes))
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Per-file edit drafts (crash recovery) ───────────────────────────────
// Drafts live as JSON files under the OS cache dir (see `drafts_dir`), one
// per source file, named by the SHA-256 of the absolute path so any path
// (spaces, unicode, length) maps to a safe filename. This replaces the old
// localStorage store: no ~5 MB browser quota, so a large note's draft always
// fits and never evicts another file's draft. The frontend `draft-store.ts`
// drives these; the in-memory tab buffer stays authoritative, so a failed
// draft write only weakens crash recovery, never loses live edits.

#[derive(serde::Serialize, serde::Deserialize)]
pub struct DraftPayload {
    pub content: String,
    #[serde(rename = "savedAt")]
    pub saved_at: u64,
    #[serde(rename = "diskHashAtWrite")]
    pub disk_hash_at_write: Option<String>,
}

/// SHA-256 hex of a source path, used as the draft's filename stem.
fn draft_key(path: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(path.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn draft_file(path: &str) -> Result<PathBuf, String> {
    let dir = drafts_dir().ok_or("no drafts directory available")?;
    Ok(dir.join(format!("{}.json", draft_key(path))))
}

/// Persist a draft for `path`. Written atomically so a crash mid-write can't
/// corrupt the recovery file.
#[tauri::command]
pub async fn write_draft(
    path: String,
    content: String,
    disk_hash: Option<String>,
    saved_at: u64,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = drafts_dir().ok_or("no drafts directory available")?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let payload = DraftPayload {
            content,
            saved_at,
            disk_hash_at_write: disk_hash,
        };
        let json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        atomic_write(&dir.join(format!("{}.json", draft_key(&path))), &json)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Read the draft for `path`, or `None` if there isn't one (or it's
/// unreadable/corrupt — a bad draft should never block opening the file).
#[tauri::command]
pub async fn read_draft(path: String) -> Result<Option<DraftPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let file = draft_file(&path)?;
        match fs::read_to_string(&file) {
            Ok(s) => Ok(serde_json::from_str::<DraftPayload>(&s).ok()),
            Err(_) => Ok(None),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Delete the draft for `path` (after a successful save or explicit discard).
/// A missing file is success — the end state is "no draft".
#[tauri::command]
pub async fn clear_draft(path: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let file = draft_file(&path)?;
        match fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
pub struct PastedImage {
    pub absolute_path: String,
    pub relative_href: String,
}

/// Writes raw image bytes (base64-encoded by the frontend) into an
/// `assets/` folder beside the markdown file `base_path`. Returns both
/// the absolute path (for asset:// preview) and the markdown-relative
/// href the editor should insert.
#[tauri::command]
pub async fn write_pasted_image(
    base_path: String,
    extension: String,
    base64_data: String,
) -> Result<PastedImage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let base = PathBuf::from(&base_path);
        let parent = base
            .parent()
            .ok_or("base_path has no parent directory")?
            .to_path_buf();
        let assets = parent.join("assets");
        fs::create_dir_all(&assets).map_err(|e| format!("Failed to create assets dir: {e}"))?;

        // Share the drag-drop allow-list so paste and drop accept exactly the
        // same formats (previously paste rejected avif/ico/tif/tiff that drop
        // allowed).
        let ext = extension.trim_start_matches('.').to_lowercase();
        if !DROP_IMAGE_EXTS.contains(&ext.as_str()) {
            return Err(format!("Unsupported image extension: {ext}"));
        }

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(base64_data.as_bytes())
            .map_err(|e| format!("Invalid base64: {e}"))?;

        // `paste-<millis>` as the stem, but routed through the same
        // collision-safe helper the drop path uses so two pastes in the same
        // millisecond (or a stepped-back clock) get `-1`/`-2` rather than
        // clobbering each other.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let abs = unique_asset_path(&assets, &format!("paste-{stamp}"), &ext);
        let filename = abs
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_string();
        fs::write(&abs, &bytes).map_err(|e| format!("Failed to write image: {e}"))?;

        let canonical = fs::canonicalize(&abs).unwrap_or(abs);
        let canonical = strip_windows_verbatim(canonical);
        Ok(PastedImage {
            absolute_path: canonical.to_string_lossy().into_owned(),
            relative_href: format!("assets/{}", filename),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Image extensions accepted for import (drop or picker). Kept in sync with
/// the frontend's `IMAGE_EXTS` so both sides agree on what counts as an image.
const DROP_IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "avif", "ico", "tif", "tiff",
];

/// Sanitizes a dropped file's stem into a markdown-href-safe filename stem:
/// keeps `[a-z0-9_]`, collapses every other run (spaces, dots, punctuation)
/// to a single `-`, lowercases, and trims dashes. Unlike a display name, an
/// asset filename can't contain spaces — a space terminates the URL in
/// `![](assets/my photo.png)` — so they're folded to `-`. Falls back to
/// `"image"` when nothing usable remains.
fn sanitize_asset_stem(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "image".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns a path in `dir` for `stem.ext` that doesn't yet exist, adding a
/// `-1`, `-2`, … suffix on collision so a dropped image never overwrites an
/// existing asset.
fn unique_asset_path(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    let mut n = 1u32;
    loop {
        let candidate = dir.join(format!("{stem}-{n}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Copies a dropped local image file into the `assets/` folder beside the
/// markdown file `base_path`, preserving its (sanitized) name and
/// de-duplicating on collision. Returns the absolute path and the
/// markdown-relative href, mirroring [`write_pasted_image`].
#[tauri::command]
pub async fn import_dropped_image(
    base_path: String,
    source_path: String,
) -> Result<PastedImage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let src = PathBuf::from(&source_path);
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .ok_or("Dropped file has no extension")?;
        if !DROP_IMAGE_EXTS.contains(&ext.as_str()) {
            return Err(format!("Unsupported image extension: {ext}"));
        }
        if !src.is_file() {
            return Err("Dropped path is not a file".to_string());
        }

        let parent = PathBuf::from(&base_path)
            .parent()
            .ok_or("base_path has no parent directory")?
            .to_path_buf();
        let assets = parent.join("assets");
        fs::create_dir_all(&assets).map_err(|e| format!("Failed to create assets dir: {e}"))?;

        let stem = sanitize_asset_stem(src.file_stem().and_then(|s| s.to_str()).unwrap_or("image"));
        let target = unique_asset_path(&assets, &stem, &ext);
        fs::copy(&src, &target).map_err(|e| format!("Failed to copy image: {e}"))?;

        let filename = target
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or_default()
            .to_string();
        let canonical = fs::canonicalize(&target).unwrap_or(target);
        let canonical = strip_windows_verbatim(canonical);
        Ok(PastedImage {
            absolute_path: canonical.to_string_lossy().into_owned(),
            relative_href: format!("assets/{}", filename),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

const EXPORT_HTML_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<title>__TITLE__</title>
<style>
  body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; max-width: 820px; margin: 2rem auto; padding: 0 1.5rem; color: #1a1a1a; line-height: 1.7; }
  h1, h2, h3, h4, h5, h6 { margin-top: 1.6em; margin-bottom: 0.6em; line-height: 1.25; }
  h1 { border-bottom: 1px solid #e0e0e0; padding-bottom: 0.3em; }
  h2 { border-bottom: 1px solid #efefef; padding-bottom: 0.2em; }
  pre { background: #f6f8fa; border-radius: 8px; padding: 14px 18px; overflow-x: auto; }
  code { font-family: "SFMono-Regular", Consolas, "Liberation Mono", monospace; font-size: 0.9em; background: #f3f3f3; padding: 1px 5px; border-radius: 4px; }
  pre code { background: none; padding: 0; }
  blockquote { border-left: 4px solid #d8d8d8; margin: 1em 0; padding: 0.4em 1em; color: #555; background: #fafafa; }
  .table-wrap { overflow-x: auto; margin: 1.2em 0; }
  table { border-collapse: collapse; width: 100%; margin: 0; }
  th, td { border: 1px solid #e1e4e8; padding: 8px 14px; text-align: left; }
  th { background: #f6f8fa; }
  th.nowrap, td.nowrap { white-space: nowrap; }
  img { max-width: 100%; height: auto; }
  hr { border: 0; border-top: 1px solid #e0e0e0; margin: 2em 0; }
  .codeblock { position: relative; }
  .codeblock-copy, .codeblock-lang { display: none; }
  .task-list-checkbox { margin-right: 0.4em; }
  .hl-comment { color: #696c77; font-style: italic; }
  .hl-keyword, .hl-storage { color: #a626a4; }
  .hl-keyword.hl-operator { color: #0b6e99; }
  .hl-string, .hl-markup.hl-inline.hl-raw { color: #387038; }
  .hl-constant, .hl-entity.hl-other.hl-attribute-name { color: #865b00; }
  .hl-entity.hl-name.hl-function, .hl-support.hl-function, .hl-meta.hl-function-call .hl-variable.hl-function { color: #3363cf; }
  .hl-entity.hl-name.hl-type, .hl-entity.hl-name.hl-class, .hl-support.hl-type, .hl-support.hl-class, .hl-entity.hl-other.hl-inherited-class { color: #865b00; }
  .hl-variable.hl-parameter, .hl-entity.hl-name.hl-tag, .hl-markup.hl-heading { color: #c0392b; }
  math { font-family: "Latin Modern Math", "STIX Two Math", "Cambria Math", math; font-size: 1.05em; }
  .md-math-display { display: block; text-align: center; overflow-x: auto; margin: 0.9em 0; padding: 0.25em 0; }
  .md-math-error { font-family: "SFMono-Regular", Consolas, "Liberation Mono", monospace; font-size: 0.88em; color: #666; background: #f3f3f3; border: 1px dashed #d0d0d0; border-radius: 4px; padding: 0.1em 0.35em; }
  .md-math-display.md-math-error { text-align: left; padding: 0.6em 1em; }
  mtd { padding-left: 0; padding-right: 0; }
  mo.small { font-size: 70%; }
  mtable { border-color: currentColor; border-spacing: 0; border-collapse: collapse; }
  mtr:last-child > mtd:empty:only-child, mtr:last-child:has(> mtd:empty)::after { display: none; }
  mtable.menv-alignlike > mtr > mtd:nth-child(odd), mtable.menv-cells-right > mtr > mtd, mtable.menv-multline > mtr > mtd:last-child, mtd.cell-right { text-align: right; text-align: -webkit-right; }
  mtable.menv-alignlike > mtr > mtd:nth-child(even), mtable.menv-cells-left > mtr > mtd, mtable.menv-multline > mtr > mtd:first-child, mtd.cell-left { text-align: left; }
  mtable.menv-multline > mtr > mtd { width: 100%; }
  mtable.menv-align > mtr > mtd:nth-child(2n + 3) { padding-left: 1em; }
  mtable.menv-cases > mtr > mtd:first-child { padding-right: 1em; }
  mtable.menv-arraylike > mtr > mtd { padding-left: 0.4em; padding-right: 0.4em; }
  mtable.menv-matrix > mtr > mtd:first-child { padding-left: 0; }
  mtable.menv-matrix > mtr > mtd:last-child { padding-right: 0; }
  mo.mop-negated { background: linear-gradient(to top left, transparent 0%, transparent calc(50% - 0.8px), currentColor 50%, transparent calc(50% + 0.8px), transparent 100%); }
  mtd.menv-left-solid { border-left: 0.06em solid; }
  mtd.menv-right-solid { border-right: 0.06em solid; }
  mtd.menv-left-dashed { border-left: 0.06em dashed; }
  mtd.menv-right-dashed { border-right: 0.06em dashed; }
  mtr.menv-hline { border-top: 0.06em solid; }
  mtr.menv-hdashline { border-top: 0.06em dashed; }
  mtr.menv-hline > mtd.menv-nonumber:only-child, mtr.menv-hdashline:empty > mtd.menv-nonumber:only-child { padding-top: 0.1em; padding-bottom: 0; }
  mtd.menv-border-only:empty { width: 0.1em; padding: 0; margin: 0; }
  @media print {
    body { max-width: none; margin: 0; padding: 0; color: #000; }
    a { color: #000; text-decoration: underline; }
    pre, blockquote, table, .md-math-display { page-break-inside: avoid; }
    /* No horizontal scrollbar on paper — let wide tables wrap instead of
       losing their right-hand columns. */
    .table-wrap, .md-math-display { overflow-x: visible; }
    th.nowrap, td.nowrap { white-space: normal; }
  }
</style>
</head>
<body>
__BODY__
</body>
</html>
"#;

/// Renders the markdown source to a self-contained HTML file at
/// `out_path`. The styling is intentionally minimal and theme-agnostic
/// so the exported file looks reasonable in any browser without
/// shipping the editor's design tokens.
#[tauri::command]
pub async fn export_html(
    source: String,
    base_path: String,
    out_path: String,
    title: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let base = PathBuf::from(&base_path);
        let base_dir = base.parent();
        let body = markdown::render(&source, base_dir);
        let document = EXPORT_HTML_TEMPLATE
            .replace("__TITLE__", &crate::util::html_escape(&title))
            .replace("__BODY__", &body);
        fs::write(&out_path, document).map_err(|e| format!("Failed to write HTML: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn pick_export_path(app: tauri::AppHandle, suggested_name: String) -> Option<String> {
    let window = app.get_webview_window("main")?;
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_parent(&window)
            .add_filter("HTML", &["html", "htm"])
            .set_file_name(&suggested_name)
            .blocking_save_file()
            .map(|p| p.to_string())
    })
    .await
    .ok()
    .flatten()
}

/// Exports the user's color configuration to a `.json` file the user
/// picks via a native save dialog. `theme` is a flat map of color-config
/// field names to their values, assembled by the frontend from the
/// Colors-tab controls. The JSON shape is intentionally flat:
///
/// ```json
/// {
///   "theme": "dark" | "light" | "system",   // optional
///   "h1_color": "#rrggbb",
///   "h2_color": "#rrggbb",
///   "h3_color": "#rrggbb",
///   "bullet_color": "#rrggbb",
///   "code_bg_color": "#rrggbb",
///   "code_accent_color": "#rrggbb",
///   "note_bg_color": "#rrggbb",
///   "note_accent_color": "#rrggbb"
/// }
/// ```
///
/// Returns `Ok(true)` after a successful write, `Ok(false)` when the user
/// cancels the dialog. Validation of the field set lives on the frontend
/// (which owns the canonical color-field list); this command only
/// serializes whatever map it's handed.
#[tauri::command]
pub async fn export_theme(
    app: tauri::AppHandle,
    theme: std::collections::HashMap<String, String>,
) -> Result<bool, String> {
    let window = app
        .get_webview_window("main")
        .ok_or("main window unavailable")?;
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_parent(&window)
            .add_filter("JSON", &["json"])
            .set_file_name("oxidemd-theme.json")
            .blocking_save_file()
            .map(|p| p.to_string())
    })
    .await
    .map_err(|e| e.to_string())?;

    let chosen = match picked {
        Some(p) => p,
        None => return Ok(false),
    };

    tauri::async_runtime::spawn_blocking(move || {
        // Stamp a `name` field derived from the chosen filename stem so a
        // re-import shows a sensible label without renaming. A name
        // already present in the map (e.g. set by the frontend) wins.
        let mut theme = theme;
        if !theme.contains_key("name") {
            let stem = std::path::Path::new(&chosen)
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("Theme")
                .to_string();
            theme.insert("name".to_string(), stem);
        }
        let json = serde_json::to_string_pretty(&theme)
            .map_err(|e| format!("Failed to serialize theme: {e}"))?;
        fs::write(&chosen, json).map_err(|e| format!("Failed to write theme: {e}"))?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The result of a successful theme import: the picked file's stem (its
/// name without the `.json` extension) plus the parsed flat color map.
/// The stem is surfaced so the frontend can pre-fill the "save as" name
/// when persisting the imported theme via `save_custom_theme`.
#[derive(serde::Serialize)]
pub struct ImportedTheme {
    pub name: String,
    pub colors: std::collections::HashMap<String, String>,
}

/// Imports a color configuration from a `.json` file the user picks via
/// a native open dialog. Returns the picked file's stem plus the parsed
/// flat map (see `export_theme` for the shape) on success, or `Ok(None)`
/// when the user cancels. A file that isn't a flat JSON object of strings
/// is surfaced as `Err`. The frontend validates the field names and
/// values before applying.
#[tauri::command]
pub async fn import_theme(app: tauri::AppHandle) -> Result<Option<ImportedTheme>, String> {
    let window = app
        .get_webview_window("main")
        .ok_or("main window unavailable")?;
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_parent(&window)
            .add_filter("JSON", &["json"])
            .blocking_pick_file()
            .map(|p| p.to_string())
    })
    .await
    .map_err(|e| e.to_string())?;

    let chosen = match picked {
        Some(p) => p,
        None => return Ok(None),
    };

    tauri::async_runtime::spawn_blocking(move || {
        let path = PathBuf::from(&chosen);
        let stem = path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("theme")
            .to_string();
        let content =
            fs::read_to_string(&path).map_err(|e| format!("Failed to read theme: {e}"))?;
        let colors: std::collections::HashMap<String, String> =
            serde_json::from_str(&content).map_err(|e| format!("Not a valid theme file: {e}"))?;
        // A `name` field in the JSON wins over the file stem so a theme
        // imported under a renamed file still surfaces its intended label.
        let name = colors
            .get("name")
            .cloned()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(stem);
        Ok(Some(ImportedTheme { name, colors }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
pub struct ThemeInfo {
    pub name: String,
    pub filename: String,
}

#[derive(serde::Serialize)]
pub struct CustomTheme {
    pub name: String,
    pub filename: String,
    pub colors: std::collections::HashMap<String, String>,
}

/// True when `name` is a single, safe path component — not empty, not
/// `.`/`..`, no path separators, not absolute or drive-prefixed. The
/// webview hands us bare filenames for fonts and themes; this guards the
/// `dir.join(name)` calls against traversal (`../../etc/passwd`) and
/// absolute-path replacement before we read, write, or delete. Both
/// separators are rejected on every platform: a backslash isn't a
/// separator on Linux, so `components()` alone would wave `..\foo`
/// through, yet `dir.join` on Windows would treat it as one.
fn is_safe_filename_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut components = std::path::Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// Sanitizes a user-supplied theme name into a safe filename stem: drops
/// every char outside `[A-Za-z0-9 _-]` (which removes path separators and
/// `.` along the way, so `..` and `foo/bar` can't escape the directory),
/// trims, and collapses internal whitespace runs to a single space. Falls
/// back to `"theme"` if nothing usable remains.
fn sanitize_theme_stem(name: &str) -> String {
    let filtered: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-'))
        .collect();
    let collapsed = filtered.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "theme".to_string()
    } else {
        collapsed
    }
}

/// Persists a color theme into the custom-themes directory so it appears
/// in the frontend's custom-themes dropdown across restarts. `name` is
/// sanitized into a safe filename stem; an existing file with that stem
/// is overwritten. Mirrors `install_font`.
#[tauri::command]
pub async fn save_custom_theme(
    name: String,
    theme: std::collections::HashMap<String, String>,
) -> Result<ThemeInfo, String> {
    let stem = sanitize_theme_stem(&name);
    let dir = themes_dir().ok_or("Could not determine themes directory")?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let filename = format!("{stem}.json");
    let dest = dir.join(&filename);
    let json = serde_json::to_string_pretty(&theme)
        .map_err(|e| format!("Failed to serialize theme: {e}"))?;
    fs::write(&dest, json).map_err(|e| format!("Failed to write theme: {e}"))?;

    Ok(ThemeInfo {
        name: stem,
        filename,
    })
}

/// Lists every persisted custom theme by reading `themes_dir()`. Files
/// that don't parse as a flat string map are skipped rather than aborting
/// the listing. Sorted by name. Mirrors `list_custom_fonts`.
#[tauri::command]
pub fn list_custom_themes() -> Vec<CustomTheme> {
    let dir = match themes_dir() {
        Some(d) => d,
        None => return vec![],
    };
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return vec![],
    };
    let mut themes = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_json = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("json"))
            .unwrap_or(false);
        if !is_json {
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let colors: std::collections::HashMap<String, String> = match serde_json::from_str(&content)
        {
            Ok(m) => m,
            Err(_) => continue,
        };
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        // `name` field inside the JSON (added by newer exports) takes
        // priority so a renamed file still shows its intended label.
        let name = colors
            .get("name")
            .cloned()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                path.file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&filename)
                    .to_string()
            });
        themes.push(CustomTheme {
            name,
            filename,
            colors,
        });
    }
    themes.sort_by_key(|t| t.name.to_lowercase());
    themes
}

// Themes bundled with the app — embedded at compile time so they're
// always available without a separate install step. Tuple of
// (slug, file content); the slug becomes the `builtin:<slug>` ID used
// for selection persistence so it can't collide with a user-imported
// theme of the same name.
const BUILTIN_THEMES: &[(&str, &str)] = &[
    (
        "catppuccin-mocha",
        include_str!("../themes/catppuccin-mocha.json"),
    ),
    ("dracula", include_str!("../themes/dracula.json")),
    ("gruvbox-dark", include_str!("../themes/gruvbox-dark.json")),
    ("nord", include_str!("../themes/nord.json")),
    ("rose-pine", include_str!("../themes/rose-pine.json")),
    (
        "solarized-light",
        include_str!("../themes/solarized-light.json"),
    ),
    ("tokyo-night", include_str!("../themes/tokyo-night.json")),
    (
        "tokyo-night-storm",
        include_str!("../themes/tokyo-night-storm.json"),
    ),
];

/// Returns the app's built-in theme set. Same shape as
/// `list_custom_themes` but the `filename` carries a `builtin:` sentinel
/// so the frontend can flag them as non-deletable.
#[tauri::command]
pub fn list_builtin_themes() -> Vec<CustomTheme> {
    let mut themes = Vec::new();
    for (slug, content) in BUILTIN_THEMES {
        let colors: std::collections::HashMap<String, String> = match serde_json::from_str(content)
        {
            Ok(m) => m,
            Err(_) => continue,
        };
        let name = colors
            .get("name")
            .cloned()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| slug.to_string());
        themes.push(CustomTheme {
            name,
            filename: format!("builtin:{slug}"),
            colors,
        });
    }
    themes.sort_by_key(|t| t.name.to_lowercase());
    themes
}

/// Removes a persisted custom theme by filename. Rejects any `filename`
/// containing a path separator or `..` so the call can't escape the
/// themes directory. Mirrors `remove_font`.
#[tauri::command]
pub fn delete_custom_theme(filename: String) -> Result<(), String> {
    if !is_safe_filename_component(&filename) {
        return Err("Invalid theme filename".to_string());
    }
    let dir = themes_dir().ok_or("Could not determine themes directory")?;
    let path = dir.join(&filename);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("Failed to remove theme: {e}"))?;
    }
    Ok(())
}

/// Returns true if `url` uses a scheme we're willing to hand off to the
/// OS `open` handler. We restrict to http/https/mailto to avoid turning
/// link clicks into arbitrary-command execution (`javascript:`, shell
/// URI handlers, etc.) or local-file access escalation (`file:`).
fn is_allowed_open_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    if !is_allowed_open_url(&url) {
        return Err("Refusing to open URL: scheme not allowed".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || open::that(&url).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
pub struct FontInfo {
    pub name: String,
    pub filename: String,
}

#[tauri::command]
pub async fn install_font(app: tauri::AppHandle) -> Result<Option<FontInfo>, String> {
    let window = app
        .get_webview_window("main")
        .ok_or("main window unavailable")?;
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_parent(&window)
            .add_filter("Font Files", &["ttf", "otf", "woff", "woff2"])
            .blocking_pick_file()
            .map(|p| p.to_string())
    })
    .await
    .map_err(|e| e.to_string())?;

    let src_path = match picked {
        Some(p) => p,
        None => return Ok(None),
    };

    let dir = fonts_dir().ok_or("Could not determine fonts directory")?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let src = PathBuf::from(&src_path);
    let filename = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid font filename")?
        .to_string();
    let dest = dir.join(&filename);
    fs::copy(&src, &dest).map_err(|e| format!("Failed to copy font: {e}"))?;

    let name = src
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(&filename)
        .to_string();

    Ok(Some(FontInfo { name, filename }))
}

#[tauri::command]
pub fn remove_font(filename: String) -> Result<(), String> {
    if !is_safe_filename_component(&filename) {
        return Err("Invalid font filename".to_string());
    }
    let dir = fonts_dir().ok_or("Could not determine fonts directory")?;
    let path = dir.join(&filename);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("Failed to remove font: {e}"))?;
    }
    Ok(())
}

#[tauri::command]
pub fn list_custom_fonts() -> Vec<FontInfo> {
    let dir = match fonts_dir() {
        Some(d) => d,
        None => return vec![],
    };
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return vec![],
    };
    let extensions = ["ttf", "otf", "woff", "woff2"];
    let mut fonts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if extensions.contains(&ext.to_lowercase().as_str()) {
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string();
                let name = path
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&filename)
                    .to_string();
                fonts.push(FontInfo { name, filename });
            }
        }
    }
    fonts.sort_by(|a, b| a.name.cmp(&b.name));
    fonts
}

#[tauri::command]
pub async fn get_font_data(filename: String) -> Result<String, String> {
    if !is_safe_filename_component(&filename) {
        return Err("Invalid font filename".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let dir = fonts_dir().ok_or("Could not determine fonts directory")?;
        let path = dir.join(&filename);
        let bytes = fs::read(&path).map_err(|e| format!("Failed to read font: {e}"))?;
        Ok(base64::engine::general_purpose::STANDARD.encode(&bytes))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Raw bytes of a local image as base64, for the context menu's
/// "Copy Image". The webview can't fetch() asset: URLs (CSP connect-src),
/// so the bytes come through IPC instead. Exposes nothing the asset
/// protocol doesn't already serve for rendering. Capped so a stray
/// multi-GB path can't balloon the IPC message.
const COPY_IMAGE_MAX_BYTES: u64 = 32 * 1024 * 1024;

#[tauri::command]
pub async fn read_image_base64(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        // Image files only. A path scope can't apply here (documents may
        // reference images anywhere on disk, same as the asset protocol),
        // but the extension check keeps this command from doubling as a
        // generic bytes-reader for non-image files.
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "avif" | "ico") => {}
            _ => return Err(format!("{path}: not an image file")),
        }
        let meta = fs::metadata(&p).map_err(|e| format!("{path}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{path}: not a file"));
        }
        if meta.len() > COPY_IMAGE_MAX_BYTES {
            return Err("image is too large to copy".into());
        }
        let bytes = fs::read(&p).map_err(|e| format!("{path}: {e}"))?;
        Ok(base64::engine::general_purpose::STANDARD.encode(&bytes))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize)]
pub struct OpenResult {
    pub html: String,
    pub title: String,
    pub path: String,
    pub raw: String,
    /// SHA-256 (hex) of the file's bytes on disk at the moment this result
    /// was produced — the content read (`open_file`) or written (`save_file`,
    /// save-as). The frontend seeds `tab.diskHash` from this instead of
    /// re-reading the disk: a second read races external writers, and an
    /// external edit landing between the save and the hash read would poison
    /// the baseline that guards against silently clobbering it.
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_crlf_needs_every_break_to_be_crlf() {
        assert!(is_crlf(b"a\r\nb\r\n"));
        assert!(!is_crlf(b"a\nb\n"));
        assert!(!is_crlf(b"a\r\nb\n"));
        assert!(!is_crlf(b"no break"));
    }

    #[test]
    fn save_keeps_the_files_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let crlf = dir.path().join("crlf.md");
        let lf = dir.path().join("lf.md");
        fs::write(&crlf, "# T\r\nold\r\n").unwrap();
        fs::write(&lf, "# T\nold\n").unwrap();
        let content = to_lf("# T\r\nnew\n".to_string());
        assert_eq!(content, "# T\nnew\n");
        write_keeping_line_endings(&crlf, &content).unwrap();
        write_keeping_line_endings(&lf, &content).unwrap();
        write_keeping_line_endings(&dir.path().join("new.md"), &content).unwrap();
        assert_eq!(fs::read_to_string(&crlf).unwrap(), "# T\r\nnew\r\n");
        assert_eq!(fs::read_to_string(&lf).unwrap(), "# T\nnew\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("new.md")).unwrap(),
            "# T\nnew\n"
        );
    }

    #[test]
    fn percent_decode_basic_space() {
        assert_eq!(percent_decode("a%20b"), "a b");
    }

    #[test]
    fn percent_decode_leaves_unencoded_text() {
        assert_eq!(percent_decode("plain text"), "plain text");
    }

    #[test]
    fn percent_decode_ignores_malformed_trailing_percent() {
        assert_eq!(percent_decode("abc%"), "abc%");
        assert_eq!(percent_decode("abc%2"), "abc%2");
        assert_eq!(percent_decode("abc%zz"), "abc%zz");
    }

    #[test]
    fn percent_decode_handles_percent_at_end_of_string() {
        // "%2F" fully fits in the buffer.
        assert_eq!(percent_decode("a%2F"), "a/");
    }

    #[test]
    fn percent_decode_handles_multiple_sequences() {
        assert_eq!(percent_decode("%2Fa%20b%2Fc"), "/a b/c");
    }

    // Default extension set, as a Vec<String>, for tests that exercise
    // the extension-aware helpers with today's shipped behaviour.
    fn default_exts() -> Vec<String> {
        MD_EXTS_DEFAULT.iter().map(|e| e.to_string()).collect()
    }

    #[test]
    fn is_md_file_checks_extension_case_insensitively() {
        let exts = default_exts();
        assert!(is_md_file(std::path::Path::new("a.md"), &exts));
        assert!(is_md_file(std::path::Path::new("a.MD"), &exts));
        assert!(is_md_file(std::path::Path::new("a.markdown"), &exts));
        assert!(is_md_file(std::path::Path::new("a.MDown"), &exts));
        assert!(is_md_file(std::path::Path::new("a.mkd"), &exts));
        assert!(!is_md_file(std::path::Path::new("a.txt"), &exts));
        assert!(!is_md_file(std::path::Path::new("a"), &exts));
    }

    #[test]
    fn is_md_file_honors_a_custom_extension_list() {
        // A user-configured list replaces the defaults entirely: .mdx
        // matches, the dropped default .mkd no longer does.
        let exts = vec!["md".to_string(), "mdx".to_string()];
        assert!(is_md_file(std::path::Path::new("a.mdx"), &exts));
        assert!(is_md_file(std::path::Path::new("a.MDX"), &exts));
        assert!(is_md_file(std::path::Path::new("a.md"), &exts));
        assert!(!is_md_file(std::path::Path::new("a.mkd"), &exts));
    }

    #[test]
    fn md_extensions_falls_back_to_defaults_when_empty() {
        let mut cfg = Config {
            md_extensions: Vec::new(),
            ..Config::default()
        };
        assert_eq!(md_extensions(&cfg), default_exts());
        // A non-empty list is returned unchanged.
        cfg.md_extensions = vec!["mdx".to_string()];
        assert_eq!(md_extensions(&cfg), vec!["mdx".to_string()]);
    }

    #[test]
    fn ensure_md_extension_appends_when_missing() {
        let exts = default_exts();
        assert_eq!(
            ensure_md_extension(PathBuf::from("notes"), &exts).to_string_lossy(),
            "notes.md"
        );
    }

    #[test]
    fn ensure_md_extension_keeps_existing_markdown_extensions() {
        let exts = default_exts();
        assert_eq!(
            ensure_md_extension(PathBuf::from("notes.md"), &exts).to_string_lossy(),
            "notes.md"
        );
        assert_eq!(
            ensure_md_extension(PathBuf::from("notes.markdown"), &exts).to_string_lossy(),
            "notes.markdown"
        );
        assert_eq!(
            ensure_md_extension(PathBuf::from("notes.MKD"), &exts).to_string_lossy(),
            "notes.MKD"
        );
    }

    #[test]
    fn ensure_md_extension_appends_to_non_markdown_extension() {
        let exts = default_exts();
        // A non-markdown extension is preserved, not replaced.
        assert_eq!(
            ensure_md_extension(PathBuf::from("notes.txt"), &exts).to_string_lossy(),
            "notes.txt.md"
        );
    }

    #[test]
    fn md_href_filter_rejects_empty_and_fragments() {
        let exts = default_exts();
        assert!(md_href_to_decoded_path("", &exts).is_none());
        assert!(md_href_to_decoded_path("#anchor", &exts).is_none());
    }

    #[test]
    fn md_href_filter_rejects_remote_schemes() {
        let exts = default_exts();
        assert!(md_href_to_decoded_path("http://example.com/a.md", &exts).is_none());
        assert!(md_href_to_decoded_path("HTTPS://example.com/a.md", &exts).is_none());
        assert!(md_href_to_decoded_path("mailto:a@b.c", &exts).is_none());
        assert!(md_href_to_decoded_path("data:text/plain,hi", &exts).is_none());
        assert!(md_href_to_decoded_path("javascript:alert(1)", &exts).is_none());
        assert!(md_href_to_decoded_path("//cdn.example.com/a.md", &exts).is_none());
    }

    #[test]
    fn md_href_filter_rejects_non_markdown_extensions() {
        let exts = default_exts();
        assert!(md_href_to_decoded_path("page.html", &exts).is_none());
        assert!(md_href_to_decoded_path("./notes.txt", &exts).is_none());
        assert!(md_href_to_decoded_path("image.png", &exts).is_none());
    }

    #[test]
    fn md_href_filter_accepts_relative_md() {
        let exts = default_exts();
        assert_eq!(
            md_href_to_decoded_path("notes.md", &exts).as_deref(),
            Some("notes.md")
        );
        assert_eq!(
            md_href_to_decoded_path("./sub/notes.md", &exts).as_deref(),
            Some("./sub/notes.md")
        );
    }

    #[test]
    fn md_href_filter_honors_custom_extensions() {
        // With .mdx configured, a relative .mdx link resolves; the
        // dropped .mkd default no longer does.
        let exts = vec!["md".to_string(), "mdx".to_string()];
        assert_eq!(
            md_href_to_decoded_path("notes.mdx", &exts).as_deref(),
            Some("notes.mdx")
        );
        assert!(md_href_to_decoded_path("notes.mkd", &exts).is_none());
    }

    #[test]
    fn md_href_filter_strips_query_and_fragment() {
        let exts = default_exts();
        assert_eq!(
            md_href_to_decoded_path("notes.md#section", &exts).as_deref(),
            Some("notes.md")
        );
        assert_eq!(
            md_href_to_decoded_path("notes.md?v=2", &exts).as_deref(),
            Some("notes.md")
        );
    }

    #[test]
    fn open_url_allows_http_https_mailto() {
        assert!(is_allowed_open_url("http://example.com"));
        assert!(is_allowed_open_url("https://example.com/path?q=1"));
        assert!(is_allowed_open_url("HTTPS://EXAMPLE.COM"));
        assert!(is_allowed_open_url("mailto:a@b.c"));
        assert!(is_allowed_open_url("MAILTO:a@b.c"));
    }

    #[test]
    fn open_url_rejects_dangerous_schemes() {
        assert!(!is_allowed_open_url(""));
        assert!(!is_allowed_open_url("javascript:alert(1)"));
        assert!(!is_allowed_open_url("JAVASCRIPT:alert(1)"));
        assert!(!is_allowed_open_url("file:///etc/passwd"));
        assert!(!is_allowed_open_url("FILE:///etc/passwd"));
        assert!(!is_allowed_open_url("data:text/html,<script>"));
        assert!(!is_allowed_open_url("vbscript:msgbox(1)"));
        // No scheme at all is refused (we don't want to pass bare paths
        // or relative strings to the OS shell).
        assert!(!is_allowed_open_url("example.com"));
        assert!(!is_allowed_open_url("/etc/passwd"));
    }

    #[test]
    fn safe_filename_accepts_plain_names() {
        for ok in [
            "font.ttf",
            "My Font.otf",
            "theme-dark.json",
            "a.b.c.woff2",
            "résumé.ttf",
        ] {
            assert!(is_safe_filename_component(ok), "should accept {ok:?}");
        }
    }

    #[test]
    fn safe_filename_rejects_traversal_and_separators() {
        // Both separators are rejected on every platform — a backslash is
        // a separator on Windows but a literal on Linux, so the guard
        // can't lean on `Path::components` alone.
        for bad in [
            "",
            ".",
            "..",
            "../secret",
            "..\\secret",
            "a/b",
            "a\\b",
            "foo/",
            "foo\\",
            "/etc/passwd",
            "C:\\Windows\\System32\\x",
            "sub/dir/font.ttf",
        ] {
            assert!(!is_safe_filename_component(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn md_href_filter_decodes_percent_sequences() {
        let exts = default_exts();
        assert_eq!(
            md_href_to_decoded_path("my%20notes.md", &exts).as_deref(),
            Some("my notes.md")
        );
    }

    #[test]
    fn scan_lines_matches_case_insensitively() {
        // The caller lowercases the query; scan_lines lowercases each
        // line, so a mixed-case line matches a lowercased needle and
        // vice versa.
        let content = "Hello FOO world\nnothing here\nfoo again\n";
        let m = scan_lines(content, "foo", 200, 1000);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].line_number, 1);
        assert_eq!(m[0].line_text, "Hello FOO world");
        assert_eq!(m[1].line_number, 3);
        assert_eq!(m[1].line_text, "foo again");
    }

    #[test]
    fn scan_lines_treats_query_as_literal_not_regex() {
        // `.` and `[abc]` are literal characters here — a plain substring
        // search, never a regex. `a.b` matches only the literal "a.b".
        let content = "axb should not match\na.b literal match\n[abc] bracket line\n";
        let dot = scan_lines(content, "a.b", 200, 1000);
        assert_eq!(dot.len(), 1);
        assert_eq!(dot[0].line_number, 2);
        let bracket = scan_lines(content, "[abc]", 200, 1000);
        assert_eq!(bracket.len(), 1);
        assert_eq!(bracket[0].line_number, 3);
    }

    #[test]
    fn scan_lines_empty_query_yields_nothing() {
        let content = "anything at all\n";
        assert!(scan_lines(content, "", 200, 1000).is_empty());
    }

    #[test]
    fn truncate_line_cuts_on_char_boundary() {
        // A line of multibyte chars truncated mid-string must stay valid
        // UTF-8 — byte slicing would panic here, char-based never does.
        let line = "héllo wörld ".repeat(40); // well over 200 chars, multibyte
        let cut = truncate_line(&line, 200);
        assert_eq!(cut.chars().count(), 200);
        // Round-tripping through chars() proves it's still valid UTF-8.
        assert_eq!(
            cut.chars().count(),
            cut.chars().collect::<String>().chars().count()
        );
        // A short line is returned unchanged.
        assert_eq!(truncate_line("hôla", 200), "hôla");
    }

    #[test]
    fn scan_lines_truncates_long_match_lines() {
        let long = format!("match {}", "x".repeat(500));
        let content = format!("{long}\n");
        let m = scan_lines(&content, "match", 200, 1000);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].line_text.chars().count(), 200);
    }

    #[test]
    fn scan_lines_stops_at_remaining_cap() {
        // `remaining` is the global budget left; scan_lines must stop
        // collecting once it's reached even if more lines would match.
        let content = "foo\nfoo\nfoo\nfoo\nfoo\n";
        let m = scan_lines(content, "foo", 200, 3);
        assert_eq!(m.len(), 3);
    }
}

#[derive(serde::Serialize)]
pub struct UpdateResult {
    pub available: bool,
    pub version: String,
    pub body: String,
}

/// Replace the set of filesystem paths being watched for changes. Pass
/// the union of the currently-open file paths and the open folder root
/// (if any). An empty vector stops all watches.
#[tauri::command]
pub async fn watch_paths(app: tauri::AppHandle, paths: Vec<String>) -> Result<(), String> {
    let bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    crate::watcher::set_watch_paths(app, bufs)
}

#[tauri::command]
pub async fn check_for_updates(app: tauri::AppHandle) -> Result<UpdateResult, String> {
    let updater = app
        .updater_builder()
        .build()
        .map_err(|e: tauri_plugin_updater::Error| e.to_string())?;
    match updater.check().await {
        Ok(Some(update)) => Ok(UpdateResult {
            available: true,
            version: update.version.clone(),
            body: update.body.clone().unwrap_or_default(),
        }),
        Ok(None) => Ok(UpdateResult {
            available: false,
            version: String::new(),
            body: String::new(),
        }),
        Err(e) => Err(format!("{e}")),
    }
}

/// Sentinel error returned when in-app update is impossible for the
/// running install format (RPM/DEB on Linux). The frontend matches on
/// this exact string to fall back to "open the releases page" instead
/// of showing a generic failure toast. Only the Linux build can hit the
/// unsupported-package path, so the const is gated to that target to
/// stay dead-code-clean elsewhere.
#[cfg(target_os = "linux")]
pub const UPDATE_UNSUPPORTED_PACKAGE: &str = "UNSUPPORTED_PACKAGE";

/// Downloads the latest update, installs it in place, and restarts the
/// app. The check phase is folded in so the frontend only needs one
/// invoke; `update-progress` events fire during the download with
/// `{ downloaded, total }` byte counters so a progress bar can track it.
///
/// On Linux, in-place install only works for AppImage builds — the
/// `APPIMAGE` env var is the canonical "I'm running as an AppImage"
/// signal. RPM/DEB users get `UPDATE_UNSUPPORTED_PACKAGE` so the
/// frontend can route them to the releases page (root is needed to
/// replace `/usr/bin/oxidemd` and we don't want to escalate).
#[tauri::command]
pub async fn download_and_install_update(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_none() {
            return Err(UPDATE_UNSUPPORTED_PACKAGE.into());
        }
    }

    let updater = app
        .updater_builder()
        .build()
        .map_err(|e: tauri_plugin_updater::Error| e.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "No update available".to_string())?;

    let app_for_progress = app.clone();
    update
        .download_and_install(
            move |downloaded, total| {
                let _ = app_for_progress.emit(
                    "update-progress",
                    serde_json::json!({
                        "downloaded": downloaded,
                        "total": total,
                    }),
                );
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;

    // `restart()` diverges (`-> !`) so the function ends here; the
    // restart is what actually applies the new binary to the running
    // process. The user sees the window close and reopen on the new
    // version.
    app.restart();
}
