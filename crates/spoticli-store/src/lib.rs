use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use spoticli_core::{
    AudioFeatures, CandidateMatch, Coverage, ErrorCode, EvalTri, Expr, ItemKind, OccurrenceRow,
    ParsedRef, PlaylistRecord, RefKind, Result, SpotiError, parse_query, parse_ref,
};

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
                    PRIMARY KEY (set_name, ord)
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
            })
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

                let track_rowid: i64 = tx
                    .prepare_cached("SELECT rowid FROM tracks WHERE id = ?1")
                    .map_err(|err| {
                        SpotiError::new(
                            ErrorCode::EInternal,
                            format!("prepare track rowid failed: {err}"),
                        )
                    })?
                    .query_row(params![tid], |r| r.get(0))
                    .map_err(|err| {
                        SpotiError::new(
                            ErrorCode::EInternal,
                            format!("query track rowid failed: {err}"),
                        )
                    })?;

                if let Ok(mut del_stmt) =
                    tx.prepare_cached("DELETE FROM tracks_fts WHERE rowid = ?1")
                {
                    let _ = del_stmt.execute(params![track_rowid]);
                }
                tx.prepare_cached(
                    "INSERT INTO tracks_fts (rowid, track_id, title, artist, album, tags) VALUES (?1, ?2, ?3, ?4, ?5, '')",
                )
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("prepare fts failed: {err}"))
                })?
                .execute(params![
                    track_rowid,
                    tid,
                    item.title,
                    item.artist,
                    item.album
                ])
                .map_err(|err| {
                    SpotiError::new(ErrorCode::EInternal, format!("fts index failed: {err}"))
                })?;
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
        let Some(tid) = &item.track_id else {
            return Ok(());
        };
        let uri = item
            .uri
            .clone()
            .unwrap_or_else(|| format!("spotify:track:{tid}"));
        self.conn
            .execute(
                "
                INSERT INTO tracks (id, uri, title, artist, album, year, isrc, playable)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(id) DO UPDATE SET
                    title = excluded.title,
                    artist = excluded.artist,
                    album = excluded.album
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
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("upsert liked track failed: {err}"),
                )
            })?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO liked_tracks (track_id, added_at) VALUES (?1, ?2)",
                params![tid, added_at],
            )
            .map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("insert liked_tracks failed: {err}"),
                )
            })?;
        Ok(())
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
        {
            let mut stmt = self
                .conn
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
        let joined = tags.join(" ");
        if let Ok(mut fts_stmt) = self.conn.prepare_cached(
            "UPDATE tracks_fts SET tags = ?2 WHERE rowid = (SELECT rowid FROM tracks WHERE id = ?1)",
        ) {
            let _ = fts_stmt.execute(params![track_id, joined]);
        }
        Ok(())
    }

    /// Replaces the credited artist IDs of each mirrored track (call after ingesting the tracks).
    pub fn record_track_artists(&mut self, links: &[(String, Vec<String>)]) -> Result<()> {
        let db_err = |err: rusqlite::Error| {
            SpotiError::new(ErrorCode::EInternal, format!("track_artists: {err}"))
        };
        let tx = self.conn.transaction().map_err(db_err)?;
        {
            let mut clear = tx
                .prepare_cached("DELETE FROM track_artists WHERE track_id = ?1")
                .map_err(db_err)?;
            let mut artist = tx
                .prepare_cached("INSERT OR IGNORE INTO artists (id) VALUES (?1)")
                .map_err(db_err)?;
            let mut link = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO track_artists (track_id, artist_id, pos) VALUES (?1, ?2, ?3)",
                )
                .map_err(db_err)?;
            for (track_id, artist_ids) in links {
                clear.execute(params![track_id]).map_err(db_err)?;
                for (pos, artist_id) in artist_ids.iter().enumerate() {
                    artist.execute(params![artist_id]).map_err(db_err)?;
                    link.execute(params![track_id, artist_id, pos as i64])
                        .map_err(db_err)?;
                }
            }
        }
        tx.commit().map_err(db_err)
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
        self.conn
            .execute(
                "INSERT INTO artists (id, name, genres, fetched_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name, genres = excluded.genres, fetched_at = excluded.fetched_at",
                params![artist_id, name, genres.join("\n"), fetched_at],
            )
            .map_err(db_err)?;
        let track_ids = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT track_id FROM track_artists WHERE artist_id = ?1")
                .map_err(db_err)?;
            stmt.query_map(params![artist_id], |row| row.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?
        };
        for track_id in &track_ids {
            let joined_genres = {
                let mut stmt = self
                    .conn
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
                self.add_tags(track_id, &tags)?;
            }
        }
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
            1 => Ok(matches.into_iter().next().expect("single match")),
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
                       COALESCE(t.plays, 0), t.skip_rate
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
                       af.tempo, af.energy, af.valence, t.plays, t.skip_rate
                FROM liked_tracks l
                JOIN tracks t ON t.id = l.track_id
                LEFT JOIN audio_features af ON af.track_id = t.id
                ORDER BY l.added_at DESC, t.id ASC
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;

        let rows = stmt
            .query_map([], |r| {
                let tid: String = r.get(0)?;
                let short_ref = Some(format!("t:{}", &tid[..tid.len().min(5)]));
                let pl_count = playlist_counts.get(&tid).copied().unwrap_or(0);
                let tags = tags_map.get(&tid).cloned().unwrap_or_default();
                Ok((
                    tid,
                    short_ref,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<i32>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<i32>>(7)?.map(|v| v != 0),
                    r.get::<_, Option<f64>>(8)?,
                    r.get::<_, Option<f64>>(9)?,
                    r.get::<_, Option<f64>>(10)?,
                    r.get::<_, u32>(11)?,
                    r.get::<_, Option<f64>>(12)?,
                    pl_count,
                    tags,
                ))
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

        Ok(rows
            .into_iter()
            .enumerate()
            .map(
                |(
                    pos,
                    (
                        _tid,
                        short_ref,
                        uri,
                        title,
                        artist,
                        album,
                        year,
                        added_at,
                        playable,
                        bpm,
                        energy,
                        valence,
                        plays,
                        skip_rate,
                        playlist_count,
                        tags,
                    ),
                )| OccurrenceRow {
                    occ: format!("liked/{pos}"),
                    pos,
                    kind: ItemKind::Track,
                    r#ref: short_ref,
                    uri: Some(uri),
                    artist,
                    title,
                    album,
                    year,
                    added_at: Some(added_at),
                    bpm,
                    energy,
                    valence,
                    tags,
                    plays,
                    skip_rate,
                    playable,
                    playlist_count,
                    liked: true,
                },
            )
            .collect())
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

        let mut selected: Vec<OccurrenceRow> = base_rows
            .into_iter()
            .filter(|row| {
                expr.evaluate(row, &|r, s| self.eval_membership(r, s))
                    .is_true()
            })
            .collect();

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

    fn eval_membership(&self, row: &OccurrenceRow, target: &str) -> EvalTri {
        if target.eq_ignore_ascii_case("liked") {
            return if row.liked {
                EvalTri::True
            } else {
                EvalTri::False
            };
        }
        let Some(uri) = row.uri.as_deref() else {
            return EvalTri::False;
        };
        if let Ok(pl) = self.resolve_playlist(target)
            && let Some(vid) = pl.latest_view_id
        {
            let count: i64 = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM occurrences WHERE view_id = ?1 AND uri = ?2",
                    params![vid as i64, uri],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            return if count > 0 {
                EvalTri::True
            } else {
                EvalTri::False
            };
        }
        EvalTri::False
    }

    pub fn save_set(
        &self,
        name: &str,
        source_desc: &str,
        created_at: &str,
        rows: &[OccurrenceRow],
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO sets (name, source_desc, created_at) VALUES (?1, ?2, ?3)",
                params![name, source_desc, created_at],
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("save set failed: {err}"))
            })?;
        self.conn
            .execute("DELETE FROM set_members WHERE set_name = ?1", params![name])
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("clear set failed: {err}"))
            })?;

        for (ord, row) in rows.iter().enumerate() {
            let tid = row
                .uri
                .as_deref()
                .and_then(|u| u.strip_prefix("spotify:track:"))
                .map(str::to_owned);
            self.conn
                .execute(
                    "
                    INSERT INTO set_members (
                        set_name, ord, occ_ref, track_id, uri, title, artist, album, year, kind
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                    ",
                    params![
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
                    ],
                )
                .map_err(|err| {
                    SpotiError::new(
                        ErrorCode::EInternal,
                        format!("insert set member failed: {err}"),
                    )
                })?;
        }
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
                       af.tempo, af.energy, af.valence, COALESCE(t.plays, 0), t.skip_rate, t.playable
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
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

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
                       af.tempo, af.energy, af.valence, t.plays, t.skip_rate
                FROM tracks t
                LEFT JOIN audio_features af ON af.track_id = t.id
                ORDER BY t.artist COLLATE NOCASE ASC, t.title COLLATE NOCASE ASC
                ",
            )
            .map_err(|err| {
                SpotiError::new(ErrorCode::EInternal, format!("prepare failed: {err}"))
            })?;

        let rows = stmt
            .query_map([], |r| {
                let tid: String = r.get(0)?;
                let short_ref = Some(format!("t:{}", &tid[..tid.len().min(5)]));
                let pl_count = playlist_counts.get(&tid).copied().unwrap_or(0);
                let liked = liked_ids.contains(&tid);
                let tags = tags_map.get(&tid).cloned().unwrap_or_default();
                Ok((
                    tid,
                    short_ref,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<i32>>(5)?,
                    r.get::<_, Option<i32>>(6)?.map(|v| v != 0),
                    r.get::<_, Option<f64>>(7)?,
                    r.get::<_, Option<f64>>(8)?,
                    r.get::<_, Option<f64>>(9)?,
                    r.get::<_, u32>(10)?,
                    r.get::<_, Option<f64>>(11)?,
                    pl_count,
                    liked,
                    tags,
                ))
            })
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("query failed: {err}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| SpotiError::new(ErrorCode::EInternal, format!("row error: {err}")))?;

        Ok(rows
            .into_iter()
            .enumerate()
            .map(
                |(
                    pos,
                    (
                        tid,
                        short_ref,
                        uri,
                        title,
                        artist,
                        album,
                        year,
                        playable,
                        bpm,
                        energy,
                        valence,
                        plays,
                        skip_rate,
                        playlist_count,
                        liked,
                        tags,
                    ),
                )| OccurrenceRow {
                    occ: format!("lib/{tid}"),
                    pos,
                    kind: ItemKind::Track,
                    r#ref: short_ref,
                    uri: Some(uri),
                    artist,
                    title,
                    album,
                    year,
                    added_at: None,
                    bpm,
                    energy,
                    valence,
                    tags,
                    plays,
                    skip_rate,
                    playable,
                    playlist_count,
                    liked,
                },
            )
            .collect())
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
