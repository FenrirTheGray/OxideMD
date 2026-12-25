//! File-system watcher for the currently open file(s) and folder.
//!
//! We keep a single recursive `RecommendedWatcher` behind a mutex. When the
//! frontend calls `set_watch_paths`, the previous watcher is dropped and a
//! new one is created with just the caller's paths. Events from the OS are
//! emitted to the webview as the `fs-changed` event carrying the path that
//! changed.
//!
//! Plain files are watched twice: by themselves (to catch in-place content
//! edits) and through their parent directory (to survive replacement). A
//! rename-based save — ours or anyone else's — unlinks the old inode, and
//! inotify silently kills a direct watch on the file when that happens; the
//! parent directory's inode survives the swap, so its watch keeps reporting
//! the new file. See `set_watch_paths`.
//!
//! ## Coalescing
//!
//! Raw `notify` fires a burst of events per change: a single editor save is
//! several write/truncate/rename events, and a `git checkout` over a large
//! tree can produce thousands of events per second. Forwarding every one of
//! them would spam the webview. We apply a cheap leading-edge coalesce per
//! path: the first event for a path is emitted immediately (so the UI stays
//! responsive), then further events for that same path are dropped until a
//! short quiet window has elapsed. The frontend already coalesces
//! `fs-changed` per path on its side too — this just stops the Rust side
//! from flooding the IPC channel in the first place.

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

static WATCHER: Mutex<Option<RecommendedWatcher>> = Mutex::new(None);

/// Minimum quiet window between two emitted `fs-changed` events for the
/// same path. The first event in a burst is emitted immediately; events
/// that arrive within this window of the last emit for that path are
/// dropped. Tuned to swallow an editor's multi-event save and a
/// `git checkout` storm while still feeling instant for a real edit.
const COALESCE_WINDOW: Duration = Duration::from_millis(150);

/// Hard cap on how many per-path timestamps `should_emit` tracks. The map
/// only needs the paths touched within the last `COALESCE_WINDOW`;
/// anything older can't suppress a future event. A long-lived watch over
/// a churning tree (a `git checkout` storm touching thousands of files)
/// would otherwise grow the map without bound. When the cap is hit we
/// clear the whole map — O(1) amortized, and forgetting debounce state at
/// worst lets a few paths re-emit once (which the frontend coalesces)
/// rather than paying an O(n) staleness sweep on every insert.
const MAX_TRACKED_PATHS: usize = 8192;

/// Decide whether an event for `path` at time `now` should be emitted,
/// updating `last_emit` when it should. Pure leading-edge debounce: emit
/// if we've never emitted for this path, or if the last emit was longer
/// ago than `window`; otherwise drop. Extracted from the watcher callback
/// so the coalesce decision can be unit-tested without spinning up
/// `notify`.
fn should_emit(
    last_emit: &mut HashMap<PathBuf, Instant>,
    path: &Path,
    now: Instant,
    window: Duration,
) -> bool {
    match last_emit.get(path) {
        Some(&prev) if now.duration_since(prev) < window => false,
        _ => {
            // Bound memory: drop everything once we cross the cap. See
            // MAX_TRACKED_PATHS for why a full clear is the right trade.
            if last_emit.len() >= MAX_TRACKED_PATHS {
                last_emit.clear();
            }
            last_emit.insert(path.to_path_buf(), now);
            true
        }
    }
}

/// Plan the `(path, RecursiveMode)` registrations for `paths`.
///
/// Explicit paths are always registered first with `RecursiveMode::Recursive`
/// (harmless on plain files, required for open folders). Non-directory paths
/// then add a `NonRecursive` watch on their parent directory so the watch
/// survives rename-based saves (atomic writes, `git`, `sed -i`, etc.) that
/// unlink the old inode and kill a direct inotify watch on the file.
///
/// Registering explicit paths first guarantees that having a root-level file
/// open alongside its containing folder never downgrades the folder's
/// recursive watch to non-recursive. Files directly under a filesystem root
/// (`/` or a Windows drive root) skip the parent watch so we never watch the
/// whole root directory.
fn plan_watches<F>(paths: &[PathBuf], is_dir: F) -> Vec<(PathBuf, RecursiveMode)>
where
    F: Fn(&Path) -> bool,
{
    let mut plan = Vec::new();
    let mut watched_recursive: HashSet<PathBuf> = HashSet::new();
    for path in paths {
        if watched_recursive.insert(path.clone()) {
            plan.push((path.clone(), RecursiveMode::Recursive));
        }
    }

    let mut watched_non_recursive: HashSet<PathBuf> = HashSet::new();
    for path in paths {
        if !is_dir(path) {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty()
                    && parent.parent().is_some()
                    && !watched_recursive.contains(parent)
                    && watched_non_recursive.insert(parent.to_path_buf())
                {
                    plan.push((parent.to_path_buf(), RecursiveMode::NonRecursive));
                }
            }
        }
    }
    plan
}

/// Replace the currently-watched paths with `paths`. The previous watcher
/// (if any) is dropped, which stops all prior watches atomically.
///
/// Paths that fail to watch (non-existent, permission denied, etc.) are
/// silently skipped — a stale path shouldn't prevent watching the rest.
pub fn set_watch_paths(app: AppHandle, paths: Vec<PathBuf>) -> Result<(), String> {
    // Drop the old watcher FIRST, outside the channel setup, so its
    // background thread shuts down before we allocate the new one.
    {
        let mut guard = WATCHER.lock().map_err(|e| e.to_string())?;
        *guard = None;
    }

    if paths.is_empty() {
        return Ok(());
    }

    let app_handle = app.clone();
    // Per-path timestamp of the last emitted `fs-changed`, owned by the
    // watcher callback closure (notify invokes it from a single
    // background thread, so a plain HashMap behind the closure's `mut`
    // capture is enough — no extra synchronization needed).
    let mut last_emit: HashMap<PathBuf, Instant> = HashMap::new();
    // The watched roots, re-emitted when the OS reports that it dropped
    // events (inotify queue overflow carries `Flag::Rescan` with no paths
    // attached). Without this, a `git checkout`/rsync storm can silently
    // lose a whole batch of changes: the frontend has no way to know it
    // missed anything, and no later event will re-trigger a refresh.
    let rescan_roots: Vec<PathBuf> = paths.clone();
    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if event.need_rescan() {
                    for root in &rescan_roots {
                        let s = root.to_string_lossy().into_owned();
                        let _ = app_handle.emit("fs-changed", s);
                    }
                    return;
                }
                // Only forward events that actually represent a change. We
                // skip Access events (read-only probes, cache stats) because
                // they'd cause spurious reloads on every hover/indexer pass.
                let relevant = matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                );
                if !relevant {
                    return;
                }
                let now = Instant::now();
                for path in event.paths {
                    // Leading-edge coalesce: emit the first event for a
                    // path immediately, then drop the burst that follows
                    // it until the quiet window elapses.
                    if !should_emit(&mut last_emit, &path, now, COALESCE_WINDOW) {
                        continue;
                    }
                    let s = path.to_string_lossy().into_owned();
                    let _ = app_handle.emit("fs-changed", s);
                }
            }
        },
        Config::default(),
    )
    .map_err(|e| e.to_string())?;

    // Watch each explicit path recursively first, then add non-recursive
    // parent-directory watches for plain files so rename-based saves survive
    // inode replacement without downgrading an open folder's recursive watch.
    for (watch_path, mode) in plan_watches(&paths, Path::is_dir) {
        let _ = watcher.watch(&watch_path, mode);
    }

    let mut guard = WATCHER.lock().map_err(|e| e.to_string())?;
    *guard = Some(watcher);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_event_for_a_path_is_emitted() {
        let mut last = HashMap::new();
        let now = Instant::now();
        assert!(should_emit(
            &mut last,
            Path::new("/a.md"),
            now,
            COALESCE_WINDOW
        ));
    }

    #[test]
    fn burst_within_window_is_dropped() {
        let mut last = HashMap::new();
        let t0 = Instant::now();
        let p = Path::new("/a.md");
        assert!(should_emit(&mut last, p, t0, COALESCE_WINDOW));
        // Two more events 10ms and 50ms later — both inside the window.
        assert!(!should_emit(
            &mut last,
            p,
            t0 + Duration::from_millis(10),
            COALESCE_WINDOW
        ));
        assert!(!should_emit(
            &mut last,
            p,
            t0 + Duration::from_millis(50),
            COALESCE_WINDOW
        ));
    }

    #[test]
    fn event_after_window_is_emitted_again() {
        let mut last = HashMap::new();
        let t0 = Instant::now();
        let p = Path::new("/a.md");
        assert!(should_emit(&mut last, p, t0, COALESCE_WINDOW));
        // Past the quiet window — a genuinely new change should get through.
        assert!(should_emit(
            &mut last,
            p,
            t0 + COALESCE_WINDOW + Duration::from_millis(1),
            COALESCE_WINDOW,
        ));
    }

    #[test]
    fn tracked_paths_stay_bounded() {
        // A storm of distinct paths must not grow the map without bound:
        // once it crosses MAX_TRACKED_PATHS the map is cleared, so its
        // size never exceeds the cap.
        let mut last = HashMap::new();
        let now = Instant::now();
        for i in 0..(MAX_TRACKED_PATHS * 3) {
            let p = PathBuf::from(format!("/file-{i}.md"));
            assert!(should_emit(&mut last, &p, now, COALESCE_WINDOW));
            assert!(
                last.len() <= MAX_TRACKED_PATHS,
                "map exceeded cap: {}",
                last.len()
            );
        }
    }

    #[test]
    fn distinct_paths_are_coalesced_independently() {
        let mut last = HashMap::new();
        let t0 = Instant::now();
        // A storm touching many distinct paths still emits one per path —
        // the coalesce is per-path, not global.
        assert!(should_emit(
            &mut last,
            Path::new("/a.md"),
            t0,
            COALESCE_WINDOW
        ));
        assert!(should_emit(
            &mut last,
            Path::new("/b.md"),
            t0,
            COALESCE_WINDOW
        ));
        // ...but a second hit on /a.md within the window is still dropped.
        assert!(!should_emit(
            &mut last,
            Path::new("/a.md"),
            t0 + Duration::from_millis(5),
            COALESCE_WINDOW,
        ));
    }

    #[test]
    fn plan_watches_keeps_folder_recursive_when_root_file_precedes_it() {
        // Regression: syncWatcher() lists open tabs before the open folder
        // root. Watching the file's parent NonRecursive first used to poison
        // the dedup set and skip the folder's Recursive watch, breaking
        // notifications for all subdirectories.
        let paths = vec![PathBuf::from("/docs/readme.md"), PathBuf::from("/docs")];
        let plan = plan_watches(&paths, |p| p == Path::new("/docs"));
        assert_eq!(
            plan,
            vec![
                (PathBuf::from("/docs/readme.md"), RecursiveMode::Recursive),
                (PathBuf::from("/docs"), RecursiveMode::Recursive),
            ]
        );
    }

    #[test]
    fn plan_watches_adds_deduped_parent_watch_for_plain_files() {
        let paths = vec![
            PathBuf::from("/docs/a.md"),
            PathBuf::from("/docs/b.md"),
            PathBuf::from("/top.md"),
        ];
        let plan = plan_watches(&paths, |_| false);
        assert_eq!(
            plan,
            vec![
                (PathBuf::from("/docs/a.md"), RecursiveMode::Recursive),
                (PathBuf::from("/docs/b.md"), RecursiveMode::Recursive),
                (PathBuf::from("/top.md"), RecursiveMode::Recursive),
                // /docs added once (deduped); `/` skipped (filesystem root).
                (PathBuf::from("/docs"), RecursiveMode::NonRecursive),
            ]
        );
    }
}
