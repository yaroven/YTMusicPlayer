//! YouTube Music catalog: search by category, artist / album / playlist
//! pages, the home page, radio ("Up next") and the lyrics of a song.
//!
//! Uses the web client's own endpoints at music.youtube.com (InnerTube, the
//! API the YouTube Music site and yt-dlp use). Unofficial: no quota and no
//! sign-in, but its JSON shapes can change, so parsing is lenient — unknown
//! renderers are skipped, never an error. Responses are 50–600 KB of JSON,
//! parsed and dropped per request; nothing is cached here.

use crate::youtube_session::YouTubeSession;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::api::{
    client::Rating,
    models::{Track, clean_artist},
};

const BASE: &str = "https://music.youtube.com/youtubei/v1";
const CLIENT_NAME: &str = "WEB_REMIX";
/// Any recent web client version works; YouTube accepts old ones for years.
const CLIENT_VERSION: &str = "1.20260901.01.00";
/// The player endpoint's loudness data is only given to this client.
const IOS_CLIENT: &str = "IOS";
const IOS_VERSION: &str = "20.10.4";
/// Browse ids that are the account's own (Home, the library).
const PERSONAL: [&str; 3] = ["FEmusic_home", "FEmusic_liked", "FEmusic_library"];

/// YouTube no longer takes the stored sign-in: it answered as to a stranger
/// (HTTP 200, empty lists) although the request was signed.
#[derive(Debug, thiserror::Error)]
#[error("the YouTube sign-in has expired, sign in again")]
pub struct SignInExpired;

/// Whether YouTube answered as the account (`logged_in` in the response's
/// tracking parameters); `None` when it doesn't say.
fn answered_signed_in(data: &Value) -> Option<bool> {
    data.pointer("/responseContext/serviceTrackingParams")?
        .as_array()?
        .iter()
        .filter_map(|service| service["params"].as_array())
        .flatten()
        .find(|p| p["key"] == "logged_in")
        .map(|p| p["value"] == "1")
}

/// YouTube Music's own "Liked Music" playlist.
pub const LIKED_MUSIC: &str = "VLLM";

/// Continuation pages fetched for long playlists (~100 tracks each).
const MAX_PAGES: usize = 10;

/// Search filters (protobuf params the web client sends for each tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchKind {
    Songs,
    Albums,
    Artists,
    Playlists,
}

impl SearchKind {
    pub const ALL: [Self; 4] = [Self::Songs, Self::Albums, Self::Artists, Self::Playlists];

    fn params(self) -> &'static str {
        match self {
            Self::Songs => "EgWKAQIIAWoMEA4QChADEAQQCRAF",
            Self::Albums => "EgWKAQIYAWoMEA4QChADEAQQCRAF",
            Self::Artists => "EgWKAQIgAWoMEA4QChADEAQQCRAF",
            Self::Playlists => "EgWKAQIoAWoMEA4QChADEAQQCRAF",
        }
    }

    /// "Songs" / "Albums" … in the chosen language.
    pub fn label_in(self, lang: crate::i18n::Lang) -> &'static str {
        match (lang, self) {
            (crate::i18n::Lang::En, _) => self.label(),
            (_, Self::Songs) => "Пісні",
            (_, Self::Albums) => "Альбоми",
            (_, Self::Artists) => "Виконавці",
            (_, Self::Playlists) => "Плейлисти",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Songs => "Songs",
            Self::Albums => "Albums",
            Self::Artists => "Artists",
            Self::Playlists => "Playlists",
        }
    }
}

/// What a catalog entry opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Song,
    Album,
    Artist,
    Playlist,
}

/// A search result or a card on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub kind: ItemKind,
    /// Video id for songs, browse id (`MPREb_…`, `UC…`, `VL…`) otherwise.
    pub id: Arc<str>,
    pub title: Arc<str>,
    /// "Album • ABBA • 1992", "Artist • 290M monthly audience", …
    pub subtitle: Arc<str>,
    /// Square art URL (≈226 px) when the catalog gives one.
    pub thumbnail: Option<Arc<str>>,
    /// Songs only: playable.
    pub track: Option<Track>,
    /// YouTube Music's "E" badge: explicit lyrics (18+).
    pub explicit: bool,
}

/// A titled row of cards (home page, artist page sections).
#[derive(Debug, Clone, PartialEq)]
pub struct Shelf {
    pub title: String,
    pub items: Vec<Item>,
}

/// An album, artist or playlist page.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub kind: ItemKind,
    pub id: String,
    pub title: String,
    /// "Album • ABBA • 1992", the artist's audience, …
    pub subtitle: String,
    pub thumbnail: Option<String>,
    /// Songs on the page (album tracks, artist's top songs, playlist).
    pub tracks: Vec<Track>,
    /// Other sections (albums, singles, similar artists, …).
    pub shelves: Vec<Shelf>,
    /// Artists: the YouTube channel id to subscribe to.
    pub channel_id: Option<String>,
}

/// A mood chip over Home ("Relax", "Workout"): Home again, filtered.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeChip {
    pub title: String,
    pub params: String,
}

/// Home: its chips, its first shelves, and how to get more of them.
#[derive(Debug, Clone, Default)]
pub struct HomeFeed {
    pub chips: Vec<HomeChip>,
    pub shelves: Vec<Shelf>,
    pub continuation: Option<String>,
    /// The visitor id YouTube gave; continuations need it back.
    pub visitor: Option<String>,
}

/// Lyrics text, with the provider's credit line.
#[derive(Debug, Clone, PartialEq)]
pub struct Lyrics {
    pub text: String,
    pub source: String,
}

#[derive(Clone)]
pub struct Catalog {
    http: reqwest::Client,
    /// Signed in, YouTube Music answers as the account (its home, library).
    session: Option<YouTubeSession>,
}

impl Catalog {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            session: None,
        }
    }

    pub fn with_session(mut self, session: YouTubeSession) -> Self {
        self.session = Some(session);
        self
    }

    async fn call(&self, endpoint: &str, body: Value) -> Result<Value> {
        self.call_as(CLIENT_NAME, CLIENT_VERSION, endpoint, body)
            .await
    }

    async fn call_as(
        &self,
        client: &str,
        version: &str,
        endpoint: &str,
        body: Value,
    ) -> Result<Value> {
        self.send(client, version, endpoint, body, None).await
    }

    /// `visitor`: a feed's continuations need the visitor id its first
    /// answer came with (Home answers them with nothing otherwise).
    async fn send(
        &self,
        client: &str,
        version: &str,
        endpoint: &str,
        mut body: Value,
        visitor: Option<&str>,
    ) -> Result<Value> {
        body["context"] = json!({
            "client": { "clientName": client, "clientVersion": version, "hl": "en", "gl": "US" }
        });
        if let Some(visitor) = visitor {
            body["context"]["client"]["visitorData"] = json!(visitor);
        }
        // Pages that are the account's own: an anonymous answer to them looks
        // like an empty library.
        let personal = body["browseId"]
            .as_str()
            .is_some_and(|id| id == LIKED_MUSIC || PERSONAL.iter().any(|p| id.starts_with(p)));
        let mut sent_as = None;
        let mut request = self
            .http
            .post(format!("{BASE}/{endpoint}?prettyPrint=false"))
            .header("Origin", "https://music.youtube.com");
        // Only YouTube Music's own client goes as the account.
        if client == CLIENT_NAME
            && let Some(session) = &self.session
        {
            for (name, value) in session.headers("https://music.youtube.com") {
                request = request.header(name, value);
                sent_as = Some(session);
            }
        }
        let response = request
            .json(&body)
            .send()
            .await
            .with_context(|| format!("YouTube Music {endpoint}"))?;
        let status = response.status();
        // Writes (like, playlist edits) with stale cookies get 401, not the
        // stranger's answer reads get (2026-12-03, user's log).
        if status == reqwest::StatusCode::UNAUTHORIZED
            && let Some(session) = sent_as
        {
            session.set_expired(true);
            return Err(SignInExpired.into());
        }
        if !status.is_success() {
            bail!("YouTube Music {endpoint}: HTTP {status}");
        }
        if let Some(session) = sent_as {
            // Rotated cookies, or the session goes stale sooner.
            session.absorb_set_cookies(
                response
                    .headers()
                    .get_all(reqwest::header::SET_COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok()),
            );
        }
        let data: Value = response.json().await?;
        if let Some(session) = sent_as
            && personal
            && let Some(signed_in) = answered_signed_in(&data)
        {
            session.set_expired(!signed_in);
            if !signed_in {
                return Err(SignInExpired.into());
            }
        }
        Ok(data)
    }

    pub async fn search(&self, query: &str, kind: SearchKind) -> Result<Vec<Item>> {
        let data = self
            .call("search", json!({ "query": query, "params": kind.params() }))
            .await?;
        Ok(parse_search(&data, kind))
    }

    /// The song and the clip of the same recording, as YouTube Music pairs
    /// them ("Song" / "Video"). YouTube only gives its own apps the exact
    /// pair and the time map, so this finds the other half by search: the
    /// studio track for a clip, the official clip for a song, matched by
    /// title, artist and length (see [`MediaPair`]). Without `find_clip` a
    /// song costs one request (what it is) and its clip isn't looked for —
    /// enough to know what to play.
    pub async fn media_pair(
        &self,
        video_id: &str,
        title: &str,
        artist: &str,
        find_clip: bool,
    ) -> Result<MediaPair> {
        let data = self
            .call("next", json!({ "videoId": video_id, "isAudioOnly": true }))
            .await?;
        // The queue's own entry for it says what it is and how long.
        let entry = find_all(&data, "playlistPanelVideoRenderer")
            .into_iter()
            .find(|r| r.get("videoId").and_then(Value::as_str) == Some(video_id));
        let kind = entry
            .and_then(|r| find_first(r, "musicVideoType"))
            .or_else(|| find_first(&data["currentVideoEndpoint"], "musicVideoType"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let length = entry
            .and_then(|r| parse_duration(&text(r.get("lengthText"))))
            .map(f64::from);
        let cover = entry.and_then(|r| album_art(r.get("thumbnail")?));
        // YouTube Music's own name for it ("Fence" / "Sevendust"): the listed
        // one may be the video's ('Sevendust - "Fence" (Official …)', on the
        // label's channel), which matches no song (NixNsandZ34).
        let (own_title, own_artist) = entry.map(queue_names).unwrap_or_default();
        let (listed_title, listed_artist) = (title, artist);
        let title = if own_title.is_empty() {
            title
        } else {
            &own_title
        };
        let artist = if own_artist.is_empty() {
            artist
        } else {
            &own_artist
        };
        let lead = lead_artist(artist);
        let query = format!("{lead} {}", song_title(title, &lead));
        let is_song = matches!(
            kind,
            "MUSIC_VIDEO_TYPE_ATV" | "MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK"
        );
        if is_song && !find_clip {
            return Ok(MediaPair {
                song: video_id.to_owned(),
                cover,
                video: None,
                offset: 0.0,
            });
        }
        let params = if is_song {
            SEARCH_VIDEOS
        } else {
            SearchKind::Songs.params()
        };
        let found = self
            .call("search", json!({ "query": query, "params": params }))
            .await
            .map(|data| search_rows(&data))
            .unwrap_or_default();
        let other = found.into_iter().find(|(t, kind, _)| {
            t.video_id.as_ref() != video_id
                && (!is_song || kind.as_deref() == Some("MUSIC_VIDEO_TYPE_OMV"))
                && (same_recording(title, artist, &t.title, &t.artist)
                    || same_recording(listed_title, listed_artist, &t.title, &t.artist))
                && match (length, t.duration_secs.map(f64::from)) {
                    // A clip runs as long as its song or longer (an intro,
                    // an outro), not much shorter.
                    (Some(mine), Some(theirs)) if is_song => {
                        theirs >= mine - 3.0 && theirs <= mine + 180.0
                    }
                    (Some(mine), Some(theirs)) => theirs <= mine + 3.0 && theirs >= mine * 0.6,
                    _ => true,
                }
        });
        let Some((other, _, other_cover)) = other else {
            // Nothing better: a song without a clip, or a clip without its
            // song (then its own sound).
            return Ok(MediaPair {
                song: video_id.to_owned(),
                cover,
                video: (!is_song).then(|| video_id.to_owned()),
                offset: 0.0,
            });
        };
        let (song_len, video_len) = if is_song {
            (length, other.duration_secs.map(f64::from))
        } else {
            (other.duration_secs.map(f64::from), length)
        };
        Ok(MediaPair {
            song: if is_song {
                video_id.to_owned()
            } else {
                other.video_id.to_string()
            },
            // A clip's queue entry has only its frame: the studio song's
            // row carries the album art (user's report 2026-11-23).
            cover: if is_song {
                cover
            } else {
                other_cover.map(|c| large_art(&c)).or(cover)
            },
            video: Some(if is_song {
                other.video_id.to_string()
            } else {
                video_id.to_owned()
            }),
            offset: clip_offset(song_len, video_len),
        })
    }

    /// Album (`MPREb_…`), artist (`UC…`) or playlist (`VL…` / `PL…`) page.
    pub async fn page(&self, browse_id: &str) -> Result<Page> {
        // Explore chips carry their params after a `#` (see `nav_button`).
        let params = browse_id.split_once('#').map(|(_, params)| params);
        let id = page_id(browse_id);
        let mut body = json!({ "browseId": id });
        if let Some(params) = params {
            body["params"] = json!(params);
        }
        let data = self.call("browse", body).await?;
        let mut page = parse_page(&id, &data);
        // Long playlists come in pages.
        let mut token = continuation(&data);
        let mut pages = 1;
        while let (Some(t), ItemKind::Playlist) = (token.take(), page.kind) {
            if pages >= MAX_PAGES {
                break;
            }
            pages += 1;
            let more = self.call("browse", json!({ "continuation": t })).await?;
            let before = page.tracks.len();
            page.tracks.extend(songs_in(&more, None));
            if page.tracks.len() == before {
                break;
            }
            token = continuation(&more);
        }
        // An artist page lists 5 top songs; its "Show all" playlist has
        // them all (with durations), so Play / Shuffle get the full set.
        if page.kind == ItemKind::Artist
            && let Some(all) = top_songs_playlist(&data)
        {
            match Box::pin(self.page(&all)).await {
                Ok(list) if list.tracks.len() > page.tracks.len() => page.tracks = list.tracks,
                Ok(_) => {}
                Err(err) => tracing::debug!(%err, "artist's top songs"),
            }
        }
        Ok(page)
    }

    /// A playlist's songs with each entry's `setVideoId`, which removing
    /// that entry again needs. Paged like [`Catalog::page`].
    pub async fn playlist_entries(&self, playlist_id: &str) -> Result<(Vec<Track>, Vec<String>)> {
        let data = self
            .call(
                "browse",
                json!({ "browseId": format!("VL{}", bare(playlist_id)) }),
            )
            .await?;
        let mut entries = playlist_entries_in(&data);
        let mut token = continuation(&data);
        let mut pages = 1;
        while let Some(t) = token.take() {
            if pages >= MAX_PAGES {
                break;
            }
            pages += 1;
            let more = self.call("browse", json!({ "continuation": t })).await?;
            let before = entries.len();
            entries.extend(playlist_entries_in(&more));
            if entries.len() == before {
                break;
            }
            token = continuation(&more);
        }
        Ok(entries.into_iter().unzip())
    }

    /// The signed-in account's liked songs ("Liked Music"), newest first.
    /// Without a sign-in this is empty.
    pub async fn library_liked(&self) -> Result<Vec<Track>> {
        Ok(self.page(LIKED_MUSIC).await?.tracks)
    }

    /// The account's playlists (not Liked Music, not the "New playlist"
    /// button, which has no page of its own).
    pub async fn library_playlists(&self) -> Result<Vec<Item>> {
        let data = self
            .call("browse", json!({ "browseId": "FEmusic_liked_playlists" }))
            .await?;
        Ok(own_playlists(&data))
    }

    /// Albums the account saved to its library.
    pub async fn library_albums(&self) -> Result<Vec<Item>> {
        let data = self
            .call("browse", json!({ "browseId": "FEmusic_liked_albums" }))
            .await?;
        Ok(library_cards(&data)
            .into_iter()
            .filter(|item| item.kind == ItemKind::Album)
            .collect())
    }

    /// Artists the account follows (its "corpus" artists: everyone it has
    /// songs or albums from, which is what the app's Artists list shows).
    pub async fn library_artists(&self) -> Result<Vec<Item>> {
        let data = self
            .call(
                "browse",
                json!({ "browseId": "FEmusic_library_corpus_track_artists" }),
            )
            .await?;
        Ok(find_all(&data, "musicResponsiveListItemRenderer")
            .into_iter()
            .filter_map(|r| list_item(r, None))
            .filter(|item| item.kind == ItemKind::Artist)
            .map(|mut item| {
                // Library rows point at "MPLA<channel id>"; the channel id
                // is what a page and a subscription need.
                if let Some(channel) = item.id.strip_prefix("MPLA") {
                    item.id = channel.into();
                }
                item
            })
            .collect())
    }

    // --- writes (signed in) ---------------------------------------------------
    //
    // The same endpoints the YouTube Music site uses, so the account's
    // library changes for real — and without the Data API's quota or its
    // weekly token expiry.

    /// Likes, dislikes or un-rates a song.
    pub async fn rate(&self, video_id: &str, rating: Rating) -> Result<()> {
        let endpoint = match rating {
            Rating::Like => "like/like",
            Rating::Dislike => "like/dislike",
            Rating::None => "like/removelike",
        };
        self.write(endpoint, json!({ "target": { "videoId": video_id } }))
            .await?;
        Ok(())
    }

    /// Subscribes to a channel (following an artist) or undoes it.
    pub async fn subscribe(&self, channel_id: &str, on: bool) -> Result<()> {
        let endpoint = if on {
            "subscription/subscribe"
        } else {
            "subscription/unsubscribe"
        };
        self.write(endpoint, json!({ "channelIds": [channel_id] }))
            .await?;
        Ok(())
    }

    /// Creates a private playlist; returns its id (`PL…`).
    pub async fn create_playlist(&self, title: &str) -> Result<String> {
        self.create_playlist_with(title, &[]).await
    }

    /// Creates a private playlist holding `video_ids` (in that order) in one
    /// request; returns its id.
    pub async fn create_playlist_with(&self, title: &str, video_ids: &[&str]) -> Result<String> {
        let mut body = json!({ "title": title, "privacyStatus": "PRIVATE" });
        if !video_ids.is_empty() {
            body["videoIds"] = json!(video_ids);
        }
        let data = self.write("playlist/create", body).await?;
        let id = data
            .get("playlistId")
            .or_else(|| find_first(&data, "playlistId"))
            .and_then(Value::as_str)
            .context("YouTube Music didn't return the new playlist's id")?;
        Ok(id.trim_start_matches("VL").to_owned())
    }

    pub async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        self.write(
            "playlist/delete",
            json!({ "playlistId": bare(playlist_id) }),
        )
        .await?;
        Ok(())
    }

    pub async fn rename_playlist(&self, playlist_id: &str, title: &str) -> Result<()> {
        self.edit_playlist(
            playlist_id,
            json!({ "action": "ACTION_SET_PLAYLIST_NAME", "playlistName": title }),
        )
        .await?;
        Ok(())
    }

    /// Adds a song to a playlist; returns its `setVideoId`, which a later
    /// removal needs.
    pub async fn add_to_playlist(&self, playlist_id: &str, video_id: &str) -> Result<String> {
        let data = self
            .edit_playlist(
                playlist_id,
                json!({ "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id }),
            )
            .await?;
        Ok(find_first(&data, "setVideoId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    /// Removes a song from a playlist. `set_video_id` is the id of that
    /// entry (one song can sit in a playlist more than once).
    pub async fn remove_from_playlist(
        &self,
        playlist_id: &str,
        video_id: &str,
        set_video_id: &str,
    ) -> Result<()> {
        self.edit_playlist(
            playlist_id,
            json!({
                "action": "ACTION_REMOVE_VIDEO",
                "removedVideoId": video_id,
                "setVideoId": set_video_id,
            }),
        )
        .await?;
        Ok(())
    }

    /// Moves the entry `set_video_id` in front of `before` (another entry's
    /// `setVideoId`), or to the end when `before` is `None`.
    pub async fn move_in_playlist(
        &self,
        playlist_id: &str,
        set_video_id: &str,
        before: Option<&str>,
    ) -> Result<()> {
        let mut action =
            json!({ "action": "ACTION_MOVE_VIDEO_BEFORE", "setVideoId": set_video_id });
        if let Some(before) = before {
            action["movedSetVideoIdSuccessor"] = json!(before);
        }
        self.edit_playlist(playlist_id, action).await?;
        Ok(())
    }

    async fn edit_playlist(&self, playlist_id: &str, action: Value) -> Result<Value> {
        self.write(
            "browse/edit_playlist",
            json!({ "playlistId": bare(playlist_id), "actions": [action] }),
        )
        .await
    }

    /// A write needs the sign-in, and YouTube reports failures in the body
    /// rather than the status code.
    async fn write(&self, endpoint: &str, body: Value) -> Result<Value> {
        if self.session.is_none() {
            bail!("sign in to YouTube first (Sign in with Google)");
        }
        let data = self.call(endpoint, body).await?;
        match data.get("status").and_then(Value::as_str) {
            None | Some("STATUS_SUCCEEDED") => Ok(data),
            Some(status) => bail!("YouTube Music {endpoint}: {status}"),
        }
    }

    /// Explore: charts, new releases, moods and genres. Its chips open as
    /// pages like any other ([`Catalog::page`]).
    pub async fn explore(&self) -> Result<Vec<Shelf>> {
        let data = self
            .call("browse", json!({ "browseId": "FEmusic_explore" }))
            .await?;
        Ok(parse_shelves(&data))
    }

    /// What YouTube Music suggests while you type (no quota, ~100 ms).
    pub async fn suggestions(&self, query: &str) -> Result<Vec<String>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let data = self
            .call("music/get_search_suggestions", json!({ "input": query }))
            .await?;
        Ok(parse_suggestions(&data))
    }

    /// The home page's shelves (personalised once signed in).
    pub async fn home(&self) -> Result<Vec<Shelf>> {
        Ok(self.home_feed(None).await?.shelves)
    }

    /// Home's first shelves and its mood chips; with `params` (a chip's),
    /// Home for that mood.
    pub async fn home_feed(&self, params: Option<&str>) -> Result<HomeFeed> {
        let mut body = json!({ "browseId": "FEmusic_home" });
        if let Some(params) = params {
            body["params"] = json!(params);
        }
        let data = self.call("browse", body).await?;
        Ok(HomeFeed {
            chips: parse_home_chips(&data),
            shelves: parse_shelves(&data),
            continuation: home_continuation(&data),
            visitor: data
                .pointer("/responseContext/visitorData")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// Home's next shelves (about three at a time) and the token after.
    pub async fn more_home(
        &self,
        token: &str,
        visitor: Option<&str>,
    ) -> Result<(Vec<Shelf>, Option<String>)> {
        let data = self
            .send(
                CLIENT_NAME,
                CLIENT_VERSION,
                "browse",
                json!({ "continuation": token }),
                visitor,
            )
            .await?;
        let shelves = parse_shelves(&data);
        let next = if shelves.is_empty() {
            None
        } else {
            home_continuation(&data)
        };
        Ok((shelves, next))
    }

    /// The song's radio: what YouTube Music plays after it (≈50 songs,
    /// the song itself first).
    pub async fn radio(&self, video_id: &str) -> Result<Vec<Track>> {
        let data = self.next(video_id).await?;
        Ok(parse_radio(&data))
    }

    /// "Related" tab: similar songs, artists and albums.
    pub async fn related(&self, video_id: &str) -> Result<Vec<Shelf>> {
        let next = self.next(video_id).await?;
        let Some(id) = tab_browse_id(&next, "Related") else {
            return Ok(Vec::new());
        };
        let data = self.call("browse", json!({ "browseId": id })).await?;
        Ok(parse_shelves(&data))
    }

    /// Plain lyrics from YouTube Music's provider, when it has them.
    pub async fn lyrics(&self, video_id: &str) -> Result<Option<Lyrics>> {
        let next = self.next(video_id).await?;
        let Some(id) = tab_browse_id(&next, "Lyrics") else {
            return Ok(None);
        };
        let data = self.call("browse", json!({ "browseId": id })).await?;
        Ok(parse_lyrics(&data))
    }

    /// Loudness of the AAC stream (itag 140) relative to YouTube's target,
    /// in dB (positive: louder than the target; YouTube turns it down).
    /// Only the iOS client's player response carries it.
    pub async fn loudness_db(&self, video_id: &str) -> Result<Option<f32>> {
        let data = self
            .call_as(
                IOS_CLIENT,
                IOS_VERSION,
                "player",
                json!({ "videoId": video_id }),
            )
            .await?;
        Ok(parse_loudness(&data))
    }

    /// The page id of the song's (first) artist, as YouTube Music links
    /// it under the song.
    pub async fn artist_id(&self, video_id: &str) -> Result<Option<String>> {
        let data = self.next(video_id).await?;
        let items = find_all(&data, "playlistPanelVideoRenderer");
        let song = items
            .iter()
            .find(|v| v.get("videoId").and_then(Value::as_str) == Some(video_id))
            .or(items.first());
        Ok(song
            .and_then(|v| v.pointer("/longBylineText/runs"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|run| run.pointer("/navigationEndpoint/browseEndpoint/browseId"))
            .filter_map(Value::as_str)
            .find(|id| id.starts_with("UC"))
            .map(str::to_owned))
    }

    async fn next(&self, video_id: &str) -> Result<Value> {
        self.call(
            "next",
            json!({
                "videoId": video_id,
                "playlistId": format!("RDAMVM{video_id}"),
                "isAudioOnly": true,
            }),
        )
        .await
    }
}

// --- parsing ---------------------------------------------------------------------
//
// YouTube Music's JSON is a tree of "renderers". Helpers find them anywhere
// below a node, so wrapper changes (tabs, sections) don't break parsing.

/// All values under `key`, depth-first, without descending into matches.
fn find<'a>(v: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                if k == key {
                    out.push(child);
                } else {
                    find(child, key, out);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|c| find(c, key, out)),
        _ => {}
    }
}

fn find_all<'a>(v: &'a Value, key: &str) -> Vec<&'a Value> {
    let mut out = Vec::new();
    find(v, key, &mut out);
    out
}

fn find_first<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    find_all(v, key).into_iter().next()
}

/// Concatenated `runs[].text` (or `simpleText`).
fn text(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return s.to_owned();
    }
    v.get("runs")
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|r| r.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

fn runs(v: Option<&Value>) -> &[Value] {
    v.and_then(|v| v.get("runs"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn page_type(endpoint: &Value) -> Option<&str> {
    endpoint
        .pointer("/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
        .and_then(Value::as_str)
}

fn kind_of(page_type: &str) -> Option<ItemKind> {
    Some(match page_type {
        "MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK" => ItemKind::Album,
        // The library's own rows link to "MPLA<channel id>" pages.
        "MUSIC_PAGE_TYPE_ARTIST"
        | "MUSIC_PAGE_TYPE_USER_CHANNEL"
        | "MUSIC_PAGE_TYPE_LIBRARY_ARTIST" => ItemKind::Artist,
        "MUSIC_PAGE_TYPE_PLAYLIST" => ItemKind::Playlist,
        _ => return None,
    })
}

/// "3:52" / "1:02:03" → seconds.
fn parse_duration(s: &str) -> Option<u32> {
    let mut total = 0u32;
    let mut parts = 0;
    for part in s.trim().split(':') {
        total = total.checked_mul(60)?.checked_add(part.parse().ok()?)?;
        parts += 1;
    }
    (parts >= 2).then_some(total)
}

/// The thumbnail ≥ 200 px wide (else the largest), as an URL.
fn thumbnail(v: &Value) -> Option<Arc<str>> {
    let thumbs = find_first(v, "thumbnails")?.as_array()?;
    let pick = thumbs
        .iter()
        .find(|t| t.get("width").and_then(Value::as_u64).unwrap_or(0) >= 200)
        .or_else(|| thumbs.last())?;
    pick.get("url").and_then(Value::as_str).map(Arc::from)
}

/// The largest thumbnail below `v` when it's album art: a
/// googleusercontent picture (square, resizable through its URL), not a
/// video frame from i.ytimg.com.
fn album_art(v: &Value) -> Option<Arc<str>> {
    let thumbs = find_first(v, "thumbnails")?.as_array()?;
    let url = thumbs
        .iter()
        .max_by_key(|t| t.get("width").and_then(Value::as_u64).unwrap_or(0))?
        .get("url")?
        .as_str()?;
    url.contains("googleusercontent.com/")
        .then(|| Arc::from(url))
}

/// A googleusercontent picture at the queue entry's size (544 px): search
/// rows ask for 120 px, too small for the big cover.
fn large_art(url: &str) -> Arc<str> {
    match url.rfind("=w") {
        Some(cut) => format!("{}=w544-h544-l90-rj", &url[..cut]).into(),
        None => url.into(),
    }
}

/// YouTube Music's "E" badge anywhere below `v`.
fn explicit_badge(v: &Value) -> bool {
    find_all(v, "iconType")
        .into_iter()
        .filter_map(Value::as_str)
        .any(|icon| icon == "MUSIC_EXPLICIT_BADGE")
}

/// `musicNavigationButtonRenderer`: an Explore chip ("Charts", "Chill"),
/// which opens a browse page. Mood categories need `params`, kept after a
/// `#` in the id — browse ids never contain one ([`Catalog::page`] splits
/// it off again).
fn nav_button(r: &Value) -> Option<Item> {
    let title = text(r.get("buttonText"));
    let endpoint = r.get("clickCommand")?.get("browseEndpoint")?;
    let id = endpoint.get("browseId")?.as_str()?;
    let id = match endpoint.get("params").and_then(Value::as_str) {
        Some(params) => format!("{id}#{params}"),
        None => id.to_owned(),
    };
    Some(Item {
        kind: ItemKind::Playlist,
        id: id.into(),
        title: title.into(),
        subtitle: "".into(),
        thumbnail: None,
        track: None,
        explicit: false,
    })
}

/// `musicResponsiveListItemRenderer`: a row in search results, shelves and
/// track lists. `album_artist` fills in album pages' artist-less rows.
fn list_item(r: &Value, album_artist: Option<&str>) -> Option<Item> {
    let columns = r.get("flexColumns")?.as_array()?;
    let column = |i: usize| {
        columns
            .get(i)
            .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
    };
    let title = text(column(0));
    if title.is_empty() {
        return None;
    }
    let second = runs(column(1));
    let subtitle = text(column(1));
    let thumbnail = r.get("thumbnail").and_then(thumbnail);

    let video_id = r
        .pointer("/playlistItemData/videoId")
        .or_else(|| find_first(r, "watchEndpoint").and_then(|w| w.get("videoId")))
        .and_then(Value::as_str);
    let browse = r
        .get("navigationEndpoint")
        .filter(|e| e.get("browseEndpoint").is_some());
    match (video_id, browse) {
        (_, Some(endpoint)) => {
            let kind = page_type(endpoint).and_then(kind_of)?;
            let id = endpoint.pointer("/browseEndpoint/browseId")?.as_str()?;
            Some(Item {
                kind,
                id: id.into(),
                title: title.into(),
                subtitle: subtitle.into(),
                thumbnail,
                track: None,
                explicit: explicit_badge(r),
            })
        }
        (Some(video_id), None) => {
            // Artists are the runs linking to artist pages; else the first run.
            let artists: Vec<&str> = second
                .iter()
                .filter(|run| {
                    run.get("navigationEndpoint")
                        .and_then(page_type)
                        .is_some_and(|t| kind_of(t) == Some(ItemKind::Artist))
                })
                .filter_map(|run| run.get("text").and_then(Value::as_str))
                .collect();
            let artist = if !artists.is_empty() {
                artists.join(", ")
            } else if let Some(artist) = album_artist {
                artist.to_owned()
            } else {
                second
                    .first()
                    .and_then(|run| run.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let duration = r
                .get("fixedColumns")
                .and_then(|c| c.get(0))
                .map(|c| text(c.pointer("/musicResponsiveListItemFixedColumnRenderer/text")))
                .and_then(|s| parse_duration(&s))
                .or_else(|| {
                    second
                        .iter()
                        .rev()
                        .filter_map(|run| run.get("text").and_then(Value::as_str))
                        .find_map(parse_duration)
                });
            let explicit = explicit_badge(r);
            let track = Track {
                video_id: video_id.into(),
                title: title.as_str().into(),
                artist: clean_artist(&artist),
                duration_secs: duration,
                explicit,
            };
            Some(Item {
                kind: ItemKind::Song,
                id: video_id.into(),
                title: title.into(),
                subtitle: subtitle.into(),
                thumbnail,
                track: Some(track),
                explicit,
            })
        }
        (None, None) => None,
    }
}

/// `musicTwoRowItemRenderer`: a card (album, playlist, artist, song).
fn card(r: &Value) -> Option<Item> {
    let title = text(r.get("title"));
    let subtitle = text(r.get("subtitle"));
    let endpoint = r.get("navigationEndpoint")?;
    let thumbnail = r.get("thumbnailRenderer").and_then(thumbnail);
    if let Some(video_id) = endpoint
        .pointer("/watchEndpoint/videoId")
        .and_then(Value::as_str)
    {
        let artist = runs(r.get("subtitle"))
            .iter()
            .find(|run| run.get("navigationEndpoint").is_some())
            .and_then(|run| run.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Some(Item {
            kind: ItemKind::Song,
            id: video_id.into(),
            track: Some(Track {
                video_id: video_id.into(),
                title: title.as_str().into(),
                artist: clean_artist(artist),
                duration_secs: None,
                explicit: explicit_badge(r),
            }),
            title: title.into(),
            subtitle: subtitle.into(),
            thumbnail,
            explicit: explicit_badge(r),
        });
    }
    let kind = page_type(endpoint).and_then(kind_of)?;
    let id = endpoint.pointer("/browseEndpoint/browseId")?.as_str()?;
    Some(Item {
        kind,
        id: id.into(),
        title: title.into(),
        subtitle: subtitle.into(),
        thumbnail,
        track: None,
        explicit: explicit_badge(r),
    })
}

/// Playlist ids travel as `PL…` here; browse ids carry a `VL` prefix.
fn bare(playlist_id: &str) -> &str {
    playlist_id.trim_start_matches("VL")
}

/// True for YouTube Music's own liked list, however it is spelled.
fn is_liked_music(id: &str) -> bool {
    matches!(id, "LM" | "VLLM")
}

/// The account's own playlists: the library's playlist cards without
/// "Liked Music" (shown as Liked music) and without the "New playlist"
/// button, which has no page.
fn own_playlists(data: &Value) -> Vec<Item> {
    library_cards(data)
        .into_iter()
        .filter(|item| item.kind == ItemKind::Playlist && !is_liked_music(&item.id))
        .collect()
}

/// Cards in a library grid (its playlists, saved albums).
fn library_cards(data: &Value) -> Vec<Item> {
    find_all(data, "musicTwoRowItemRenderer")
        .into_iter()
        .filter_map(card)
        .collect()
}

/// Plain query strings from `music/get_search_suggestions`.
fn parse_suggestions(data: &Value) -> Vec<String> {
    find_all(data, "searchSuggestionRenderer")
        .into_iter()
        .map(|s| text(s.get("suggestion")))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Title and first artist of a queue entry.
fn queue_names(entry: &Value) -> (String, String) {
    let artist = runs(entry.get("longBylineText"))
        .first()
        .and_then(|run| run.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    (text(entry.get("title")), artist.to_owned())
}

/// YouTube Music's search filter for videos (clips).
const SEARCH_VIDEOS: &str = "EgWKAQIQAWoMEA4QChADEAQQCRAF";

/// A song and its clip (YouTube Music's "Song" / "Video"), see
/// [`Catalog::media_pair`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaPair {
    /// What plays as sound: the studio track (the clip's own sound only
    /// when no studio track was found).
    pub song: String,
    /// The square album art YouTube Music shows for the song (a
    /// googleusercontent picture, any size on request), when it has one;
    /// clips only have their 16:9 frame on i.ytimg.com.
    pub cover: Option<Arc<str>>,
    /// The clip "Video" shows, when there is one.
    pub video: Option<String>,
    /// Seconds the clip runs ahead of the song: clip time = song time +
    /// offset. Guessed from the lengths (a longer clip has an intro), so it
    /// can be a few seconds off when the extra is an outro instead.
    pub offset: f64,
}

/// A longer clip is taken to have an intro of the difference (up to 45 s;
/// beyond that it's more likely scenes after the song).
fn clip_offset(song: Option<f64>, video: Option<f64>) -> f64 {
    match (song, video) {
        (Some(song), Some(video)) if video > song && video - song <= 45.0 => video - song,
        _ => 0.0,
    }
}

/// Search rows that play (songs, clips), with the kind of video each is
/// and its album art (songs have one).
fn search_rows(data: &Value) -> Vec<(Track, Option<String>, Option<Arc<str>>)> {
    find_all(data, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|r| {
            let track = list_item(r, None)?.track?;
            let kind = find_first(r, "musicVideoType")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((track, kind, r.get("thumbnail").and_then(album_art)))
        })
        .collect()
}

/// Lower case, letters and digits only, words single-spaced.
fn normalized(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A title without its decorations: bracketed parts ("(Official Video)",
/// "[4K]"), "feat. …", normalized.
fn bare_title(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let lower = out.to_lowercase();
    let cut = [" feat.", " feat ", " ft.", " ft "]
        .iter()
        .filter_map(|n| lower.find(n))
        .min()
        .unwrap_or(lower.len());
    normalized(&lower[..cut])
}

/// An artist's lead name: the first of several, without "VEVO" / "Official".
fn lead_artist(artist: &str) -> String {
    let first = artist.split([',', '&']).next().unwrap_or(artist);
    let mut name = normalized(first).replace("vevo", "");
    for tail in [" official", " music", " topic"] {
        if let Some(stripped) = name.trim_end().strip_suffix(tail) {
            name = stripped.to_owned();
        }
    }
    name.trim().to_owned()
}

/// The same title by the same artist, decorations ("(Official Video)",
/// "Remastered", "feat. …", "Artist - " in a clip's title, a "VEVO"
/// channel) aside.
fn same_recording(title: &str, artist: &str, other_title: &str, other_artist: &str) -> bool {
    let (x, y) = (lead_artist(artist), lead_artist(other_artist));
    let (a, b) = (song_title(title, &x), song_title(other_title, &x));
    !a.is_empty() && a == b && related(&x, &y)
}

fn related(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (a.contains(b) || b.contains(a))
}

/// A clip's title without the artist in it ("Artist - Title", "Title –
/// Artist") and without decorations, normalized; `artist` is the lead
/// artist ([`lead_artist`]).
fn song_title(title: &str, artist: &str) -> String {
    let dashed = title.replace(['–', '—'], "-");
    let title = match dashed.split_once(" - ") {
        Some((left, right)) if related(&lead_artist(left), artist) => right.to_owned(),
        Some((left, right)) if related(&lead_artist(&bare_title(right)), artist) => left.to_owned(),
        _ => dashed,
    };
    bare_title(&title)
}

fn parse_search(data: &Value, kind: SearchKind) -> Vec<Item> {
    find_all(data, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|r| list_item(r, None))
        .filter(|item| match kind {
            SearchKind::Songs => item.kind == ItemKind::Song,
            SearchKind::Albums => item.kind == ItemKind::Album,
            SearchKind::Artists => item.kind == ItemKind::Artist,
            SearchKind::Playlists => item.kind == ItemKind::Playlist,
        })
        .collect()
}

/// Songs in list rows (album tracks, top songs, playlist items).
/// Playlist rows as `(song, setVideoId)`; the set id is empty when the
/// list isn't the account's own (search results, other people's playlists).
fn playlist_entries_in(data: &Value) -> Vec<(Track, String)> {
    find_all(data, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|r| {
            let set_id = r
                .pointer("/playlistItemData/playlistSetVideoId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some((list_item(r, None)?.track?, set_id))
        })
        .collect()
}

fn songs_in(data: &Value, album_artist: Option<&str>) -> Vec<Track> {
    find_all(data, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|r| list_item(r, album_artist))
        .filter_map(|item| item.track)
        .collect()
}

/// Carousels of cards (and of song rows) with their titles.
fn parse_shelves(data: &Value) -> Vec<Shelf> {
    let carousels = find_all(data, "musicCarouselShelfRenderer")
        .into_iter()
        .filter_map(|shelf| {
            let title = text(shelf.pointer("/header/musicCarouselShelfBasicHeaderRenderer/title"));
            let items = shelf_items(shelf.get("contents")?.as_array()?);
            (!items.is_empty()).then_some(Shelf { title, items })
        });
    // Explore and "moods & genres" lay their cards out in grids instead.
    let grids = find_all(data, "gridRenderer")
        .into_iter()
        .filter_map(|grid| {
            let title = text(grid.pointer("/header/gridHeaderRenderer/title"));
            let items = shelf_items(grid.get("items")?.as_array()?);
            (!items.is_empty()).then_some(Shelf { title, items })
        });
    carousels.chain(grids).collect()
}

/// Home's mood chips (each a filtered Home).
fn parse_home_chips(data: &Value) -> Vec<HomeChip> {
    find_all(data, "chipCloudChipRenderer")
        .into_iter()
        .filter_map(|chip| {
            let title = text(chip.get("text"));
            let params = chip
                .pointer("/navigationEndpoint/browseEndpoint/params")?
                .as_str()?;
            (!title.is_empty()).then(|| HomeChip {
                title,
                params: params.to_owned(),
            })
        })
        .collect()
}

/// More of Home's shelves: the section list's own continuation.
fn home_continuation(data: &Value) -> Option<String> {
    find_first(data, "nextContinuationData")?
        .get("continuation")?
        .as_str()
        .map(str::to_owned)
}

/// The cards of a carousel or grid, whichever renderer they use.
fn shelf_items(contents: &[Value]) -> Vec<Item> {
    contents
        .iter()
        .filter_map(|c| {
            c.get("musicTwoRowItemRenderer")
                .and_then(card)
                .or_else(|| {
                    c.get("musicResponsiveListItemRenderer")
                        .and_then(|r| list_item(r, None))
                })
                .or_else(|| c.get("musicNavigationButtonRenderer").and_then(nav_button))
        })
        .collect()
}

/// The playlist behind an artist page's "Top songs" shelf.
fn top_songs_playlist(data: &Value) -> Option<String> {
    find_all(data, "musicShelfRenderer")
        .into_iter()
        .find_map(|shelf| {
            shelf
                .get("bottomEndpoint")
                .or_else(|| shelf.pointer("/title/runs/0/navigationEndpoint"))
                .and_then(|e| e.pointer("/browseEndpoint/browseId"))
                .and_then(Value::as_str)
                .filter(|id| id.starts_with("VL"))
                .map(str::to_owned)
        })
}

fn parse_page(id: &str, data: &Value) -> Page {
    let kind = if id.starts_with("MPRE") {
        ItemKind::Album
    } else if id.starts_with("UC") {
        ItemKind::Artist
    } else {
        ItemKind::Playlist
    };
    let header = [
        "musicImmersiveHeaderRenderer",
        "musicVisualHeaderRenderer",
        "musicResponsiveHeaderRenderer",
        "musicDetailHeaderRenderer",
    ]
    .iter()
    .find_map(|key| find_first(data, key));
    let title = header.map(|h| text(h.get("title"))).unwrap_or_default();
    let strapline = header
        .map(|h| text(h.get("straplineTextOne")))
        .unwrap_or_default();
    let subtitle = match (header.map(|h| text(h.get("subtitle"))), kind) {
        (Some(s), ItemKind::Album) if !strapline.is_empty() => format!("{s} • {strapline}"),
        (Some(s), _) if !s.is_empty() => s,
        _ => header
            .and_then(|h| h.get("monthlyListenerCount"))
            .map(|c| text(Some(c)))
            .unwrap_or_default(),
    };
    let thumbnail = header
        .and_then(|h| h.get("thumbnail"))
        .and_then(thumbnail)
        .map(|t| t.to_string());
    let channel_id = header
        .and_then(|h| find_first(h, "subscribeButtonRenderer"))
        .and_then(|s| s.get("channelId"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    // Track lists live in shelves (not carousels).
    let album_artist =
        (kind == ItemKind::Album && !strapline.is_empty()).then_some(strapline.as_str());
    let tracks: Vec<Track> = ["musicShelfRenderer", "musicPlaylistShelfRenderer"]
        .iter()
        .flat_map(|key| find_all(data, key))
        .flat_map(|shelf| songs_in(shelf, album_artist))
        .collect();
    let shelves = parse_shelves(data)
        .into_iter()
        // Video carousels duplicate the songs; keep albums, artists, lists.
        .filter(|s| s.items.iter().any(|i| i.kind != ItemKind::Song))
        .collect();
    Page {
        kind,
        id: id.to_owned(),
        title,
        subtitle,
        thumbnail,
        tracks,
        shelves,
        channel_id,
    }
}

fn parse_radio(data: &Value) -> Vec<Track> {
    find_all(data, "playlistPanelVideoRenderer")
        .into_iter()
        .filter_map(|r| {
            let video_id = r.get("videoId")?.as_str()?;
            let title = text(r.get("title"));
            let artist = runs(r.get("longBylineText"))
                .first()
                .and_then(|run| run.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(Track {
                video_id: video_id.into(),
                title: title.as_str().into(),
                artist: clean_artist(artist),
                duration_secs: parse_duration(&text(r.get("lengthText"))),
                explicit: false,
            })
        })
        .collect()
}

fn tab_browse_id(next: &Value, title: &str) -> Option<String> {
    find_all(next, "tabRenderer")
        .into_iter()
        .find(|tab| tab.get("title").and_then(Value::as_str) == Some(title))?
        .pointer("/endpoint/browseEndpoint/browseId")?
        .as_str()
        .map(str::to_owned)
}

fn parse_lyrics(data: &Value) -> Option<Lyrics> {
    let shelf = find_first(data, "musicDescriptionShelfRenderer")?;
    let text_ = text(shelf.get("description"));
    (!text_.is_empty()).then(|| Lyrics {
        text: text_,
        source: text(shelf.get("footer")),
    })
}

fn parse_loudness(data: &Value) -> Option<f32> {
    let per_format = data
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .and_then(|formats| {
            formats
                .iter()
                .find(|f| f.get("itag").and_then(Value::as_u64) == Some(140))
        })
        .and_then(|f| f.get("loudnessDb"))
        .and_then(Value::as_f64);
    let track = || {
        let config = data.pointer("/playerConfig/audioConfig")?;
        let absolute = config.get("trackAbsoluteLoudnessLkfs")?.as_f64()?;
        let target = config.get("loudnessTargetLkfs")?.as_f64()?;
        Some(absolute - target)
    };
    per_format.or_else(track).map(|db| db as f32)
}

/// The id the page for `browse_id` gets ([`Page::id`]): playlist ids with
/// their `VL` prefix, an Explore chip's params dropped.
pub fn page_id(browse_id: &str) -> String {
    let id = browse_id.split_once('#').map_or(browse_id, |(id, _)| id);
    if id.starts_with("PL") || id.starts_with("OLAK") || id.starts_with("RD") {
        format!("VL{id}")
    } else {
        id.to_owned()
    }
}

/// The next page of a track list. The list's own `continuationCommand`
/// comes first: a playlist page also carries the section list's
/// `nextContinuationData` (more shelves, no songs), and following that one
/// cut every playlist (and its sync) off at 100 songs.
fn continuation(data: &Value) -> Option<String> {
    find_first(data, "continuationCommand")
        .and_then(|c| c.get("token"))
        .or_else(|| find_first(data, "nextContinuationData").and_then(|c| c.get("continuation")))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    #[test]
    fn pairs_a_song_with_its_clip() {
        assert!(same_recording(
            "Bohemian Rhapsody",
            "Queen",
            "Queen - Bohemian Rhapsody (Official Video Remastered)",
            "Queen Official"
        ));
        assert!(same_recording(
            "Numb",
            "Linkin Park",
            "Numb [Official Music Video] [4K UPGRADE] – Linkin Park",
            "Linkin Park"
        ));
        assert!(!same_recording(
            "Numb",
            "Linkin Park",
            "Numb / Encore",
            "Linkin Park"
        ));
        assert!(!same_recording("Halo", "Beyoncé", "Halo", "Soil"));
        assert_eq!(clip_offset(Some(355.0), Some(367.0)), 12.0);
        assert_eq!(
            clip_offset(Some(200.0), Some(400.0)),
            0.0,
            "a long extra is more likely an outro"
        );
        assert_eq!(clip_offset(Some(200.0), Some(195.0)), 0.0);
    }

    /// `cargo test -- --ignored live_media_pair --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_media_pair() {
        let catalog = Catalog::new(reqwest::Client::new());
        // The song finds its clip, the clip finds its song.
        let song = catalog
            .media_pair("BSTsnWoslP4", "Bohemian Rhapsody", "Queen", true)
            .await
            .unwrap();
        println!("{song:?}");
        assert_eq!(song.song, "BSTsnWoslP4");
        assert!(song.video.is_some(), "Bohemian Rhapsody has a clip");
        let clip = catalog
            .media_pair(
                "fJ9rUzIMcZQ",
                "Queen – Bohemian Rhapsody (Official Video Remastered)",
                "Queen Official",
                false,
            )
            .await
            .unwrap();
        println!("{clip:?}");
        assert_ne!(clip.song, "fJ9rUzIMcZQ", "the clip plays the studio track");
        assert_eq!(clip.video.as_deref(), Some("fJ9rUzIMcZQ"));
        // The same clip listed by its video's name on the label's channel.
        let listed = catalog
            .media_pair(
                "NixNsandZ34",
                "Sevendust - \"Fence\" (Official Music Video)",
                "Rise Records",
                false,
            )
            .await
            .unwrap();
        assert_eq!(listed.song, "QCLMxzpSEN8");
        // A clip's own queue entry has only its frame: the album art comes
        // from the studio song (user's report 2026-11-23).
        let fence = catalog
            .media_pair("NixNsandZ34", "Fence", "Sevendust", false)
            .await
            .unwrap();
        println!("{fence:?}");
        assert_ne!(fence.song, "NixNsandZ34");
        assert!(
            fence
                .cover
                .as_deref()
                .is_some_and(|c| c.contains("googleusercontent")),
            "the album's cover, not the clip's frame"
        );
    }

    use super::*;

    #[test]
    fn home_chips_and_continuation() {
        let home = json!({ "contents": [
            { "chipCloudChipRenderer": { "text": { "runs": [{ "text": "Relax" }] },
                "navigationEndpoint": { "browseEndpoint": { "browseId": "FEmusic_home", "params": "relax" } } } }
        ], "continuations": [{ "nextContinuationData": { "continuation": "more" } }] });
        assert_eq!(
            parse_home_chips(&home),
            vec![HomeChip {
                title: "Relax".into(),
                params: "relax".into()
            }]
        );
        assert_eq!(home_continuation(&home).as_deref(), Some("more"));
    }

    #[test]
    fn follows_the_track_lists_continuation() {
        // A playlist page has the section list's continuation (more shelves)
        // as well as its track list's: the track list's is the one to follow.
        let page = json!({ "contents": { "sectionListRenderer": {
            "continuations": [{ "nextContinuationData": { "continuation": "shelves" } }],
            "contents": [{ "musicPlaylistShelfRenderer": { "contents": [
                { "continuationItemRenderer": { "continuationEndpoint": {
                    "continuationCommand": { "token": "songs" } } } }
            ] } }]
        } } });
        assert_eq!(continuation(&page).as_deref(), Some("songs"));
    }

    fn browse(id: &str, page_type: &str) -> Value {
        json!({ "browseEndpoint": { "browseId": id,
            "browseEndpointContextSupportedConfigs": { "browseEndpointContextMusicConfig": { "pageType": page_type } } } })
    }

    fn column(runs: Value) -> Value {
        json!({ "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": runs } } })
    }

    fn song_row() -> Value {
        json!({ "musicResponsiveListItemRenderer": {
            "flexColumns": [
                column(json!([{ "text": "Dancing Queen" }])),
                column(json!([
                    { "text": "ABBA", "navigationEndpoint": browse("UCabba", "MUSIC_PAGE_TYPE_ARTIST") },
                    { "text": " • " },
                    { "text": "Arrival", "navigationEndpoint": browse("MPREb_x", "MUSIC_PAGE_TYPE_ALBUM") },
                    { "text": " • " },
                    { "text": "3:52" }
                ]))
            ],
            "playlistItemData": { "videoId": "YkLLcIKhJ64" },
            "thumbnail": { "musicThumbnailRenderer": { "thumbnail": { "thumbnails": [
                { "url": "small", "width": 60 }, { "url": "big", "width": 226 } ] } } }
        } })
    }

    fn album_row() -> Value {
        json!({ "musicResponsiveListItemRenderer": {
            "flexColumns": [
                column(json!([{ "text": "ABBA Gold" }])),
                column(json!([{ "text": "Album" }, { "text": " • " }, { "text": "ABBA" }, { "text": " • " }, { "text": "1992" }]))
            ],
            "navigationEndpoint": browse("MPREb_gold", "MUSIC_PAGE_TYPE_ALBUM")
        } })
    }

    #[test]
    fn search_rows() {
        let data = json!({ "contents": [ song_row(), album_row() ] });
        let songs = parse_search(&data, SearchKind::Songs);
        assert_eq!(songs.len(), 1);
        let t = songs[0].track.as_ref().unwrap();
        assert_eq!(
            (&*t.title, &*t.artist, t.duration_secs),
            ("Dancing Queen", "ABBA", Some(232))
        );
        assert_eq!(songs[0].thumbnail.as_deref(), Some("big"));

        let albums = parse_search(&data, SearchKind::Albums);
        assert_eq!(albums.len(), 1);
        assert_eq!(
            (albums[0].kind, &*albums[0].id),
            (ItemKind::Album, "MPREb_gold")
        );
        assert_eq!(&*albums[0].subtitle, "Album • ABBA • 1992");
    }

    #[test]
    fn album_page_uses_the_album_artist() {
        let row = json!({ "musicResponsiveListItemRenderer": {
            "flexColumns": [ column(json!([{ "text": "Mamma Mia" }])), column(json!([])) ],
            "fixedColumns": [ { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [ { "text": "3:33" } ] } } } ],
            "playlistItemData": { "videoId": "unFR0ZXmB0E" }
        } });
        let data = json!({
            "header": { "musicResponsiveHeaderRenderer": {
                "title": { "runs": [ { "text": "ABBA Gold" } ] },
                "subtitle": { "runs": [ { "text": "Album" }, { "text": " • " }, { "text": "1992" } ] },
                "straplineTextOne": { "runs": [ { "text": "ABBA" } ] }
            } },
            "contents": { "musicShelfRenderer": { "contents": [ row ] } }
        });
        let page = parse_page("MPREb_gold", &data);
        assert_eq!(page.kind, ItemKind::Album);
        assert_eq!(page.title, "ABBA Gold");
        assert_eq!(page.subtitle, "Album • 1992 • ABBA");
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(&*page.tracks[0].artist, "ABBA");
        assert_eq!(page.tracks[0].duration_secs, Some(213));
    }

    #[test]
    fn artist_page_sections() {
        let data = json!({
            "header": { "musicImmersiveHeaderRenderer": {
                "title": { "runs": [ { "text": "ABBA" } ] },
                "subscriptionButton": { "subscribeButtonRenderer": { "channelId": "UCyt" } }
            } },
            "contents": [
                { "musicShelfRenderer": { "contents": [ song_row() ] } },
                { "musicCarouselShelfRenderer": {
                    "header": { "musicCarouselShelfBasicHeaderRenderer": { "title": { "runs": [ { "text": "Albums" } ] } } },
                    "contents": [ { "musicTwoRowItemRenderer": {
                        "title": { "runs": [ { "text": "Arrival" } ] },
                        "subtitle": { "runs": [ { "text": "1976" } ] },
                        "navigationEndpoint": browse("MPREb_arrival", "MUSIC_PAGE_TYPE_ALBUM")
                    } } ]
                } },
                { "musicCarouselShelfRenderer": {
                    "header": { "musicCarouselShelfBasicHeaderRenderer": { "title": { "runs": [ { "text": "Videos" } ] } } },
                    "contents": [ { "musicTwoRowItemRenderer": {
                        "title": { "runs": [ { "text": "Dancing Queen" } ] },
                        "navigationEndpoint": { "watchEndpoint": { "videoId": "x" } }
                    } } ]
                } }
            ]
        });
        let page = parse_page("UCabba", &data);
        assert_eq!(page.kind, ItemKind::Artist);
        assert_eq!(page.channel_id.as_deref(), Some("UCyt"));
        assert_eq!(page.tracks.len(), 1, "top songs");
        assert_eq!(page.shelves.len(), 1, "video carousel dropped");
        assert_eq!(page.shelves[0].title, "Albums");
        assert_eq!(page.shelves[0].items[0].kind, ItemKind::Album);
    }

    #[test]
    fn explicit_badge_and_explore_chips() {
        // A song row with YouTube Music's "E" badge.
        let mut row = song_row();
        row["musicResponsiveListItemRenderer"]["badges"] = json!([
            { "musicInlineBadgeRenderer": { "icon": { "iconType": "MUSIC_EXPLICIT_BADGE" } } }
        ]);
        let items = parse_search(&json!({ "contents": [row] }), SearchKind::Songs);
        assert!(items[0].explicit);
        assert!(
            items[0].track.as_ref().unwrap().explicit,
            "the queue shows it too"
        );
        let plain = parse_search(&json!({ "contents": [song_row()] }), SearchKind::Songs);
        assert!(!plain[0].explicit);

        // Explore: chips in a grid, and a mood chip's params kept in the id.
        let data = json!({ "contents": { "gridRenderer": {
            "header": { "gridHeaderRenderer": { "title": { "runs": [{ "text": "Browse" }] } } },
            "items": [
                { "musicNavigationButtonRenderer": {
                    "buttonText": { "runs": [{ "text": "Charts" }] },
                    "clickCommand": { "browseEndpoint": { "browseId": "FEmusic_charts" } } } },
                { "musicNavigationButtonRenderer": {
                    "buttonText": { "runs": [{ "text": "Chill" }] },
                    "clickCommand": { "browseEndpoint": {
                        "browseId": "FEmusic_moods_and_genres_category", "params": "ggMPOg1u" } } } }
            ] } } });
        let shelves = parse_shelves(&data);
        assert_eq!(shelves.len(), 1);
        assert_eq!(shelves[0].title, "Browse");
        assert_eq!(&*shelves[0].items[0].id, "FEmusic_charts");
        assert_eq!(
            &*shelves[0].items[1].id,
            "FEmusic_moods_and_genres_category#ggMPOg1u"
        );
    }

    /// A song's queue entry carries its album art (googleusercontent,
    /// square); a clip's entry only has its frame, which isn't one.
    #[test]
    fn album_art_is_the_square_googleusercontent_picture() {
        let entry = json!({ "thumbnail": { "thumbnails": [
            { "url": "https://lh3.googleusercontent.com/a=w60-h60-l90-rj", "width": 60 },
            { "url": "https://lh3.googleusercontent.com/a=w544-h544-l90-rj", "width": 544 },
            { "url": "https://lh3.googleusercontent.com/a=w120-h120-l90-rj", "width": 120 } ] } });
        assert_eq!(
            album_art(&entry["thumbnail"]).as_deref(),
            Some("https://lh3.googleusercontent.com/a=w544-h544-l90-rj")
        );
        let clip = json!({ "thumbnails": [
            { "url": "https://i.ytimg.com/vi/x/hqdefault.jpg", "width": 480 } ] });
        assert_eq!(album_art(&clip), None);
        assert_eq!(
            &*large_art("https://yt3.googleusercontent.com/a=w120-h120-l90-rj"),
            "https://yt3.googleusercontent.com/a=w544-h544-l90-rj"
        );
    }

    #[test]
    fn an_anonymous_answer_is_recognized() {
        let answer = |v: &str| {
            json!({ "responseContext": { "serviceTrackingParams": [
                { "service": "CSI", "params": [{ "key": "c", "value": "WEB_REMIX" }] },
                { "service": "GFEEDBACK", "params": [{ "key": "logged_in", "value": v }] } ] } })
        };
        assert_eq!(answered_signed_in(&answer("1")), Some(true));
        assert_eq!(answered_signed_in(&answer("0")), Some(false));
        assert_eq!(answered_signed_in(&json!({})), None);
    }

    #[test]
    fn suggestions_are_plain_queries() {
        let data = json!({ "contents": [
            { "searchSuggestionRenderer": { "suggestion": { "runs": [
                { "text": "abba " }, { "text": "dancing queen", "bold": true } ] } } },
            { "searchSuggestionRenderer": { "suggestion": { "runs": [{ "text": "" }] } } }
        ] });
        assert_eq!(parse_suggestions(&data), ["abba dancing queen"]);
    }

    #[test]
    fn radio_and_tabs() {
        let data = json!({
            "contents": [
                { "playlistPanelVideoRenderer": {
                    "videoId": "5mHzaIehRTE",
                    "title": { "runs": [ { "text": "Lay All Your Love On Me" } ] },
                    "longBylineText": { "runs": [ { "text": "ABBA" }, { "text": " • " }, { "text": "Super Trouper" } ] },
                    "lengthText": { "runs": [ { "text": "4:35" } ] }
                } },
                { "tabRenderer": { "title": "Lyrics", "endpoint": { "browseEndpoint": { "browseId": "MPLYt_x" } } } }
            ]
        });
        let radio = parse_radio(&data);
        assert_eq!(radio.len(), 1);
        assert_eq!(
            (&*radio[0].artist, radio[0].duration_secs),
            ("ABBA", Some(275))
        );
        assert_eq!(tab_browse_id(&data, "Lyrics").as_deref(), Some("MPLYt_x"));
        assert_eq!(tab_browse_id(&data, "Related"), None);
    }

    #[test]
    fn loudness_from_the_aac_format_else_the_track() {
        let data = json!({ "streamingData": { "adaptiveFormats": [
            { "itag": 251, "loudnessDb": 1.0 }, { "itag": 140, "loudnessDb": 3.68 } ] } });
        assert_eq!(parse_loudness(&data), Some(3.68));
        let data = json!({ "playerConfig": { "audioConfig": {
            "trackAbsoluteLoudnessLkfs": -10.0, "loudnessTargetLkfs": -14.0 } } });
        assert_eq!(parse_loudness(&data), Some(4.0));
        assert_eq!(parse_loudness(&json!({})), None);
    }

    #[test]
    fn lyrics_and_durations() {
        let data = json!({ "musicDescriptionShelfRenderer": {
            "description": { "runs": [ { "text": "Half-past twelve\nAnd I'm watching" } ] },
            "footer": { "runs": [ { "text": "Source: Musixmatch" } ] }
        } });
        let lyrics = parse_lyrics(&data).unwrap();
        assert!(lyrics.text.starts_with("Half-past"));
        assert_eq!(lyrics.source, "Source: Musixmatch");
        assert_eq!(parse_duration("1:02:03"), Some(3723));
        assert_eq!(parse_duration("1.7B plays"), None);
        assert_eq!(parse_duration("42"), None);
    }

    /// The library's playlist rows carry the ids a removal needs, and the
    /// account's playlist list skips Liked Music and the "New playlist"
    /// button (which has no page of its own).
    #[test]
    fn library_rows_and_cards() {
        let mut row = song_row();
        row["musicResponsiveListItemRenderer"]["playlistItemData"]["playlistSetVideoId"] =
            json!("set-1");
        let data = json!({ "contents": [ row, song_row() ] });
        let (tracks, set_ids) = playlist_entries_in(&data)
            .into_iter()
            .unzip::<_, _, Vec<_>, Vec<_>>();
        assert_eq!(tracks.len(), 2);
        assert_eq!(&*tracks[0].video_id, "YkLLcIKhJ64");
        assert_eq!(set_ids, ["set-1", ""], "unknown set ids stay empty");

        let card = |title: &str, id: &str, page_type: &str| {
            json!({ "musicTwoRowItemRenderer": {
                "title": { "runs": [ { "text": title } ] },
                "subtitle": { "runs": [ { "text": "Playlist" } ] },
                "navigationEndpoint": browse(id, page_type)
            } })
        };
        let library = json!({ "contents": [
            // The "New playlist" button: no browse endpoint at all.
            json!({ "musicTwoRowItemRenderer": {
                "title": { "runs": [ { "text": "New playlist" } ] } } }),
            card("Liked Music", "VLLM", "MUSIC_PAGE_TYPE_PLAYLIST"),
            card("Road trip", "VLPLroad", "MUSIC_PAGE_TYPE_PLAYLIST"),
            card("ABBA Gold", "MPREb_gold", "MUSIC_PAGE_TYPE_ALBUM"),
        ] });
        let playlists = own_playlists(&library);
        assert_eq!(playlists.len(), 1, "{playlists:?}");
        assert_eq!(
            (&*playlists[0].title, &*playlists[0].id),
            ("Road trip", "VLPLroad")
        );
        assert_eq!(bare("VLPLroad"), "PLroad");
        assert_eq!(bare("PLroad"), "PLroad");
    }

    /// Network: the real endpoints still parse.
    #[tokio::test]
    #[ignore]
    async fn live_catalog() {
        let catalog = Catalog::new(reqwest::Client::new());
        let songs = catalog
            .search("abba dancing queen", SearchKind::Songs)
            .await
            .unwrap();
        assert!(songs.iter().any(|s| s.track.is_some()), "{songs:?}");
        let albums = catalog.search("abba", SearchKind::Albums).await.unwrap();
        let album = catalog.page(&albums[0].id).await.unwrap();
        assert!(!album.tracks.is_empty(), "{album:?}");
        let artists = catalog.search("abba", SearchKind::Artists).await.unwrap();
        let artist = catalog.page(&artists[0].id).await.unwrap();
        assert!(
            artist.tracks.len() > 5 && !artist.shelves.is_empty(),
            "the full top songs: {artist:?}"
        );
        assert!(artist.tracks.iter().all(|t| t.duration_secs.is_some()));
        assert_eq!(
            catalog.artist_id("uelHwf8o7_U").await.unwrap().as_deref(),
            Some("UCedvOgsKFzcK3hA5taf3KoQ"),
            "Eminem, not Rihanna"
        );
        let radio = catalog.radio("YkLLcIKhJ64").await.unwrap();
        assert!(radio.len() > 10);
        assert!(catalog.lyrics("YkLLcIKhJ64").await.unwrap().is_some());
        assert!(!catalog.home().await.unwrap().is_empty());
        // Home's chips, and more shelves behind the first answer.
        let feed = catalog.home_feed(None).await.unwrap();
        assert!(!feed.chips.is_empty(), "home chips");
        let (more, _) = catalog
            .more_home(
                feed.continuation.as_deref().unwrap(),
                feed.visitor.as_deref(),
            )
            .await
            .unwrap();
        assert!(!more.is_empty(), "more home shelves");
        // A playlist past 100 songs comes whole (its own continuation).
        let long = catalog
            .page("VLPL0GvsLQil0MmYC96KEs_7dTNsLm1PS6JX")
            .await
            .unwrap();
        assert!(long.tracks.len() > 100, "{} songs", long.tracks.len());

        // Explore: shelves, and a chip that opens as a page of its own.
        let explore = catalog.explore().await.unwrap();
        assert!(explore.len() > 2, "{explore:?}");
        let chip = explore
            .iter()
            .flat_map(|shelf| &shelf.items)
            .find(|item| item.id.starts_with("FEmusic_"))
            .expect("an Explore chip");
        let page = catalog.page(&chip.id).await.unwrap();
        assert!(!page.shelves.is_empty(), "{}: {page:?}", chip.id);

        let suggestions = catalog.suggestions("abba danc").await.unwrap();
        assert!(
            suggestions.iter().any(|s| s.contains("dancing")),
            "{suggestions:?}"
        );
        assert!(catalog.suggestions("  ").await.unwrap().is_empty());

        // "E" badges: explicit songs are marked, clean ones aren't.
        let explicit = catalog.search("eminem", SearchKind::Songs).await.unwrap();
        assert!(explicit.iter().any(|s| s.explicit), "{explicit:?}");
        assert!(songs.iter().all(|s| !s.explicit), "ABBA isn't explicit");
    }

    /// Separate from `live_catalog`: the player endpoint challenges
    /// datacenter IPs (CI), unlike the browse / search ones.
    #[tokio::test]
    #[ignore]
    async fn live_loudness() {
        let catalog = Catalog::new(reqwest::Client::new());
        assert!(catalog.loudness_db("YkLLcIKhJ64").await.unwrap().is_some());
    }
}
