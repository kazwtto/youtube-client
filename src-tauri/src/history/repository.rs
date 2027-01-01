use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use tokio::sync::OnceCell;

use crate::core::error::{AppError, AppResult};
use crate::rpc::model::now_millis;

use super::model::{HistoryEntry, HistoryQuery, WatchEventInput};

/// SQLite history repository. `SqlitePool` is cloneable and thread-safe.
#[derive(Clone)]
pub struct HistoryRepository {
    path: std::path::PathBuf,
    pool: Arc<OnceCell<SqlitePool>>,
}

impl HistoryRepository {
    /// Defers opening SQLite and applying migrations until history is first used.
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            pool: Arc::new(OnceCell::new()),
        }
    }

    /// Compatibility constructor; database work is lazy despite being async.
    pub async fn connect(path: &Path) -> AppResult<Self> {
        Ok(Self::new(path))
    }

    async fn pool(&self) -> AppResult<&SqlitePool> {
        self.pool
            .get_or_try_init(|| async {
                let options = SqliteConnectOptions::new()
                    .filename(&self.path)
                    .create_if_missing(true)
                    .foreign_keys(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .pragma("wal_autocheckpoint", "128")
                    .pragma("journal_size_limit", "524288")
                    .synchronous(SqliteSynchronous::Normal)
                    .busy_timeout(Duration::from_secs(5));

                let pool = SqlitePoolOptions::new()
                    .max_connections(3)
                    .connect_with(options)
                    .await?;

                sqlx::migrate!("./src/history/migrations")
                    .run(&pool)
                    .await
                    .map_err(|error| AppError::Database(error.to_string()))?;

                Self::compact_if_needed(&pool).await;
                Ok(pool)
            })
            .await
    }

    async fn compact_if_needed(pool: &SqlitePool) {
        // Reclaim space after a migration or bulk deletion, never on progress writes.
        // A busy database or a full disk must not prevent history from opening.
        let pages = sqlx::query_as::<_, (i64, i64)>(
            "SELECT freelist_count, page_count FROM pragma_freelist_count, pragma_page_count",
        )
        .fetch_one(pool)
        .await;
        if let Ok((free, total)) = pages {
            if free >= 8 && free * 5 >= total {
                let _ = sqlx::query("VACUUM").execute(pool).await;
            }
        }
    }

    /// Manual maintenance also releases WAL space when no reader needs it.
    pub async fn optimize_storage(&self) -> AppResult<()> {
        if !self.path.try_exists()? {
            return Ok(());
        }
        let pool = self.pool().await?;
        let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
            .fetch_one(pool)
            .await?;
        if free > 0 {
            sqlx::query("VACUUM").execute(pool).await?;
        }
        let (busy, _, _) = sqlx::query_as::<_, (i64, i64, i64)>("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(pool)
            .await?;
        if busy != 0 {
            return Err(AppError::Database("history is busy".into()));
        }
        Ok(())
    }

    /// Lists history aggregated by video, with optional title/channel search and profile scope.
    pub async fn list(&self, query: HistoryQuery) -> AppResult<Vec<HistoryEntry>> {
        let pool = self.pool().await?;
        let limit = query.limit.clamp(1, 500);
        let offset = query.offset.max(0);
        let trimmed_search = query.search.trim();
        let has_search = !trimmed_search.is_empty();
        let search = format!("%{trimmed_search}%");
        let profile_filter = query
            .profile_id
            .as_deref()
            .filter(|id| !id.is_empty() && *id != "all")
            .unwrap_or("default");
        let all_profiles = query.profile_id.as_deref() == Some("all");

        let rows = if !has_search && !all_profiles {
            sqlx::query_as::<_, HistoryEntry>(
                r#"
                WITH ranked AS (
                    SELECT w.video_id,
                           w.watched_at,
                           w.position_secs,
                           w.watched_secs,
                           ROW_NUMBER() OVER (PARTITION BY w.video_id ORDER BY w.watched_at DESC, w.id DESC) AS rn,
                           COUNT(*) OVER (PARTITION BY w.video_id) AS watch_count
                    FROM watch_events w
                    WHERE w.profile_id = ?1
                )
                SELECT v.id AS id,
                       v.title AS title,
                       v.channel AS channel,
                       v.duration_secs AS duration_secs,
                       v.thumbnail_path AS thumbnail_path,
                       r.watched_at AS last_watched_at,
                       r.watch_count AS watch_count,
                       r.position_secs AS position_secs,
                       r.watched_secs AS watched_secs
                FROM ranked r
                JOIN videos v ON v.id = r.video_id
                WHERE r.rn = 1
                ORDER BY r.watched_at DESC
                LIMIT ?2 OFFSET ?3
                "#,
            )
            .bind(profile_filter)
            .bind(limit)
            .bind(offset)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as::<_, HistoryEntry>(
                r#"
                WITH ranked AS (
                    SELECT w.video_id,
                           w.watched_at,
                           w.position_secs,
                           w.watched_secs,
                           ROW_NUMBER() OVER (PARTITION BY w.video_id ORDER BY w.watched_at DESC, w.id DESC) AS rn,
                           COUNT(*) OVER (PARTITION BY w.video_id) AS watch_count
                    FROM watch_events w
                    WHERE (?4 OR w.profile_id = ?5)
                )
                SELECT v.id AS id,
                       v.title AS title,
                       v.channel AS channel,
                       v.duration_secs AS duration_secs,
                       v.thumbnail_path AS thumbnail_path,
                       r.watched_at AS last_watched_at,
                       r.watch_count AS watch_count,
                       r.position_secs AS position_secs,
                       r.watched_secs AS watched_secs
                FROM ranked r
                JOIN videos v ON v.id = r.video_id
                WHERE r.rn = 1
                  AND (?1 = '%%' OR v.title LIKE ?1 OR v.channel LIKE ?1)
                ORDER BY r.watched_at DESC
                LIMIT ?2 OFFSET ?3
                "#,
            )
            .bind(&search)
            .bind(limit)
            .bind(offset)
            .bind(all_profiles)
            .bind(profile_filter)
            .fetch_all(pool)
            .await?
        };

        Ok(rows)
    }

    /// Returns the latest useful resume point for a video within a profile.
    pub async fn resume_position(&self, video_id: &str, profile_id: &str) -> AppResult<Option<f64>> {
        let pool = self.pool().await?;
        let progress = sqlx::query_as::<_, (f64, Option<f64>)>(
            r#"
            SELECT latest.position_secs, v.duration_secs
            FROM watch_events latest
            JOIN videos v ON v.id = latest.video_id
            WHERE latest.video_id = ?1 AND latest.profile_id = ?2
            ORDER BY latest.watched_at DESC, latest.id DESC
            LIMIT 1
            "#,
        )
        .bind(video_id)
        .bind(profile_id)
        .fetch_optional(pool)
        .await?;

        let Some((position, duration)) = progress else {
            return Ok(None);
        };
        if !position.is_finite() || position < 2.0 {
            return Ok(None);
        }
        if duration.is_some_and(|duration| position >= duration - 5.0) {
            return Ok(None);
        }

        Ok(Some(position))
    }

    /// Records a playback event, updating the video metadata.
    pub async fn record(&self, event: WatchEventInput) -> AppResult<()> {
        let pool = self.pool().await?;
        let watched_at = event.watched_at.unwrap_or_else(now_millis);
        let mut tx = pool.begin().await?;

        sqlx::query(
            r#"
            INSERT INTO videos (id, title, channel, duration_secs, thumbnail_path, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                channel = excluded.channel,
                duration_secs = excluded.duration_secs,
                thumbnail_path = COALESCE(excluded.thumbnail_path, videos.thumbnail_path),
                updated_at = excluded.updated_at
            "#,
        )
        .bind(&event.video_id)
        .bind(&event.title)
        .bind(&event.channel)
        .bind(event.duration_secs)
        .bind(&event.thumbnail_url)
        .bind(watched_at)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO watch_events (video_id, watched_at, position_secs, completed, watched_secs, session_key, profile_id)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
        )
        .bind(&event.video_id)
        .bind(watched_at)
        .bind(event.position_secs.unwrap_or_default())
        .bind(false)
        .bind(event.watched_secs.unwrap_or_default())
        .bind(&event.session_key)
        .bind(&event.profile_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(())
    }

    /// Updates progress for the active playback session.
    pub async fn update_progress(&self, event: WatchEventInput) -> AppResult<()> {
        let pool = self.pool().await?;
        let Some(session_key) = event.session_key.as_deref() else {
            return Err(AppError::Validation("watch session key is missing".into()));
        };
        let mut tx = pool.begin().await?;
        let watched_at = now_millis();

        sqlx::query(
            r#"
            UPDATE videos SET title = ?1, channel = ?2,
                duration_secs = COALESCE(?3, duration_secs),
                thumbnail_path = COALESCE(thumbnail_path, ?4), updated_at = ?5
            WHERE id = ?6 AND (title IS NOT ?1 OR channel IS NOT ?2
                OR duration_secs IS NOT COALESCE(?3, duration_secs)
                OR (thumbnail_path IS NULL AND ?4 IS NOT NULL))
            "#,
        )
        .bind(&event.title)
        .bind(&event.channel)
        .bind(event.duration_secs)
        .bind(&event.thumbnail_url)
        .bind(watched_at)
        .bind(&event.video_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "UPDATE watch_events SET position_secs = ?1, watched_secs = ?2 WHERE session_key = ?3",
        )
        .bind(event.position_secs.unwrap_or_default())
        .bind(event.watched_secs.unwrap_or_default())
        .bind(session_key)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(())
    }

    /// Adds imported browser history without duplicating videos already saved.
    pub async fn import_browser_history(&self, events: Vec<WatchEventInput>) -> AppResult<usize> {
        let pool = self.pool().await?;
        let mut tx = pool.begin().await?;
        let mut imported = 0;

        for event in events {
            let watched_at = event.watched_at.unwrap_or_else(now_millis);
            sqlx::query(
                r#"
                INSERT INTO videos (id, title, channel, duration_secs, thumbnail_path, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(id) DO NOTHING
                "#,
            )
            .bind(&event.video_id)
            .bind(&event.title)
            .bind(&event.channel)
            .bind(event.duration_secs)
            .bind(&event.thumbnail_url)
            .bind(watched_at)
            .execute(&mut *tx)
            .await?;

            let inserted = sqlx::query(
                "INSERT INTO watch_events (video_id, watched_at, profile_id)
                 SELECT ?1, ?2, ?3 WHERE NOT EXISTS (
                     SELECT 1 FROM watch_events WHERE video_id = ?1 AND profile_id = ?3
                 )",
            )
            .bind(&event.video_id)
            .bind(watched_at)
            .bind(&event.profile_id)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                continue;
            }
            imported += 1;
        }

        tx.commit().await?;
        Ok(imported)
    }

    /// Removes a video's events for a profile (or all profiles) and prunes orphan video metadata.
    pub async fn delete(&self, id: &str, profile_id: Option<&str>) -> AppResult<bool> {
        let pool = self.pool().await?;
        if let Some(pid) = profile_id.filter(|value| !value.is_empty() && *value != "all") {
            let mut tx = pool.begin().await?;
            sqlx::query("DELETE FROM watch_events WHERE video_id = ?1 AND profile_id = ?2")
                .bind(id)
                .bind(pid)
                .execute(&mut *tx)
                .await?;
            let deleted = sqlx::query(
                "DELETE FROM videos WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM watch_events WHERE video_id = ?1)",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(deleted.rows_affected() > 0)
        } else {
            let deleted = sqlx::query("DELETE FROM videos WHERE id = ?1")
                .bind(id)
                .execute(pool)
                .await?;
            Ok(deleted.rows_affected() > 0)
        }
    }

    /// Clears history for a profile (or all profiles) and prunes orphan video metadata.
    pub async fn clear(&self, profile_id: Option<&str>) -> AppResult<()> {
        let pool = self.pool().await?;
        if let Some(pid) = profile_id.filter(|value| !value.is_empty() && *value != "all") {
            let mut tx = pool.begin().await?;
            sqlx::query("DELETE FROM watch_events WHERE profile_id = ?1")
                .bind(pid)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM videos WHERE NOT EXISTS (SELECT 1 FROM watch_events WHERE video_id = videos.id)",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        } else {
            // Foreign keys cascade to watch_events within the same statement.
            sqlx::query("DELETE FROM videos")
                .execute(pool)
                .await?;
        }
        Self::compact_if_needed(pool).await;
        Ok(())
    }

    pub async fn retained_thumbnails(&self) -> AppResult<std::collections::HashSet<String>> {
        let ids = sqlx::query_scalar::<_, String>("SELECT id FROM videos")
            .fetch_all(self.pool().await?)
            .await?;
        Ok(ids.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::model::{HistoryQuery, WatchEventInput};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ytdesktop-history-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("history.db")
    }

    fn event(
        video_id: &str,
        title: &str,
        channel: &str,
        thumbnail: Option<&str>,
        watched_at: i64,
    ) -> WatchEventInput {
        WatchEventInput {
            video_id: video_id.into(),
            title: title.into(),
            channel: channel.into(),
            duration_secs: Some(120.0),
            thumbnail_url: thumbnail.map(str::to_string),
            watched_at: Some(watched_at),
            position_secs: None,
            watched_secs: None,
            session_key: None,
            profile_id: "default".into(),
        }
    }

    #[tokio::test]
    async fn optimize_reclaims_free_pages_without_losing_history() -> AppResult<()> {
        let path = temp_db("optimize");
        let repo = HistoryRepository::new(&path);
        repo.optimize_storage().await?;
        assert!(!path.exists());
        repo.record(event("abc", "Test", "Channel", None, 1_000)).await?;
        let pool = repo.pool().await?;
        sqlx::query("CREATE TABLE scratch AS SELECT zeroblob(262144) AS data")
            .execute(pool).await?;
        sqlx::query("DROP TABLE scratch").execute(pool).await?;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(pool).await?;
        let before = path.metadata()?.len();
        repo.optimize_storage().await?;
        assert!(path.metadata()?.len() < before);
        repo.optimize_storage().await?;
        let rows = repo.list(HistoryQuery::default()).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "abc");
        pool.close().await;
        std::fs::remove_dir_all(path.parent().expect("test directory"))?;
        Ok(())
    }

    #[tokio::test]
    async fn records_and_lists_watch_events() {
        let path = temp_db("roundtrip");
        let repository = HistoryRepository::connect(&path).await.expect("connect");

        repository
            .record(event(
                "abc",
                "First",
                "Channel",
                Some("https://img/1.jpg"),
                1_000,
            ))
            .await
            .expect("record");
        repository
            .record(event("abc", "First updated", "Channel", None, 2_000))
            .await
            .expect("record");

        let rows = repository
            .list(HistoryQuery::default())
            .await
            .expect("list");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "abc");
        assert_eq!(rows[0].title, "First updated");
        assert_eq!(rows[0].channel, "Channel");
        assert_eq!(rows[0].duration_secs, Some(120.0));
        assert_eq!(rows[0].thumbnail_path.as_deref(), Some("https://img/1.jpg"));
        assert_eq!(rows[0].last_watched_at, 2_000);
        assert_eq!(rows[0].watch_count, 2);

        drop(repository);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[tokio::test]
    async fn searches_titles_and_channels() {
        let path = temp_db("search");
        let repository = HistoryRepository::connect(&path).await.expect("connect");

        repository
            .record(event("a", "Rust tutorial", "Code", None, 1_000))
            .await
            .expect("record");
        repository
            .record(event("b", "Gaming", "Rust players", None, 2_000))
            .await
            .expect("record");
        repository
            .record(event("c", "Cooking", "Chef", None, 3_000))
            .await
            .expect("record");

        let rows = repository
            .list(HistoryQuery {
                search: "rust".into(),
                ..Default::default()
            })
            .await
            .expect("list");
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a"]);

        let rows = repository
            .list(HistoryQuery {
                search: "chef".into(),
                ..Default::default()
            })
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "c");

        drop(repository);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[tokio::test]
    async fn deletes_and_clears_history() {
        let path = temp_db("delete");
        let repository = HistoryRepository::connect(&path).await.expect("connect");

        repository
            .record(event("a", "One", "Channel", None, 1_000))
            .await
            .expect("record");
        repository
            .record(event("b", "Two", "Channel", None, 2_000))
            .await
            .expect("record");

        repository.delete("a", None).await.expect("delete");
        let rows = repository
            .list(HistoryQuery::default())
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "b");

        repository.clear(None).await.expect("clear");
        assert!(repository
            .list(HistoryQuery::default())
            .await
            .expect("list")
            .is_empty());

        drop(repository);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[tokio::test]
    async fn import_and_thumbnail_lifetime_are_profile_scoped() -> AppResult<()> {
        let path = temp_db("profile-import");
        let repository = HistoryRepository::new(&path);
        let other = repository.clone();
        let shared = event("abc", "Same", "Channel", None, 1_000);
        let mut isolated = shared.clone();
        isolated.profile_id = "isolated".into();
        repository.record(isolated).await?;
        assert!(other.pool.initialized());
        assert_eq!(other.import_browser_history(vec![shared.clone(), shared]).await?, 1);
        assert!(!repository.delete("abc", Some("default")).await?);
        assert!(repository.retained_thumbnails().await?.contains("abc"));
        assert!(repository.delete("abc", Some("isolated")).await?);
        assert!(repository.retained_thumbnails().await?.is_empty());
        repository.pool().await?.close().await;
        std::fs::remove_dir_all(path.parent().expect("test directory"))?;
        Ok(())
    }

    #[tokio::test]
    async fn isolates_history_by_profile() {
        let path = temp_db("profiles");
        let repository = HistoryRepository::connect(&path).await.expect("connect");

        let mut e1 = event("v1", "Video 1", "Chan", None, 1_000);
        e1.profile_id = "default".into();
        e1.position_secs = Some(42.0);
        repository.record(e1).await.expect("record default");

        let mut e2 = event("v1", "Video 1", "Chan", None, 2_000);
        e2.profile_id = "alt".into();
        e2.position_secs = Some(99.0);
        repository.record(e2).await.expect("record alt");

        assert_eq!(
            repository.resume_position("v1", "default").await.expect("resume"),
            Some(42.0)
        );
        assert_eq!(
            repository.resume_position("v1", "alt").await.expect("resume"),
            Some(99.0)
        );

        repository.delete("v1", Some("default")).await.expect("delete default");
        assert!(repository
            .list(HistoryQuery {
                profile_id: Some("default".into()),
                ..Default::default()
            })
            .await
            .expect("list default")
            .is_empty());
        assert_eq!(
            repository
                .list(HistoryQuery {
                    profile_id: Some("alt".into()),
                    ..Default::default()
                })
                .await
                .expect("list alt")
                .len(),
            1
        );

        drop(repository);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
