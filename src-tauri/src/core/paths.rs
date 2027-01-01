use std::path::PathBuf;

use tauri::{AppHandle, Manager};

use crate::core::error::AppResult;

pub(crate) fn isolated_tab_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("tab-")?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub(crate) const BROWSER_CACHES: &[&str] = &[
    "GPUPersistentCache",
    "ShaderCache",
    "component_crx_cache",
    "Default/Cache",
    "Default/Code Cache",
    "Default/GPUCache",
    "Default/DawnGraphiteCache",
    "Default/DawnWebGPUCache",
];

pub(crate) fn linked(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub(crate) fn plain_directory(path: &std::path::Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir() && !linked(&meta))
}

/// Return true if any disposable cache was inaccessible. Never descend into
/// offline site data, cookies, extensions, symlinks or junctions.
#[cfg(windows)]
pub(crate) fn trim_closed_tab_caches(profiles: Vec<PathBuf>) -> bool {
    let mut partial = false;
    for profile in profiles {
        let browser = profile.join("EBWebView");
        if !profile.parent().is_some_and(plain_directory)
            || !plain_directory(&profile)
            || !plain_directory(&browser)
        {
            continue;
        }
        let default = browser.join("Default");
        for name in BROWSER_CACHES {
            if name.starts_with("Default/") && !plain_directory(&default) {
                continue;
            }
            let dir = browser.join(name);
            if plain_directory(&dir) && std::fs::remove_dir_all(dir).is_err() {
                partial = true;
            }
        }
    }
    partial
}

/// Directories and files used by the application.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub settings_file: PathBuf,
    pub tabs_file: PathBuf,
    pub data_dir: PathBuf,
    pub extensions_dir: PathBuf,
    pub thumbnails_dir: PathBuf,
    pub database_file: PathBuf,
    /// Root folder for the per-webview WebView2 user data directories.
    pub webview_data_dir: PathBuf,
    /// Shared/default YouTube WebView2 data directories.
    pub profiles_dir: PathBuf,
    /// Per-tab isolated YouTube WebView2 data directories.
    pub isolated_tabs_dir: PathBuf,
}

impl AppPaths {
    /// Resolves and creates the app directories.
    pub fn resolve(app: &AppHandle) -> AppResult<Self> {
        let config_dir = app.path().app_config_dir()?;
        let data_dir = app.path().app_data_dir()?;
        let extensions_dir = data_dir.join("extensions");
        let thumbnails_dir = data_dir.join("thumbnails");
        let webview_data_dir = data_dir.join("webview");
        let profiles_dir = webview_data_dir.join("profiles");
        let isolated_tabs_dir = webview_data_dir.join("tabs");

        std::fs::create_dir_all(&config_dir)?;
        std::fs::create_dir_all(&data_dir)?;
        std::fs::create_dir_all(&extensions_dir)?;
        std::fs::create_dir_all(&thumbnails_dir)?;
        std::fs::create_dir_all(&webview_data_dir)?;
        std::fs::create_dir_all(&profiles_dir)?;
        std::fs::create_dir_all(&isolated_tabs_dir)?;

        let legacy_yt_dir = webview_data_dir.join("yt");
        let default_profile_dir = profiles_dir.join("default");
        if legacy_yt_dir.exists() && !default_profile_dir.exists() {
            let _ = std::fs::rename(&legacy_yt_dir, &default_profile_dir);
        }

        Ok(Self {
            settings_file: config_dir.join("settings.json"),
            tabs_file: config_dir.join("tabs.json"),
            database_file: data_dir.join("history.db"),
            data_dir,
            extensions_dir,
            thumbnails_dir,
            webview_data_dir,
            profiles_dir,
            isolated_tabs_dir,
        })
    }

    pub fn tab_webview_dir(&self, tab_id: &str, isolated: bool) -> PathBuf {
        if isolated {
            self.isolated_tabs_dir.join(tab_id)
        } else {
            self.profiles_dir.join("default")
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_disposable_webview_caches_are_trimmed() -> std::io::Result<()> {
        assert_eq!(isolated_tab_number("tab-45"), Some(45));
        assert_eq!(isolated_tab_number("tab-1-backup"), None);
        assert_eq!(isolated_tab_number("tab-"), None);
        let root = std::env::temp_dir().join(format!("yt-cache-test-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let profile = root.join("tab-45");
        let browser = profile.join("EBWebView");
        let keep = [
            "Default/Network",
            "Default/Service Worker/CacheStorage",
            "Default/Local Extension Settings",
            "Default/IndexedDB",
        ];
        let discard = ["Default/Cache", "Default/GPUCache", "GPUPersistentCache"];
        for name in keep.iter().chain(&discard) {
            let dir = browser.join(name);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("example"), b"test")?;
        }
        trim_closed_tab_caches(vec![profile]);
        for name in keep {
            assert!(browser.join(name).join("example").is_file());
        }
        for name in discard {
            assert!(!browser.join(name).exists());
        }
        std::fs::remove_dir_all(root)
    }
}
