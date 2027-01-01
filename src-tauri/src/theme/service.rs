use tauri::{Manager, Theme};

use crate::core::error::{AppError, AppResult};

use super::model::{Backdrop, ResolvedTheme, ThemeMode, ThemeSettings};
use super::{registry, tokens};

/// Resolves, applies, and synchronizes the theme on the window and the YouTube webview.
pub struct ThemeService;

impl ThemeService {
    pub fn resolve(settings: &ThemeSettings, system_dark: bool) -> AppResult<ResolvedTheme> {
        let definition = registry::find(&settings.theme_id)
            .ok_or_else(|| AppError::Validation(format!("unknown theme: {}", settings.theme_id)))?;

        validate_hex(&settings.accent)?;

        let effective_dark = match settings.mode {
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
            ThemeMode::System => system_dark,
        };

        let palette = if effective_dark {
            &definition.dark
        } else {
            &definition.light
        };

        // High contrast is defined by solid black/white surfaces; a translucent
        // material behind the window would reduce the contrast it promises.
        let mut effective = settings.clone();
        if definition.id == "high-contrast" {
            effective.backdrop = Backdrop::Solid;
        }

        Ok(ResolvedTheme {
            theme_id: definition.id.to_string(),
            name: definition.name.to_string(),
            mode: settings.mode,
            effective_mode: if effective_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            backdrop: effective.backdrop,
            accent: settings.accent.clone(),
            motion: settings.motion,
            hide_scrollbars: settings.hide_scrollbars,
            tokens: tokens::build(palette, &effective, effective_dark),
        })
    }

    /// Applies the theme to the native window (Mica/Acrylic and light/dark mode).
    pub fn apply_to_window(window: &tauri::Window, resolved: &ResolvedTheme) -> AppResult<()> {
        let dark = resolved.effective_mode == ThemeMode::Dark;

        window.set_theme(Some(if dark { Theme::Dark } else { Theme::Light }))?;

        #[cfg(windows)]
        {
            use tauri::window::Color;
            use window_vibrancy::{apply_acrylic, apply_mica, clear_acrylic, clear_mica};

            // Applying a material can change the window frame on some Windows
            // builds, which visibly grows the window. Restore the client size
            // afterwards if the compositor changed it.
            let size_before = window.inner_size().ok();
            let resizable =
                !window.is_maximized().unwrap_or(false) && !window.is_fullscreen().unwrap_or(false);

            let material_active = match resolved.backdrop {
                Backdrop::Mica => {
                    let _ = clear_acrylic(window);
                    apply_mica(window, Some(dark)).is_ok()
                }
                Backdrop::Acrylic => {
                    let _ = clear_mica(window);
                    apply_acrylic(window, None).is_ok()
                }
                Backdrop::Solid => false,
            };
            if material_active && set_material_transparency(window, true) {
                window.set_background_color(Some(Color(0, 0, 0, 0)))?;
            } else {
                window.set_background_color(Some(fallback_background(resolved)))?;
                set_material_transparency(window, false);
                let _ = clear_mica(window);
                let _ = clear_acrylic(window);
            }

            if resizable {
                if let Some(before) = size_before {
                    if window
                        .inner_size()
                        .map(|now| now != before)
                        .unwrap_or(false)
                    {
                        let _ = window.set_size(tauri::Size::Physical(before));
                    }
                }
            }
        }

        Ok(())
    }

    /// Pushes the resolved theme into all live YouTube tab webviews and keeps
    /// their native background color opaque in Solid mode so redraws never flash transparent.
    pub fn apply_to_youtube(window: &tauri::Window, resolved: &ResolvedTheme) -> AppResult<()> {
        let payload = serde_json::to_string(resolved)?;
        let script =
            format!("window.__ytdesktopApplyTheme && window.__ytdesktopApplyTheme({payload});");

        let labels: Vec<String> = window
            .app_handle()
            .try_state::<crate::core::state::AppState>()
            .and_then(|state| {
                state.tabs.lock().ok().map(|manager| {
                    manager
                        .snapshot()
                        .tabs
                        .into_iter()
                        .filter(|tab| !tab.sleeping)
                        .map(|tab| tab.webview_label)
                        .collect()
                })
            })
            .unwrap_or_else(|| vec!["yt".to_string()]);

        #[cfg(windows)]
        let native_bg = match resolved.backdrop {
            Backdrop::Solid => fallback_background(resolved),
            Backdrop::Mica | Backdrop::Acrylic => tauri::window::Color(0, 0, 0, 0),
        };

        for label in labels {
            if let Some(webview) = window.get_webview(&label) {
                #[cfg(windows)]
                {
                    let _ = webview.set_background_color(Some(native_bg));
                }
                let _ = webview.eval(&script);
            }
        }
        Ok(())
    }
}

/// Use the same client region as Tao, but allow an opaque window to be
/// restored when the user switches back to Solid or a material is unavailable.
#[cfg(windows)]
fn set_material_transparency(window: &tauri::Window, enabled: bool) -> bool {
    use windows::Win32::Graphics::{
        Dwm::{DwmEnableBlurBehindWindow, DWM_BB_BLURREGION, DWM_BB_ENABLE, DWM_BLURBEHIND},
        Gdi::{CreateRectRgn, DeleteObject},
    };
    let Ok(hwnd) = window.hwnd() else { return false };
    let mut blur = DWM_BLURBEHIND {
        dwFlags: DWM_BB_ENABLE,
        fEnable: enabled.into(),
        ..Default::default()
    };
    // SAFETY: the HWND belongs to this live window. DWM consumes the region
    // synchronously. Release our only GDI handle on both success and failure.
    unsafe {
        if !enabled {
            return DwmEnableBlurBehindWindow(hwnd, &blur).is_ok();
        }
        let region = CreateRectRgn(0, 0, -1, -1);
        if region.0.is_null() {
            return false;
        }
        blur.dwFlags |= DWM_BB_BLURREGION;
        blur.hRgnBlur = region;
        let applied = DwmEnableBlurBehindWindow(hwnd, &blur).is_ok();
        let _ = DeleteObject(region.into());
        applied
    }
}

#[cfg(windows)]
pub(crate) fn fallback_background(resolved: &ResolvedTheme) -> tauri::window::Color {
    let value = resolved
        .tokens
        .get("--color-bg-solid")
        .and_then(|value| value.strip_prefix('#'))
        .filter(|value| value.len() == 6 && value.chars().all(|ch| ch.is_ascii_hexdigit()));
    let Some(value) = value else {
        return tauri::window::Color(15, 15, 15, 255);
    };
    let channel = |start| u8::from_str_radix(&value[start..start + 2], 16).unwrap_or(15);
    tauri::window::Color(channel(0), channel(2), channel(4), 255)
}

fn validate_hex(value: &str) -> AppResult<()> {
    let trimmed = value.trim();
    let valid = trimmed.len() == 7
        && trimmed.starts_with('#')
        && trimmed[1..].chars().all(|c| c.is_ascii_hexdigit());

    if valid {
        Ok(())
    } else {
        Err(AppError::Validation(format!("invalid color: {value}")))
    }
}
