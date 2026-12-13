use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use spoticli_core::{
    AudioFeatures, CandidateMatch, Coverage, ErrorCode, EvalTri, Expr, ItemKind, OccurrenceRow,
    ParsedRef, PlaylistRecord, RefKind, Result, SpotiError, parse_query, parse_ref,
};

fn database_error(err: impl std::fmt::Display) -> SpotiError {
    SpotiError::new(
        ErrorCode::EInternal,
        format!("mirror operation failed: {err}"),
    )
}

#[derive(Debug, Default, Serialize)]
pub struct ImportReport {
    pub accepted: usize,
    pub fetched: Vec<String>,
    pub duplicates: Vec<String>,
    pub absent: Vec<String>,
    pub unplayable: Vec<String>,
}

/// Parsed and checked before opening an HTTP session or a write transaction.
pub struct SetManifest<'a> {
    name: &'a str,
    entries: Vec<(&'a str, &'a str)>,
    pub missing_ids: Vec<&'a str>,
    duplicates: Vec<String>,
}

pub type ArtistCredits = Vec<(String, String)>;

pub struct CatalogTrack {
    pub item: IngestItem,
    pub artists: ArtistCredits,
    pub release: Option<spoticli_core::model::TrackRelease>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestItem {
    pub kind: ItemKind,
    pub track_id: Option<String>,
    pub uri: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: Option<i32>,
    pub isrc: Option<String>,
    pub added_at: Option<String>,
    pub playable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistProfile {
    pub id: String,
    pub short_ref: String,
    pub name: String,
    pub coverage: Coverage,
    pub snapshot_id: Option<String>,
    pub total_occurrences: usize,
    pub unique_tracks: usize,
    pub duplicate_occurrences: usize,
    pub local_items: usize,
    pub unavailable_items: usize,
    pub episodes: usize,
    pub liked_overlap: usize,
    pub unique_at_risk: usize,
    pub median_bpm: Option<f64>,
    pub median_energy: Option<f64>,
    pub decades: BTreeMap<String, usize>,
    pub top_artists: Vec<(String, usize)>,
    pub top_tags: Vec<(String, usize)>,
}

#[derive(Debug, Clone)]
pub struct SelectRequest<'a> {
    pub source: &'a str,
    pub where_expr: Option<&'a str>,
    pub take_membership: Option<usize>,
    pub display_limit: Option<usize>,
    pub after_offset: usize,
    pub save_as: Option<&'a str>,
    pub created_at: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionSlice {
    pub view_label: Option<String>,
    pub set_handle: Option<String>,
    pub coverage: Coverage,
    pub selected_count: usize,
    pub shown_rows: Vec<OccurrenceRow>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriageSummary {
    pub playlists_total: usize,
    pub playlists_complete: usize,
    pub playlists_restricted: usize,
    pub tracks_total: usize,
    pub liked_total: usize,
    pub enriched_tracks: usize,
    pub tagged_tracks: usize,
    pub sets_saved: usize,
    pub plans_saved: usize,
    pub unfinished_runs: usize,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("failed creating store directory: {err}"),
                )
            })?;
        }
        let conn = Connection::open(path).map_err(|err| {
            SpotiError::new(ErrorCode::EInternal, format!("sqlite open failed: {err}"))
        })?;
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("sqlite busy_timeout failed: {err}"),
                )
            })?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("sqlite memory open failed: {err}"),
            )
        })?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        self.conn
            .execute_batch(
                "
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA foreign_keys = ON;

                CREATE TABLE IF NOT EXISTS playlists (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    description TEXT NOT NULL DEFAULT '',
                    owner_id TEXT NOT NULL DEFAULT 'me',
                    owned_by_me INTEGER NOT NULL DEFAULT 1,
                    collaborative INTEGER NOT NULL DEFAULT 0,
                    public INTEGER,
                    snapshot_id TEXT,
                    coverage TEXT NOT NULL DEFAULT 'unobserved',
                    item_count INTEGER,
                    latest_view_id INTEGER,
                    last_added_at TEXT
                );

                CREATE TABLE IF NOT EXISTS views (
                    view_id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_id TEXT NOT NULL,
                    snapshot_id TEXT,
                    coverage TEXT NOT NULL,
                    observed_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS tracks (
                    id TEXT PRIMARY KEY,
                    uri TEXT NOT NULL,
                    title TEXT NOT NULL,
                    artist TEXT NOT NULL,
                    album TEXT NOT NULL,
                    year INTEGER,
                    isrc TEXT,
                    playable INTEGER,
                    plays INTEGER NOT NULL DEFAULT 0,
                    skip_rate REAL
                );

                CREATE TABLE IF NOT EXISTS audio_features (
                    track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                    tempo REAL,
                    energy REAL,
                    valence REAL,
                    danceability REAL,
                    acousticness REAL,
                    instrumentalness REAL
                );

                CREATE TABLE IF NOT EXISTS track_tags (
                    track_id TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                    tag TEXT NOT NULL,
                    weight REAL NOT NULL DEFAULT 1.0,
                    PRIMARY KEY (track_id, tag)
                );

                CREATE TABLE IF NOT EXISTS feature_lookups (
                    track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                    found INTEGER NOT NULL,
                    looked_up_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS artists (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL DEFAULT '',
                    genres TEXT NOT NULL DEFAULT '',
                    fetched_at TEXT
                );

                CREATE TABLE IF NOT EXISTS track_artists (
                    track_id TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                    artist_id TEXT NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
                    pos INTEGER NOT NULL,
                    PRIMARY KEY (track_id, artist_id)
                );
                CREATE INDEX IF NOT EXISTS idx_track_artists_artist ON track_artists(artist_id);

                CREATE TABLE IF NOT EXISTS occurrences (
                    view_id INTEGER NOT NULL REFERENCES views(view_id) ON DELETE CASCADE,
                    pos INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    track_id TEXT,
                    uri TEXT,
                    title TEXT NOT NULL,
                    artist TEXT NOT NULL,
                    album TEXT NOT NULL,
                    year INTEGER,
                    added_at TEXT,
                    playable INTEGER,
                    PRIMARY KEY (view_id, pos)
                );

                CREATE TABLE IF NOT EXISTS liked_tracks (
                    track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                    added_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS track_releases (
                    track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                    album_id TEXT NOT NULL,
                    album_type TEXT,
                    total_tracks INTEGER,
                    disc_number INTEGER,
                    track_number INTEGER,
                    duration_ms INTEGER
                );
                CREATE TABLE IF NOT EXISTS saved_albums (uri TEXT PRIMARY KEY);
                CREATE TABLE IF NOT EXISTS album_homes (
                    track_uri TEXT PRIMARY KEY,
                    album_uri TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS sets (
                    name TEXT PRIMARY KEY,
                    source_desc TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS set_members (
                    set_name TEXT NOT NULL REFERENCES sets(name) ON DELETE CASCADE,
                    ord INTEGER NOT NULL,
                    occ_ref TEXT NOT NULL,
                    track_id TEXT,
                    uri TEXT,
                    title TEXT NOT NULL,
                    artist TEXT NOT NULL,
                    album TEXT NOT NULL,
                    year INTEGER,
                    kind TEXT NOT NULL,
                    added_at TEXT,
                    PRIMARY KEY (set_name, ord)
                );

                CREATE TABLE IF NOT EXISTS cluster_runs (
                    run_id INTEGER PRIMARY KEY,
                    source_desc TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS cluster_members (
                    run_id INTEGER NOT NULL REFERENCES cluster_runs(run_id) ON DELETE CASCADE,
                    grp INTEGER NOT NULL,
                    ord INTEGER NOT NULL,
                    occ_ref TEXT NOT NULL,
                    track_id TEXT,
                    uri TEXT,
                    title TEXT NOT NULL,
                    artist TEXT NOT NULL,
                    album TEXT NOT NULL,
                    year INTEGER,
                    kind TEXT NOT NULL,
                    PRIMARY KEY (run_id, ord)
                );
                CREATE INDEX IF NOT EXISTS idx_cluster_members_run_grp ON cluster_members(run_id, grp);

                CREATE TABLE IF NOT EXISTS mirror_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS plans (
                    plan_id TEXT PRIMARY KEY,
                    digest TEXT NOT NULL,
                    risk TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS runs (
                    run_id TEXT PRIMARY KEY,
                    plan_id TEXT NOT NULL,
                    status TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS id_sequences (
                    prefix TEXT PRIMARY KEY,
                    last_val INTEGER NOT NULL
                );

                CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5(
                    track_id UNINDEXED,
                    title,
                    artist,
                    album,
                    tags,
                    tokenize = 'unicode61 remove_diacritics 2'
                );
                ",
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("schema initialization failed: {err}"),
                )
            })?;
        let has_dates = |conn: &Connection| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('set_members') WHERE name='added_at')",
                [], |row| row.get::<_, bool>(0)
            ).map_err(database_error)
        };
        if !has_dates(&self.conn)? {
            // Another CLI may migrate the same older mirror between the probe and the lock.
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(database_error)?;
            if !has_dates(&tx)? {
                tx.execute("ALTER TABLE set_members ADD COLUMN added_at TEXT", [])
                    .map_err(database_error)?;
            }
            tx.commit().map_err(database_error)?;
        }
        Ok(())
    }

    pub fn upsert_playlist_meta(&self, pl: &PlaylistRecord) -> Result<()> {
        self.conn
            .execute(
                "
                INSERT INTO playlists (
                    id, name, description, owner_id, owned_by_me, collaborative,
                    public, snapshot_id, coverage, item_count, latest_view_id, last_added_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    description = excluded.description,
                    owner_id = excluded.owner_id,
                    owned_by_me = excluded.owned_by_me,
                    collaborative = excluded.collaborative,
                    public = excluded.public,
                    snapshot_id = excluded.snapshot_id,
                    coverage = excluded.coverage,
                    item_count = excluded.item_count,
                    latest_view_id = COALESCE(excluded.latest_view_id, playlists.latest_view_id),
                    last_added_at = COALESCE(excluded.last_added_at, playlists.last_added_at)
                ",
                params![
                    pl.id,
                    pl.name,
                    pl.description,
                    pl.owner_id,
                    i32::from(pl.owned_by_me),
                    i32::from(pl.collaborative),
                    pl.public.map(i32::from),
                    pl.snapshot_id,
                    pl.coverage.as_str(),
                    pl.item_count.map(|c| c as i64),
                    pl.latest_view_id.map(|v| v as i64),
                    pl.last_added_at,
                ],
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("upsert playlist failed: {err}"),
                )
            })?;
        Ok(())
    }

    pub fn ingest_playlist_view(
        &mut self,
        playlist_id: &str,
        snapshot_id: Option<&str>,
        coverage: Coverage,
        observed_at: &str,
        items: &[IngestItem],
    ) -> Result<u64> {
        let tx = self.conn.transaction().map_err(|err| {
            SpotiError::new(ErrorCode::EInternal, format!("begin tx failed: {err}"))
        })?;

        tx.execute(
            "INSERT INTO views (source_id, snapshot_id, coverage, observed_at) VALUES (?1, ?2, ?3, ?4)",
            params![playlist_id, snapshot_id, coverage.as_str(), observed_at],
        )
        .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("insert view failed: {err}")))?;
        let view_id = tx.last_insert_rowid() as u64;

        let mut max_added: Option<String> = None;
        for (pos, item) in items.iter().enumerate() {
            if let (Some(tid), Some(uri)) = (&item.track_id, &item.uri)
                && item.kind == ItemKind::Track
            {
                tx.execute(
                    "
                    INSERT INTO tracks (id, uri, title, artist, album, year, isrc, playable)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                    ON CONFLICT(id) DO UPDATE SET
                        title = excluded.title,
                        artist = excluded.artist,
                        album = excluded.album,
                        year = COALESCE(excluded.year, tracks.year),
                        isrc = COALESCE(excluded.isrc, tracks.isrc),
                        playable = COALESCE(excluded.playable, tracks.playable)
                    ",
                    params![
                        tid,
                        uri,
                        item.title,
                        item.artist,
                        item.album,
                        item.year,
                        item.isrc,
                        item.playable.map(i32::from),
                    ],
                )
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("upsert track failed: {err}"))
                })?;

                refresh_track_fts(&tx, tid)?;
            }

            if let Some(added) = &item.added_at
                && max_added.as_ref().is_none_or(|cur| added > cur)
            {
                max_added = Some(added.clone());
            }

            tx.execute(
                "
                INSERT INTO occurrences (
                    view_id, pos, kind, track_id, uri, title, artist, album, year, added_at, playable
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ",
                params![
                    view_id as i64,
                    pos as i64,
                    item.kind.as_str(),
                    item.track_id,
                    item.uri,
                    item.title,
                    item.artist,
                    item.album,
                    item.year,
                    item.added_at,
                    item.playable.map(i32::from),
                ],
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("insert occurrence failed: {err}"))
            })?;
        }

        let item_count = match coverage {
            Coverage::Complete => Some(items.len() as i64),
            _ => None,
        };
        tx.execute(
            "
            UPDATE playlists
            SET snapshot_id = COALESCE(?2, snapshot_id),
                coverage = ?3,
                item_count = COALESCE(?4, item_count),
                latest_view_id = ?5,
                last_added_at = COALESCE(?6, last_added_at)
            WHERE id = ?1
            ",
            params![
                playlist_id,
                snapshot_id,
                coverage.as_str(),
                item_count,
                view_id as i64,
                max_added,
            ],
        )
        .map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("update playlist view pointer failed: {err}"),
            )
        })?;

        tx.commit().map_err(|err| {
            SpotiError::new(ErrorCode::EInternal, format!("commit view failed: {err}"))
        })?;
        Ok(view_id)
    }

    pub fn upsert_liked(&self, item: &IngestItem, added_at: &str) -> Result<()> {
        upsert_liked_on(&self.conn, item, added_at)
    }

    pub fn replace_liked(&mut self, items: &[(IngestItem, String)]) -> Result<usize> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("replace liked tracks failed: {err}"),
            )
        };
        let tx = self.conn.transaction().map_err(db_err)?;
        let mut incoming_ids: HashSet<&str> = HashSet::with_capacity(items.len());
        for (item, added_at) in items {
            if let Some(tid) = item.track_id.as_deref() {
                incoming_ids.insert(tid);
                upsert_liked_on(&tx, item, added_at)?;
            }
        }

        let existing_ids: Vec<String> = {
            let mut stmt = tx
                .prepare_cached("SELECT track_id FROM liked_tracks")
                .map_err(db_err)?;
            stmt.query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?
        };

        let mut pruned = 0usize;
        {
            let mut del_stmt = tx
                .prepare_cached("DELETE FROM liked_tracks WHERE track_id = ?1")
                .map_err(db_err)?;
            for existing_id in &existing_ids {
                if !incoming_ids.contains(existing_id.as_str()) {
                    pruned += del_stmt.execute(params![existing_id]).map_err(db_err)?;
                }
            }
        }

        tx.commit().map_err(db_err)?;
        Ok(pruned)
    }

    pub fn upsert_features(&self, track_id: &str, feat: &AudioFeatures) -> Result<()> {
        self.conn
            .execute(
                "
                INSERT INTO audio_features (
                    track_id, tempo, energy, valence, danceability, acousticness, instrumentalness
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(track_id) DO UPDATE SET
                    tempo = excluded.tempo,
                    energy = excluded.energy,
                    valence = excluded.valence,
                    danceability = excluded.danceability,
                    acousticness = excluded.acousticness,
                    instrumentalness = excluded.instrumentalness
                ",
                params![
                    track_id,
                    feat.tempo,
                    feat.energy,
                    feat.valence,
                    feat.danceability,
                    feat.acousticness,
                    feat.instrumentalness,
                ],
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("upsert features failed: {err}"),
                )
            })?;
        Ok(())
    }

    pub fn add_tags(&self, track_id: &str, tags: &[&str]) -> Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("begin add_tags tx failed: {err}"),
            )
        })?;
        insert_tags_and_refresh_fts(&tx, track_id, tags)?;
        tx.commit().map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("commit add_tags tx failed: {err}"),
            )
        })?;
        Ok(())
    }

    /// Replaces credits without overwriting previously enriched artist metadata.
    pub fn record_track_artists(&mut self, links: &[(String, ArtistCredits)]) -> Result<()> {
        let tx = self.conn.transaction().map_err(database_error)?;
        for (track_id, credits) in links {
            record_credits_on(&tx, track_id, credits)?;
        }
        tx.commit().map_err(database_error)
    }

    /// Removes playlists the user no longer follows from the mirror (their views stay for audit,
    /// but they no longer count as holding tracks). Returns the number removed.
    pub fn forget_playlists(&mut self, playlist_ids: &[String]) -> Result<usize> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(ErrorCode::EInternal, format!("forget playlists: {err}"))
        };
        let tx = self.conn.transaction().map_err(db_err)?;
        let mut removed = 0usize;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM playlists WHERE id = ?1")
                .map_err(db_err)?;
            for id in playlist_ids {
                removed += stmt.execute(params![id]).map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(removed)
    }

    /// Track IDs that have neither audio features nor a recorded feature lookup.
    pub fn pending_feature_lookups(&self) -> Result<Vec<String>> {
        self.string_column(
            "SELECT t.id FROM tracks t
             WHERE NOT EXISTS (SELECT 1 FROM audio_features af WHERE af.track_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM feature_lookups fl WHERE fl.track_id = t.id)
             ORDER BY t.id",
        )
    }

    /// Artist IDs credited on mirrored tracks whose genres were never fetched.
    pub fn pending_artist_lookups(&self) -> Result<Vec<String>> {
        self.string_column("SELECT id FROM artists WHERE fetched_at IS NULL ORDER BY id")
    }

    /// Fetched artists that have at least one genre. Zero after a full probe batch means
    /// Spotify does not serve genres to this app.
    pub fn artists_with_genres(&self) -> Result<usize> {
        self.count_artists("fetched_at IS NOT NULL AND genres <> ''", params![])
    }

    fn count_artists(&self, filter: &str, args: impl rusqlite::Params) -> Result<usize> {
        self.conn
            .query_row(
                &format!("SELECT COUNT(*) FROM artists WHERE {filter}"),
                args,
                |row| row.get::<_, i64>(0),
            )
            .map(|n| usize::try_from(n).unwrap_or(0))
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("count artists: {err}")))
    }

    /// Stores one audio-feature batch and marks every requested track as looked up, so tracks
    /// that `ReccoBeats` does not know are not requested again.
    pub fn record_feature_batch(
        &mut self,
        requested: &[String],
        found: &[(String, AudioFeatures)],
        looked_up_at: &str,
    ) -> Result<()> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(ErrorCode::EInternal, format!("feature batch: {err}"))
        };
        let found_ids: HashSet<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
        let tx = self.conn.transaction().map_err(db_err)?;
        {
            let mut feat = tx
                .prepare_cached(
                    "INSERT INTO audio_features (
                        track_id, tempo, energy, valence, danceability, acousticness, instrumentalness
                    )
                    SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1)
                    ON CONFLICT(track_id) DO UPDATE SET
                        tempo = excluded.tempo,
                        energy = excluded.energy,
                        valence = excluded.valence,
                        danceability = excluded.danceability,
                        acousticness = excluded.acousticness,
                        instrumentalness = excluded.instrumentalness",
                )
                .map_err(db_err)?;
            for (track_id, f) in found {
                feat.execute(params![
                    track_id,
                    f.tempo,
                    f.energy,
                    f.valence,
                    f.danceability,
                    f.acousticness,
                    f.instrumentalness,
                ])
                .map_err(db_err)?;
            }
            let mut lookup = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO feature_lookups (track_id, found, looked_up_at) VALUES (?1, ?2, ?3)",
                )
                .map_err(db_err)?;
            for track_id in requested {
                lookup
                    .execute(params![
                        track_id,
                        i64::from(found_ids.contains(track_id.as_str())),
                        looked_up_at
                    ])
                    .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    /// Stores one artist's genres, then re-tags every mirrored track credited to that artist
    /// with the union of the genres of all its fetched artists. Returns the re-tagged track count.
    pub fn record_artist_genres(
        &mut self,
        artist_id: &str,
        name: &str,
        genres: &[String],
        fetched_at: &str,
    ) -> Result<usize> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(ErrorCode::EInternal, format!("artist genres: {err}"))
        };
        let tx = self.conn.transaction().map_err(db_err)?;
        tx.execute(
            "INSERT INTO artists (id, name, genres, fetched_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name, genres = excluded.genres, fetched_at = excluded.fetched_at",
            params![artist_id, name, genres.join("\n"), fetched_at],
        )
        .map_err(db_err)?;
        let track_ids = {
            let mut stmt = tx
                .prepare_cached("SELECT track_id FROM track_artists WHERE artist_id = ?1")
                .map_err(db_err)?;
            stmt.query_map(params![artist_id], |row| row.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?
        };
        for track_id in &track_ids {
            let joined_genres = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT a.genres FROM track_artists ta JOIN artists a ON a.id = ta.artist_id
                         WHERE ta.track_id = ?1 AND a.fetched_at IS NOT NULL",
                    )
                    .map_err(db_err)?;
                stmt.query_map(params![track_id], |row| row.get::<_, String>(0))
                    .map_err(db_err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(db_err)?
            };
            let mut tags: Vec<&str> = joined_genres
                .iter()
                .flat_map(|g| g.split('\n'))
                .filter(|g| !g.is_empty())
                .collect();
            tags.sort_unstable();
            tags.dedup();
            if !tags.is_empty() {
                insert_tags_and_refresh_fts(&tx, track_id, &tags)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(track_ids.len())
    }

    fn string_column(&self, sql: &str) -> Result<Vec<String>> {
        let db_err = |err: rusqlite::Error| SpotiError::new(ErrorCode::EInternal, format!("{err}"));
        let mut stmt = self.conn.prepare(sql).map_err(db_err)?;
        stmt.query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)
    }

    pub fn history_catalog(&self) -> Result<Vec<HistoryTrack>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.uri,t.artist,t.title,r.duration_ms FROM tracks t
             LEFT JOIN track_releases r ON r.track_id=t.id WHERE t.uri='spotify:track:' || t.id",
            )
            .map_err(database_error)?;
        stmt.query_map([], |row| {
            Ok(HistoryTrack {
                uri: row.get(0)?,
                artist: row.get(1)?,
                title: row.get(2)?,
                duration_ms: row.get(3)?,
            })
        })
        .map_err(database_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(database_error)
    }

    pub fn apply_history(&self, stats: &[(String, u32, f64)], imported_at: &str) -> Result<()> {
        if stats.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction().map_err(database_error)?;
        for (id, plays, skip_rate) in stats {
            self.set_track_history(id, *plays, Some(*skip_rate))?;
        }
        self.mark_history_imported(imported_at)?;
        tx.commit().map_err(database_error)
    }

    pub fn set_track_history(
        &self,
        track_id: &str,
        plays: u32,
        skip_rate: Option<f64>,
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE tracks SET plays = ?2, skip_rate = ?3 WHERE id = ?1",
                params![track_id, plays, skip_rate],
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("update history failed: {err}"),
                )
            })?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO mirror_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("set mirror_meta failed: {err}"),
                )
            })?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM mirror_meta WHERE key = ?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("get mirror_meta failed: {err}"),
                )
            })
    }

    pub fn delete_meta(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM mirror_meta WHERE key = ?1", params![key])
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("delete mirror_meta failed: {err}"),
                )
            })?;
        Ok(())
    }

    /// Adds `units` to the quota counter of `bucket` for the hour that starts at `hour_unix`
    /// (`mirror_meta` key `quota.<upstream>.<bucket>.<hour_unix>`). The upsert is one
    /// statement, so two processes that count at the same time lose nothing.
    pub fn add_quota_units(
        &self,
        upstream: &str,
        bucket: &str,
        hour_unix: u64,
        units: u64,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO mirror_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE
                 SET value = CAST(CAST(value AS INTEGER) + ?2 AS TEXT)",
                params![
                    format!("quota.{upstream}.{bucket}.{hour_unix:010}"),
                    units.to_string()
                ],
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("count quota units: {err}"))
            })?;
        Ok(())
    }

    /// The quota counters of `upstream` as `(bucket, hour_unix, units)`, for every hour that
    /// starts at or after `min_hour_unix`. Older counters are deleted on the way.
    pub fn quota_units_since(
        &self,
        upstream: &str,
        min_hour_unix: u64,
    ) -> Result<Vec<(String, u64, u64)>> {
        let fail =
            |err| SpotiError::new(ErrorCode::EInternal, format!("read quota counters: {err}"));
        let prefix = format!("quota.{upstream}.");
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM mirror_meta WHERE key LIKE ?1 || '%' ORDER BY key")
            .map_err(fail)?;
        let rows = stmt
            .query_map(params![prefix], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(fail)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(fail)?;
        let mut counters = Vec::new();
        for (key, value) in rows {
            let parsed = key[prefix.len()..]
                .rsplit_once('.')
                .and_then(|(bucket, hour)| Some((bucket, hour.parse::<u64>().ok()?)))
                .zip(value.parse::<u64>().ok());
            match parsed {
                Some(((bucket, hour), units)) if hour >= min_hour_unix => {
                    counters.push((bucket.to_owned(), hour, units));
                }
                // Out of the window, or not a counter this version wrote.
                _ => self.delete_meta(&key)?,
            }
        }
        Ok(counters)
    }

    pub fn mark_history_imported(&self, imported_at: &str) -> Result<()> {
        self.set_meta("history_imported_at", imported_at)
    }

    pub fn has_history_imported(&self) -> Result<bool> {
        if self.get_meta("history_imported_at")?.is_some() {
            return Ok(true);
        }
        let has_track_history: i64 = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tracks WHERE plays > 0 OR skip_rate IS NOT NULL)",
                [],
                |r| r.get(0),
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("check history imported failed: {err}"),
                )
            })?;
        Ok(has_track_history != 0)
    }

    pub fn update_playlist_details_local(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        description: Option<&str>,
        public: Option<bool>,
    ) -> Result<()> {
        if name.is_none() && description.is_none() && public.is_none() {
            return Ok(());
        }
        self.conn
            .execute(
                "
                UPDATE playlists
                SET name = COALESCE(?2, name),
                    description = COALESCE(?3, description),
                    public = COALESCE(?4, public)
                WHERE id = ?1
                ",
                params![playlist_id, name, description, public.map(i32::from)],
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("update playlist details failed: {err}"),
                )
            })?;
        Ok(())
    }

    pub fn record_releases(
        &mut self,
        releases: &[spoticli_core::model::TrackRelease],
    ) -> Result<()> {
        let tx = self.conn.transaction().map_err(database_error)?;
        for release in releases {
            record_release_on(&tx, release)?;
        }
        tx.commit().map_err(database_error)
    }

    pub fn track_release(&self, id: &str) -> Result<Option<spoticli_core::model::TrackRelease>> {
        self.conn.query_row(
            "SELECT album_id,album_type,total_tracks,disc_number,track_number,duration_ms FROM track_releases WHERE track_id=?1",
            [id], |row| Ok(spoticli_core::model::TrackRelease {
                track_id: id.to_owned(),
                album_id: row.get(0)?,
                album_type: row.get(1)?,
                total_tracks: row.get(2)?,
                disc_number: row.get(3)?,
                track_number: row.get(4)?,
                duration_ms: row.get(5)?,
            })
        ).optional().map_err(database_error)
    }

    /// Exact track URIs only. Prefer an owned playlist over a verified album.
    pub fn permanent_homes(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT o.uri, 'spotify:playlist:' || p.id
             FROM playlists p JOIN occurrences o ON p.latest_view_id=o.view_id
             WHERE p.owned_by_me=1 AND p.coverage='complete' AND o.kind='track' AND o.uri IS NOT NULL
             UNION ALL
             SELECT t.uri, a.uri FROM tracks t JOIN track_releases r ON r.track_id=t.id
             JOIN saved_albums a ON a.uri='spotify:album:' || r.album_id
             WHERE t.uri='spotify:track:' || t.id ORDER BY 2 DESC"
        ).map_err(database_error)?;
        let mut homes = HashMap::new();
        for row in stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(database_error)?
        {
            let (uri, home) = row.map_err(database_error)?;
            homes.entry(uri).or_insert(home);
        }
        Ok(homes)
    }

    pub fn record_album_state(&mut self, uris: &[String], saved: bool) -> Result<()> {
        let sql = if saved {
            "INSERT OR IGNORE INTO saved_albums(uri) VALUES (?1)"
        } else {
            "DELETE FROM saved_albums WHERE uri=?1"
        };
        let tx = self.conn.transaction().map_err(database_error)?;
        for uri in uris {
            tx.execute(sql, [uri]).map_err(database_error)?;
        }
        tx.commit().map_err(database_error)
    }

    pub fn ensure_album_removable(&self, uri: &str) -> Result<()> {
        let used: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM album_homes WHERE album_uri=?1)",
                [uri],
                |r| r.get(0),
            )
            .map_err(database_error)?;
        if used {
            return Err(SpotiError::new(
                ErrorCode::EWouldOrphan,
                format!("restore unliked tracks relying on {uri} before unsaving it"),
            ));
        }
        Ok(())
    }

    pub fn record_unliked(&mut self, uris: &[String], homes: &[String]) -> Result<()> {
        let tx = self.conn.transaction().map_err(database_error)?;
        for (uri, home) in uris.iter().zip(homes) {
            let id = uri
                .strip_prefix("spotify:track:")
                .ok_or_else(|| SpotiError::new(ErrorCode::EBadArg, "expected a track URI"))?;
            tx.execute(
                "DELETE FROM liked_tracks WHERE track_id=(SELECT id FROM tracks
                 WHERE id=?1 AND uri=?2)",
                [id, uri],
            )
            .map_err(database_error)?;
            if home.starts_with("spotify:album:") {
                tx.execute(
                    "INSERT OR REPLACE INTO album_homes VALUES (?1,?2)",
                    [uri, home],
                )
                .map_err(database_error)?;
            }
        }
        tx.commit().map_err(database_error)
    }

    pub fn record_saved_liked_uris(&mut self, uris: &[String], added_at: &str) -> Result<usize> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("record saved liked uris failed: {err}"),
            )
        };
        let tx = self.conn.transaction().map_err(db_err)?;
        let mut inserted = 0usize;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO liked_tracks (track_id, added_at)
                     SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM tracks WHERE id = ?1)",
                )
                .map_err(db_err)?;
            for uri in uris {
                if let Some(tid) = uri.strip_prefix("spotify:track:")
                    && !tid.is_empty()
                {
                    inserted += stmt.execute(params![tid, added_at]).map_err(db_err)?;
                    tx.execute("DELETE FROM album_homes WHERE track_uri=?1", [uri])
                        .map_err(db_err)?;
                }
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(inserted)
    }

    pub fn triage(&self) -> Result<TriageSummary> {
        let playlists_total = self.scalar_usize("SELECT COUNT(*) FROM playlists")?;
        let playlists_complete =
            self.scalar_usize("SELECT COUNT(*) FROM playlists WHERE coverage = 'complete'")?;
        let playlists_restricted =
            self.scalar_usize("SELECT COUNT(*) FROM playlists WHERE coverage = 'restricted'")?;
        let tracks_total = self.scalar_usize("SELECT COUNT(*) FROM tracks")?;
        let liked_total = self.scalar_usize("SELECT COUNT(*) FROM liked_tracks")?;
        let enriched_tracks = self.scalar_usize("SELECT COUNT(*) FROM audio_features")?;
        let tagged_tracks = self.scalar_usize("SELECT COUNT(DISTINCT track_id) FROM track_tags")?;
        let sets_saved = self.scalar_usize("SELECT COUNT(*) FROM sets")?;
        let plans_saved = self.scalar_usize("SELECT COUNT(*) FROM plans")?;
        let unfinished_runs =
            self.scalar_usize("SELECT COUNT(*) FROM runs WHERE status != 'completed'")?;

        Ok(TriageSummary {
            playlists_total,
            playlists_complete,
            playlists_restricted,
            tracks_total,
            liked_total,
            enriched_tracks,
            tagged_tracks,
            sets_saved,
            plans_saved,
            unfinished_runs,
        })
    }

    fn scalar_usize(&self, sql: &str) -> Result<usize> {
        self.conn
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .map(|v| v as usize)
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))
    }

    pub fn list_playlists(&self) -> Result<Vec<PlaylistRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT id, name, description, owner_id, owned_by_me, collaborative,
                       public, snapshot_id, coverage, item_count, latest_view_id, last_added_at
                FROM playlists
                ORDER BY name COLLATE NOCASE ASC, id ASC
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;

        let mut records: Vec<PlaylistRecord> = stmt
            .query_map([], |r| {
                Ok(PlaylistRecord {
                    id: r.get(0)?,
                    short_ref: String::new(),
                    name: r.get(1)?,
                    description: r.get(2)?,
                    owner_id: r.get(3)?,
                    owned_by_me: r.get::<_, i32>(4)? != 0,
                    collaborative: r.get::<_, i32>(5)? != 0,
                    public: r.get::<_, Option<i32>>(6)?.map(|v| v != 0),
                    snapshot_id: r.get(7)?,
                    coverage: Coverage::from_db(&r.get::<_, String>(8)?),
                    item_count: r.get::<_, Option<i64>>(9)?.map(|v| v as usize),
                    latest_view_id: r.get::<_, Option<i64>>(10)?.map(|v| v as u64),
                    last_added_at: r.get(11)?,
                })
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("row read failed: {err}"))
            })?;

        let all_ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
        for rec in &mut records {
            rec.short_ref = format!("p:{}", unique_prefix(&rec.id, &all_ids, 4));
        }
        Ok(records)
    }

    /// Keep immutable views for saved selections and recovery, but detach a view
    /// that predates a confirmed remote change. Normal sync will hydrate it again.
    pub fn mark_playlist_stale(&self, id: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE playlists SET coverage='unobserved', latest_view_id=NULL,
                 snapshot_id=NULL, item_count=NULL, last_added_at=NULL WHERE id=?1",
                [id],
            )
            .map_err(database_error)?;
        Ok(())
    }

    /// A persisted plan can outlive the view against which it was compiled.
    pub fn ensure_playlist_observed(&self, id: &str) -> Result<()> {
        let stale: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM playlists WHERE id=?1 AND coverage='unobserved')",
                [id],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if stale {
            return Err(SpotiError::new(
                ErrorCode::EStale,
                format!("playlist `{id}` has no current mirror view, sync first"),
            )
            .with_fix("spoticli sync"));
        }
        Ok(())
    }

    pub fn resolve_playlist(&self, raw_ref: &str) -> Result<PlaylistRecord> {
        let parsed: ParsedRef = parse_ref(raw_ref);
        let all = self.list_playlists()?;

        let matches: Vec<PlaylistRecord> = match &parsed.kind {
            RefKind::PlaylistPrefix(pfx) => all
                .iter()
                .filter(|p| p.id.starts_with(pfx.as_str()))
                .cloned()
                .collect(),
            RefKind::SpotifyUri { entity, id } if entity == "playlist" => {
                all.iter().filter(|p| p.id == *id).cloned().collect()
            }
            RefKind::ExactName(name) => all
                .iter()
                .filter(|p| p.name.eq_ignore_ascii_case(name))
                .cloned()
                .collect(),
            RefKind::BareToken(tok) => match_bare_playlist_token(&all, tok),
            _ => Vec::new(),
        };

        match matches.len() {
            1 => {
                let pl = matches.into_iter().next().expect("single match");
                self.ensure_playlist_observed(&pl.id)?;
                Ok(pl)
            }
            0 => {
                let mut scored: Vec<(usize, &PlaylistRecord)> = all
                    .iter()
                    .map(|p| {
                        (
                            strsim::damerau_levenshtein(
                                &p.name.to_ascii_lowercase(),
                                &raw_ref.to_ascii_lowercase(),
                            ),
                            p,
                        )
                    })
                    .collect();
                scored.sort_by_key(|(d, _)| *d);
                let cands: Vec<CandidateMatch> = scored
                    .into_iter()
                    .take(3)
                    .map(|(_, p)| CandidateMatch {
                        r#ref: p.short_ref.clone(),
                        name: p.name.clone(),
                        owner: p.owner_id.clone(),
                        items: p.item_count,
                    })
                    .collect();
                Err(SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("playlist `{raw_ref}` not found in local mirror"),
                )
                .with_fix("spoticli ls")
                .with_candidates(cands))
            }
            n => {
                let cands: Vec<CandidateMatch> = matches
                    .iter()
                    .map(|p| CandidateMatch {
                        r#ref: p.short_ref.clone(),
                        name: p.name.clone(),
                        owner: p.owner_id.clone(),
                        items: p.item_count,
                    })
                    .collect();
                let first_ref = cands[0].r#ref.clone();
                Err(SpotiError::new(
                    ErrorCode::EAmbiguous,
                    format!("`{raw_ref}` matches {n} playlists"),
                )
                .with_fix(format!("spoticli items {first_ref}"))
                .with_candidates(cands))
            }
        }
    }

    /// Reuse only the immutable view that was actually observed at the plan's snapshot.
    /// During an interrupted sync the listing can be newer than the latest complete view.
    pub fn slots_at_snapshot(
        &self,
        playlist_id: &str,
        snapshot: &str,
    ) -> Result<Option<Vec<Option<String>>>> {
        let view: Option<i64> = self
            .conn
            .query_row(
                "SELECT v.view_id FROM playlists p JOIN views v ON v.view_id=p.latest_view_id
             WHERE p.id=?1 AND v.source_id=p.id AND p.snapshot_id=?2 AND v.snapshot_id=?2
             AND p.coverage='complete' AND v.coverage='complete'",
                params![playlist_id, snapshot],
                |r| r.get(0),
            )
            .optional()
            .map_err(database_error)?;
        let Some(view) = view else {
            return Ok(None);
        };
        let mut stmt = self
            .conn
            .prepare("SELECT uri FROM occurrences WHERE view_id=?1 ORDER BY pos")
            .map_err(database_error)?;
        stmt.query_map([view], |r| r.get(0))
            .map_err(database_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map(Some)
            .map_err(database_error)
    }

    pub fn load_playlist_occurrences(&self, pl: &PlaylistRecord) -> Result<Vec<OccurrenceRow>> {
        if pl.coverage == Coverage::Restricted {
            return Err(SpotiError::new(
                ErrorCode::ERestrictedSource,
                format!(
                    "playlist `{}` ({}) is restricted in Development Mode (not owned or collaborative)",
                    pl.name, pl.short_ref
                ),
            )
            .with_fix("spoticli ls --where owned:true"));
        }
        let Some(view_id) = pl.latest_view_id else {
            return Ok(Vec::new());
        };
        let playlist_counts = self.track_playlist_counts()?;
        let liked_ids = self.liked_track_set()?;
        let tags_map = self.all_track_tags()?;

        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT o.pos, o.kind, o.track_id, o.uri, o.title, o.artist, o.album,
                       o.year, o.added_at, o.playable,
                       af.tempo, af.energy, af.valence,
                       COALESCE(t.plays, 0), t.skip_rate, t.isrc
                FROM occurrences o
                LEFT JOIN tracks t ON t.id = o.track_id
                LEFT JOIN audio_features af ON af.track_id = o.track_id
                WHERE o.view_id = ?1
                ORDER BY o.pos ASC
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;

        let rows = stmt
            .query_map(params![view_id as i64], |r| {
                let pos = r.get::<_, i64>(0)? as usize;
                let kind = ItemKind::from_db(&r.get::<_, String>(1)?);
                let track_id = r.get::<_, Option<String>>(2)?;
                let uri = r.get::<_, Option<String>>(3)?;
                let short_track_ref = track_id
                    .as_deref()
                    .map(|tid| format!("t:{}", &tid[..tid.len().min(5)]));
                let pl_count = track_id
                    .as_deref()
                    .and_then(|tid| playlist_counts.get(tid).copied())
                    .unwrap_or(1);
                let is_liked = track_id
                    .as_deref()
                    .is_some_and(|tid| liked_ids.contains(tid));
                let tags = track_id
                    .as_deref()
                    .and_then(|tid| tags_map.get(tid).cloned())
                    .unwrap_or_default();

                Ok(OccurrenceRow {
                    occ: format!("v{view_id}/{pos}"),
                    pos,
                    kind,
                    r#ref: short_track_ref,
                    uri,
                    title: r.get(4)?,
                    artist: r.get(5)?,
                    album: r.get(6)?,
                    year: r.get(7)?,
                    isrc: r.get(15)?,
                    added_at: r.get(8)?,
                    playable: r.get::<_, Option<i32>>(9)?.map(|v| v != 0),
                    bpm: r.get(10)?,
                    energy: r.get(11)?,
                    valence: r.get(12)?,
                    tags,
                    plays: r.get::<_, u32>(13)?,
                    skip_rate: r.get(14)?,
                    playlist_count: pl_count,
                    liked: is_liked,
                })
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

        Ok(rows)
    }

    pub fn load_liked_occurrences(&self) -> Result<Vec<OccurrenceRow>> {
        let playlist_counts = self.track_playlist_counts()?;
        let tags_map = self.all_track_tags()?;
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT t.id, t.uri, t.title, t.artist, t.album, t.year, l.added_at, t.playable,
                       af.tempo, af.energy, af.valence, t.plays, t.skip_rate, t.isrc
                FROM liked_tracks l
                JOIN tracks t ON t.id = l.track_id
                LEFT JOIN audio_features af ON af.track_id = t.id
                ORDER BY l.added_at DESC, t.id ASC
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;

        let mut rows = stmt
            .query_map([], |r| {
                let tid: String = r.get(0)?;
                let short_ref = Some(format!("t:{}", &tid[..tid.len().min(5)]));
                let playlist_count = playlist_counts.get(&tid).copied().unwrap_or(0);
                let tags = tags_map.get(&tid).cloned().unwrap_or_default();
                Ok(OccurrenceRow {
                    occ: String::new(),
                    pos: 0,
                    kind: ItemKind::Track,
                    r#ref: short_ref,
                    uri: Some(r.get::<_, String>(1)?),
                    title: r.get(2)?,
                    artist: r.get(3)?,
                    album: r.get(4)?,
                    year: r.get(5)?,
                    isrc: r.get(13)?,
                    added_at: Some(r.get::<_, String>(6)?),
                    playable: r.get::<_, Option<i32>>(7)?.map(|v| v != 0),
                    bpm: r.get(8)?,
                    energy: r.get(9)?,
                    valence: r.get(10)?,
                    tags,
                    plays: r.get(11)?,
                    skip_rate: r.get(12)?,
                    playlist_count,
                    liked: true,
                })
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

        for (pos, row) in rows.iter_mut().enumerate() {
            row.occ = format!("liked/{pos}");
            row.pos = pos;
        }
        Ok(rows)
    }

    pub fn load_source_occurrences(
        &self,
        source: &str,
    ) -> Result<(Option<String>, Coverage, Vec<OccurrenceRow>)> {
        let parsed = parse_ref(source);
        match parsed.kind {
            RefKind::Liked => Ok((
                Some("liked".to_owned()),
                Coverage::Complete,
                self.load_liked_occurrences()?,
            )),
            RefKind::Set(name) => {
                let rows = self.load_set(&name)?;
                Ok((Some(format!("s:{name}")), Coverage::Complete, rows))
            }
            RefKind::Cluster { run, group } => {
                let label = match group {
                    Some(g) => format!("c:{run}.{g}"),
                    None => format!("c:{run}"),
                };
                let rows = self.load_cluster_occurrences(run, group)?;
                Ok((Some(label), Coverage::Complete, rows))
            }
            _ => {
                let pl = self.resolve_playlist(source)?;
                let view_label = pl.latest_view_id.map(|v| format!("v{v}"));
                let rows = self.load_playlist_occurrences(&pl)?;
                Ok((view_label, pl.coverage, rows))
            }
        }
    }

    pub fn select_occurrences(&self, req: &SelectRequest<'_>) -> Result<SelectionSlice> {
        let (view_label, coverage, base_rows) = self.load_source_occurrences(req.source)?;
        let expr: Expr = match req.where_expr {
            Some(q) => parse_query(q)?,
            None => Expr::MatchAll,
        };

        let mut selected = Vec::new();
        let mut features = expr.needs_audio_features().then(|| self.conn.prepare_cached(
            "SELECT danceability,acousticness,instrumentalness FROM audio_features WHERE track_id=?1"
        )).transpose().map_err(database_error)?;
        for row in base_rows {
            let audio = if let (Some(stmt), Some(id)) = (
                &mut features,
                row.uri
                    .as_deref()
                    .and_then(|u| u.strip_prefix("spotify:track:")),
            ) {
                stmt.query_row([id], |r| {
                    Ok(AudioFeatures {
                        tempo: row.bpm,
                        energy: row.energy,
                        valence: row.valence,
                        danceability: r.get(0)?,
                        acousticness: r.get(1)?,
                        instrumentalness: r.get(2)?,
                    })
                })
                .optional()
                .map_err(database_error)?
            } else {
                None
            };
            if expr
                .evaluate_with_audio(&row, &|r, s| self.eval_membership(r, s), audio.as_ref())
                .is_true()
            {
                selected.push(row);
            }
        }

        if let Some(take_n) = req.take_membership {
            selected.truncate(take_n);
        }

        let selected_count = selected.len();
        let set_handle = if let Some(raw_set) = req.save_as {
            let clean = raw_set.strip_prefix("s:").unwrap_or(raw_set);
            self.save_set(clean, req.source, req.created_at, &selected)?;
            Some(format!("s:{clean}"))
        } else {
            None
        };

        let window_start = req.after_offset.min(selected_count);
        let shown_end = match req.display_limit {
            Some(lim) => (window_start + lim).min(selected_count),
            None => selected_count,
        };
        let next_cursor = if shown_end < selected_count {
            Some(format!("off_{shown_end}"))
        } else {
            None
        };
        let shown_rows = selected[window_start..shown_end].to_vec();

        Ok(SelectionSlice {
            view_label,
            set_handle,
            coverage,
            selected_count,
            shown_rows,
            next_cursor,
        })
    }

    pub fn eval_membership(&self, row: &OccurrenceRow, target: &str) -> EvalTri {
        match parse_ref(target).kind {
            RefKind::Liked => {
                if row.liked {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }
            RefKind::Set(name) => {
                let exists: i64 = match row.uri.as_deref() {
                    Some(uri) => self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM set_members WHERE set_name = ?1 AND uri = ?2)",
                        )
                        .and_then(|mut stmt| stmt.query_row(params![name, uri], |r| r.get(0)))
                        .unwrap_or(0),
                    None => self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM set_members WHERE set_name = ?1 AND occ_ref = ?2)",
                        )
                        .and_then(|mut stmt| stmt.query_row(params![name, row.occ], |r| r.get(0)))
                        .unwrap_or(0),
                };
                if exists != 0 {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }
            RefKind::Cluster { run, group } => {
                let exists: i64 = match (group, row.uri.as_deref()) {
                    (Some(g), Some(uri)) => self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM cluster_members WHERE run_id = ?1 AND grp = ?2 AND uri = ?3)",
                        )
                        .and_then(|mut stmt| {
                            stmt.query_row(params![run as i64, g as i64, uri], |r| r.get(0))
                        })
                        .unwrap_or(0),
                    (None, Some(uri)) => self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM cluster_members WHERE run_id = ?1 AND uri = ?2)",
                        )
                        .and_then(|mut stmt| {
                            stmt.query_row(params![run as i64, uri], |r| r.get(0))
                        })
                        .unwrap_or(0),
                    (Some(g), None) => self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM cluster_members WHERE run_id = ?1 AND grp = ?2 AND occ_ref = ?3)",
                        )
                        .and_then(|mut stmt| {
                            stmt.query_row(params![run as i64, g as i64, row.occ], |r| r.get(0))
                        })
                        .unwrap_or(0),
                    (None, None) => self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM cluster_members WHERE run_id = ?1 AND occ_ref = ?2)",
                        )
                        .and_then(|mut stmt| {
                            stmt.query_row(params![run as i64, row.occ], |r| r.get(0))
                        })
                        .unwrap_or(0),
                };
                if exists != 0 {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }
            _ => {
                let Some(uri) = row.uri.as_deref() else {
                    return EvalTri::False;
                };
                if let Ok(pl) = self.resolve_playlist(target)
                    && let Some(vid) = pl.latest_view_id
                {
                    let exists: i64 = self
                        .conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM occurrences WHERE view_id = ?1 AND uri = ?2)",
                        )
                        .and_then(|mut stmt| {
                            stmt.query_row(params![vid as i64, uri], |r| r.get(0))
                        })
                        .unwrap_or(0);
                    return if exists != 0 {
                        EvalTri::True
                    } else {
                        EvalTri::False
                    };
                }
                EvalTri::False
            }
        }
    }

    /// Validate the entire input before spending quota. Each distinct URI needs
    /// at most one lookup, even if it occurs more than once in the file.
    pub fn prepare_set<'a>(&self, name: &'a str, manifest: &'a str) -> Result<SetManifest<'a>> {
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(SpotiError::new(ErrorCode::EBadArg, "expected s:<name>"));
        }
        let mut known = self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM tracks WHERE id=?1 AND uri=?2)")
            .map_err(database_error)?;
        let mut parsed = SetManifest {
            name,
            entries: Vec::new(),
            missing_ids: Vec::new(),
            duplicates: Vec::new(),
        };
        let mut seen = HashSet::new();
        for (line, raw) in manifest.lines().enumerate() {
            let uri = raw.split('#').next().unwrap_or_default().trim();
            if uri.is_empty() {
                continue;
            }
            let Some(id) = uri.strip_prefix("spotify:track:").filter(|id| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }) else {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!("expected a track URI at line {}", line + 1),
                ));
            };
            if !seen.insert(uri) {
                parsed.duplicates.push(uri.to_owned());
                continue;
            }
            parsed.entries.push((id, uri));
            if !known
                .query_row(params![id, uri], |r| r.get::<_, bool>(0))
                .map_err(database_error)?
            {
                parsed.missing_ids.push(id);
            }
        }
        Ok(parsed)
    }

    /// Commit the catalog cache and ordered selection together, after the last
    /// network read. A failed or empty import leaves the previous set intact.
    pub fn import_set(
        &mut self,
        manifest: SetManifest<'_>,
        fetched: &[CatalogTrack],
        provenance: &str,
        created_at: &str,
        keep_unplayable: bool,
    ) -> Result<ImportReport> {
        let name = manifest.name;
        let mut report = ImportReport {
            duplicates: manifest.duplicates,
            ..ImportReport::default()
        };
        let tx = self.conn.transaction().map_err(database_error)?;
        for track in fetched {
            let item = &track.item;
            let (Some(id), Some(uri)) = (&item.track_id, &item.uri) else {
                return Err(SpotiError::new(
                    ErrorCode::EInternal,
                    "missing catalog identity",
                ));
            };
            upsert_track_on(&tx, id, item)?;
            record_credits_on(&tx, id, &track.artists)?;
            if let Some(release) = &track.release {
                record_release_on(&tx, release)?;
            }
            report.fetched.push(uri.clone());
        }
        tx.execute(
            "INSERT OR REPLACE INTO sets(name,source_desc,created_at) VALUES (?1,?2,?3)",
            params![name, provenance, created_at],
        )
        .map_err(database_error)?;
        tx.execute("DELETE FROM set_members WHERE set_name=?1", [name])
            .map_err(database_error)?;
        for (id, uri) in manifest.entries {
            let playable = tx
                .query_row(
                    "SELECT playable FROM tracks WHERE id=?1 AND uri=?2",
                    [id, uri],
                    |r| r.get::<_, Option<bool>>(0),
                )
                .optional()
                .map_err(database_error)?;
            match playable {
                None => report.absent.push(uri.to_owned()),
                Some(playable) => {
                    if playable == Some(false) {
                        report.unplayable.push(uri.to_owned());
                        if !keep_unplayable {
                            continue;
                        }
                    }
                    tx.execute(
                        "INSERT INTO set_members(set_name,ord,occ_ref,track_id,uri,title,artist,album,year,kind)
                         SELECT ?1,?2,?3,id,uri,title,artist,album,year,'track' FROM tracks WHERE id=?4",
                        params![name, report.accepted as i64, format!("s:{name}/{}", report.accepted), id],
                    ).map_err(database_error)?;
                    report.accepted += 1;
                }
            }
        }
        if report.accepted == 0 {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("no usable tracks: {report:?}"),
            ));
        }
        tx.commit().map_err(database_error)?;
        Ok(report)
    }

    pub fn save_set(
        &self,
        name: &str,
        source_desc: &str,
        created_at: &str,
        rows: &[OccurrenceRow],
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("begin save_set tx failed: {err}"),
            )
        })?;
        tx.execute(
            "INSERT OR REPLACE INTO sets (name, source_desc, created_at) VALUES (?1, ?2, ?3)",
            params![name, source_desc, created_at],
        )
        .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("save set failed: {err}")))?;
        tx.execute("DELETE FROM set_members WHERE set_name = ?1", params![name])
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("clear set failed: {err}"))
            })?;

        {
            let mut stmt = tx
                .prepare_cached(
                    "
                    INSERT INTO set_members (
                        set_name, ord, occ_ref, track_id, uri, title, artist, album, year, kind, added_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                    ",
                )
                .map_err(|err| {
                    SpotiError::new(
                        ErrorCode::EInternal,
                        format!("prepare set member insert failed: {err}"),
                    )
                })?;
            for (ord, row) in rows.iter().enumerate() {
                let tid = row
                    .uri
                    .as_deref()
                    .and_then(|u| u.strip_prefix("spotify:track:"));
                stmt.execute(params![
                    name,
                    ord as i64,
                    row.occ,
                    tid,
                    row.uri,
                    row.title,
                    row.artist,
                    row.album,
                    row.year,
                    row.kind.as_str(),
                    row.added_at,
                ])
                .map_err(|err| {
                    SpotiError::new(
                        ErrorCode::EInternal,
                        format!("insert set member failed: {err}"),
                    )
                })?;
            }
        }
        tx.commit().map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("commit save_set tx failed: {err}"),
            )
        })?;
        Ok(())
    }

    pub fn load_set(&self, name: &str) -> Result<Vec<OccurrenceRow>> {
        let exists: Option<String> = self
            .conn
            .query_row(
                "SELECT name FROM sets WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("query set failed: {err}"))
            })?;

        if exists.is_none() {
            return Err(SpotiError::new(
                ErrorCode::ENotFound,
                format!("named set `s:{name}` does not exist"),
            )
            .with_fix("spoticli select <source> --save-as s:<name>"));
        }

        let playlist_counts = self.track_playlist_counts()?;
        let liked_ids = self.liked_track_set()?;
        let tags_map = self.all_track_tags()?;

        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT sm.ord, sm.occ_ref, sm.track_id, sm.uri, sm.title, sm.artist, sm.album, sm.year, sm.kind,
                       af.tempo, af.energy, af.valence, COALESCE(t.plays, 0), t.skip_rate, t.playable, t.isrc, sm.added_at
                FROM set_members sm
                LEFT JOIN tracks t ON t.id = sm.track_id
                LEFT JOIN audio_features af ON af.track_id = sm.track_id
                WHERE sm.set_name = ?1
                ORDER BY sm.ord ASC
                ",
            )
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}")))?;

        let rows = stmt
            .query_map(params![name], |r| {
                let ord = r.get::<_, i64>(0)? as usize;
                let occ_ref: String = r.get(1)?;
                let tid: Option<String> = r.get(2)?;
                let short_ref = tid
                    .as_deref()
                    .map(|id| format!("t:{}", &id[..id.len().min(5)]));
                let pl_count = tid
                    .as_deref()
                    .and_then(|id| playlist_counts.get(id).copied())
                    .unwrap_or(0);
                let liked = tid.as_deref().is_some_and(|id| liked_ids.contains(id));
                let tags = tid
                    .as_deref()
                    .and_then(|id| tags_map.get(id).cloned())
                    .unwrap_or_default();

                Ok(OccurrenceRow {
                    occ: occ_ref,
                    pos: ord,
                    kind: ItemKind::from_db(&r.get::<_, String>(8)?),
                    r#ref: short_ref,
                    uri: r.get(3)?,
                    title: r.get(4)?,
                    artist: r.get(5)?,
                    album: r.get(6)?,
                    year: r.get(7)?,
                    isrc: r.get(15)?,
                    added_at: r.get(16)?,
                    bpm: r.get(9)?,
                    energy: r.get(10)?,
                    valence: r.get(11)?,
                    tags,
                    plays: r.get(12)?,
                    skip_rate: r.get(13)?,
                    playable: r.get::<_, Option<i32>>(14)?.map(|v| v != 0),
                    playlist_count: pl_count,
                    liked,
                })
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

        Ok(rows)
    }

    pub fn allocate_cluster_run_id(&self) -> Result<u64> {
        let next_val: i64 = self
            .conn
            .query_row(
                "
                INSERT INTO id_sequences (prefix, last_val)
                VALUES ('c', 1)
                ON CONFLICT(prefix) DO UPDATE SET last_val = id_sequences.last_val + 1
                RETURNING last_val
                ",
                [],
                |r| r.get(0),
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("allocate cluster run id failed: {err}"),
                )
            })?;
        Ok(next_val as u64)
    }

    pub fn save_cluster_run(
        &mut self,
        run_id: u64,
        source_desc: &str,
        payload_json: &str,
        created_at: &str,
        members: &[(usize, &OccurrenceRow)],
    ) -> Result<()> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("save cluster run failed: {err}"),
            )
        };
        let tx = self.conn.transaction().map_err(db_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO cluster_runs (run_id, source_desc, payload_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![run_id as i64, source_desc, payload_json, created_at],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM cluster_members WHERE run_id = ?1",
            params![run_id as i64],
        )
        .map_err(db_err)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "
                    INSERT INTO cluster_members (
                        run_id, grp, ord, occ_ref, track_id, uri, title, artist, album, year, kind
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                    ",
                )
                .map_err(db_err)?;
            for (ord, (grp, row)) in members.iter().enumerate() {
                let tid = row
                    .uri
                    .as_deref()
                    .and_then(|u| u.strip_prefix("spotify:track:"))
                    .map(str::to_owned);
                stmt.execute(params![
                    run_id as i64,
                    *grp as i64,
                    ord as i64,
                    row.occ,
                    tid,
                    row.uri,
                    row.title,
                    row.artist,
                    row.album,
                    row.year,
                    row.kind.as_str(),
                ])
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    pub fn load_cluster_run_json(&self, run_id: u64) -> Result<(String, String)> {
        self.conn
            .query_row(
                "SELECT source_desc, payload_json FROM cluster_runs WHERE run_id = ?1",
                params![run_id as i64],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("load cluster run failed: {err}"),
                )
            })?
            .ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::ENotFound,
                    format!("cluster run `c:{run_id}` not found"),
                )
                .with_fix("spoticli cluster <source>")
            })
    }

    pub fn load_cluster_occurrences(
        &self,
        run_id: u64,
        group: Option<usize>,
    ) -> Result<Vec<OccurrenceRow>> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT run_id FROM cluster_runs WHERE run_id = ?1",
                params![run_id as i64],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("query cluster run failed: {err}"),
                )
            })?;

        if exists.is_none() {
            return Err(SpotiError::new(
                ErrorCode::ENotFound,
                format!("cluster run `c:{run_id}` not found"),
            )
            .with_fix("spoticli cluster <source>"));
        }

        let playlist_counts = self.track_playlist_counts()?;
        let liked_ids = self.liked_track_set()?;
        let tags_map = self.all_track_tags()?;

        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<OccurrenceRow> {
            let ord = r.get::<_, i64>(0)? as usize;
            let occ_ref: String = r.get(1)?;
            let tid: Option<String> = r.get(2)?;
            let short_ref = tid
                .as_deref()
                .map(|id| format!("t:{}", &id[..id.len().min(5)]));
            let pl_count = tid
                .as_deref()
                .and_then(|id| playlist_counts.get(id).copied())
                .unwrap_or(0);
            let liked = tid.as_deref().is_some_and(|id| liked_ids.contains(id));
            let tags = tid
                .as_deref()
                .and_then(|id| tags_map.get(id).cloned())
                .unwrap_or_default();

            Ok(OccurrenceRow {
                occ: occ_ref,
                pos: ord,
                kind: ItemKind::from_db(&r.get::<_, String>(8)?),
                r#ref: short_ref,
                uri: r.get(3)?,
                title: r.get(4)?,
                artist: r.get(5)?,
                album: r.get(6)?,
                year: r.get(7)?,
                isrc: r.get(15)?,
                added_at: None,
                bpm: r.get(9)?,
                energy: r.get(10)?,
                valence: r.get(11)?,
                tags,
                plays: r.get(12)?,
                skip_rate: r.get(13)?,
                playable: r.get::<_, Option<i32>>(14)?.map(|v| v != 0),
                playlist_count: pl_count,
                liked,
            })
        };

        let rows = if let Some(grp) = group {
            let mut stmt = self
                .conn
                .prepare(
                    "
                    SELECT cm.ord, cm.occ_ref, cm.track_id, cm.uri, cm.title, cm.artist, cm.album, cm.year, cm.kind,
                           af.tempo, af.energy, af.valence, COALESCE(t.plays, 0), t.skip_rate, t.playable, t.isrc
                    FROM cluster_members cm
                    LEFT JOIN tracks t ON t.id = cm.track_id
                    LEFT JOIN audio_features af ON af.track_id = cm.track_id
                    WHERE cm.run_id = ?1 AND cm.grp = ?2
                    ORDER BY cm.ord ASC
                    ",
                )
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
                })?;
            stmt.query_map(params![run_id as i64, grp as i64], map_row)
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}"))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "
                    SELECT cm.ord, cm.occ_ref, cm.track_id, cm.uri, cm.title, cm.artist, cm.album, cm.year, cm.kind,
                           af.tempo, af.energy, af.valence, COALESCE(t.plays, 0), t.skip_rate, t.playable, t.isrc
                    FROM cluster_members cm
                    LEFT JOIN tracks t ON t.id = cm.track_id
                    LEFT JOIN audio_features af ON af.track_id = cm.track_id
                    WHERE cm.run_id = ?1
                    ORDER BY cm.ord ASC
                    ",
                )
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
                })?;
            stmt.query_map(params![run_id as i64], map_row)
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}"))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?
        };

        if let Some(g) = group
            && rows.is_empty()
        {
            return Err(SpotiError::new(
                ErrorCode::ENotFound,
                format!("cluster group c:{run_id}.{g} not found"),
            )
            .with_fix("spoticli cluster <source>"));
        }

        Ok(rows)
    }

    pub fn playlist_profile(&self, raw_ref: &str) -> Result<PlaylistProfile> {
        let pl = self.resolve_playlist(raw_ref)?;
        let rows = if pl.coverage == Coverage::Restricted {
            Vec::new()
        } else {
            self.load_playlist_occurrences(&pl)?
        };

        let mut seen_uris = HashSet::new();
        let mut dup_count = 0usize;
        let mut local_items = 0usize;
        let mut unavailable_items = 0usize;
        let mut episodes = 0usize;
        let mut liked_overlap = 0usize;
        let mut unique_at_risk = 0usize;
        let mut bpms = Vec::new();
        let mut energies = Vec::new();
        let mut decades: BTreeMap<String, usize> = BTreeMap::new();
        let mut artist_counts: HashMap<String, usize> = HashMap::new();
        let mut tag_counts: HashMap<String, usize> = HashMap::new();

        for row in &rows {
            match row.kind {
                ItemKind::Local => local_items += 1,
                ItemKind::Unavailable => unavailable_items += 1,
                ItemKind::Episode => episodes += 1,
                ItemKind::Track => {}
            }
            if let Some(uri) = &row.uri
                && !seen_uris.insert(uri.clone())
            {
                dup_count += 1;
            }
            if row.liked {
                liked_overlap += 1;
            }
            if !row.liked && row.playlist_count <= 1 && row.kind == ItemKind::Track {
                unique_at_risk += 1;
            }
            if let Some(b) = row.bpm {
                bpms.push(b);
            }
            if let Some(e) = row.energy {
                energies.push(e);
            }
            if let Some(y) = row.year {
                let dec = format!("{}s", (y / 10) * 10);
                *decades.entry(dec).or_insert(0) += 1;
            }
            if !row.artist.is_empty() {
                *artist_counts.entry(row.artist.clone()).or_insert(0) += 1;
            }
            for tag in &row.tags {
                *tag_counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }

        let mut top_artists: Vec<_> = artist_counts.into_iter().collect();
        top_artists.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_artists.truncate(8);

        let mut top_tags: Vec<_> = tag_counts.into_iter().collect();
        top_tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_tags.truncate(10);

        Ok(PlaylistProfile {
            id: pl.id,
            short_ref: pl.short_ref,
            name: pl.name,
            coverage: pl.coverage,
            snapshot_id: pl.snapshot_id,
            total_occurrences: rows.len(),
            unique_tracks: seen_uris.len(),
            duplicate_occurrences: dup_count,
            local_items,
            unavailable_items,
            episodes,
            liked_overlap,
            unique_at_risk,
            median_bpm: median(&mut bpms),
            median_energy: median(&mut energies),
            decades,
            top_artists,
            top_tags,
        })
    }

    pub fn fts_search_tracks(&self, fts_query: &str, limit: usize) -> Result<Vec<(String, f64)>> {
        let sanitized = fts_query
            .split_whitespace()
            .map(|tok| format!("\"{}\"", tok.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");
        if sanitized.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT track_id, -bm25(tracks_fts, 0.0, 3.0, 2.0, 1.0, 2.5) AS score
                FROM tracks_fts
                WHERE tracks_fts MATCH ?1
                ORDER BY score DESC
                LIMIT ?2
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("fts prepare failed: {err}"))
            })?;

        let hits = stmt
            .query_map(params![sanitized, limit as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
            })
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("fts query failed: {err}"))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("fts row error: {err}"))
            })?;
        Ok(hits)
    }

    pub fn all_tracks_as_occurrences(&self) -> Result<Vec<OccurrenceRow>> {
        let playlist_counts = self.track_playlist_counts()?;
        let liked_ids = self.liked_track_set()?;
        let tags_map = self.all_track_tags()?;

        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT t.id, t.uri, t.title, t.artist, t.album, t.year, t.playable,
                       af.tempo, af.energy, af.valence, t.plays, t.skip_rate, t.isrc
                FROM tracks t
                LEFT JOIN audio_features af ON af.track_id = t.id
                ORDER BY t.artist COLLATE NOCASE ASC, t.title COLLATE NOCASE ASC
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;

        let mut rows = stmt
            .query_map([], |r| {
                let tid: String = r.get(0)?;
                let short_ref = Some(format!("t:{}", &tid[..tid.len().min(5)]));
                let playlist_count = playlist_counts.get(&tid).copied().unwrap_or(0);
                let liked = liked_ids.contains(&tid);
                let tags = tags_map.get(&tid).cloned().unwrap_or_default();
                Ok(OccurrenceRow {
                    occ: format!("lib/{tid}"),
                    pos: 0,
                    kind: ItemKind::Track,
                    r#ref: short_ref,
                    uri: Some(r.get::<_, String>(1)?),
                    title: r.get(2)?,
                    artist: r.get(3)?,
                    album: r.get(4)?,
                    year: r.get(5)?,
                    isrc: r.get(12)?,
                    added_at: None,
                    playable: r.get::<_, Option<i32>>(6)?.map(|v| v != 0),
                    bpm: r.get(7)?,
                    energy: r.get(8)?,
                    valence: r.get(9)?,
                    tags,
                    plays: r.get(10)?,
                    skip_rate: r.get(11)?,
                    playlist_count,
                    liked,
                })
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

        for (pos, row) in rows.iter_mut().enumerate() {
            row.pos = pos;
        }
        Ok(rows)
    }

    pub fn allocate_id(&self, prefix: &str) -> Result<String> {
        let next_val: i64 = self
            .conn
            .query_row(
                "
                INSERT INTO id_sequences (prefix, last_val)
                VALUES (?1, 1)
                ON CONFLICT(prefix) DO UPDATE SET last_val = id_sequences.last_val + 1
                RETURNING last_val
                ",
                params![prefix],
                |r| r.get(0),
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("allocate id failed: {err}"))
            })?;
        Ok(format!("{prefix}_{next_val:04}"))
    }

    /// Atomically allocates the next monotonic `p_NNNN` ID, invokes `build(&plan_id)`, and
    /// persists the compiled plan inside a single `BEGIN IMMEDIATE` transaction. If `build`
    /// returns `Err(...)` (e.g. `E_WOULD_ORPHAN`), the transaction rolls back so no ID is burned.
    pub fn compile_and_save_plan<T, F>(&mut self, created_at: &str, build: F) -> Result<T>
    where
        F: FnOnce(&str) -> Result<(String, String, String, T)>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("begin plan tx failed: {err}"))
            })?;

        let next_val: i64 = tx
            .query_row(
                "
                INSERT INTO id_sequences (prefix, last_val)
                VALUES ('p', 1)
                ON CONFLICT(prefix) DO UPDATE SET last_val = id_sequences.last_val + 1
                RETURNING last_val
                ",
                [],
                |r| r.get(0),
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("allocate plan id failed: {err}"),
                )
            })?;
        let plan_id = format!("p_{next_val:04}");

        let (digest, risk, payload_json, out) = build(&plan_id)?;
        tx.execute(
            "INSERT INTO plans (plan_id, digest, risk, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![plan_id, digest, risk, payload_json, created_at],
        )
        .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("save plan failed: {err}")))?;

        tx.commit().map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("commit plan tx failed: {err}"),
            )
        })?;
        Ok(out)
    }

    pub fn save_plan(
        &self,
        plan_id: &str,
        digest: &str,
        risk: &str,
        payload_json: &str,
        created_at: &str,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO plans (plan_id, digest, risk, payload_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![plan_id, digest, risk, payload_json, created_at],
            )
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("save plan failed: {err}")))?;
        Ok(())
    }

    pub fn load_plan_json(&self, plan_id: &str) -> Result<(String, String)> {
        self.conn
            .query_row(
                "SELECT digest, payload_json FROM plans WHERE plan_id = ?1",
                params![plan_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("load plan failed: {err}"))
            })?
            .ok_or_else(|| {
                SpotiError::new(ErrorCode::ENotFound, format!("plan `{plan_id}` not found"))
                    .with_fix("spoticli plan ls")
            })
    }

    pub fn list_plans(&self) -> Result<Vec<(String, String, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT plan_id, digest, risk, created_at FROM plans ORDER BY created_at DESC")
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;
        Ok(rows)
    }

    pub fn save_run(
        &self,
        run_id: &str,
        plan_id: &str,
        status: &str,
        payload_json: &str,
        updated_at: &str,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO runs (run_id, plan_id, status, payload_json, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![run_id, plan_id, status, payload_json, updated_at],
            )
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("save run failed: {err}")))?;
        Ok(())
    }

    pub fn load_run_json(&self, run_id: &str) -> Result<(String, String, String)> {
        self.conn
            .query_row(
                "SELECT plan_id, status, payload_json FROM runs WHERE run_id = ?1",
                params![run_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("load run failed: {err}"))
            })?
            .ok_or_else(|| {
                SpotiError::new(ErrorCode::ENotFound, format!("run `{run_id}` not found"))
                    .with_fix("spoticli run ls")
            })
    }

    pub fn list_runs(&self) -> Result<Vec<(String, String, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT run_id, plan_id, status, updated_at FROM runs ORDER BY updated_at DESC, run_id DESC")
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;
        Ok(rows)
    }

    pub fn isrc_by_uri_map(&self) -> Result<BTreeMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT uri, isrc FROM tracks WHERE isrc IS NOT NULL AND isrc != ''")
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;
        let mut map = BTreeMap::new();
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?;
        for pair in rows {
            let (uri, isrc) = pair.map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("row read failed: {err}"))
            })?;
            map.insert(uri, isrc);
        }
        Ok(map)
    }

    pub fn latest_liked_watermark(&self) -> Result<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT track_id, added_at FROM liked_tracks ORDER BY added_at DESC, track_id ASC LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("query watermark failed: {err}"))
            })
    }

    pub fn track_playlist_counts(&self) -> Result<HashMap<String, usize>> {
        let mut stmt = self
            .conn
            .prepare(
                "
                SELECT o.track_id, COUNT(DISTINCT p.id)
                FROM playlists p
                JOIN occurrences o ON o.view_id = p.latest_view_id
                WHERE o.track_id IS NOT NULL
                GROUP BY o.track_id
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;
        let mut map = HashMap::new();
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?;
        for pair in rows {
            let (tid, cnt) = pair.map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("row read failed: {err}"))
            })?;
            map.insert(tid, cnt);
        }
        Ok(map)
    }

    pub fn liked_track_set(&self) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT track_id FROM liked_tracks")
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?;
        let mut set = HashSet::new();
        for item in rows {
            set.insert(item.map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("row read failed: {err}"))
            })?);
        }
        Ok(set)
    }

    fn all_track_tags(&self) -> Result<HashMap<String, Vec<String>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT track_id, tag FROM track_tags ORDER BY weight DESC, tag ASC")
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?;
        for pair in rows {
            let (tid, tag) = pair.map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("row read failed: {err}"))
            })?;
            map.entry(tid).or_default().push(tag);
        }
        Ok(map)
    }
}

pub struct HistoryTrack {
    pub uri: String,
    pub artist: String,
    pub title: String,
    pub duration_ms: Option<u32>,
}

fn insert_tags_and_refresh_fts(conn: &Connection, track_id: &str, tags: &[&str]) -> Result<()> {
    {
        let mut stmt = conn
            .prepare_cached(
                "INSERT OR REPLACE INTO track_tags (track_id, tag, weight) VALUES (?1, ?2, 1.0)",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare tag failed: {err}"))
            })?;
        for tag in tags {
            stmt.execute(params![track_id, tag.to_ascii_lowercase()])
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("insert tag failed: {err}"))
                })?;
        }
    }
    refresh_track_fts(conn, track_id)
}

fn refresh_track_fts(conn: &Connection, track_id: &str) -> Result<()> {
    let db_err = |err: rusqlite::Error| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("refresh tracks_fts failed: {err}"),
        )
    };
    let row: Option<(i64, String, String, String, String)> = conn
        .prepare_cached(
            "
            SELECT t.rowid, t.title, t.artist, t.album,
                   COALESCE((SELECT GROUP_CONCAT(tag, ' ') FROM track_tags WHERE track_id = ?1), '')
            FROM tracks t
            WHERE t.id = ?1
            ",
        )
        .map_err(db_err)?
        .query_row(params![track_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()
        .map_err(db_err)?;

    let Some((rowid, title, artist, album, tags)) = row else {
        return Ok(());
    };

    conn.prepare_cached("DELETE FROM tracks_fts WHERE rowid = ?1")
        .map_err(db_err)?
        .execute(params![rowid])
        .map_err(db_err)?;

    conn.prepare_cached(
        "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, tags) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .map_err(db_err)?
    .execute(params![rowid, track_id, title, artist, album, tags])
    .map_err(db_err)?;

    Ok(())
}

fn record_credits_on(conn: &Connection, tid: &str, credits: &[(String, String)]) -> Result<()> {
    conn.prepare_cached("DELETE FROM track_artists WHERE track_id=?1")
        .map_err(database_error)?
        .execute([tid])
        .map_err(database_error)?;
    let mut artist = conn
        .prepare_cached(
            "INSERT INTO artists(id,name) VALUES (?1,?2)
         ON CONFLICT(id) DO UPDATE SET name=excluded.name WHERE artists.name=''",
        )
        .map_err(database_error)?;
    let mut link = conn
        .prepare_cached(
            "INSERT OR REPLACE INTO track_artists(track_id,artist_id,pos) VALUES (?1,?2,?3)",
        )
        .map_err(database_error)?;
    for (pos, (id, name)) in credits.iter().enumerate() {
        artist.execute(params![id, name]).map_err(database_error)?;
        link.execute(params![tid, id, pos as i64])
            .map_err(database_error)?;
    }
    Ok(())
}

fn record_release_on(conn: &Connection, r: &spoticli_core::model::TrackRelease) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO track_releases
         (track_id,album_id,album_type,total_tracks,disc_number,track_number,duration_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
    )
    .map_err(database_error)?
    .execute(params![
        r.track_id,
        r.album_id,
        r.album_type,
        r.total_tracks,
        r.disc_number,
        r.track_number,
        r.duration_ms
    ])
    .map_err(database_error)?;
    Ok(())
}

fn upsert_track_on(conn: &Connection, tid: &str, item: &IngestItem) -> Result<()> {
    let uri = item
        .uri
        .clone()
        .unwrap_or_else(|| format!("spotify:track:{tid}"));
    conn.prepare_cached(
        "
        INSERT INTO tracks (id, uri, title, artist, album, year, isrc, playable)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            artist = excluded.artist,
            album = excluded.album,
            year = COALESCE(excluded.year, tracks.year),
            isrc = COALESCE(excluded.isrc, tracks.isrc),
            playable = COALESCE(excluded.playable, tracks.playable)
        ",
    )
    .map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("prepare upsert track failed: {err}"),
        )
    })?
    .execute(params![
        tid,
        uri,
        item.title,
        item.artist,
        item.album,
        item.year,
        item.isrc,
        item.playable.map(i32::from),
    ])
    .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("upsert track failed: {err}")))?;
    refresh_track_fts(conn, tid)
}

fn upsert_liked_on(conn: &Connection, item: &IngestItem, added_at: &str) -> Result<()> {
    let Some(tid) = item.track_id.as_deref() else {
        return Ok(());
    };
    upsert_track_on(conn, tid, item)?;
    conn.prepare_cached("INSERT OR REPLACE INTO liked_tracks (track_id, added_at) VALUES (?1, ?2)")
        .map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("prepare insert liked_tracks failed: {err}"),
            )
        })?
        .execute(params![tid, added_at])
        .map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("insert liked_tracks failed: {err}"),
            )
        })?;
    Ok(())
}

fn match_bare_playlist_token(all: &[PlaylistRecord], tok: &str) -> Vec<PlaylistRecord> {
    let exact_id: Vec<_> = all.iter().filter(|p| p.id == tok).cloned().collect();
    if !exact_id.is_empty() {
        return exact_id;
    }
    let pfx: Vec<_> = all
        .iter()
        .filter(|p| p.id.starts_with(tok))
        .cloned()
        .collect();
    if !pfx.is_empty() {
        return pfx;
    }
    let exact_name: Vec<_> = all
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(tok))
        .cloned()
        .collect();
    if !exact_name.is_empty() {
        return exact_name;
    }
    let lower = tok.to_ascii_lowercase();
    all.iter()
        .filter(|p| p.name.to_ascii_lowercase().contains(&lower))
        .cloned()
        .collect()
}

fn unique_prefix<'a>(target: &'a str, all: &[String], min_len: usize) -> &'a str {
    let max_len = target.len();
    for len in min_len.min(max_len)..=max_len {
        let prefix = &target[..len];
        let matches = all.iter().filter(|id| id.starts_with(prefix)).count();
        if matches <= 1 {
            return prefix;
        }
    }
    target
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some(f64::midpoint(values[mid - 1], values[mid]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_playlist(id: &str, name: &str) -> PlaylistRecord {
        PlaylistRecord {
            id: id.to_owned(),
            short_ref: String::new(),
            name: name.to_owned(),
            description: "initial desc".to_owned(),
            owner_id: "me".to_owned(),
            owned_by_me: true,
            collaborative: false,
            public: Some(false),
            snapshot_id: Some("snap_1".to_owned()),
            coverage: Coverage::Complete,
            item_count: None,
            latest_view_id: None,
            last_added_at: None,
        }
    }

    fn sample_ingest(
        id: &str,
        title: &str,
        artist: &str,
        album: &str,
        isrc: Option<&str>,
    ) -> IngestItem {
        IngestItem {
            kind: ItemKind::Track,
            track_id: Some(id.to_owned()),
            uri: Some(format!("spotify:track:{id}")),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            year: Some(2001),
            isrc: isrc.map(str::to_owned),
            added_at: Some("2025-01-10T12:00:00Z".to_owned()),
            playable: Some(true),
        }
    }

    #[test]
    fn legacy_selection_survives_release_migration_and_reopen() {
        let path = std::env::temp_dir().join(format!(
            "spoticli_legacy_{}_{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("
            CREATE TABLE sets(name TEXT PRIMARY KEY,source_desc TEXT NOT NULL,created_at TEXT NOT NULL);
            CREATE TABLE set_members(
                set_name TEXT NOT NULL REFERENCES sets(name) ON DELETE CASCADE,
                ord INTEGER NOT NULL,occ_ref TEXT NOT NULL,track_id TEXT,uri TEXT,
                title TEXT NOT NULL,artist TEXT NOT NULL,album TEXT NOT NULL,year INTEGER,
                kind TEXT NOT NULL, PRIMARY KEY(set_name,ord));
            INSERT INTO sets VALUES('old','liked','2025-01-01');
            INSERT INTO set_members VALUES('old',0,'liked/0','a','spotify:track:a','Overture','Test','Suite',2001,'track');
        ").unwrap();
        drop(conn);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load_set("old").unwrap()[0].added_at, None);
        store
            .upsert_liked(
                &sample_ingest("a", "Overture", "Test", "Suite", None),
                "2025-01-01",
            )
            .unwrap();
        let release = spoticli_core::model::TrackRelease {
            track_id: "a".into(),
            album_id: "suite".into(),
            album_type: Some("album".into()),
            total_tracks: Some(9),
            disc_number: Some(1),
            track_number: Some(2),
            duration_ms: Some(9000),
        };
        store
            .record_releases(std::slice::from_ref(&release))
            .unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.track_release("a").unwrap(), Some(release));
        assert_eq!(
            reopened.load_set("old").unwrap()[0].uri.as_deref(),
            Some("spotify:track:a")
        );
    }

    #[test]
    fn cluster_runs_save_load_update_and_selectors() {
        let mut store = Store::open_in_memory().expect("open in memory");
        let pl = sample_playlist("pl_main_0001", "Main Mix");
        store.upsert_playlist_meta(&pl).expect("upsert playlist");
        let items = vec![
            sample_ingest(
                "trk_a1",
                "Teardrop",
                "Massive Attack",
                "Mezzanine",
                Some("GBAAA9800001"),
            ),
            sample_ingest(
                "trk_b2",
                "Windowlicker",
                "Aphex Twin",
                "Windowlicker EP",
                Some("GBWAR9900002"),
            ),
            sample_ingest(
                "trk_c3",
                "Archangel",
                "Burial",
                "Untrue",
                Some("GBHYP0700003"),
            ),
        ];
        store
            .ingest_playlist_view(
                "pl_main_0001",
                Some("snap_1"),
                Coverage::Complete,
                "2025-01-15T00:00:00Z",
                &items,
            )
            .expect("ingest playlist");

        let pl_loaded = store
            .resolve_playlist("pl_main_0001")
            .expect("resolve playlist");
        let occs = store
            .load_playlist_occurrences(&pl_loaded)
            .expect("load occs");
        assert_eq!(occs.len(), 3);

        let run1 = store.allocate_cluster_run_id().expect("alloc run 1");
        let run2 = store.allocate_cluster_run_id().expect("alloc run 2");
        assert_eq!(run1, 1);
        assert_eq!(run2, 2);

        store
            .save_cluster_run(
                run1,
                "Main Mix",
                r#"{"run_id":1,"k":2}"#,
                "2025-01-15T01:00:00Z",
                &[(1, &occs[0]), (2, &occs[1]), (2, &occs[2])],
            )
            .expect("save cluster run");

        let (src, json) = store
            .load_cluster_run_json(run1)
            .expect("load cluster json");
        assert_eq!(src, "Main Mix");
        assert_eq!(json, r#"{"run_id":1,"k":2}"#);

        // Enrich after saving cluster to verify live joins on load.
        store
            .upsert_features(
                "trk_b2",
                &AudioFeatures {
                    tempo: Some(128.0),
                    energy: Some(0.85),
                    valence: Some(0.45),
                    danceability: None,
                    acousticness: None,
                    instrumentalness: None,
                },
            )
            .expect("upsert features");
        store
            .add_tags("trk_b2", &["idm", "electronic"])
            .expect("add tags");
        store
            .upsert_liked(&items[1], "2025-01-16T00:00:00Z")
            .expect("upsert liked");

        let (label_grp, cov_grp, grp2) =
            store.load_source_occurrences("c:1.2").expect("load c:1.2");
        assert_eq!(label_grp.as_deref(), Some("c:1.2"));
        assert_eq!(cov_grp, Coverage::Complete);
        assert_eq!(grp2.len(), 2);
        assert_eq!(grp2[0].title, "Windowlicker");
        assert_eq!(grp2[0].bpm, Some(128.0));
        assert_eq!(grp2[0].isrc.as_deref(), Some("GBWAR9900002"));
        assert!(grp2[0].liked);
        assert_eq!(grp2[0].playlist_count, 1);
        assert_eq!(
            grp2[0].tags,
            vec!["electronic".to_owned(), "idm".to_owned()]
        );
        assert_eq!(grp2[1].title, "Archangel");
        assert_eq!(grp2[1].isrc.as_deref(), Some("GBHYP0700003"));

        let (label_all, cov_all, all_members) =
            store.load_source_occurrences("c:1").expect("load c:1");
        assert_eq!(label_all.as_deref(), Some("c:1"));
        assert_eq!(cov_all, Coverage::Complete);
        assert_eq!(all_members.len(), 3);

        // Missing group returns ENotFound.
        let missing_grp = store
            .load_source_occurrences("c:1.9")
            .expect_err("missing group should fail");
        assert_eq!(missing_grp.code, ErrorCode::ENotFound);
        assert!(missing_grp.message.contains("c:1.9"));

        // Missing run returns ENotFound.
        let missing_run = store
            .load_cluster_run_json(99)
            .expect_err("missing run should fail");
        assert_eq!(missing_run.code, ErrorCode::ENotFound);

        // Updating an existing cluster run replaces its payload and members.
        store
            .save_cluster_run(
                run1,
                "Main Mix v2",
                r#"{"run_id":1,"k":1}"#,
                "2025-01-16T02:00:00Z",
                &[(1, &occs[0])],
            )
            .expect("update cluster run");
        let (src2, json2) = store.load_cluster_run_json(run1).expect("reload json");
        assert_eq!(src2, "Main Mix v2");
        assert_eq!(json2, r#"{"run_id":1,"k":1}"#);
        let updated = store
            .load_cluster_occurrences(run1, None)
            .expect("reload members");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].title, "Teardrop");
        assert!(store.load_cluster_occurrences(run1, Some(2)).is_err());
    }

    #[test]
    fn replace_liked_prunes_unliked_and_indexes_liked_only_tracks_in_fts() {
        let mut store = Store::open_in_memory().expect("open in memory");
        let t1 = sample_ingest(
            "lik_01",
            "Halcyon On And On",
            "Orbital",
            "Orbital 2",
            Some("GBLDN9300001"),
        );
        let t2 = sample_ingest(
            "lik_02",
            "Roygbiv",
            "Boards of Canada",
            "Music Has the Right to Children",
            Some("GBWAR9800002"),
        );
        let t3 = sample_ingest(
            "lik_03",
            "Kiara",
            "Bonobo",
            "Black Sands",
            Some("GBZEN1000003"),
        );

        // Upsert liked-only track directly and confirm FTS5 indexes it.
        store
            .upsert_liked(&t1, "2025-01-01T00:00:00Z")
            .expect("upsert liked t1");
        let hits = store
            .fts_search_tracks("Halcyon", 10)
            .expect("fts search t1");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "lik_01");

        // Replace liked set with [t2, t3]: t1 must be pruned (count = 1), t2 & t3 indexed in FTS5.
        let pruned = store
            .replace_liked(&[
                (t2.clone(), "2025-01-02T00:00:00Z".to_owned()),
                (t3.clone(), "2025-01-03T00:00:00Z".to_owned()),
            ])
            .expect("replace liked");
        assert_eq!(pruned, 1);

        let liked = store.load_liked_occurrences().expect("load liked");
        let liked_titles: Vec<&str> = liked.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(liked_titles, vec!["Kiara", "Roygbiv"]);
        assert_eq!(liked[0].isrc.as_deref(), Some("GBZEN1000003"));
        assert_eq!(liked[1].isrc.as_deref(), Some("GBWAR9800002"));

        let fts_roygbiv = store
            .fts_search_tracks("Roygbiv", 10)
            .expect("fts search t2");
        assert_eq!(fts_roygbiv.len(), 1);
        assert_eq!(fts_roygbiv[0].0, "lik_02");

        let fts_bonobo = store
            .fts_search_tracks("Bonobo", 10)
            .expect("fts search t3");
        assert_eq!(fts_bonobo.len(), 1);
        assert_eq!(fts_bonobo[0].0, "lik_03");

        // record_saved_liked_uris re-likes mirrored t1, ignores already-liked t2, unmirrored & non-track URIs.
        let inserted = store
            .record_saved_liked_uris(
                &[
                    "spotify:track:lik_01".to_owned(),
                    "spotify:track:lik_02".to_owned(),
                    "spotify:track:not_in_mirror".to_owned(),
                    "spotify:episode:ep_999".to_owned(),
                ],
                "2025-01-05T00:00:00Z",
            )
            .expect("record saved liked uris");
        assert_eq!(inserted, 1);
        assert!(
            store
                .liked_track_set()
                .expect("liked set")
                .contains("lik_01")
        );
    }

    #[test]
    fn fts_preserves_tags_across_reingest_and_accumulates_add_tags() {
        let mut store = Store::open_in_memory().expect("open in memory");
        let pl = sample_playlist("pl_fts_0001", "FTS Playlist");
        store.upsert_playlist_meta(&pl).expect("upsert playlist");
        let track = sample_ingest(
            "trk_fts1",
            "Dayvan Cowboy",
            "Boards of Canada",
            "The Campfire Headphase",
            None,
        );

        store
            .ingest_playlist_view(
                "pl_fts_0001",
                Some("snap_1"),
                Coverage::Complete,
                "2025-02-01T00:00:00Z",
                std::slice::from_ref(&track),
            )
            .expect("initial ingest");

        // Two separate add_tags calls must BOTH remain searchable in tracks_fts.
        store
            .add_tags("trk_fts1", &["downtempo"])
            .expect("first add_tags");
        store
            .add_tags("trk_fts1", &["shoegaze"])
            .expect("second add_tags");

        let hit_first = store
            .fts_search_tracks("downtempo", 10)
            .expect("fts downtempo");
        assert_eq!(hit_first.len(), 1);
        assert_eq!(hit_first[0].0, "trk_fts1");

        let hit_second = store
            .fts_search_tracks("shoegaze", 10)
            .expect("fts shoegaze");
        assert_eq!(hit_second.len(), 1);
        assert_eq!(hit_second[0].0, "trk_fts1");

        // Re-ingesting the playlist must NOT wipe existing tags from tracks_fts.
        store
            .ingest_playlist_view(
                "pl_fts_0001",
                Some("snap_2"),
                Coverage::Complete,
                "2025-02-02T00:00:00Z",
                std::slice::from_ref(&track),
            )
            .expect("second ingest");

        let hit_after_1 = store
            .fts_search_tracks("downtempo", 10)
            .expect("fts downtempo after reingest");
        assert_eq!(hit_after_1.len(), 1);
        assert_eq!(hit_after_1[0].0, "trk_fts1");

        let hit_after_2 = store
            .fts_search_tracks("shoegaze", 10)
            .expect("fts shoegaze after reingest");
        assert_eq!(hit_after_2.len(), 1);
        assert_eq!(hit_after_2[0].0, "trk_fts1");
    }

    #[test]
    fn mirror_meta_history_tracking_and_local_playlist_details() {
        let store = Store::open_in_memory().expect("open in memory");
        assert!(!store.has_history_imported().expect("fresh history false"));
        assert_eq!(store.get_meta("missing").expect("get missing"), None);

        store.set_meta("sync_v", "1").expect("set meta");
        assert_eq!(
            store.get_meta("sync_v").expect("get meta").as_deref(),
            Some("1")
        );
        store.set_meta("sync_v", "2").expect("update meta");
        assert_eq!(
            store.get_meta("sync_v").expect("get updated").as_deref(),
            Some("2")
        );

        // Case 1: mark_history_imported sets mirror_meta and flips has_history_imported.
        store
            .mark_history_imported("2025-03-01T10:00:00Z")
            .expect("mark history");
        assert!(store.has_history_imported().expect("marked history true"));
        assert_eq!(
            store
                .get_meta("history_imported_at")
                .expect("get history_imported_at")
                .as_deref(),
            Some("2025-03-01T10:00:00Z")
        );

        // Case 2: fresh store flips has_history_imported after set_track_history.
        let mut store2 = Store::open_in_memory().expect("open store2");
        let pl = sample_playlist("pl_hist_01", "History List");
        store2.upsert_playlist_meta(&pl).expect("upsert pl");
        store2
            .ingest_playlist_view(
                "pl_hist_01",
                Some("snap_1"),
                Coverage::Complete,
                "2025-03-01T00:00:00Z",
                &[sample_ingest(
                    "trk_h1",
                    "Nude",
                    "Radiohead",
                    "In Rainbows",
                    None,
                )],
            )
            .expect("ingest track");
        assert!(!store2.has_history_imported().expect("no history yet"));
        store2
            .set_track_history("trk_h1", 5, Some(0.1))
            .expect("set track history");
        assert!(
            store2
                .has_history_imported()
                .expect("track history makes true")
        );

        // update_playlist_details_local updates only supplied fields.
        store2
            .update_playlist_details_local("pl_hist_01", Some("Renamed"), None, Some(true))
            .expect("partial details update");
        let updated = store2
            .resolve_playlist("pl_hist_01")
            .expect("resolve updated");
        assert_eq!(updated.name, "Renamed");
        assert_eq!(updated.description, "initial desc");
        assert_eq!(updated.public, Some(true));

        store2
            .update_playlist_details_local("pl_hist_01", None, Some("new description"), None)
            .expect("desc update");
        let updated2 = store2
            .resolve_playlist("pl_hist_01")
            .expect("resolve updated2");
        assert_eq!(updated2.name, "Renamed");
        assert_eq!(updated2.description, "new description");
        assert_eq!(updated2.public, Some(true));
    }

    #[test]
    fn isrc_populated_everywhere_and_eval_membership_supports_sets_and_clusters() {
        let mut store = Store::open_in_memory().expect("open in memory");
        let pl_a = sample_playlist("pl_alpha_1", "Alpha");
        let pl_b = sample_playlist("pl_beta_2", "Beta");
        store.upsert_playlist_meta(&pl_a).expect("upsert alpha");
        store.upsert_playlist_meta(&pl_b).expect("upsert beta");

        let item1 = sample_ingest(
            "trk_001",
            "Everything In Its Right Place",
            "Radiohead",
            "Kid A",
            Some("GBAYE0000682"),
        );
        let item2 = sample_ingest(
            "trk_002",
            "Idioteque",
            "Radiohead",
            "Kid A",
            Some("GBAYE0000689"),
        );

        store
            .ingest_playlist_view(
                "pl_alpha_1",
                Some("s1"),
                Coverage::Complete,
                "2025-04-01T00:00:00Z",
                &[item1.clone(), item2.clone()],
            )
            .expect("ingest alpha");
        store
            .ingest_playlist_view(
                "pl_beta_2",
                Some("s2"),
                Coverage::Complete,
                "2025-04-01T00:00:00Z",
                std::slice::from_ref(&item2),
            )
            .expect("ingest beta");
        store
            .upsert_liked(&item1, "2025-04-02T00:00:00Z")
            .expect("like item1");

        let alpha_rec = store.resolve_playlist("pl_alpha_1").expect("resolve alpha");
        let alpha_rows = store
            .load_playlist_occurrences(&alpha_rec)
            .expect("load alpha occs");
        assert_eq!(alpha_rows.len(), 2);
        assert_eq!(alpha_rows[0].isrc.as_deref(), Some("GBAYE0000682"));
        assert_eq!(alpha_rows[1].isrc.as_deref(), Some("GBAYE0000689"));

        let all_rows = store.all_tracks_as_occurrences().expect("load all tracks");
        assert_eq!(all_rows.len(), 2);
        let isrc_by_title: HashMap<&str, Option<&str>> = all_rows
            .iter()
            .map(|r| (r.title.as_str(), r.isrc.as_deref()))
            .collect();
        assert_eq!(
            isrc_by_title.get("Everything In Its Right Place").copied(),
            Some(Some("GBAYE0000682"))
        );
        assert_eq!(
            isrc_by_title.get("Idioteque").copied(),
            Some(Some("GBAYE0000689"))
        );

        // Save set s:opener with item1 only, and verify ISRC on load_set.
        store
            .save_set("opener", "Alpha", "2025-04-03T00:00:00Z", &alpha_rows[..1])
            .expect("save set");
        let set_rows = store.load_set("opener").expect("load set");
        assert_eq!(set_rows.len(), 1);
        assert_eq!(set_rows[0].isrc.as_deref(), Some("GBAYE0000682"));

        // Save cluster run 1 with item1 in group 1 and item2 in group 2.
        let run_id = store.allocate_cluster_run_id().expect("alloc cluster");
        store
            .save_cluster_run(
                run_id,
                "Alpha",
                "{}",
                "2025-04-03T00:00:00Z",
                &[(1, &alpha_rows[0]), (2, &alpha_rows[1])],
            )
            .expect("save cluster");

        // Verify eval_membership across playlist, liked, s:name, c:run, and c:run.grp.
        assert_eq!(
            store.eval_membership(&alpha_rows[0], "liked"),
            EvalTri::True
        );
        assert_eq!(
            store.eval_membership(&alpha_rows[1], "liked"),
            EvalTri::False
        );

        assert_eq!(
            store.eval_membership(&alpha_rows[0], "Beta"),
            EvalTri::False
        );
        assert_eq!(store.eval_membership(&alpha_rows[1], "Beta"), EvalTri::True);

        assert_eq!(
            store.eval_membership(&alpha_rows[0], "s:opener"),
            EvalTri::True
        );
        assert_eq!(
            store.eval_membership(&alpha_rows[1], "s:opener"),
            EvalTri::False
        );

        assert_eq!(store.eval_membership(&alpha_rows[0], "c:1"), EvalTri::True);
        assert_eq!(
            store.eval_membership(&alpha_rows[0], "c:1.1"),
            EvalTri::True
        );
        assert_eq!(
            store.eval_membership(&alpha_rows[0], "c:1.2"),
            EvalTri::False
        );
        assert_eq!(
            store.eval_membership(&alpha_rows[1], "c:1.2"),
            EvalTri::True
        );
        assert_eq!(
            store.eval_membership(&alpha_rows[1], "c:99.1"),
            EvalTri::False
        );

        // Verify select_occurrences works end-to-end with in:s:... and in:c:... filters.
        let slice = store
            .select_occurrences(&SelectRequest {
                source: "Alpha",
                where_expr: Some("in:c:1.2 -in:s:opener"),
                take_membership: None,
                display_limit: None,
                after_offset: 0,
                save_as: None,
                created_at: "2025-04-03T00:00:00Z",
            })
            .expect("select with in:c and in:s");
        assert_eq!(slice.selected_count, 1);
        assert_eq!(slice.shown_rows[0].title, "Idioteque");
    }
}
