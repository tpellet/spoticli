//! Every upstream limit spoticli relies on, in one place.
//!
//! Each constant carries its value, its status and one source URL, in its doc comment and as a
//! row of [`TABLE`] (printed by `spoticli capabilities`). Status meanings:
//!
//! - `Documented`: the upstream's own documentation states the number.
//! - `Observed`: no official number; a live run or a public report showed it.
//! - `Chosen`: spoticli's own safety margin. The upstream publishes no number, or spoticli
//!   stays below the published one on purpose.
//!
//! Spotify publishes neither its request rate per window nor its daily quotas, so every pacing
//! and quota number here is `Chosen` and says which evidence it rests on. The evidence is the
//! live run of 2026-12-09: a full sync (about 865 requests in 4 min 47 s) passed, then 601
//! single-artist lookups ended in a 429 with `Retry-After: 86331`.

use serde::Serialize;

/// How far a number can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitStatus {
    Documented,
    Observed,
    Chosen,
}

/// One row of [`TABLE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limit {
    pub name: &'static str,
    pub upstream: &'static str,
    pub value: u64,
    pub status: LimitStatus,
    pub what: &'static str,
    pub source: &'static str,
}

/// Declares each limit once: the constant, its doc comment and its [`TABLE`] row.
macro_rules! upstream_limits {
    ($(
        $name:ident: $ty:ty = $value:expr, $upstream:literal, $status:ident,
        $what:literal, $source:literal;
    )*) => {
        $(
            #[doc = concat!(
                $what, "\n\nValue: `", stringify!($value), "`. Upstream: ", $upstream,
                ". Status: ", stringify!($status), ". Source: <", $source, ">"
            )]
            pub const $name: $ty = $value;
        )*

        /// Every limit of this module as data, in declaration order.
        #[allow(clippy::unnecessary_cast, clippy::cast_lossless)]
        pub const TABLE: &[Limit] = &[
            $(Limit {
                name: stringify!($name),
                upstream: $upstream,
                value: $name as u64,
                status: LimitStatus::$status,
                what: $what,
                source: $source,
            },)*
        ];
    };
}

upstream_limits! {
    // Request rate.
    SPOTIFY_WINDOW_SECS: u64 = 30, "spotify", Documented,
        "Spotify counts requests in a rolling 30 s window. It publishes no request count for the window.",
        "https://developer.spotify.com/documentation/web-api/concepts/rate-limits";
    SPOTIFY_REQUESTS_PER_WINDOW: u32 = 60, "spotify", Chosen,
        "Most Spotify requests spoticli starts in any rolling window. Margin: two thirds of the rate of the 2026-12-09 sync (about 90 per 30 s), which met no 429.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    SPOTIFY_BURST: u32 = 10, "spotify", Chosen,
        "Spotify requests that may start back to back before pacing begins. The docs warn that a sudden burst can be limited even at low traffic, so the burst stays small.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    RECCOBEATS_WINDOW_SECS: u64 = 30, "reccobeats", Chosen,
        "Window spoticli uses to pace ReccoBeats. ReccoBeats says its limits are configured internally and publishes none.",
        "https://reccobeats.com/docs/documentation/rate-limiting";
    RECCOBEATS_REQUESTS_PER_WINDOW: u32 = 120, "reccobeats", Chosen,
        "Most ReccoBeats requests spoticli starts in any rolling window (4 per second). Evidence: 737 back-to-back batches ran clean on 2026-12-09.",
        "https://reccobeats.com/docs/documentation/rate-limiting";
    RECCOBEATS_BURST: u32 = 10, "reccobeats", Chosen,
        "ReccoBeats requests that may start back to back before pacing begins.",
        "https://reccobeats.com/docs/documentation/rate-limiting";

    // 429 handling.
    RATE_LIMIT_RETRIES_PER_RUN: u32 = 1, "spotify", Chosen,
        "429 responses one run waits out and retries. Spotify allows three to five retries per request; spoticli stops the run on the second 429.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    PATIENT_MAX_WAIT_SECS: u64 = 300, "spotify", Chosen,
        "Longest Retry-After a long run (sync, enrich, plan apply) waits out. A longer one stops the run and is recorded.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    FAIL_FAST_MAX_WAIT_SECS: u64 = 2, "spotify", Chosen,
        "Longest Retry-After a short interactive command waits out.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    QUOTA_FALLBACK_WAIT_SECS: u64 = 3_600, "spotify", Chosen,
        "Block recorded for a QUOTA_EXCEEDED 429 that carries no Retry-After header. The docs promise the header and say the wait can be long.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";

    // Daily quota. Spotify groups endpoints into quota buckets and publishes neither the
    // groups nor their limits, so spoticli counts three buckets of its own.
    DAILY_WINDOW_SECS: u64 = 86_400, "spotify", Chosen,
        "Period of spoticli's own quota ledger. Spotify does not publish its quota period; the 2026-12-09 block lasted 86,331 s.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    SPOTIFY_DAILY_CAP_CATALOG: u64 = 300, "spotify", Chosen,
        "Catalog items (artists by ID) per rolling 24 h; a multi-ID request costs one unit per item. Margin: half of the 601 lookups that ended in the 24 h block.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    SPOTIFY_DAILY_CAP_READ: u64 = 600, "spotify", Chosen,
        "Library and playlist read requests per rolling 24 h. Kept at the total cap: on 2026-12-12 the quota block came after 622 reads and 184 writes.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    SPOTIFY_DAILY_CAP_WRITE: u64 = 300, "spotify", Chosen,
        "Write requests (POST, PUT, DELETE) per rolling 24 h. No evidence exists for writes; the cap fills the total cap next to the read cap.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    SPOTIFY_DAILY_CAP_TOTAL: u64 = 600, "spotify", Chosen,
        "All Spotify quota units per rolling 24 h. Margin: 75% of the 806 requests (18 minutes, no other traffic in the previous 24 h) after which Spotify answered QUOTA_EXCEEDED on 2026-12-12, with a Retry-After ending 24 h after the first of them.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal";
    GENRE_PROBE_BATCH: usize = 20, "spotify", Chosen,
        "Artists `enrich` fetches before it decides that Spotify serves no genres. All 601 artists fetched on 2026-12-09 had none.",
        "https://developer.spotify.com/personal/documentation/web-api/references/changes/february-2026";

    // Page and batch sizes.
    PLAYLISTS_PAGE_LIMIT: usize = 50, "spotify", Documented,
        "Maximum `limit` of GET /me/playlists.",
        "https://developer.spotify.com/personal/documentation/web-api/tutorials/read-playlists";
    SAVED_TRACKS_PAGE_LIMIT: usize = 50, "spotify", Documented,
        "Maximum `limit` of GET /me/tracks.",
        "https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml";
    PLAYLIST_ITEMS_READ_LIMIT: usize = 100, "spotify", Documented,
        "Maximum limit for GET /playlists/{playlist_id}/items in the Personal OpenAPI schema.",
        "https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml";
    PLAYLIST_ITEMS_WRITE_LIMIT: usize = 100, "spotify", Documented,
        "Maximum items per POST or DELETE /playlists/{id}/items request.",
        "https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml";
    PLAYLIST_MAX_ITEMS: usize = 10_000, "spotify", Observed,
        "Largest playlist Spotify accepts, as reported by users and forum moderators. The Web API docs state no cap.",
        "https://community.spotify.com/t5/Spotify-for-Developers/Hard-limit-on-playlist-changes/m-p/5822415";
    LIBRARY_URIS_BATCH_LIMIT: usize = 40, "spotify", Documented,
        "Maximum URIs per PUT or DELETE /me/library request.",
        "https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml";
    ARTISTS_BATCH_LIMIT: usize = 50, "spotify", Documented,
        "Maximum IDs per GET /artists request. Available again on the Personal tier since 2026-12-08; each ID costs one quota unit.",
        "https://developer.spotify.com/personal/documentation/web-api/references/changes/december-2026";
    TRACKS_BATCH_LIMIT: usize = 100, "spotify", Documented,
        "Maximum IDs per GET /tracks request. Each ID costs one catalog unit.",
        "https://developer.spotify.com/personal/documentation/web-api/reference/get-several-tracks";
    CATALOG_SEARCH_DEV_LIMIT: usize = 10, "spotify", Documented,
        "Maximum `limit` of GET /search since February 2026.",
        "https://developer.spotify.com/personal/documentation/web-api/references/changes/february-2026";
    RECCOBEATS_BATCH_LIMIT: usize = 40, "reccobeats", Observed,
        "Track IDs per GET /audio-features request. Evidence: 737 batches of 40 were accepted on 2026-12-09.",
        "https://reccobeats.com/docs/apis/get-audio-features";

    // Tokens and transport.
    ACCESS_TOKEN_LIFETIME_SECS: u64 = 3_600, "spotify-accounts", Documented,
        "Lifetime of a Spotify access token. spoticli reads `expires_in` from each token response; this is the documented value of that field.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/access-token";
    TOKEN_REFRESH_MARGIN_SECS: u64 = 60, "spotify-accounts", Chosen,
        "How long before expiry spoticli refreshes the access token, so no request fails with 401 first.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/refresh-tokens";
    REFRESH_TOKEN_LIFETIME_DAYS: u64 = 180, "spotify-accounts", Documented,
        "Lifetime of a refresh token, counted from `spoticli auth login`. A refresh does not extend it.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/refresh-tokens";
    HTTP_TIMEOUT_SECS: u64 = 20, "all", Chosen,
        "Client-side timeout of one HTTP request. No upstream documents a server-side timeout.",
        "https://developer.spotify.com/personal/documentation/web-api/concepts/api-calls";
}

/// spoticli's own grouping of Spotify endpoints for the daily quota ledger. Spotify groups
/// endpoints into quota buckets too, but publishes neither the groups nor their limits
/// (<https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaBucket {
    /// Catalog items fetched by ID (`GET /artists`, `GET /artists/{id}`): one unit per item.
    Catalog,
    /// Library and playlist reads (`GET /me`, `/me/playlists`, `/me/tracks`,
    /// `/playlists/{id}/items`): one unit per request.
    Read,
    /// Every `POST`, `PUT` and `DELETE`: one unit per request.
    Write,
}

impl QuotaBucket {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// Requests one paginated read of `items` items takes at `page_size` per page. An empty list
/// still costs one request.
pub const fn pages(items: usize, page_size: usize) -> usize {
    let pages = items.div_ceil(page_size);
    if pages == 0 { 1 } else { pages }
}
