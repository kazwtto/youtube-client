use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::core::error::{AppError, AppResult};
use crate::core::paths::{isolated_tab_number, linked, AppPaths};
use crate::core::state::AppState;

static MAINTENANCE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageUsage {
    executable: u64,
    browser: u64,
    isolated: u64,
    cache: u64,
    extensions: u64,
    history: u64,
    thumbnails: u64,
    session: u64,
    other: u64,
    // A subset of isolated + cache. Never add this to the total.
    closed_profiles: u64,
    incomplete: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Optimization {
    usage: StorageUsage,
    freed: Option<u64>,
    partial: bool,
}

impl StorageUsage {
    fn optimizable_bytes(&self) -> u64 {
        self.cache + self.history + self.thumbnails
    }
}

struct Inventory {
    data: PathBuf,
    roots: Vec<PathBuf>,
    protected: HashSet<String>,
    executable: PathBuf,
}

impl Inventory {
    fn new(app: &AppHandle, paths: &AppPaths, protected: HashSet<String>) -> AppResult<Self> {
        let resolver = app.path();
        let mut roots = vec![
            paths.data_dir.clone(),
            resolver.app_config_dir()?,
            resolver.app_local_data_dir()?,
            resolver.app_cache_dir()?,
        ];
        roots.sort_by_key(|path| path.components().count());
        let mut unique = Vec::new();
        for root in roots {
            if !unique
                .iter()
                .any(|parent: &PathBuf| root.starts_with(parent))
            {
                unique.push(root);
            }
        }
        Ok(Self {
            data: paths.data_dir.clone(),
            roots: unique,
            protected,
            executable: std::env::current_exe()?,
        })
    }

    // Metadata only. Do not open files or follow junctions out of a profile.
    fn scan(&self) -> StorageUsage {
        let mut result = StorageUsage::default();
        let mut pending = self.roots.clone();
        pending.push(self.executable.clone());
        while let Some(path) = pending.pop() {
            let metadata = match path.symlink_metadata() {
                Ok(value) if !linked(&value) => value,
                Ok(_) => continue,
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        result.incomplete = true;
                    }
                    continue;
                }
            };
            if metadata.is_dir() {
                let Ok(entries) = path.read_dir() else {
                    result.incomplete = true;
                    continue;
                };
                for entry in entries {
                    match entry {
                        Ok(item) => pending.push(item.path()),
                        Err(_) => result.incomplete = true,
                    }
                }
            } else if metadata.is_file() {
                self.account(&path, metadata.len(), &mut result);
            }
        }
        result
    }

    fn account(&self, path: &Path, bytes: u64, result: &mut StorageUsage) {
        if path == self.executable {
            result.executable = bytes;
            return;
        }
        let relative = path
            .strip_prefix(&self.data)
            .ok()
            .or_else(|| {
                self.roots
                    .iter()
                    .find_map(|root| path.strip_prefix(root).ok())
            })
            .unwrap_or(path);
        let tab_id = relative
            .strip_prefix("webview/tabs")
            .ok()
            .and_then(|rest| rest.iter().next()?.to_str())
            .filter(|id| isolated_tab_number(id).is_some());
        if tab_id.is_some_and(|id| !self.protected.contains(id)) {
            result.closed_profiles += bytes;
        }
        let category = if relative.starts_with("extensions") {
            &mut result.extensions
        } else if relative.starts_with("thumbnails") {
            &mut result.thumbnails
        } else if relative.starts_with("webview") || relative.starts_with("EBWebView") {
            if cache_path(relative) {
                &mut result.cache
            } else if tab_id.is_some() {
                &mut result.isolated
            } else {
                &mut result.browser
            }
        } else {
            match relative.to_str() {
                Some("history.db" | "history.db-shm" | "history.db-wal" | "history.db-journal") => {
                    &mut result.history
                }
                Some("tabs.json" | "tabs.json.tmp" | "settings.json") => &mut result.session,
                _ => &mut result.other,
            }
        };
        *category += bytes;
    }
}

fn cache_path(relative: &Path) -> bool {
    let mut parts = relative.iter();
    if !parts.any(|part| part == "EBWebView") {
        return false;
    }
    let rest = parts.as_path();
    crate::core::paths::BROWSER_CACHES
        .iter()
        .any(|dir| rest.starts_with(dir))
}

fn protected_profiles(app: &AppHandle, state: &AppState) -> AppResult<HashSet<String>> {
    let mut ids: HashSet<_> = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot()
        .tabs
        .into_iter()
        .filter(|tab| tab.isolated)
        .map(|tab| tab.id)
        .collect();
    if app
        .get_webview(crate::window::layout::AUTH_WEB_WEBVIEW_LABEL)
        .is_some()
    {
        let auth = state
            .auth_modal_dir
            .lock()
            .map_err(|_| AppError::State("auth profile unavailable".into()))?;
        if let Some(id) = auth
            .as_ref()
            .and_then(|dir| dir.file_name())
            .and_then(|s| s.to_str())
        {
            ids.insert(id.to_owned());
        }
    }
    for label in app.webview_windows().keys() {
        if let Some(suffix) = label.strip_prefix("extension-options-tab-") {
            if let Some((number, _)) = suffix.split_once('-') {
                ids.insert(format!("tab-{number}"));
            }
        }
    }
    Ok(ids)
}

async fn measure(app: &AppHandle, state: &AppState) -> AppResult<StorageUsage> {
    let inventory = Inventory::new(app, &state.paths, protected_profiles(app, state)?)?;
    tokio::task::spawn_blocking(move || inventory.scan())
        .await
        .map_err(|e| AppError::Other(e.to_string()))
}

#[tauri::command]
pub async fn storage_usage(app: AppHandle, state: State<'_, AppState>) -> AppResult<StorageUsage> {
    let _guard = MAINTENANCE.lock().await;
    measure(&app, &state).await
}

#[cfg(windows)]
async fn clear_webview_caches(app: &AppHandle, state: &AppState) -> AppResult<bool> {
    use webview2_com::ClearBrowsingDataCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Profile2, ICoreWebView2_13, COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
    };
    use windows_core::Interface;

    let tabs = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot()
        .tabs;
    let mut seen = HashSet::new();
    let mut views = Vec::new();
    if let Some(ui) = app.get_webview(crate::window::layout::UI_WEBVIEW_LABEL) {
        views.push(ui);
    }
    for tab in tabs {
        if let Some(view) = app.get_webview(&tab.webview_label) {
            if seen.insert(state.paths.tab_webview_dir(&tab.id, tab.isolated)) {
                views.push(view);
            }
        }
    }

    // Queue all profiles on the GUI thread and wait outside it. Only clear
    // the HTTP disk cache. Site storage and session cookies are independent.
    let mut pending = Vec::new();
    let mut partial = false;
    for view in views {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let queued = view.with_webview(move |platform| {
            let callback = ClearBrowsingDataCompletedHandler::create(Box::new(move |result| {
                let _ = tx.send(result.is_ok());
                Ok(())
            }));
            // SAFETY: Tauri supplies a live controller on its owning STA.
            // No COM object crosses the asynchronous wait.
            unsafe {
                let _ = platform
                    .controller()
                    .CoreWebView2()
                    .and_then(|core| core.cast::<ICoreWebView2_13>())
                    .and_then(|core| core.Profile())
                    .and_then(|profile| profile.cast::<ICoreWebView2Profile2>())
                    .and_then(|profile| {
                        profile.ClearBrowsingData(
                            COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE,
                            &callback,
                        )
                    });
            }
        });
        if queued.is_ok() {
            pending.push(rx);
        } else {
            partial = true;
        }
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(12);
    for rx in pending {
        partial |= !matches!(tokio::time::timeout_at(deadline, rx).await, Ok(Ok(true)));
    }
    Ok(partial)
}

#[tauri::command]
pub async fn storage_optimize(
    app: AppHandle,
    state: State<'_, AppState>,
) -> AppResult<Optimization> {
    let _guard = MAINTENANCE.lock().await;
    let before = measure(&app, &state).await?;
    let mut partial = before.incomplete;
    #[cfg(windows)]
    {
        partial |= clear_webview_caches(&app, &state).await?;
        let closed = closed_profiles(&app, &state).await?;
        partial |=
            tokio::task::spawn_blocking(move || crate::core::paths::trim_closed_tab_caches(closed))
                .await
                .map_err(|e| AppError::Other(e.to_string()))?;
    }
    partial |= state.history.optimize_storage().await.is_err();
    if state.paths.database_file.is_file() {
        partial |= super::history::prune_thumbnails(&state, true)
            .await
            .is_err();
    }
    let usage = measure(&app, &state).await?;
    partial |= usage.incomplete;
    // An unreadable subtree is not evidence that space was reclaimed.
    let freed = (!before.incomplete && !usage.incomplete).then(|| {
        before
            .optimizable_bytes()
            .saturating_sub(usage.optimizable_bytes())
    });
    Ok(Optimization {
        usage,
        freed,
        partial,
    })
}

async fn closed_profiles(app: &AppHandle, state: &AppState) -> AppResult<Vec<PathBuf>> {
    let root = state.paths.isolated_tabs_dir.clone();
    let candidates = tokio::task::spawn_blocking(move || -> AppResult<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for ancestor in root.ancestors().take(3) {
            if !crate::core::paths::plain_directory(ancestor) {
                return Err(AppError::Permission("invalid profile root".into()));
            }
        }
        for entry in root.read_dir()? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(isolated_tab_number)
                .is_some()
                && crate::core::paths::plain_directory(&entry.path())
            {
                paths.push(entry.path());
            }
        }
        Ok(paths)
    })
    .await
    .map_err(|e| AppError::Other(e.to_string()))??;
    let protected = protected_profiles(app, state)?;
    Ok(candidates
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|id| id.to_str())
                .is_some_and(|id| !protected.contains(id))
        })
        .collect())
}

#[tauri::command]
pub async fn tabs_clear_isolated_data(
    app: AppHandle,
    state: State<'_, AppState>,
) -> AppResult<u32> {
    let _guard = MAINTENANCE.lock().await;
    let closed = closed_profiles(&app, &state).await?;
    tokio::task::spawn_blocking(move || {
        let mut removed = 0;
        for path in closed {
            let Some(id) = path.file_name().and_then(|id| id.to_str()) else {
                continue;
            };
            // Recheck a profile that might have been reopened while the
            // previous one was being removed. Never hold the lock for a walk.
            let shared = app.state::<AppState>();
            let staged = {
                let tabs = shared
                    .tabs
                    .lock()
                    .map_err(|_| AppError::State("tabs unavailable".into()))?;
                if tabs.tab_by_id(id).is_some() || !crate::core::paths::plain_directory(&path) {
                    continue;
                }
                let staging = path.with_file_name(format!(".removing-{id}"));
                if staging.try_exists()? {
                    return Err(AppError::State("profile cleanup interrupted".into()));
                }
                std::fs::rename(&path, &staging)?;
                staging
            };
            if let Err(err) = std::fs::remove_dir_all(&staged) {
                if !path.exists() {
                    let _ = std::fs::rename(&staged, &path);
                }
                return Err(err.into());
            }
            removed += 1;
        }
        Ok(removed)
    })
    .await
    .map_err(|e| AppError::Other(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_each_file_once_and_separates_closed_profiles() {
        let root = std::env::temp_dir().join(format!("yt-inventory-{}", std::process::id()));
        let inventory = Inventory {
            data: root.join("data"),
            roots: vec![root.join("data"), root.join("config")],
            protected: HashSet::from(["tab-2".to_owned()]),
            executable: root.join("client.exe"),
        };
        std::fs::create_dir(&root).unwrap();
        for (name, size) in [
            ("client.exe", 70),
            ("config/tabs.json", 2),
            ("config/settings.json", 3),
            ("data/history.db", 8),
            ("data/history.db-wal", 4),
            ("data/history.db-shm", 3),
            ("data/thumbnails/abc.jpg", 9),
            ("data/extensions/item/manifest.json", 60),
            (
                "data/webview/tabs/tab-2/EBWebView/Default/Network/Cookies",
                23,
            ),
            (
                "data/webview/tabs/tab-3/EBWebView/Default/Service Worker/CacheStorage/file",
                26,
            ),
            ("data/webview/tabs/tab-3/EBWebView/Default/Cache/data", 16),
            (
                "data/webview/profiles/default/EBWebView/Default/Code Cache/item",
                11,
            ),
            ("data/webview/ui/EBWebView/Default/Preferences", 10),
            ("data/extra", 5),
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![1u8; size]).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("data/cycle")).unwrap();
        let usage = inventory.scan();
        assert_eq!(usage.executable, 70);
        assert_eq!(usage.session, 5);
        assert_eq!(usage.history, 15);
        assert_eq!(usage.thumbnails, 9);
        assert_eq!(usage.extensions, 60);
        assert_eq!(usage.cache, 27);
        assert_eq!(usage.isolated, 49);
        assert_eq!(usage.browser, 10);
        assert_eq!(usage.other, 5);
        assert_eq!(usage.closed_profiles, 42);
        assert_eq!(usage.optimizable_bytes(), 51);
        assert!(!usage.incomplete);
        std::fs::remove_dir_all(root).unwrap();
    }
}
