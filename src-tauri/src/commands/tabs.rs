use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tauri::{Emitter, Manager, State, Window};
use tokio::sync::oneshot;

use crate::commands::window::YoutubeNavState;
use crate::core::error::{AppError, AppResult};
use crate::core::state::AppState;
use crate::tabs::{CloseTabOutcome, TabSessionSnapshot, TabState};
use crate::theme::model::ThemeSettings;
use crate::theme::service::ThemeService;
use crate::window::layout::{
    active_youtube_label, create_tab_webview, layout_active_youtube_only, layout_webviews,
    set_webview_muted, sync_youtube_webview_bounds,
};

pub(crate) struct NativeTabTransition {
    generation: u64,
    outgoing: Option<String>,
    incoming: String,
    out_finished: Option<oneshot::Sender<bool>>,
    in_prepared: Option<oneshot::Sender<bool>>,
}

pub(crate) fn transitioning_youtube_label(state: &AppState) -> Option<String> {
    state.tab_transition.lock().ok()?.as_ref()?.outgoing.clone()
}

#[tauri::command]
pub fn tab_transition_ready(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    generation: u64,
    ready: bool,
) {
    let Ok(mut pending) = state.tab_transition.lock() else {
        return;
    };
    let Some(change) = pending
        .as_mut()
        .filter(|change| change.generation == generation)
    else {
        return;
    };
    let sender = if webview.label() == change.incoming {
        change.in_prepared.take()
    } else if change.outgoing.as_deref() == Some(webview.label()) {
        change.out_finished.take()
    } else {
        None
    };
    if let Some(sender) = sender {
        let _ = sender.send(ready);
    }
}

fn dispatch_tab_motion(
    webview: &tauri::Webview,
    generation: u64,
    phase: &str,
    direction: i32,
    vertical: bool,
    background: &str,
) -> tauri::Result<()> {
    let script = include_str!("../../../injected/tab-transition.js");
    let color = serde_json::Value::String(background.to_owned());
    webview.eval(format!(
        "({script})({generation},'{phase}',{direction},{vertical},{color});"
    ))
}

pub(crate) fn finish_tab_motion(webview: &tauri::Webview, generation: u64, play: bool) {
    let method = if play { "play" } else { "cleanup" };
    let _ = webview.eval(format!(
        "(function(){{const motion=window.__ytdesktopTabMotion;if(motion?.generation==={generation})motion.{method}();}})();"
    ));
}

fn stop_tab_motion(window: &Window, change: NativeTabTransition) {
    for label in change
        .outgoing
        .iter()
        .chain(std::iter::once(&change.incoming))
    {
        if let Some(webview) = window.get_webview(label) {
            finish_tab_motion(&webview, change.generation, false);
        }
    }
}

pub(crate) fn cancel_tab_motion(window: &Window, state: &AppState) {
    let interrupted = state.tab_transition.lock().ok().and_then(|mut pending| {
        state.tab_transition_gen.fetch_add(1, Ordering::SeqCst);
        pending.take()
    });
    if let Some(change) = interrupted {
        stop_tab_motion(window, change);
    }
}

async fn prepare_tab_motion(
    window: &Window,
    state: &AppState,
    generation: u64,
    previous: &tauri::Webview,
    next: &tauri::Webview,
) -> bool {
    let (out_finished, wait_for_exit) = oneshot::channel();
    let (in_prepared, wait_for_entry) = oneshot::channel();
    if let Ok(mut pending) = state.tab_transition.lock() {
        if state.tab_transition_gen.load(Ordering::SeqCst) != generation {
            return false;
        }
        *pending = Some(NativeTabTransition {
            generation,
            outgoing: Some(previous.label().to_owned()),
            incoming: next.label().to_owned(),
            out_finished: Some(out_finished),
            in_prepared: Some(in_prepared),
        });
    } else {
        return false;
    }

    let settings = state
        .settings
        .read()
        .ok()
        .map(|s| s.snapshot().tabs.layout)
        .unwrap_or_default();
    let vertical = matches!(
        settings,
        crate::settings::model::TabLayout::Sidebar
            | crate::settings::model::TabLayout::SidebarHover
            | crate::settings::model::TabLayout::Command
    );
    let direction = state
        .tabs
        .lock()
        .ok()
        .map(|manager| {
            let snapshot = manager.snapshot();
            let old = snapshot
                .tabs
                .iter()
                .position(|tab| tab.webview_label == previous.label());
            let new = snapshot
                .tabs
                .iter()
                .position(|tab| tab.webview_label == next.label());
            if matches!((old, new), (Some(old), Some(new)) if new < old) {
                -1
            } else {
                1
            }
        })
        .unwrap_or(1);
    let background = tab_motion_background(window, state);

    let _ = layout_webviews(window);
    let prepared = dispatch_tab_motion(
        next,
        generation,
        "prepare",
        direction,
        vertical,
        &background,
    );
    if prepared.is_err() || next.show().is_err() {
        return false;
    }
    // Finish the outgoing animation only once the destination has confirmed
    // its initial frame. If it fails, the previous page stays visible.
    let transition = async {
        if !wait_for_entry.await.unwrap_or(false)
            || state.tab_transition_gen.load(Ordering::SeqCst) != generation
            || dispatch_tab_motion(
                previous,
                generation,
                "exit",
                direction,
                vertical,
                &background,
            )
            .is_err()
        {
            return false;
        }
        wait_for_exit.await.unwrap_or(false)
    };
    tokio::time::timeout(Duration::from_millis(400), transition)
        .await
        .unwrap_or(false)
}

fn tab_motion_background(window: &Window, state: &AppState) -> String {
    resolved_theme(window, state)
        .and_then(|theme| theme.tokens.get("--color-bg-solid").cloned())
        .unwrap_or_else(|| "#0f0f0f".to_string())
}

pub(crate) async fn prepare_loaded_tab_entry(
    window: &Window,
    state: &AppState,
    webview: &tauri::Webview,
) -> Option<u64> {
    let (send, receive) = oneshot::channel();
    let generation = {
        let mut pending = state.tab_transition.lock().ok()?;
        let change = pending.as_mut()?;
        if change.incoming != webview.label()
            || change.outgoing.is_some()
            || change.in_prepared.is_some()
        {
            return None;
        }
        change.in_prepared = Some(send);
        change.generation
    };
    let bg = tab_motion_background(window, state);
    let queued = dispatch_tab_motion(webview, generation, "prepare", 1, true, &bg).is_ok();
    let ready = queued
        && matches!(
            tokio::time::timeout(Duration::from_millis(220), receive).await,
            Ok(Ok(true))
        );
    if let Ok(mut pending) = state.tab_transition.lock() {
        if pending
            .as_ref()
            .is_some_and(|change| change.generation == generation)
        {
            *pending = None;
        }
    }
    if ready && state.tab_transition_gen.load(Ordering::SeqCst) == generation {
        return Some(generation);
    }
    finish_tab_motion(webview, generation, false);
    None
}

fn resolved_theme(window: &Window, state: &AppState) -> Option<crate::theme::model::ResolvedTheme> {
    let system_dark = matches!(window.theme(), Ok(tauri::Theme::Dark));
    let theme_settings = state
        .settings
        .read()
        .ok()
        .map(|s| s.snapshot().theme)
        .unwrap_or_default();
    ThemeService::resolve(&theme_settings, system_dark)
        .or_else(|_| ThemeService::resolve(&ThemeSettings::default(), system_dark))
        .ok()
}

fn emit_tabs_snapshot(window: &Window, snapshot: &TabSessionSnapshot) {
    let _ = window.app_handle().emit("tabs://updated", snapshot);
}

fn sync_active_tab_ui(window: &Window, state: &AppState, tab: &TabState) {
    let app = window.app_handle();
    let _ = app.emit(
        "youtube://nav-state",
        YoutubeNavState {
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
        },
    );
    if let Some(webview) = window.get_webview(&tab.webview_label) {
        let _ = webview.eval(
            "if (window.__ytdesktopRequestAuthSnapshot) window.__ytdesktopRequestAuthSnapshot(); if (window.__ytdesktopReportNavState) window.__ytdesktopReportNavState();",
        );
    }
    if let Ok(media) = state.media_by_tab.lock() {
        if let Some(player) = media.get(&tab.id).and_then(|m| m.last_player.as_ref()) {
            let _ = app.emit(crate::core::events::PLAYER_UPDATE, player);
        }
    }
}

async fn ensure_tab_webview(window: &Window, state: &AppState, tab: &TabState) -> AppResult<()> {
    if tab.needs_reload {
        if let Ok(mut painted) = state.painted_webviews.lock() {
            painted.remove(&tab.webview_label);
        }
        if let Some(existing) = window.get_webview(&tab.webview_label) {
            let _ = existing.close();
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }
    if window.get_webview(&tab.webview_label).is_none() {
        let theme = resolved_theme(window, state);
        let mut last_error = None;
        for attempt in 0..8 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            match create_tab_webview(window, tab, theme.as_ref()) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        if let Ok(mut manager) = state.tabs.lock() {
            if let Some(entry) = manager.tab_by_id_mut(&tab.id) {
                entry.sleeping = false;
                entry.needs_reload = false;
                let _ = manager.save();
            }
        }
    }
    Ok(())
}

fn sync_active_visibility(window: &Window, state: &AppState, label: &str) {
    if let Some(wv) = window.get_webview(label) {
        if state.youtube_visible.load(Ordering::SeqCst) {
            let _ = wv.show();
        } else {
            let _ = wv.hide();
        }
    }
}

fn is_current_transition(
    window: &Window,
    state: &AppState,
    generation: u64,
    target: &TabState,
) -> bool {
    state.tab_transition_gen.load(Ordering::SeqCst) == generation
        && active_youtube_label(window.app_handle()) == target.webview_label
}

async fn switch_active_surface(
    window: &Window,
    state: &AppState,
    prev_label: Option<String>,
    target: &TabState,
) -> AppResult<()> {
    let (generation, interrupted) = {
        let mut pending = state
            .tab_transition
            .lock()
            .map_err(|_| AppError::State("tab transition unavailable".into()))?;
        if active_youtube_label(window.app_handle()) != target.webview_label {
            return Ok(());
        }
        let generation = state.tab_transition_gen.fetch_add(1, Ordering::SeqCst) + 1;
        (generation, pending.take())
    };
    let prev_label = interrupted
        .as_ref()
        .and_then(|change| change.outgoing.clone())
        .or(prev_label);
    if let Some(change) = interrupted {
        stop_tab_motion(window, change);
    }
    let yt_visible = state.youtube_visible.load(Ordering::SeqCst);
    let already_ready = !target.needs_reload
        && window.get_webview(&target.webview_label).is_some()
        && state
            .painted_webviews
            .lock()
            .map(|set| set.contains(&target.webview_label))
            .unwrap_or(false);

    state.sidebar_peek.store(false, Ordering::SeqCst);
    let _ = window.app_handle().emit("tabs://sidebar-peek", false);

    if already_ready {
        if let Some(next) = window.get_webview(&target.webview_label) {
            let _ = sync_youtube_webview_bounds(window, &next);
            let motion_enabled = yt_visible
                && !state.youtube_loading.load(Ordering::SeqCst)
                && !state.launcher_route_active.load(Ordering::SeqCst)
                && !window.is_minimized().unwrap_or(false)
                && state
                    .settings
                    .read()
                    .map(|s| s.snapshot().theme.motion)
                    .unwrap_or(true);
            let previous = prev_label
                .as_deref()
                .filter(|label| *label != target.webview_label)
                .and_then(|label| window.get_webview(label));
            let animated = if let Some(previous) = previous.as_ref().filter(|_| motion_enabled) {
                prepare_tab_motion(window, state, generation, previous, &next).await
            } else {
                false
            };

            if let Ok(mut pending) = state.tab_transition.lock() {
                if pending
                    .as_ref()
                    .is_some_and(|change| change.generation == generation)
                {
                    *pending = None;
                }
            }
            if !is_current_transition(window, state, generation, target) {
                finish_tab_motion(&next, generation, false);
                if let Some(previous) = previous {
                    finish_tab_motion(&previous, generation, false);
                }
                return Ok(());
            }

            if motion_enabled && !animated {
                finish_tab_motion(&next, generation, false);
            }
            sync_active_visibility(window, state, &target.webview_label);
            if let Ok(mut loading_target) = state.loading_target_label.lock() {
                *loading_target = None;
            }
            state.youtube_ready.store(true, Ordering::SeqCst);
            let was_loading = state.youtube_loading.swap(false, Ordering::SeqCst);
            let _ = layout_webviews(window);
            for background in window.webviews() {
                let label = background.label();
                if label != target.webview_label && (label == "yt" || label.starts_with("yt-tab-"))
                {
                    let _ = background.hide();
                }
            }
            if let Some(previous) = previous.filter(|_| motion_enabled) {
                finish_tab_motion(&previous, generation, false);
            }
            if animated {
                finish_tab_motion(&next, generation, true);
            }
            if yt_visible
                && !state.launcher_route_active.load(Ordering::SeqCst)
                && !state.ui_elevated.load(Ordering::SeqCst)
            {
                let _ = next.set_focus();
            }
            if was_loading {
                let _ = window
                    .app_handle()
                    .emit(crate::core::events::YOUTUBE_LOADING, false);
            }
        }
    } else {
        if prev_label
            .as_deref()
            .is_some_and(|label| label != target.webview_label)
            && yt_visible
            && !window.is_minimized().unwrap_or(false)
            && state
                .settings
                .read()
                .map(|s| s.snapshot().theme.motion)
                .unwrap_or(true)
        {
            if let Ok(mut pending) = state.tab_transition.lock() {
                if state.tab_transition_gen.load(Ordering::SeqCst) == generation {
                    *pending = Some(NativeTabTransition {
                        generation,
                        outgoing: None,
                        incoming: target.webview_label.clone(),
                        out_finished: None,
                        in_prepared: None,
                    });
                }
            }
        }
        crate::window::layout::begin_youtube_surface_load(window, state, &target.webview_label);
        ensure_tab_webview(window, state, target).await?;
        if !is_current_transition(window, state, generation, target) {
            return Ok(());
        }
        sync_active_visibility(window, state, &target.webview_label);
        let _ = layout_webviews(window);
        if let Some(webview) = window.get_webview(&target.webview_label) {
            let _ = webview.eval(
                "window.__ytdesktopReportSurfacePainted && window.__ytdesktopReportSurfacePainted();",
            );
        }
    }

    if !is_current_transition(window, state, generation, target) {
        return Ok(());
    }
    sync_active_tab_ui(window, state, target);
    if state.launcher_route_active.load(Ordering::SeqCst) {
        let _ = window.app_handle().emit("app://navigate", "home");
    }
    Ok(())
}

fn close_webview_and_clear(window: &Window, state: &AppState, label: &str) {
    if let Ok(mut painted) = state.painted_webviews.lock() {
        painted.remove(label);
    }
    if let Some(wv) = window.get_webview(label) {
        #[cfg(windows)]
        crate::window::webview_popups::unwatch_webview(&wv);
        let _ = wv.close();
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockContextMenuEvent {
    pub tab_id: String,
    pub x: f64,
    pub y: f64,
}

#[tauri::command]
pub fn set_tab_dock_width(
    window: Window,
    state: State<'_, AppState>,
    width: f64,
) -> AppResult<()> {
    let clamped = (width.ceil() as u32).clamp(120, 2400);
    let prev = state.dock_width.swap(clamped, Ordering::SeqCst);
    if prev != clamped {
        let _ = layout_webviews(&window);
    }
    Ok(())
}

#[tauri::command]
pub fn tab_open_context_menu(
    window: Window,
    tab_id: String,
    x: f64,
    y: f64,
) -> AppResult<()> {
    let (dock_pos, _) = crate::window::layout::tab_dock_bounds(&window)?;
    let _ = window.app_handle().emit(
        "tabs://open-context-menu",
        DockContextMenuEvent {
            tab_id,
            x: dock_pos.x + x,
            y: dock_pos.y + y,
        },
    );
    Ok(())
}

#[tauri::command]
pub fn tabs_snapshot(state: State<'_, AppState>) -> AppResult<TabSessionSnapshot> {
    let manager = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?;
    Ok(manager.snapshot())
}

#[tauri::command]
pub async fn tab_create(
    window: Window,
    state: State<'_, AppState>,
    isolated: Option<bool>,
    url: Option<String>,
    activate: Option<bool>,
) -> AppResult<TabSessionSnapshot> {
    let activate = activate.unwrap_or(true);
    let default_isolated = state
        .settings
        .read()
        .map(|s| s.snapshot().tabs.default_isolated)
        .unwrap_or(false);
    let isolated = isolated.unwrap_or(default_isolated);

    let prev_active_label = state
        .tabs
        .lock()
        .ok()
        .and_then(|m| m.active_tab().map(|t| t.webview_label.clone()));

    let (tab, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let tab = manager.create_tab(isolated, url, activate)?;
        (tab, manager.snapshot())
    };
    emit_tabs_snapshot(&window, &snapshot);

    if activate {
        switch_active_surface(&window, &state, prev_active_label, &tab).await?;
    }

    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub async fn tab_activate(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
) -> AppResult<TabSessionSnapshot> {
    let prev_label = state
        .tabs
        .lock()
        .ok()
        .and_then(|m| m.active_tab().map(|t| t.webview_label.clone()));

    let (tab, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let tab = manager.activate_tab(&tab_id)?;
        (tab, manager.snapshot())
    };
    emit_tabs_snapshot(&window, &snapshot);

    switch_active_surface(&window, &state, prev_label, &tab).await?;

    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub async fn tab_close(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
) -> AppResult<TabSessionSnapshot> {
    let (was_active_label, outcome, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let was_active_label = manager.active_tab().map(|t| t.webview_label.clone());
        let outcome = manager.close_tab(&tab_id)?;
        (was_active_label, outcome, manager.snapshot())
    };
    emit_tabs_snapshot(&window, &snapshot);

    match outcome {
        CloseTabOutcome::Closed {
            closed,
            next_active,
        } => {
            if let Ok(mut media) = state.media_by_tab.lock() {
                media.remove(&closed.id);
            }
            if let Ok(mut active_rpc) = state.active_rpc_tab_id.lock() {
                if active_rpc.as_deref() == Some(closed.id.as_str()) {
                    *active_rpc = None;
                }
            }
            let closed_was_active =
                was_active_label.as_deref() == Some(closed.webview_label.as_str());
            if closed_was_active {
                switch_active_surface(
                    &window,
                    &state,
                    Some(closed.webview_label.clone()),
                    &next_active,
                )
                .await?;
            }
            close_webview_and_clear(&window, &state, &closed.webview_label);
        }
        CloseTabOutcome::ResetSingle(tab) => {
            if let Ok(mut media) = state.media_by_tab.lock() {
                media.remove(&tab.id);
            }
            if let Some(wv) = window.get_webview(&tab.webview_label) {
                let _ = wv.eval("location.href = 'https://www.youtube.com';");
            }
            sync_active_tab_ui(&window, &state, &tab);
        }
    }

    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub async fn tab_close_others(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
) -> AppResult<TabSessionSnapshot> {
    let prev_label = state
        .tabs
        .lock()
        .ok()
        .and_then(|m| m.active_tab().map(|t| t.webview_label.clone()));

    let (closed, active, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let (closed, active) = manager.close_other_tabs(&tab_id)?;
        (closed, active, manager.snapshot())
    };
    emit_tabs_snapshot(&window, &snapshot);

    switch_active_surface(&window, &state, prev_label, &active).await?;

    for item in closed {
        if let Ok(mut media) = state.media_by_tab.lock() {
            media.remove(&item.id);
        }
        close_webview_and_clear(&window, &state, &item.webview_label);
    }

    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub async fn tab_reopen_closed(
    window: Window,
    state: State<'_, AppState>,
) -> AppResult<TabSessionSnapshot> {
    let prev_label = state
        .tabs
        .lock()
        .ok()
        .and_then(|m| m.active_tab().map(|t| t.webview_label.clone()));

    let (reopened, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let reopened = manager.reopen_last_closed()?;
        (reopened, manager.snapshot())
    };
    emit_tabs_snapshot(&window, &snapshot);

    if let Some(tab) = reopened {
        switch_active_surface(&window, &state, prev_label, &tab).await?;
    }

    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub fn tab_reorder(
    window: Window,
    state: State<'_, AppState>,
    ordered_ids: Vec<String>,
) -> AppResult<TabSessionSnapshot> {
    let snapshot = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        manager.reorder_tabs(&ordered_ids)?;
        manager.snapshot()
    };
    emit_tabs_snapshot(&window, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub fn tab_set_pinned(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
    pinned: bool,
) -> AppResult<TabSessionSnapshot> {
    let snapshot = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        manager.set_pinned(&tab_id, pinned)?;
        manager.snapshot()
    };
    emit_tabs_snapshot(&window, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn tab_set_muted(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
    muted: bool,
) -> AppResult<TabSessionSnapshot> {
    let (label, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let label = manager.set_muted(&tab_id, muted)?;
        (label, manager.snapshot())
    };
    let _ = set_webview_muted(&window, &label, muted);
    emit_tabs_snapshot(&window, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn tab_duplicate(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
    isolated: Option<bool>,
) -> AppResult<TabSessionSnapshot> {
    let prev_active_label = state
        .tabs
        .lock()
        .ok()
        .and_then(|m| m.active_tab().map(|t| t.webview_label.clone()));

    let (tab, snapshot) = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        let source = manager
            .tab_by_id(&tab_id)
            .ok_or_else(|| AppError::NotFound(format!("tab {tab_id}")))?
            .clone();
        let next_isolated = isolated.unwrap_or(source.isolated);
        let tab = manager.create_tab(next_isolated, Some(source.url), true)?;
        (tab, manager.snapshot())
    };
    emit_tabs_snapshot(&window, &snapshot);

    switch_active_surface(&window, &state, prev_active_label, &tab).await?;

    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub async fn tab_sleep(
    window: Window,
    state: State<'_, AppState>,
    tab_id: String,
) -> AppResult<TabSessionSnapshot> {
    let label = {
        let mut manager = state
            .tabs
            .lock()
            .map_err(|_| AppError::State("tabs unavailable".into()))?;
        if manager.active_tab_id() == tab_id {
            return Err(AppError::Validation("cannot sleep the active tab".into()));
        }
        let tab = manager
            .tab_by_id_mut(&tab_id)
            .ok_or_else(|| AppError::NotFound(format!("tab {tab_id}")))?;
        tab.sleeping = true;
        tab.is_playing = false;
        let label = tab.webview_label.clone();
        manager.save()?;
        label
    };
    if let Ok(mut media) = state.media_by_tab.lock() {
        media.remove(&tab_id);
    }
    if let Ok(mut active_rpc) = state.active_rpc_tab_id.lock() {
        if active_rpc.as_deref() == Some(tab_id.as_str()) {
            *active_rpc = None;
        }
    }
    close_webview_and_clear(&window, &state, &label);
    let snapshot = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    emit_tabs_snapshot(&window, &snapshot);
    let _ = crate::commands::player::reconcile_rpc(window.app_handle(), &state);
    let latest = state
        .tabs
        .lock()
        .map_err(|_| AppError::State("tabs unavailable".into()))?
        .snapshot();
    Ok(latest)
}

#[tauri::command]
pub fn tab_sidebar_peek(
    window: Window,
    state: State<'_, AppState>,
    peek: bool,
) -> AppResult<()> {
    let is_hover_layout = state
        .settings
        .read()
        .map(|s| {
            let tabs = s.snapshot().tabs;
            tabs.enabled && tabs.layout == crate::settings::model::TabLayout::SidebarHover
        })
        .unwrap_or(false);
    let next_peek = peek && is_hover_layout;
    let previous = state.sidebar_peek.swap(next_peek, Ordering::SeqCst);
    if previous == next_peek {
        return Ok(());
    }
    if next_peek {
        layout_webviews(&window)?;
        let _ = window.app_handle().emit("tabs://sidebar-peek", true);
    } else {
        let _ = window.app_handle().emit("tabs://sidebar-peek", false);
        let win = window.clone();
        let app = window.app_handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(260)).await;
            let still_hidden = app
                .try_state::<AppState>()
                .map(|s| !s.sidebar_peek.load(Ordering::SeqCst))
                .unwrap_or(true);
            if still_hidden {
                let _ = crate::window::layout::layout_webviews(&win);
            }
        });
    }
    Ok(())
}

#[tauri::command]
pub fn tab_dock_peek(
    window: Window,
    state: State<'_, AppState>,
    peek: bool,
) -> AppResult<()> {
    let is_floating = state
        .settings
        .read()
        .map(|s| {
            let tabs = s.snapshot().tabs;
            tabs.enabled && tabs.layout == crate::settings::model::TabLayout::Floating
        })
        .unwrap_or(false);
    let next_peek = peek && is_floating;
    let previous = state.dock_peek.swap(next_peek, Ordering::SeqCst);
    if previous == next_peek {
        return Ok(());
    }
    let _ = window.app_handle().emit("tabs://dock-peek", next_peek);
    if next_peek {
        layout_webviews(&window)?;
    } else {
        let win = window.clone();
        let app = window.app_handle().clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(260)).await;
            let still_hidden = app
                .try_state::<AppState>()
                .map(|s| !s.dock_peek.load(Ordering::SeqCst))
                .unwrap_or(true);
            if still_hidden {
                let _ = crate::window::layout::layout_webviews(&win);
            }
        });
    }
    Ok(())
}

#[tauri::command]
pub fn set_sidebar_width(
    window: Window,
    state: State<'_, AppState>,
    width: u32,
    expanded: Option<bool>,
    persist: Option<bool>,
) -> AppResult<()> {
    let clamped = width.clamp(148, 220);
    state.sidebar_width.store(clamped, Ordering::SeqCst);
    if let Some(exp) = expanded {
        state.sidebar_expanded.store(exp, Ordering::SeqCst);
    }
    if persist.unwrap_or(false) {
        if let Ok(mut store) = state.settings.write() {
            let mut next = store.snapshot();
            next.tabs.sidebar_width = clamped;
            if let Some(exp) = expanded {
                next.tabs.sidebar_expanded = exp;
            }
            let _ = store.replace(next.clone());
            let _ = window
                .app_handle()
                .emit(crate::core::events::SETTINGS_CHANGED, &next);
        }
        let _ = layout_webviews(&window);
    } else if !state.launcher_route_active.load(Ordering::SeqCst) {
        let _ = layout_active_youtube_only(&window);
    }
    Ok(())
}

#[tauri::command]
pub fn tab_open_action_menu(window: Window, state: State<'_, AppState>) -> AppResult<()> {
    let enabled = state
        .settings
        .read()
        .map(|s| s.snapshot().tabs.enabled)
        .unwrap_or(true);
    if enabled {
        let _ = window.app_handle().emit("tabs://open-action-menu", true);
    }
    Ok(())
}

#[tauri::command]
pub async fn tabs_clear_isolated_data(state: State<'_, AppState>) -> AppResult<u32> {
    let active_isolated_ids: HashSet<String> = state
        .tabs
        .lock()
        .map(|manager| {
            manager
                .snapshot()
                .tabs
                .into_iter()
                .filter(|t| t.isolated)
                .map(|t| t.id)
                .collect()
        })
        .unwrap_or_default();

    let dir = state.paths.isolated_tabs_dir.clone();
    let removed = tokio::task::spawn_blocking(move || -> u32 {
        let mut count = 0u32;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !active_isolated_ids.contains(&name) && std::fs::remove_dir_all(entry.path()).is_ok() {
                    count += 1;
                }
            }
        }
        count
    })
    .await
    .unwrap_or(0);

    Ok(removed)
}
