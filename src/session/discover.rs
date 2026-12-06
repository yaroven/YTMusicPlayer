//! Browsing YouTube Music: search by category, album / artist / playlist
//! pages, the home feed, a song's radio and Related shelves, and lyrics.
//! Catalog requests are quota-free; song search falls back to the Data API
//! (signed in) and then yt-dlp when the catalog fails.

use std::{collections::HashSet, sync::Arc};

use super::PAGE_CACHE;

use anyhow::Result;

use super::{Background, Changes, Cover, Session};
use crate::{
    api::models::Track,
    catalog::{Item, Page, SearchKind, Shelf},
    lyrics, net, tr, trf,
};

/// Results per Data API search (one page, 100 quota units).
const API_RESULTS: u8 = 25;
/// Radio tracks already played or queued in the last this-many aren't
/// queued again.
const RADIO_RECENT: usize = 200;

/// "Eminem, Rihanna" / "A & B" / "X - Topic" → the first artist's name.
fn main_artist(artist: &str) -> String {
    let artist = artist.strip_suffix(" - Topic").unwrap_or(artist);
    let cut = [", ", " & ", " feat. ", " ft. ", " x ", " и ", " і "]
        .iter()
        .filter_map(|sep| artist.find(sep))
        .min()
        .unwrap_or(artist.len());
    artist[..cut].trim().to_owned()
}

/// What a search found: songs (playable) and/or cards to open.
#[derive(Debug, Clone, Default)]
pub struct Found {
    pub tracks: Vec<Track>,
    pub items: Vec<Item>,
}

/// The last online search.
#[derive(Debug, Clone)]
pub struct SearchResults {
    pub query: String,
    pub kind: SearchKind,
    pub tracks: Arc<[Track]>,
    pub items: Arc<[Item]>,
}

impl Session {
    pub(super) fn discover_event(&mut self, event: Background, changes: &mut Changes) {
        match event {
            Background::Searched {
                generation,
                query,
                kind,
                result,
            } if generation == self.search_generation => {
                self.searching = false;
                match result {
                    Ok(found) => {
                        let n = found.tracks.len() + found.items.len();
                        self.set_info(trf!(
                            self.lang,
                            "{n} {} for “{query}”",
                            "{n} {} за запитом «{query}»",
                            kind.label_in(self.lang).to_lowercase()
                        ));
                        self.search = Some(SearchResults {
                            query,
                            kind,
                            tracks: found.tracks.into(),
                            items: found.items.into(),
                        });
                        changes.search = true;
                    }
                    Err(err) => {
                        self.network_failed(&err);
                        self.set_error(net::failed(
                            self.lang,
                            "Search failed",
                            "Пошук не вдався",
                            &err,
                        ));
                    }
                }
            }
            Background::Searched { .. } => {} // a newer search replaced it
            Background::PageLoaded { generation, result } if generation == self.page_generation => {
                self.page_loading = false;
                match result {
                    Ok(page) => {
                        self.status = None;
                        let page = Arc::new(page);
                        if let Some(id) = self.page_request.clone() {
                            self.remember_page(id, page.clone());
                        }
                        self.page = Some(page);
                        changes.page = true;
                    }
                    Err(err) => {
                        if self.network_failed(&err) {
                            self.retry_page = self.page_request.clone();
                        }
                        self.set_error(net::failed(
                            self.lang,
                            "Couldn't open it",
                            "Не вдалось відкрити",
                            &err,
                        ));
                    }
                }
            }
            Background::PageLoaded { .. } => {}
            Background::Prefetched { id, result } => {
                self.prefetching.remove(&id);
                let wanted = self
                    .awaiting_prefetch
                    .take_if(|(want, _)| *want == id)
                    .map(|(_, generation)| generation);
                match (result, wanted) {
                    // Opened while it was loading: this is that page.
                    (result, Some(generation)) => {
                        self.discover_event(Background::PageLoaded { generation, result }, changes)
                    }
                    (Ok(page), None) => self.remember_page(id, Arc::new(page)),
                    (Err(err), None) => tracing::debug!(%err, "prefetch"),
                }
            }
            Background::Home(result) => match result {
                Ok(feed) => {
                    self.home = Some(feed.shelves.into());
                    // A chip's Home has chips of its own; keep the main ones.
                    if self.home_chip.is_none() || self.home_chips.is_empty() {
                        self.home_chips = feed.chips.into();
                    }
                    self.home_next = feed.continuation.map(|t| (t, feed.visitor));
                    changes.home = true;
                    // The first answer has only two shelves: fetch the next
                    // ones straight away (the window asks for more on scroll).
                    self.load_more_home();
                }
                Err(err) if err.is::<crate::catalog::SignInExpired>() => {
                    changes.account = true;
                    self.sign_in_expired();
                }
                Err(err) => {
                    self.retry_home = self.network_failed(&err);
                    self.set_error(net::failed(self.lang, "Home", "Головна", &err));
                }
            },
            Background::MoreHome { chip, result } => {
                self.home_loading_more = false;
                if chip != self.home_chip {
                    return; // another chip's Home replaced it
                }
                match result {
                    Ok((shelves, next)) => {
                        let mut all: Vec<Shelf> = self.home.as_deref().unwrap_or_default().to_vec();
                        all.extend(shelves);
                        self.home = Some(all.into());
                        self.home_next =
                            next.map(|t| (t, self.home_next.take().and_then(|(_, v)| v)));
                        changes.home = true;
                    }
                    Err(err) => tracing::debug!(%err, "more home"),
                }
            }
            Background::Suggestions { query, result } => {
                // Only the newest query's suggestions are shown.
                if query == self.suggesting {
                    self.suggestions = result.unwrap_or_default().into();
                    changes.suggestions = true;
                }
            }
            Background::Explore(result) => match result {
                Ok(shelves) => {
                    self.explore = Some(shelves.into());
                    changes.explore = true;
                }
                Err(err) => {
                    self.retry_explore = self.network_failed(&err);
                    self.set_error(net::failed(self.lang, "Explore", "Огляд", &err));
                }
            },
            Background::Related { video_id, result } => {
                if self.queue.current().is_some_and(|t| t.video_id == video_id) {
                    match result {
                        Ok(shelves) => {
                            self.related = Some((video_id, shelves.into()));
                            changes.related = true;
                        }
                        Err(err) => tracing::debug!(%err, "related"),
                    }
                }
            }
            Background::VideoPair { video_id, pair } => {
                let clip = pair
                    .as_ref()
                    .and_then(|p| Some((Arc::<str>::from(p.video.as_deref()?), p.offset)));
                let cover = pair.and_then(|p| p.cover);
                self.video_pair = Some(super::Pair {
                    video_id,
                    clip,
                    cover,
                });
            }
            Background::Upcoming { video_id, cover } => {
                let cover = match cover {
                    Some(url) => Cover::Album(url),
                    None => Cover::Video,
                };
                // Every event sends a snapshot: the window sees it there.
                self.upcoming = Some((video_id, cover));
            }
            Background::Lyrics { video_id, result } => {
                if self.queue.current().is_some_and(|t| t.video_id == video_id) {
                    let lyrics = result.unwrap_or_else(|err| {
                        tracing::debug!(%err, "lyrics");
                        None
                    });
                    self.lyrics = Some((video_id, lyrics.map(Arc::new)));
                    changes.lyrics = true;
                }
            }
            _ => unreachable!("not a discover event"),
        }
    }

    /// Searches YouTube Music in one category.
    pub fn search(&mut self, query: &str, kind: SearchKind) {
        let query = query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        self.search_generation += 1;
        self.searching = true;
        self.set_info(trf!(self.lang, "Searching “{query}”…", "Шукаю «{query}»…"));
        let (catalog, youtube, source, tx, generation) = (
            self.deps.catalog.clone(),
            self.deps.account.youtube(),
            self.deps.source.clone(),
            self.tx.clone(),
            self.search_generation,
        );
        tokio::spawn(async move {
            let result = async {
                let items = match catalog.search(&query, kind).await {
                    Ok(items) => items,
                    Err(err) if kind == SearchKind::Songs => {
                        tracing::warn!(%err, "catalog search failed; falling back");
                        let tracks = match &youtube {
                            Some(yt) => match yt.search(&query, API_RESULTS).await {
                                Ok(tracks) => tracks,
                                Err(_) => source.search(&query, API_RESULTS).await?,
                            },
                            None => source.search(&query, API_RESULTS).await?,
                        };
                        return Ok(Found {
                            tracks,
                            items: Vec::new(),
                        });
                    }
                    Err(err) => return Err(err),
                };
                let tracks = items.iter().filter_map(|i| i.track.clone()).collect();
                let items = if kind == SearchKind::Songs {
                    Vec::new()
                } else {
                    items
                };
                Ok::<_, anyhow::Error>(Found { tracks, items })
            }
            .await;
            let _ = tx.send(Background::Searched {
                generation,
                query,
                kind,
                result,
            });
        });
    }

    /// Opens an album, artist or playlist page: at once when it was opened
    /// (or prefetched) lately, else from YouTube Music.
    pub fn open_page(&mut self, browse_id: &str) {
        self.page_request = Some(browse_id.to_owned());
        self.page_generation += 1;
        self.page_loading = true;
        self.awaiting_prefetch = None;
        let generation = self.page_generation;
        if let Some(page) = self.cached_page(browse_id) {
            let _ = self.tx.send(Background::PageLoaded {
                generation,
                result: Ok((*page).clone()),
            });
            return;
        }
        self.set_info(tr!(self.lang, "Loading…", "Завантажую…"));
        if self.prefetching.contains(browse_id) {
            self.awaiting_prefetch = Some((browse_id.to_owned(), generation));
            return;
        }
        let (catalog, tx, generation, id) = (
            self.deps.catalog.clone(),
            self.tx.clone(),
            self.page_generation,
            browse_id.to_owned(),
        );
        tokio::spawn(async move {
            let result = catalog.page(&id).await;
            let _ = tx.send(Background::PageLoaded { generation, result });
        });
    }

    /// A card was pressed: start loading its page before the click ends, so
    /// opening it shows it sooner (or at once).
    pub fn prefetch_page(&mut self, browse_id: &str) {
        if self.cached_page(browse_id).is_some() || !self.prefetching.insert(browse_id.to_owned()) {
            return;
        }
        let (catalog, tx, id) = (
            self.deps.catalog.clone(),
            self.tx.clone(),
            browse_id.to_owned(),
        );
        tokio::spawn(async move {
            let result = catalog.page(&id).await;
            let _ = tx.send(Background::Prefetched { id, result });
        });
    }

    pub(super) fn cached_page(&self, browse_id: &str) -> Option<Arc<Page>> {
        self.page_cache
            .iter()
            .find(|(id, _)| id == browse_id)
            .map(|(_, page)| page.clone())
    }

    /// Keeps the last [`PAGE_CACHE`] pages (a hundred songs and a few
    /// shelves each: tens of KB).
    pub(super) fn remember_page(&mut self, browse_id: String, page: Arc<Page>) {
        self.page_cache.retain(|(id, _)| *id != browse_id);
        self.page_cache.push_back((browse_id, page));
        while self.page_cache.len() > PAGE_CACHE {
            self.page_cache.pop_front();
        }
    }

    /// Opens the page of `track`'s artist: the one YouTube Music links
    /// under the song, else the best name match.
    pub fn open_artist(&mut self, track: &Track) {
        self.page_request = None;
        self.page_generation += 1;
        self.page_loading = true;
        let name = main_artist(&track.artist);
        self.set_info(trf!(self.lang, "Opening {name}…", "Відкриваю {name}…"));
        let (catalog, tx, generation, video_id) = (
            self.deps.catalog.clone(),
            self.tx.clone(),
            self.page_generation,
            track.video_id.clone(),
        );
        tokio::spawn(async move {
            let result = async {
                let id = match catalog.artist_id(&video_id).await {
                    Ok(Some(id)) => id,
                    other => {
                        if let Err(err) = other {
                            tracing::debug!(%err, "artist from the song");
                        }
                        let found = catalog.search(&name, SearchKind::Artists).await?;
                        let pick = found
                            .iter()
                            .find(|i| i.title.eq_ignore_ascii_case(&name))
                            .or(found.first())
                            .ok_or_else(|| anyhow::anyhow!("no artist named {name}"))?;
                        pick.id.to_string()
                    }
                };
                catalog.page(&id).await
            }
            .await;
            let _ = tx.send(Background::PageLoaded { generation, result });
        });
    }

    /// Loads the home feed (once; again with `refresh`). Only signed in to
    /// YouTube: Home is the account's own, never anonymous suggestions (the
    /// window shows its sign-in screen until then).
    pub fn load_home(&mut self, refresh: bool) {
        if !self.youtube_signed_in() || (self.home.is_some() && !refresh) {
            return;
        }
        let (catalog, tx, chip) = (
            self.deps.catalog.clone(),
            self.tx.clone(),
            self.home_chip.clone(),
        );
        self.home_next = None;
        tokio::spawn(async move {
            let _ = tx.send(Background::Home(catalog.home_feed(chip.as_deref()).await));
        });
    }

    /// Home for a mood chip (its params), or the whole Home again (`None`).
    pub fn select_home_chip(&mut self, params: Option<String>) {
        self.home_chip = params;
        self.load_home(true);
    }

    pub fn home_has_more(&self) -> bool {
        self.home_next.is_some()
    }

    /// Home's next shelves (as the list nears its end).
    pub fn load_more_home(&mut self) {
        let Some((token, visitor)) = self.home_next.clone() else {
            return;
        };
        if std::mem::replace(&mut self.home_loading_more, true) {
            return;
        }
        let (catalog, tx, chip) = (
            self.deps.catalog.clone(),
            self.tx.clone(),
            self.home_chip.clone(),
        );
        tokio::spawn(async move {
            let result = catalog.more_home(&token, visitor.as_deref()).await;
            let _ = tx.send(Background::MoreHome { chip, result });
        });
    }

    /// Loads Explore (once; again with `refresh`).
    pub fn load_explore(&mut self, refresh: bool) {
        if self.explore.is_some() && !refresh {
            return;
        }
        let (catalog, tx) = (self.deps.catalog.clone(), self.tx.clone());
        tokio::spawn(async move {
            let _ = tx.send(Background::Explore(catalog.explore().await));
        });
    }

    /// Asks YouTube Music what it suggests for `query` (quota-free).
    pub fn suggest(&mut self, query: &str) {
        let query = query.trim().to_owned();
        if query == self.suggesting {
            return;
        }
        self.suggesting = query.clone();
        if query.is_empty() {
            self.suggestions = Arc::from([]);
            return;
        }
        let (catalog, tx) = (self.deps.catalog.clone(), self.tx.clone());
        tokio::spawn(async move {
            let result = catalog.suggestions(&query).await;
            let _ = tx.send(Background::Suggestions { query, result });
        });
    }

    /// Plays `track` followed by its radio.
    pub fn start_radio(&mut self, track: Track) {
        self.play(vec![track.clone()].into(), 0);
        self.set_info(trf!(self.lang, "Radio: {}", "Радіо: {}", track.title));
        self.fetch_radio(track, false);
    }

    pub(super) fn fetch_radio(&mut self, seed: Track, extend: bool) {
        if extend {
            if self.extending {
                return;
            }
            self.extending = true;
        }
        let (catalog, tx) = (self.deps.catalog.clone(), self.tx.clone());
        tokio::spawn(async move {
            let result = catalog.radio(&seed.video_id).await;
            let _ = tx.send(Background::Radio {
                seed,
                extend,
                result,
            });
        });
    }

    /// Queues radio tracks not heard recently. `extend`: autoplay at the
    /// end of the queue — start the first one if playback had stopped.
    pub(super) fn radio_arrived(&mut self, seed: Track, extend: bool, result: Result<Vec<Track>>) {
        if extend {
            self.extending = false;
        }
        let tracks = match result {
            Ok(tracks) => tracks,
            Err(err) => {
                self.set_error(trf!(self.lang, "Radio: {err:#}", "Радіо: {err:#}"));
                return;
            }
        };
        let mut seen: HashSet<Arc<str>> = self
            .queue
            .upcoming()
            .take(RADIO_RECENT)
            .map(|t| t.video_id.clone())
            .collect();
        seen.insert(seed.video_id.clone());
        if let Ok(history) = self.deps.library.history() {
            seen.extend(
                history
                    .iter()
                    .take(RADIO_RECENT)
                    .map(|t| t.video_id.clone()),
            );
        }
        let fresh: Vec<Track> = tracks
            .into_iter()
            .filter(|t| seen.insert(t.video_id.clone()))
            .collect();
        if fresh.is_empty() {
            return;
        }
        let was_idle =
            self.player_status.state == crate::audio::player::PlayState::Idle && !self.loading;
        self.queue.append(fresh);
        self.queue_changed();
        if extend && was_idle && self.queue.advance().is_some() {
            self.play_current();
        }
    }

    /// Show lyrics of the playing track (fetched now and on every change).
    pub fn want_lyrics(&mut self, on: bool) {
        self.want_lyrics = on;
        if on {
            self.fetch_lyrics();
        }
    }

    /// Show Related shelves of the playing track.
    pub fn want_related(&mut self, on: bool) {
        self.want_related = on;
        if on {
            self.fetch_related();
        }
    }

    /// The playing track changed: refresh what's shown about it.
    pub(super) fn now_changed(&mut self) {
        self.fetch_video_pair();
        if self.want_lyrics {
            self.fetch_lyrics();
        }
        if self.want_related {
            self.fetch_related();
        }
    }

    /// Looks up the playing song's clip (YouTube Music's "Video"), so the
    /// window offers it only when there is one.
    fn fetch_video_pair(&mut self) {
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        if self
            .video_pair
            .as_ref()
            .is_some_and(|p| p.video_id == track.video_id)
        {
            return;
        }
        let (source, tx) = (self.deps.source.clone(), self.tx.clone());
        tokio::spawn(async move {
            let pair = source.media_pair(&track).await;
            let _ = tx.send(Background::VideoPair {
                video_id: track.video_id,
                pair,
            });
        });
    }

    fn fetch_lyrics(&mut self) {
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        if self
            .lyrics
            .as_ref()
            .is_some_and(|(id, _)| *id == track.video_id)
        {
            return;
        }
        self.lyrics = None;
        let duration = track
            .duration_secs
            .map(|s| std::time::Duration::from_secs(s.into()))
            .or(self.player_status.duration);
        let (http, catalog, tx, cache) = (
            self.deps.http.clone(),
            self.deps.catalog.clone(),
            self.tx.clone(),
            self.deps.lyrics_cache.clone(),
        );
        let downloaded = self.downloaded_ids();
        tokio::spawn(async move {
            // Kept on disk (a download's, or played lately): offline too.
            let result = match cache.get(&track.video_id) {
                Some(kept) => Ok(Some(kept)),
                None => {
                    let found = lyrics::find(&http, &catalog, &track, duration).await;
                    if let Ok(Some(found)) = &found {
                        cache.put(&track.video_id, found, |id| downloaded.contains(id));
                    }
                    found
                }
            };
            let _ = tx.send(Background::Lyrics {
                video_id: track.video_id,
                result,
            });
        });
    }

    fn fetch_related(&mut self) {
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        if self
            .related
            .as_ref()
            .is_some_and(|(id, _)| *id == track.video_id)
        {
            return;
        }
        let (catalog, tx) = (self.deps.catalog.clone(), self.tx.clone());
        tokio::spawn(async move {
            let result = catalog.related(&track.video_id).await;
            let _ = tx.send(Background::Related {
                video_id: track.video_id,
                result,
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_artist_of_a_credit() {
        assert_eq!(main_artist("Eminem, Rihanna"), "Eminem");
        assert_eq!(main_artist("Simon & Garfunkel"), "Simon");
        assert_eq!(main_artist("ABBA - Topic"), "ABBA");
        assert_eq!(main_artist("Queen"), "Queen");
    }
}
