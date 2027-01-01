use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use crate::core::error::{AppError, AppResult};
use crate::rpc::model::now_millis;

use super::model::{TabSessionSnapshot, TabState, DEFAULT_YOUTUBE_URL};

struct DebouncedWriter {
    sender: mpsc::Sender<SessionWrite>,
}

struct SessionWrite {
    snapshot: TabSessionSnapshot,
    flushed: Option<mpsc::Sender<AppResult<()>>>,
}

fn new_history_profile(id: &str) -> String {
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("history-{id}-{}-{time}", std::process::id())
}

fn encode_session(session: &TabSessionSnapshot) -> AppResult<Vec<u8>> {
    let mut value = serde_json::to_value(session)?;
    // These fields describe the current WebView process, never a restored tab.
    if let Some(tabs) = value["tabs"].as_array_mut() {
        for tab in tabs {
            if let Some(fields) = tab.as_object_mut() {
                fields.retain(|key, value| {
                    !value.is_null() && !matches!(key.as_str(),
                        "sleeping" | "needsReload" | "isPlaying" | "canGoBack" | "canGoForward")
                });
            }
        }
    }
    Ok(serde_json::to_vec(&value)?)
}

fn write_session(path: &std::path::Path, session: &TabSessionSnapshot) -> AppResult<()> {
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, encode_session(session)?)?;
    std::fs::rename(temp, path)?;
    Ok(())
}

impl DebouncedWriter {
    fn new(path: PathBuf) -> AppResult<Self> {
        let (sender, receiver) = mpsc::channel::<SessionWrite>();
        std::thread::Builder::new()
            .name("tabs-session-writer".into())
            .spawn(move || {
                while let Ok(mut write) = receiver.recv() {
                    // Coalesce before serialization. A flush runs in the same queue,
                    // so an older pending write cannot overwrite the final state.
                    let deadline = std::time::Instant::now() + Duration::from_millis(220);
                    while write.flushed.is_none() {
                        let wait = deadline.saturating_duration_since(std::time::Instant::now());
                        let Ok(next) = receiver.recv_timeout(wait) else { break };
                        write = next;
                    }
                    let result = write_session(&path, &write.snapshot);
                    if let Some(done) = write.flushed {
                        let _ = done.send(result);
                    } else if let Err(error) = result {
                        eprintln!("Failed to save tabs: {error}");
                    }
                }
            })?;
        Ok(Self { sender })
    }

    fn schedule(&self, write: SessionWrite) -> AppResult<()> {
        self.sender.send(write)
            .map_err(|_| AppError::State("tab session writer unavailable".into()))
    }
}

pub enum CloseTabOutcome {
    Closed {
        closed: TabState,
        next_active: TabState,
    },
    ResetSingle(TabState),
}

pub struct TabManager {
    writer: DebouncedWriter,
    session: TabSessionSnapshot,
    closed_history: Vec<TabState>,
    next_tab_seq: u64,
}

impl TabManager {
    pub fn load(path: PathBuf, initial_url: Option<String>, profile_seq: u64) -> AppResult<Self> {
        let mut session = if path.exists() {
            let raw = std::fs::read_to_string(&path)?;
            match serde_json::from_str::<TabSessionSnapshot>(&raw) {
                Ok(session) => session,
                Err(_) => {
                    let backup = path.with_extension(format!("invalid-{}.json", now_millis()));
                    std::fs::copy(&path, backup)?;
                    TabSessionSnapshot::default()
                }
            }
        } else {
            let mut defaults = TabSessionSnapshot::default();
            if let Some(url) = initial_url {
                if let Some(first) = defaults.tabs.first_mut() {
                    first.url = url;
                }
            }
            defaults
        };

        if session.tabs.is_empty() {
            let mut first = TabState::default();
            first.last_active_at = now_millis();
            session.tabs.push(first);
        }

        for tab in &mut session.tabs {
            if tab.history_profile_id.is_none() {
                tab.history_profile_id = Some(if tab.isolated {
                    tab.id.clone()
                } else {
                    new_history_profile(&tab.id)
                });
            }
            tab.sleeping = tab.id != session.active_tab_id;
            tab.is_playing = false;
            tab.can_go_back = false;
            tab.can_go_forward = false;
            tab.needs_reload = false;
        }

        if !session.tabs.iter().any(|t| t.id == session.active_tab_id) {
            session.active_tab_id = session.tabs[0].id.clone();
        }
        if let Some(active) = session
            .tabs
            .iter_mut()
            .find(|t| t.id == session.active_tab_id)
        {
            active.sleeping = false;
            active.last_active_at = now_millis();
        }

        let next_tab_seq = session
            .tabs
            .iter()
            .flat_map(|t| [t.id.strip_prefix("tab-"), t.webview_label.strip_prefix("yt-tab-")])
            .flatten()
            .filter_map(|value| value.parse::<u64>().ok())
            .chain([profile_seq])
            .max()
            .unwrap_or(1)
            .checked_add(1)
            .ok_or_else(|| AppError::State("tab sequence exhausted".into()))?;

        let writer = DebouncedWriter::new(path)?;
        let manager = Self {
            writer,
            session,
            closed_history: Vec::new(),
            next_tab_seq,
        };
        manager.save_now()?;
        Ok(manager)
    }

    pub fn snapshot(&self) -> TabSessionSnapshot {
        self.session.clone()
    }

    pub fn active_tab_id(&self) -> &str {
        &self.session.active_tab_id
    }

    pub fn active_tab(&self) -> Option<&TabState> {
        self.session
            .tabs
            .iter()
            .find(|t| t.id == self.session.active_tab_id)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TabState> {
        let id = self.session.active_tab_id.clone();
        self.session.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn active_history_scope(&self, independent: bool) -> &str {
        self.active_tab()
            .map(|tab| tab.history_scope(independent))
            .unwrap_or(super::model::DEFAULT_HISTORY_SCOPE)
    }

    pub fn tab_by_id(&self, tab_id: &str) -> Option<&TabState> {
        self.session.tabs.iter().find(|t| t.id == tab_id)
    }

    pub fn tab_by_id_mut(&mut self, tab_id: &str) -> Option<&mut TabState> {
        self.session.tabs.iter_mut().find(|t| t.id == tab_id)
    }

    pub fn tab_by_label(&self, label: &str) -> Option<&TabState> {
        self.session.tabs.iter().find(|t| t.webview_label == label)
    }

    pub fn tab_by_label_mut(&mut self, label: &str) -> Option<&mut TabState> {
        self.session
            .tabs
            .iter_mut()
            .find(|t| t.webview_label == label)
    }

    fn allocate_sequence(&mut self) -> AppResult<u64> {
        let seq = self.next_tab_seq;
        self.next_tab_seq = seq.checked_add(1)
            .ok_or_else(|| AppError::State("tab sequence exhausted".into()))?;
        Ok(seq)
    }

    pub fn create_tab(
        &mut self,
        isolated: bool,
        url: Option<String>,
        activate: bool,
    ) -> AppResult<TabState> {
        let seq = self.allocate_sequence()?;
        let id = format!("tab-{seq}");
        let (account_name, account_handle, avatar_url) = if isolated {
            (None, None, None)
        } else {
            self.session
                .tabs
                .iter()
                .find(|t| !t.isolated && (t.account_name.is_some() || t.avatar_url.is_some()))
                .map(|t| {
                    (
                        t.account_name.clone(),
                        t.account_handle.clone(),
                        t.avatar_url.clone(),
                    )
                })
                .unwrap_or((None, None, None))
        };

        let tab = TabState {
            id: id.clone(),
            webview_label: format!("yt-tab-{seq}"),
            isolated,
            history_profile_id: Some(new_history_profile(&id)),
            title: "YouTube".to_string(),
            url: url.unwrap_or_else(|| DEFAULT_YOUTUBE_URL.to_string()),
            thumbnail_url: None,
            account_name,
            account_handle,
            avatar_url,
            pinned: false,
            muted: false,
            sleeping: !activate,
            needs_reload: false,
            can_go_back: false,
            can_go_forward: false,
            is_playing: false,
            last_active_at: now_millis(),
        };

        self.session.tabs.push(tab.clone());
        if activate {
            self.session.active_tab_id = id;
        }
        self.save()?;
        Ok(tab)
    }

    pub fn activate_tab(&mut self, tab_id: &str) -> AppResult<TabState> {
        let exists = self.session.tabs.iter().any(|t| t.id == tab_id);
        if !exists {
            return Err(AppError::NotFound(format!("tab {tab_id}")));
        }
        self.session.active_tab_id = tab_id.to_string();
        let now = now_millis();
        if let Some(tab) = self.tab_by_id_mut(tab_id) {
            tab.last_active_at = now;
            tab.sleeping = false;
        }
        let cloned = self
            .tab_by_id(tab_id)
            .cloned()
            .ok_or_else(|| AppError::NotFound(format!("tab {tab_id}")))?;
        self.save()?;
        Ok(cloned)
    }

    pub fn close_tab(&mut self, tab_id: &str) -> AppResult<CloseTabOutcome> {
        let index = self
            .session
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .ok_or_else(|| AppError::NotFound(format!("tab {tab_id}")))?;

        if self.session.tabs.len() <= 1 {
            let tab = &mut self.session.tabs[0];
            tab.title = "YouTube".to_string();
            tab.url = DEFAULT_YOUTUBE_URL.to_string();
            tab.thumbnail_url = None;
            tab.pinned = false;
            tab.can_go_back = false;
            tab.can_go_forward = false;
            tab.is_playing = false;
            tab.sleeping = false;
            tab.last_active_at = now_millis();
            let cloned = tab.clone();
            self.save()?;
            return Ok(CloseTabOutcome::ResetSingle(cloned));
        }

        let mut closed = self.session.tabs.remove(index);
        closed.is_playing = false;
        self.closed_history.push(closed.clone());
        if self.closed_history.len() > 20 {
            self.closed_history.remove(0);
        }

        if self.session.active_tab_id == tab_id {
            let next_index = index.min(self.session.tabs.len() - 1);
            let next_id = self.session.tabs[next_index].id.clone();
            self.session.active_tab_id = next_id;
        }
        let active_id = self.session.active_tab_id.clone();
        if let Some(active) = self.tab_by_id_mut(&active_id) {
            active.sleeping = false;
            active.last_active_at = now_millis();
        }
        let active_clone = self
            .tab_by_id(&active_id)
            .cloned()
            .ok_or_else(|| AppError::State("active tab missing".into()))?;
        self.save()?;
        Ok(CloseTabOutcome::Closed {
            closed,
            next_active: active_clone,
        })
    }

    pub fn close_other_tabs(&mut self, keep_id: &str) -> AppResult<(Vec<TabState>, TabState)> {
        if self.tab_by_id(keep_id).is_none() {
            return Err(AppError::NotFound(format!("tab {keep_id}")));
        }
        let mut closed = Vec::new();
        let mut remaining = Vec::with_capacity(self.session.tabs.len());
        for mut tab in self.session.tabs.drain(..) {
            if tab.id == keep_id || tab.pinned {
                remaining.push(tab);
            } else {
                tab.is_playing = false;
                self.closed_history.push(tab.clone());
                closed.push(tab);
            }
        }
        while self.closed_history.len() > 20 {
            self.closed_history.remove(0);
        }
        self.session.tabs = remaining;
        self.session.active_tab_id = keep_id.to_string();
        if let Some(active) = self.tab_by_id_mut(keep_id) {
            active.sleeping = false;
            active.last_active_at = now_millis();
        }
        let active_clone = self
            .tab_by_id(keep_id)
            .cloned()
            .ok_or_else(|| AppError::State("active tab missing".into()))?;
        self.save()?;
        Ok((closed, active_clone))
    }

    pub fn reopen_last_closed(&mut self) -> AppResult<Option<TabState>> {
        if self.closed_history.is_empty() {
            return Ok(None);
        }
        let seq = self.allocate_sequence()?;
        let Some(mut last) = self.closed_history.pop() else { return Ok(None) };
        // Keep the original `id` for isolated tabs so reopening restores the same WebView folder and history.
        if !last.isolated {
            last.id = format!("tab-{seq}");
        }
        last.webview_label = format!("yt-tab-{seq}");
        last.sleeping = false;
        last.is_playing = false;
        last.last_active_at = now_millis();
        self.session.active_tab_id = last.id.clone();
        self.session.tabs.push(last.clone());
        self.save()?;
        Ok(Some(last))
    }

    pub fn reorder_tabs(&mut self, ordered_ids: &[String]) -> AppResult<()> {
        let mut next = Vec::with_capacity(self.session.tabs.len());
        for id in ordered_ids {
            if let Some(pos) = self.session.tabs.iter().position(|t| &t.id == id) {
                next.push(self.session.tabs.remove(pos));
            }
        }
        next.append(&mut self.session.tabs);
        next.sort_by_key(|t| !t.pinned);
        self.session.tabs = next;
        self.save()
    }

    pub fn set_pinned(&mut self, tab_id: &str, pinned: bool) -> AppResult<()> {
        let tab = self
            .tab_by_id_mut(tab_id)
            .ok_or_else(|| AppError::NotFound(format!("tab {tab_id}")))?;
        tab.pinned = pinned;
        self.session.tabs.sort_by_key(|t| !t.pinned);
        self.save()
    }

    pub fn set_muted(&mut self, tab_id: &str, muted: bool) -> AppResult<String> {
        let tab = self
            .tab_by_id_mut(tab_id)
            .ok_or_else(|| AppError::NotFound(format!("tab {tab_id}")))?;
        tab.muted = muted;
        let label = tab.webview_label.clone();
        self.save()?;
        Ok(label)
    }

    pub fn mark_inactive_needs_reload(&mut self) {
        let active_id = self.session.active_tab_id.clone();
        for tab in &mut self.session.tabs {
            if tab.id != active_id && !tab.sleeping {
                tab.needs_reload = true;
            }
        }
    }

    pub fn save_now(&self) -> AppResult<()> {
        let (done, receiver) = mpsc::channel();
        self.writer.schedule(SessionWrite {
            snapshot: self.snapshot(),
            flushed: Some(done),
        })?;
        receiver.recv().map_err(|_| AppError::State("tab session flush failed".into()))?
    }

    pub fn save(&self) -> AppResult<()> {
        self.writer.schedule(SessionWrite {
            snapshot: self.snapshot(),
            flushed: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_session_preserves_profiles_and_flushes_latest_change() -> AppResult<()> {
        let dir = std::env::temp_dir().join(format!("yt-tabs-{}-{}", std::process::id(), now_millis()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("tabs.json");
        let mut legacy = TabSessionSnapshot::default();
        legacy.tabs[0].webview_label = "yt-tab-9".into();
        legacy.tabs[0].can_go_back = true;
        legacy.tabs[0].history_profile_id = Some("old-profile".into());
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy)?)?;
        let mut manager = TabManager::load(path.clone(), None, 12)?;
        let tab = manager.create_tab(true, None, true)?;
        assert_eq!(tab.id, "tab-13");
        manager.set_pinned(&tab.id, true)?;
        manager.save_now()?;
        let compact = std::fs::read(&path)?;
        let pretty = serde_json::to_vec_pretty(&manager.snapshot())?;
        println!("session bytes: {} -> {}", pretty.len(), compact.len());
        assert!(compact.len() < pretty.len());
        let restored: TabSessionSnapshot = serde_json::from_slice(&compact)?;
        assert_eq!(restored.active_tab_id, tab.id);
        let pinned = &restored.tabs[0];
        assert!(pinned.pinned);
        assert_eq!(pinned.id, tab.id);
        assert_eq!(pinned.history_profile_id, tab.history_profile_id);
        assert_eq!(restored.tabs[1].history_scope(true), "old-profile");
        assert!(!restored.tabs[1].can_go_back);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
