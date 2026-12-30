//! Self-destruct support: message expiries, the full-trace wipe, and Telegram reconciliation.

use crate::{Store, StoreError, gone_media_pair_key};
use postbox_core::archive::unix_seconds;
use postbox_core::views::normalize_timestamp;
use postbox_core::{ChatKey, MediaKind, Provider, extra_media_id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeSet, HashMap, HashSet};

/// `media_cache` key prefix for video thumbnails (`videothumb-v2:<video sha256>`).
pub const VIDEO_THUMB_CACHE_PREFIX: &str = "videothumb-v2:";
const PREVIEW_MAX_CHARS: usize = 160;

/// Files the caller must unlink after a wipe has committed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WipedMediaArtifacts {
    pub rel_paths: Vec<String>,
    pub orphaned_video_sha256s: Vec<String>,
}

impl WipedMediaArtifacts {
    fn merge(&mut self, other: Self) {
        self.rel_paths.extend(other.rel_paths);
        self.orphaned_video_sha256s
            .extend(other.orphaned_video_sha256s);
    }
}

fn media_label(kind: &str) -> &'static str {
    match MediaKind::parse(kind) {
        Some(MediaKind::Image) => "Photo",
        Some(MediaKind::Gif) => "GIF",
        Some(MediaKind::Video) => "Video",
        Some(MediaKind::Audio) => "Audio",
        Some(MediaKind::Voice) => "Voice message",
        Some(MediaKind::Sticker) => "Sticker",
        Some(MediaKind::Document) => "Document",
        None => "",
    }
}

fn message_preview(body: &str, media_type: Option<&str>) -> String {
    let line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return media_type.map(media_label).unwrap_or_default().to_owned();
    }
    line.chars().take(PREVIEW_MAX_CHARS).collect()
}

/// Removes what the chat row and its side tables still say about a chat with no messages left.
/// A draft with text or a staged image is something the user is writing, so it stays.
fn clear_empty_chat(tx: &Transaction<'_>, chat: &ChatKey) -> Result<(), StoreError> {
    for sql in [
        "UPDATE chats SET last_msg_preview = '', unread_count = 0
         WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
        "DELETE FROM read_watermarks
         WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
        "DELETE FROM pending_reads
         WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
        "DELETE FROM drafts
         WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3
           AND TRIM(text_body) = '' AND staged_image_path IS NULL",
    ] {
        tx.execute(sql, params![chat.provider.as_str(), chat.account, chat.id])?;
    }
    Ok(())
}

/// Points the chat row at the newest message left. When the row already describes a message
/// newer than everything wiped, it is not about a wiped message and is left alone.
fn refresh_chat_after_wipe(
    tx: &Transaction<'_>,
    chat: &ChatKey,
    newest_wiped_secs: Option<i64>,
) -> Result<(), StoreError> {
    let row_ts: Option<String> = tx
        .query_row(
            "SELECT last_msg_ts FROM chats
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
            params![chat.provider.as_str(), chat.account, chat.id],
            |row| row.get(0),
        )
        .optional()?;
    let row_secs = row_ts.as_deref().and_then(unix_seconds);
    if newest_wiped_secs.is_some() && row_secs > newest_wiped_secs {
        return Ok(());
    }

    let newest: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT ts, body, media_type FROM messages
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND deleted = 0
             ORDER BY ts_key DESC, msg_id DESC LIMIT 1",
            params![chat.provider.as_str(), chat.account, chat.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((ts, body, media_type)) = newest else {
        return clear_empty_chat(tx, chat);
    };
    tx.execute(
        "UPDATE chats SET last_msg_preview = ?4, last_msg_ts = ?5
         WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
        params![
            chat.provider.as_str(),
            chat.account,
            chat.id,
            message_preview(&body, media_type.as_deref()),
            normalize_timestamp(&ts),
        ],
    )?;
    Ok(())
}

/// Drops the cache rows for `cache_keys` plus every transcript and video thumbnail that no
/// other cached file still needs.
fn wipe_media_rows(
    tx: &Transaction<'_>,
    cache_keys: &[String],
) -> Result<WipedMediaArtifacts, StoreError> {
    let mut rel_paths = BTreeSet::new();
    let mut shas = BTreeSet::new();
    {
        let mut select =
            tx.prepare("SELECT sha256, rel_path FROM media_cache WHERE cache_key = ?1")?;
        let mut delete = tx.prepare("DELETE FROM media_cache WHERE cache_key = ?1")?;
        for cache_key in cache_keys {
            let found: Option<(String, String)> = select
                .query_row(params![cache_key], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if let Some((sha256, rel_path)) = found {
                delete.execute(params![cache_key])?;
                rel_paths.insert(rel_path);
                if !sha256.is_empty() {
                    shas.insert(sha256);
                }
            }
        }
    }

    let mut artifacts = WipedMediaArtifacts::default();
    for rel_path in rel_paths {
        let shared: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM media_cache WHERE rel_path = ?1)",
            params![rel_path],
            |row| row.get(0),
        )?;
        if !shared {
            artifacts.rel_paths.push(rel_path);
        }
    }
    for sha256 in shas {
        let thumb_key = format!("{VIDEO_THUMB_CACHE_PREFIX}{sha256}");
        let shared: bool = tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM media_cache WHERE sha256 = ?1 AND cache_key != ?2
             )",
            params![sha256, thumb_key],
            |row| row.get(0),
        )?;
        if shared {
            continue;
        }
        tx.execute(
            "DELETE FROM transcripts WHERE media_sha256 = ?1",
            params![sha256],
        )?;
        let thumbs = tx.execute(
            "DELETE FROM media_cache WHERE cache_key = ?1",
            params![thumb_key],
        )?;
        if thumbs > 0 {
            artifacts.orphaned_video_sha256s.push(sha256);
        }
    }
    Ok(artifacts)
}

fn wipe_messages_in_tx(
    tx: &Transaction<'_>,
    chat: &ChatKey,
    msg_ids: &[String],
    media_key_fn: impl Fn(&ChatKey, &str) -> String,
) -> Result<(usize, WipedMediaArtifacts), StoreError> {
    let provider = chat.provider.as_str();
    let mut cache_keys = Vec::new();
    let mut newest_wiped_secs: Option<i64> = None;
    let mut deleted = 0;
    {
        let mut extras_stmt = tx.prepare(
            "SELECT file_index FROM message_media
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND msg_id = ?4",
        )?;
        let mut ts_stmt = tx.prepare(
            "SELECT ts FROM messages
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND msg_id = ?4",
        )?;
        let mut fts_stmt = tx.prepare(
            "DELETE FROM messages_fts WHERE rowid IN (
                 SELECT rowid FROM messages
                 WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND msg_id = ?4
             )",
        )?;
        let mut messages_stmt = tx.prepare(
            "DELETE FROM messages
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND msg_id = ?4",
        )?;
        let mut extras_delete_stmt = tx.prepare(
            "DELETE FROM message_media
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND msg_id = ?4",
        )?;
        let mut gone_stmt = tx.prepare("DELETE FROM gone_media WHERE pair_key = ?1")?;
        let mut played_stmt = tx.prepare("DELETE FROM played_voice WHERE pair_key = ?1")?;
        let mut position_stmt = tx.prepare("DELETE FROM voice_positions WHERE pair_key = ?1")?;

        for msg_id in msg_ids {
            let args = params![provider, chat.account, chat.id, msg_id];
            let file_indexes = extras_stmt
                .query_map(args, |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut media_ids = vec![msg_id.clone()];
            media_ids.extend(
                file_indexes
                    .into_iter()
                    .filter_map(|index| usize::try_from(index).ok())
                    .map(|index| extra_media_id(msg_id, index)),
            );
            let ts: Option<String> = ts_stmt.query_row(args, |row| row.get(0)).optional()?;
            newest_wiped_secs = newest_wiped_secs.max(ts.as_deref().and_then(unix_seconds));

            fts_stmt.execute(args)?;
            deleted += messages_stmt.execute(args)?;
            extras_delete_stmt.execute(args)?;
            for media_id in &media_ids {
                let pair_key = gone_media_pair_key(chat, media_id);
                gone_stmt.execute(params![pair_key])?;
                played_stmt.execute(params![pair_key])?;
                position_stmt.execute(params![pair_key])?;
                cache_keys.push(media_key_fn(chat, media_id));
            }
        }
    }
    let artifacts = wipe_media_rows(tx, &cache_keys)?;
    if deleted > 0 {
        refresh_chat_after_wipe(tx, chat, newest_wiped_secs)?;
    }
    Ok((deleted, artifacts))
}

impl Store {
    pub fn set_chat_ttl_period(&self, chat: &ChatKey, ttl_period: u32) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE chats SET ttl_period = ?4
             WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND ttl_period != ?4",
            params![chat.provider.as_str(), chat.account, chat.id, ttl_period],
        )?;
        Ok(())
    }

    /// The chat's self-destruct timer in seconds, or `0` when it has none or is unknown.
    pub fn get_chat_ttl_period(&self, chat: &ChatKey) -> Result<u32, StoreError> {
        let ttl: Option<u32> = self
            .conn
            .query_row(
                "SELECT ttl_period FROM chats
                 WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
                params![chat.provider.as_str(), chat.account, chat.id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(ttl.unwrap_or(0))
    }

    /// Stores known expiries. `None` never clears an expiry that is already stored.
    pub fn update_message_expiries(
        &mut self,
        chat: &ChatKey,
        expiries: &[(String, Option<i64>)],
    ) -> Result<(), StoreError> {
        if expiries.iter().all(|(_, expires_at)| expires_at.is_none()) {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "UPDATE messages SET expires_at = ?5
                 WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3 AND msg_id = ?4",
            )?;
            for (msg_id, expires_at) in expiries {
                if let Some(expires_at) = expires_at {
                    stmt.execute(params![
                        chat.provider.as_str(),
                        chat.account,
                        chat.id,
                        msg_id,
                        expires_at,
                    ])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every Telegram chat as `(chat, ttl_period, has_cached_messages)`.
    pub fn list_telegram_chats_for_reconcile(
        &self,
    ) -> Result<Vec<(ChatKey, u32, bool)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT c.account_id, c.chat_id, c.ttl_period,
                    EXISTS (SELECT 1 FROM messages m
                            WHERE m.provider = c.provider
                              AND m.account_id = c.account_id
                              AND m.chat_id = c.chat_id)
             FROM chats c
             WHERE c.provider = ?1
             ORDER BY c.last_msg_ts DESC, c.chat_id ASC",
        )?;
        let rows = stmt.query_map(params![Provider::Telegram.as_str()], |row| {
            let chat = ChatKey::new(
                Provider::Telegram,
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
            );
            Ok((chat, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Removes every local trace of `msg_ids` in one transaction. The caller unlinks the files
    /// named in the returned artifacts.
    pub fn wipe_messages_completely(
        &mut self,
        chat: &ChatKey,
        msg_ids: &[String],
        media_key_fn: impl Fn(&ChatKey, &str) -> String,
    ) -> Result<(usize, WipedMediaArtifacts), StoreError> {
        if msg_ids.is_empty() {
            return Ok((0, WipedMediaArtifacts::default()));
        }
        // Immediate: this reads before it writes, and the UI writes on its own connection.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let wiped = wipe_messages_in_tx(&tx, chat, msg_ids, media_key_fn)?;
        tx.commit()?;
        Ok(wiped)
    }

    /// Wipes cached Telegram messages that Telegram no longer has. `live_msg_ids` is the newest
    /// page; a short page is the whole remaining history, a full one only covers messages after
    /// `oldest_live_ts_key`. Messages at that exact second may be live and cut off by the page
    /// limit, because album items share a timestamp.
    pub fn reconcile_telegram_messages(
        &mut self,
        chat: &ChatKey,
        live_msg_ids: &HashSet<String>,
        oldest_live_ts_key: Option<&str>,
        hub_returned_full_page: bool,
        media_key_fn: impl Fn(&ChatKey, &str) -> String,
    ) -> Result<(usize, WipedMediaArtifacts), StoreError> {
        if chat.provider != Provider::Telegram {
            return Ok((0, WipedMediaArtifacts::default()));
        }
        let cached: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT msg_id, ts_key FROM messages
                 WHERE provider = ?1 AND account_id = ?2 AND chat_id = ?3",
            )?;
            let rows = stmt.query_map(
                params![chat.provider.as_str(), chat.account, chat.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let pending: HashSet<String> = self
            .list_outbox_for_chat(chat)?
            .into_iter()
            .map(|record| record.client_id)
            .collect();
        let has_pending = cached.iter().any(|(msg_id, _)| pending.contains(msg_id));
        let stale: Vec<String> = cached
            .into_iter()
            .filter(|(msg_id, ts_key)| {
                let in_range = !hub_returned_full_page
                    || oldest_live_ts_key.is_some_and(|oldest| ts_key.as_str() > oldest);
                in_range && !live_msg_ids.contains(msg_id) && !pending.contains(msg_id)
            })
            .map(|(msg_id, _)| msg_id)
            .collect();
        let wiped = self.wipe_messages_completely(chat, &stale, media_key_fn)?;
        if live_msg_ids.is_empty() && !hub_returned_full_page && !has_pending {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            clear_empty_chat(&tx, chat)?;
            tx.commit()?;
        }
        Ok(wiped)
    }

    /// Wipes every message whose timer has run out. Returns the chats that changed.
    pub fn purge_expired_messages(
        &mut self,
        now_unix: i64,
        media_key_fn: impl Fn(&ChatKey, &str) -> String,
    ) -> Result<(Vec<ChatKey>, WipedMediaArtifacts), StoreError> {
        let mut expired: HashMap<ChatKey, Vec<String>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT provider, account_id, chat_id, msg_id FROM messages
                 WHERE expires_at IS NOT NULL AND expires_at <= ?1",
            )?;
            let mut rows = stmt.query(params![now_unix])?;
            while let Some(row) = rows.next()? {
                let Some(provider) = Provider::parse(&row.get::<_, String>(0)?) else {
                    continue;
                };
                let chat =
                    ChatKey::new(provider, row.get::<_, String>(1)?, row.get::<_, String>(2)?);
                expired.entry(chat).or_default().push(row.get(3)?);
            }
        }
        let mut chats = Vec::with_capacity(expired.len());
        let mut artifacts = WipedMediaArtifacts::default();
        for (chat, msg_ids) in expired {
            let (_, wiped) = self.wipe_messages_completely(&chat, &msg_ids, &media_key_fn)?;
            artifacts.merge(wiped);
            chats.push(chat);
        }
        Ok((chats, artifacts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaCacheEntry;
    use postbox_core::outbox::{OutboxRecord, format_client_id};
    use postbox_core::{Chat, Draft, ExtraMediaItem, Message, ReadStatus};

    const T1: &str = "2026-12-01T10:00:01Z";
    const T2: &str = "2026-12-01T10:00:02Z";
    const T3: &str = "2026-12-01T10:00:03Z";
    const T4: &str = "2026-12-01T10:00:04Z";

    fn telegram(id: &str) -> ChatKey {
        ChatKey::new(Provider::Telegram, "telegram", format!("telegram:u{id}"))
    }

    fn key_fn(chat: &ChatKey, media_id: &str) -> String {
        format!("{}|{media_id}", chat.id)
    }

    fn message(chat: &ChatKey, msg_id: &str, ts: &str, body: &str) -> Message {
        Message {
            chat: chat.clone(),
            msg_id: msg_id.into(),
            sender_id: "u1".into(),
            sender_name: "Karin".into(),
            from_me: false,
            ts: ts.into(),
            body: body.into(),
            reply_to_id: None,
            reply_broadcast: false,
            media_kind: None,
            mime_type: None,
            filename: None,
            file_size: None,
            reactions: Vec::new(),
            read_status: ReadStatus::None,
            deleted: false,
        }
    }

    /// Four messages, `m1` to `m4`, with bodies `body1` to `body4`.
    fn store_with_messages(chat: &ChatKey) -> Store {
        let mut store = Store::open_in_memory().unwrap();
        let row = Chat {
            key: chat.clone(),
            title: "Karin".into(),
            is_group: false,
            archived_local: false,
            archived_remote: false,
            pinned: false,
            unread_count: 2,
            last_msg_ts: T4.into(),
            last_msg_preview: "body4".into(),
            avatar_hash: None,
        };
        store.upsert_chat(&row, 1).unwrap();
        let messages = [
            message(chat, "m1", T1, "body1"),
            message(chat, "m2", T2, "body2"),
            message(chat, "m3", T3, "body3"),
            message(chat, "m4", T4, "body4"),
        ];
        store.upsert_messages_batch(&messages).unwrap();
        store
    }

    fn cache_file(store: &Store, cache_key: &str, sha256: &str, rel_path: &str) {
        let entry = MediaCacheEntry {
            cache_key: cache_key.into(),
            sha256: sha256.into(),
            rel_path: rel_path.into(),
            mime_type: "video/mp4".into(),
            byte_size: 1,
            last_accessed_at: 1,
        };
        store.upsert_media_cache(&entry).unwrap();
    }

    fn ids(msg_ids: &[&str]) -> Vec<String> {
        msg_ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn live(msg_ids: &[&str]) -> HashSet<String> {
        ids(msg_ids).into_iter().collect()
    }

    fn cached_ids(store: &Store, chat: &ChatKey) -> Vec<String> {
        let messages = store.list_messages(chat, 100, None).unwrap();
        messages.into_iter().map(|msg| msg.msg_id).collect()
    }

    fn fts_hits(store: &Store, query: &str) -> usize {
        store.search_messages_fts(query, 10).unwrap().len()
    }

    #[test]
    fn wipe_removes_every_trace_of_a_message() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        let extra_id = extra_media_id("m1", 1);
        let extra = ExtraMediaItem {
            media_id: extra_id.clone(),
            file_index: 1,
            media_kind: MediaKind::Video,
            mime_type: None,
            filename: None,
            file_size: None,
        };
        store
            .upsert_message_extra_media(&chat, "m1", &[extra])
            .unwrap();
        cache_file(&store, &key_fn(&chat, "m1"), "sha-a", "a.mp4");
        cache_file(&store, &key_fn(&chat, &extra_id), "sha-b", "b.mp4");
        let thumb_key = format!("{VIDEO_THUMB_CACHE_PREFIX}sha-b");
        cache_file(&store, &thumb_key, "sha-b", "thumb-b.png");
        store.cache_raw_transcript("sha-a", "en", "x", 1).unwrap();
        store.mark_media_gone(&chat, "m1", 1).unwrap();
        store.mark_media_gone(&chat, &extra_id, 1).unwrap();
        store.mark_voice_played(&chat, "m1", 1).unwrap();
        store
            .save_voice_position(&chat, "m1", 2_000, 60_000, 1)
            .unwrap();

        let (deleted, artifacts) = store
            .wipe_messages_completely(&chat, &ids(&["m1", "m2", "m3", "m4"]), key_fn)
            .unwrap();

        assert_eq!(deleted, 4);
        assert_eq!(artifacts.rel_paths, ids(&["a.mp4", "b.mp4"]));
        assert_eq!(artifacts.orphaned_video_sha256s, ids(&["sha-b"]));
        assert_eq!(fts_hits(&store, "body1"), 0);
        for table in [
            "messages",
            "messages_fts",
            "message_media",
            "gone_media",
            "played_voice",
            "voice_positions",
            "media_cache",
            "transcripts",
        ] {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            let rows: i64 = store.conn.query_row(&sql, [], |row| row.get(0)).unwrap();
            assert_eq!(rows, 0, "{table}");
        }
        let row = store.get_chat(&chat).unwrap().unwrap();
        assert_eq!(row.last_msg_preview, "");
        assert_eq!(row.unread_count, 0);
    }

    #[test]
    fn wipe_keeps_files_another_message_still_uses() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        cache_file(&store, &key_fn(&chat, "m1"), "sha-a", "a.mp4");
        cache_file(&store, &key_fn(&chat, "m2"), "sha-a", "a.mp4");
        let thumb_key = format!("{VIDEO_THUMB_CACHE_PREFIX}sha-a");
        cache_file(&store, &thumb_key, "sha-a", "thumb-a.png");
        store.cache_raw_transcript("sha-a", "en", "x", 1).unwrap();

        let (_, artifacts) = store
            .wipe_messages_completely(&chat, &ids(&["m1"]), key_fn)
            .unwrap();
        assert_eq!(artifacts, WipedMediaArtifacts::default());
        assert!(store.get_transcript_record("sha-a").unwrap().is_some());
        assert!(store.get_media_cache(&thumb_key).unwrap().is_some());

        let (_, artifacts) = store
            .wipe_messages_completely(&chat, &ids(&["m2"]), key_fn)
            .unwrap();
        assert_eq!(artifacts.rel_paths, ids(&["a.mp4"]));
        assert_eq!(artifacts.orphaned_video_sha256s, ids(&["sha-a"]));
        assert!(store.get_transcript_record("sha-a").unwrap().is_none());
        assert!(store.get_media_cache(&thumb_key).unwrap().is_none());
    }

    #[test]
    fn wiping_the_newest_messages_moves_the_preview_back_each_time() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        for (wiped, preview, ts) in [("m4", "body3", T3), ("m3", "body2", T2)] {
            store
                .wipe_messages_completely(&chat, &ids(&[wiped]), key_fn)
                .unwrap();
            let row = store.get_chat(&chat).unwrap().unwrap();
            assert_eq!(row.last_msg_preview, preview);
            assert_eq!(row.last_msg_ts, ts);
        }
    }

    #[test]
    fn wipe_leaves_a_row_about_a_newer_uncached_message_alone() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        let mut row = store.get_chat(&chat).unwrap().unwrap();
        row.last_msg_ts = "2026-12-02T10:00:00Z".into();
        row.last_msg_preview = "just arrived".into();
        store.upsert_chat(&row, 2).unwrap();

        store
            .wipe_messages_completely(&chat, &ids(&["m1", "m2", "m3", "m4"]), key_fn)
            .unwrap();
        let after = store.get_chat(&chat).unwrap().unwrap();
        assert_eq!(after.last_msg_preview, "just arrived");
        assert_eq!(after.unread_count, 2);
    }

    #[test]
    fn emptying_a_chat_drops_a_blank_draft_and_keeps_a_written_one() {
        for (text, kept) in [("  ", false), ("still typing", true)] {
            let chat = telegram("1");
            let mut store = store_with_messages(&chat);
            store
                .conn
                .execute(
                    "INSERT INTO drafts (provider, account_id, chat_id, text_body, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1)",
                    params![chat.provider.as_str(), chat.account, chat.id, text],
                )
                .unwrap();
            store
                .reconcile_telegram_messages(&chat, &live(&[]), None, false, key_fn)
                .unwrap();
            let drafts: Vec<Draft> = store.list_drafts().unwrap();
            assert_eq!(!drafts.is_empty(), kept, "draft {text:?}");
        }
    }

    #[test]
    fn reconcile_with_an_empty_history_wipes_the_whole_chat() {
        let chat = telegram("irina");
        let mut store = store_with_messages(&chat);
        cache_file(&store, &key_fn(&chat, "m1"), "sha-a", "a.jpg");
        let (wiped, artifacts) = store
            .reconcile_telegram_messages(&chat, &live(&[]), None, false, key_fn)
            .unwrap();
        assert_eq!(wiped, 4);
        assert_eq!(artifacts.rel_paths, ids(&["a.jpg"]));
        assert!(cached_ids(&store, &chat).is_empty());
        assert_eq!(fts_hits(&store, "body2"), 0);
        let mut row = store.get_chat(&chat).unwrap().unwrap();
        assert_eq!((row.last_msg_preview.as_str(), row.unread_count), ("", 0));

        // A stale preview goes even when no message was cached any more.
        row.last_msg_preview = "stale".into();
        row.unread_count = 1;
        store.upsert_chat(&row, 2).unwrap();
        store
            .reconcile_telegram_messages(&chat, &live(&[]), None, false, key_fn)
            .unwrap();
        let row = store.get_chat(&chat).unwrap().unwrap();
        assert_eq!((row.last_msg_preview.as_str(), row.unread_count), ("", 0));
    }

    #[test]
    fn reconcile_with_a_short_page_keeps_only_the_live_messages() {
        let chat = telegram("karin");
        let mut store = store_with_messages(&chat);
        let (wiped, _) = store
            .reconcile_telegram_messages(
                &chat,
                &live(&["m2", "m3", "m4"]),
                Some("2026-12-01T10:00:02"),
                false,
                key_fn,
            )
            .unwrap();
        assert_eq!(wiped, 1);
        assert_eq!(cached_ids(&store, &chat), ids(&["m2", "m3", "m4"]));
        assert_eq!(fts_hits(&store, "body1"), 0);
        let row = store.get_chat(&chat).unwrap().unwrap();
        assert_eq!(row.last_msg_preview, "body4");
    }

    #[test]
    fn reconcile_with_a_full_page_keeps_older_history() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        store
            .reconcile_telegram_messages(
                &chat,
                &live(&["m2", "m4"]),
                Some("2026-12-01T10:00:02"),
                true,
                key_fn,
            )
            .unwrap();
        assert_eq!(cached_ids(&store, &chat), ids(&["m1", "m2", "m4"]));

        // A full page of nothing but reactions says nothing about any message.
        store
            .reconcile_telegram_messages(&chat, &live(&[]), None, true, key_fn)
            .unwrap();
        assert_eq!(cached_ids(&store, &chat), ids(&["m1", "m2", "m4"]));
    }

    #[test]
    fn reconcile_with_a_full_page_keeps_an_album_cut_by_the_page_limit() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        store
            .upsert_message(&message(&chat, "m2-album", T2, "second photo"))
            .unwrap();
        let (wiped, _) = store
            .reconcile_telegram_messages(
                &chat,
                &live(&["m2", "m3", "m4"]),
                Some("2026-12-01T10:00:02"),
                true,
                key_fn,
            )
            .unwrap();
        assert_eq!(wiped, 0);
        assert!(store.get_message(&chat, "m2-album").unwrap().is_some());
    }

    #[test]
    fn reconcile_never_touches_other_providers() {
        for provider in [
            Provider::Whatsapp,
            Provider::Slack,
            Provider::Signal,
            Provider::Sms,
        ] {
            let chat = ChatKey::new(provider, "a", "c1");
            let mut store = store_with_messages(&chat);
            let (wiped, _) = store
                .reconcile_telegram_messages(&chat, &live(&[]), None, false, key_fn)
                .unwrap();
            assert_eq!(wiped, 0);
            assert_eq!(cached_ids(&store, &chat).len(), 4);
        }
    }

    #[test]
    fn reconcile_keeps_a_message_that_is_still_being_sent() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        let client_id = format_client_id([7; 16]);
        let record =
            OutboxRecord::new_text(client_id.clone(), chat.clone(), "sending", None, false, 1);
        store.enqueue_outbox(&record).unwrap();
        let sending = message(&chat, &client_id, "2026-12-01T10:00:05Z", "on its way");
        store.upsert_message(&sending).unwrap();

        let (wiped, _) = store
            .reconcile_telegram_messages(&chat, &live(&[]), None, false, key_fn)
            .unwrap();
        assert_eq!(wiped, 4);
        assert_eq!(cached_ids(&store, &chat), vec![client_id]);
    }

    #[test]
    fn purge_wipes_only_messages_whose_timer_ran_out() {
        let chat = telegram("1");
        let mut store = store_with_messages(&chat);
        cache_file(&store, &key_fn(&chat, "m1"), "sha-a", "a.jpg");
        let expiries = [
            ("m1".to_owned(), Some(100)),
            ("m2".to_owned(), Some(101)),
            ("m3".to_owned(), None),
        ];
        store.update_message_expiries(&chat, &expiries).unwrap();
        // An unknown expiry never clears a known one, and neither does a re-sync.
        store
            .update_message_expiries(&chat, &[("m1".to_owned(), None)])
            .unwrap();
        store
            .upsert_message(&message(&chat, "m1", T1, "body1"))
            .unwrap();

        let (chats, _) = store.purge_expired_messages(99, key_fn).unwrap();
        assert!(chats.is_empty());
        let (chats, artifacts) = store.purge_expired_messages(100, key_fn).unwrap();
        assert_eq!(chats, vec![chat.clone()]);
        assert_eq!(artifacts.rel_paths, ids(&["a.jpg"]));
        assert_eq!(cached_ids(&store, &chat), ids(&["m2", "m3", "m4"]));
        let (chats, _) = store.purge_expired_messages(100, key_fn).unwrap();
        assert!(chats.is_empty());
    }

    #[test]
    fn chat_ttl_round_trips_and_survives_a_chat_refresh() {
        let chat = telegram("1");
        let empty = telegram("2");
        let mut store = store_with_messages(&chat);
        assert_eq!(store.get_chat_ttl_period(&chat).unwrap(), 0);
        assert_eq!(store.get_chat_ttl_period(&empty).unwrap(), 0);
        store.set_chat_ttl_period(&chat, 86_400).unwrap();
        let mut row = store.get_chat(&chat).unwrap().unwrap();
        store
            .upsert_chats_batch(std::slice::from_ref(&row), 2)
            .unwrap();
        assert_eq!(store.get_chat_ttl_period(&chat).unwrap(), 86_400);

        row.key = empty.clone();
        row.last_msg_ts = T1.into();
        store.upsert_chat(&row, 2).unwrap();
        assert_eq!(
            store.list_telegram_chats_for_reconcile().unwrap(),
            vec![(chat, 86_400, true), (empty, 0, false)]
        );
    }

    #[test]
    fn a_database_without_the_ttl_columns_migrates_on_open() {
        let dir = std::env::temp_dir().join(format!("postbox-ttl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("legacy.db");
        let chat = telegram("1");
        {
            let store = Store::open(&path).unwrap();
            store
                .conn
                .execute_batch(
                    "DROP INDEX idx_messages_expires_at;
                     ALTER TABLE messages DROP COLUMN expires_at;
                     ALTER TABLE chats DROP COLUMN ttl_period;",
                )
                .unwrap();
        }
        for _ in 0..2 {
            let mut store = Store::open(&path).unwrap();
            store
                .upsert_message(&message(&chat, "m1", T1, "body1"))
                .unwrap();
            store
                .update_message_expiries(&chat, &[("m1".to_owned(), Some(5))])
                .unwrap();
            let (chats, _) = store.purge_expired_messages(5, key_fn).unwrap();
            assert_eq!(chats, vec![chat.clone()]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
