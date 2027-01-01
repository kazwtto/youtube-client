use tauri::State;

use crate::core::error::AppResult;
use crate::core::state::AppState;
use crate::history::{HistoryEntry, HistoryQuery};

pub(super) fn valid_video_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn active_profile_id(state: &AppState) -> String {
    let independent = independent_history(state);
    state
        .tabs
        .lock()
        .ok()
        .map(|manager| manager.active_history_scope(independent).to_string())
        .unwrap_or_else(|| crate::tabs::DEFAULT_HISTORY_SCOPE.to_string())
}

fn independent_history(state: &AppState) -> bool {
    state.settings.read().ok().is_some_and(|store| store.snapshot().tabs.independent_history)
}

#[tauri::command]
pub async fn history_list(
    state: State<'_, AppState>,
    mut query: HistoryQuery,
) -> AppResult<Vec<HistoryEntry>> {
    if query.profile_id.is_none() {
        query.profile_id = Some(active_profile_id(&state));
    }
    state.history.list(query).await
}

#[tauri::command]
pub async fn history_resume_position(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    video_id: String,
) -> AppResult<Option<f64>> {
    if !valid_video_id(&video_id) {
        return Err(crate::core::error::AppError::Validation(format!(
            "invalid video id: {video_id}"
        )));
    }

    let independent = independent_history(&state);
    let source_label = webview.label();
    let profile_id = state
        .tabs
        .lock()
        .ok()
        .and_then(|manager| {
            manager
                .tab_by_label(source_label)
                .map(|t| t.history_scope(independent).to_string())
        });
    let profile_id = match profile_id {
        Some(id) => id,
        None if source_label.starts_with("yt-tab-") => return Ok(None),
        None => active_profile_id(&state),
    };

    state.history.resume_position(&video_id, &profile_id).await
}

#[tauri::command]
pub async fn history_clear(
    state: State<'_, AppState>,
    profile_id: Option<String>,
) -> AppResult<()> {
    let resolved = profile_id.unwrap_or_else(|| active_profile_id(&state));
    state.history.clear(Some(&resolved)).await?;

    prune_thumbnails(&state, false).await
}

pub(super) async fn prune_thumbnails(state: &AppState, skip_recent: bool) -> AppResult<()> {
    let retained = state.history.retained_thumbnails().await?;
    let thumbnails = state.paths.thumbnails_dir.clone();
    tokio::task::spawn_blocking(move || {
        if !crate::core::paths::plain_directory(&thumbnails) {
            return Err(std::io::Error::other("invalid thumbnails directory"));
        }
        for entry in std::fs::read_dir(thumbnails)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            // Downloads can precede the transaction that references them.
            if skip_recent && !entry.metadata()?.modified()?.elapsed()
                .is_ok_and(|age| age.as_secs() >= 3600)
            {
                continue;
            }
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if path.extension().is_some_and(|ext| ext == "jpg")
                && valid_video_id(id) && !retained.contains(id)
            {
                std::fs::remove_file(path)?;
            }
        }
        Ok::<_, std::io::Error>(())
    })
    .await
    .map_err(|err| crate::core::error::AppError::Other(err.to_string()))??;

    Ok(())
}

#[tauri::command]
pub async fn history_delete(
    state: State<'_, AppState>,
    id: String,
    profile_id: Option<String>,
) -> AppResult<()> {
    let resolved = profile_id.unwrap_or_else(|| active_profile_id(&state));
    if state.history.delete(&id, Some(&resolved)).await? && valid_video_id(&id) {
        let path = state.paths.thumbnails_dir.join(format!("{id}.jpg"));
        if let Err(error) = tokio::fs::remove_file(path).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error.into());
            }
        }
    }

    Ok(())
}
