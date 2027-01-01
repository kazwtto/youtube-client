-- Search uses substring matching on videos. Maintaining a separate full-text
-- index on every playback progress update only amplified writes to the WAL.
DROP TRIGGER IF EXISTS videos_ai;
DROP TRIGGER IF EXISTS videos_ad;
DROP TRIGGER IF EXISTS videos_au;
DROP TABLE IF EXISTS videos_fts;

-- The list and resume queries partition by video, including within a profile.
DROP INDEX IF EXISTS idx_watch_events_watched_at;
DROP INDEX IF EXISTS idx_watch_events_profile_watched;
