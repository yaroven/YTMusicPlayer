use super::*;
use crate::testing::*;

#[tokio::test]
async fn stops_skipping_after_three_failures_in_a_row() {
    let (mut s, _, _) = session(Resolves::Fail).await;
    s.play(tracks("t", 5), 0);
    settle(&mut s).await;
    assert_eq!(current(&s), "t2", "skipped twice, then stopped");
    let status = s.status.as_ref().unwrap();
    assert!(
        status.is_error && status.text.contains("t2"),
        "{}",
        status.text
    );
    assert!(!s.loading);
}

#[tokio::test]
async fn offline_waits_for_the_connection_instead_of_skipping() {
    let (mut s, _, _) = session(Resolves::Offline).await;
    s.play(tracks("t", 5), 0);
    settle(&mut s).await;
    assert_eq!(
        current(&s),
        "t0",
        "nothing skipped for want of a connection"
    );
    assert!(s.is_offline() && s.view().offline);
    assert!(s.waiting_for_network && !s.loading);
    let status = s.status.as_ref().unwrap();
    assert!(
        status.text.starts_with("No internet connection"),
        "{}",
        status.text
    );

    // The connection is back: the same track loads again.
    s.tx.send(Background::Online(true)).unwrap();
    s.next_event().await;
    assert!(s.loading && !s.waiting_for_network && !s.is_offline());
    assert_eq!(current(&s), "t0");
}

#[tokio::test]
async fn a_track_that_ran_dry_offline_continues_where_it_stopped() {
    let (mut s, player, _) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 0);
    let generation = s.generation;
    s.tx.send(Background::EndedEarly {
        generation,
        at: Duration::from_secs(42),
        online: false,
    })
    .unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t0");
    assert_eq!(s.resume_at, Some(Duration::from_secs(42)));
    assert!(s.waiting_for_network);

    // Online after all: an early end is just an end.
    s.tx.send(Background::EndedEarly {
        generation,
        at: Duration::from_secs(42),
        online: true,
    })
    .unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t1");
    drop(player);
}

fn page(id: &str) -> Page {
    Page {
        kind: crate::catalog::ItemKind::Playlist,
        id: id.into(),
        title: "Road trip".into(),
        subtitle: String::new(),
        thumbnail: None,
        tracks: tracks("p", 3).to_vec(),
        shelves: Vec::new(),
        channel_id: None,
    }
}

#[tokio::test]
async fn a_page_opened_lately_opens_at_once() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    s.remember_page("PLroad".into(), Arc::new(page("VLPLroad")));
    s.open_page("PLroad");
    let changes = s.next_event().await;
    assert!(changes.page && !s.page_loading);
    assert_eq!(s.page.as_ref().unwrap().tracks.len(), 3);
}

#[tokio::test]
async fn a_page_pressed_then_opened_waits_for_the_prefetch() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    // Pressed: loading (here never finishes on its own)...
    s.prefetching.insert("PLroad".into());
    // ...clicked: no second request, the prefetch's answer is the page.
    s.open_page("PLroad");
    assert!(s.awaiting_prefetch.is_some());
    s.tx.send(Background::Prefetched {
        id: "PLroad".into(),
        result: Ok(page("VLPLroad")),
    })
    .unwrap();
    let changes = s.next_event().await;
    assert!(changes.page);
    assert!(s.prefetching.is_empty() && s.awaiting_prefetch.is_none());
    // And it's remembered for next time.
    assert!(s.cached_page("PLroad").is_some());
}

#[tokio::test]
async fn the_page_cache_is_bounded() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    for i in 0..PAGE_CACHE + 5 {
        s.remember_page(format!("PL{i}"), Arc::new(page("x")));
    }
    assert_eq!(s.page_cache.len(), PAGE_CACHE);
    assert!(s.cached_page("PL0").is_none(), "oldest dropped");
}

fn shelf(title: &str) -> Shelf {
    Shelf {
        title: title.into(),
        items: Vec::new(),
    }
}

#[tokio::test]
async fn home_grows_as_more_shelves_come_and_a_chip_replaces_it() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    s.tx.send(Background::Home(Ok(crate::catalog::HomeFeed {
        chips: vec![crate::catalog::HomeChip {
            title: "Relax".into(),
            params: "relax".into(),
        }],
        shelves: vec![shelf("Quick picks")],
        continuation: None,
        visitor: None,
    })))
    .unwrap();
    assert!(s.next_event().await.home);
    assert_eq!(s.home_chips.len(), 1);
    s.tx.send(Background::MoreHome {
        chip: None,
        result: Ok((vec![shelf("New releases")], Some("next".into()))),
    })
    .unwrap();
    assert!(s.next_event().await.home);
    let titles: Vec<_> = s
        .home
        .as_deref()
        .unwrap()
        .iter()
        .map(|s| s.title.clone())
        .collect();
    assert_eq!(titles, ["Quick picks", "New releases"]);
    assert!(s.home_has_more());

    // Another chip's Home is under way: the old feed's shelves are dropped.
    s.home_chip = Some("relax".into());
    s.tx.send(Background::MoreHome {
        chip: None,
        result: Ok((vec![shelf("Stale")], None)),
    })
    .unwrap();
    assert!(!s.next_event().await.home);
    assert_eq!(s.home.as_deref().unwrap().len(), 2);
}

#[tokio::test]
async fn results_of_a_replaced_selection_are_ignored() {
    let (mut s, _, _) = session(Resolves::Fail).await;
    s.play(tracks("old", 5), 0);
    s.play(tracks("new", 5), 0);
    settle(&mut s).await;
    // Only the new list's failures count: three of them.
    assert_eq!(current(&s), "new2");
}

#[tokio::test]
async fn previous_restarts_the_track_after_three_seconds() {
    let (mut s, player, _) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 1);
    player.at(Duration::from_secs(5));
    s.refresh_status();
    s.skip(-1);
    assert_eq!(current(&s), "t1");
    assert!(player.calls().contains(&"seek_to 0".to_owned()));

    player.at(Duration::from_secs(1));
    s.refresh_status();
    s.skip(-1);
    assert_eq!(current(&s), "t0");
}

#[tokio::test]
async fn natural_end_advances_repeat_one_replays_stale_ends_ignored() {
    let (mut s, _, events) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 0);
    events.send(PlayerEvent::Ended { generation: 1 }).unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t1");

    s.queue.repeat = Repeat::One;
    events.send(PlayerEvent::Ended { generation: 2 }).unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t1", "repeat one replays");

    events.send(PlayerEvent::Ended { generation: 1 }).unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t1", "an old track's end changes nothing");
}

/// The last run's queue comes back with its song, paused where it was;
/// play loads it from there, and the state goes back out on save.
#[tokio::test]
async fn the_last_queue_comes_back_paused_where_it_was() {
    let library = Arc::new(Library::open_in_memory().unwrap());
    let mut saved = crate::audio::queue::Queue::default();
    saved.set(tracks("t", 3), 1);
    library.set_meta("queue", &saved.to_json()).unwrap();
    library.set_meta("position", "42.0").unwrap();
    let (mut s, player, _) = session_with(Resolves::Hang, library.clone()).await;
    assert_eq!(current(&s), "t1");
    assert_eq!(s.view().state, PlayState::Idle, "nothing loads by itself");
    assert_eq!(s.resume_at, Some(Duration::from_secs(42)));
    assert!(
        !player.calls().iter().any(|c| c.starts_with("load")),
        "startup never waits on a resolve"
    );

    s.toggle_pause();
    assert!(s.loading, "play from idle loads the restored song");
    assert_eq!(
        s.resume_at,
        Some(Duration::from_secs(42)),
        "kept for the load"
    );

    s.save_state();
    assert_eq!(
        library.get_meta("position").unwrap().as_deref(),
        Some("42.0")
    );
    assert!(
        library
            .get_meta("queue")
            .unwrap()
            .unwrap()
            .contains("t0000000001")
    );

    // Another choice forgets the saved place.
    s.play(tracks("u", 2), 0);
    assert_eq!(s.resume_at, None);
}

#[tokio::test]
async fn restores_saved_volume_and_modes() {
    let library = Arc::new(Library::open_in_memory().unwrap());
    library.set_meta("volume", "0.30").unwrap();
    library.set_meta("repeat", "all").unwrap();
    library.set_meta("shuffle", "1").unwrap();
    let (s, player, _) = session_with(Resolves::Hang, library).await;
    assert!(player.calls().contains(&"volume 0.30".to_owned()));
    assert_eq!(s.queue.repeat, Repeat::All);
    assert!(s.queue.shuffle);
}

#[tokio::test]
async fn view_shows_the_loading_track() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    s.play(tracks("t", 2), 1);
    let view = s.view();
    assert!(view.loading);
    assert_eq!(view.now.unwrap().title.as_ref(), "t1");
    assert!(!view.signed_in);
}

#[tokio::test]
async fn preloaded_track_takes_over_without_reloading() {
    let (mut s, player, events) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 0);
    // As if maybe_preload had opened the next track as load 9.
    s.preload = Some(9);
    events.send(PlayerEvent::Started { generation: 9 }).unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t1");
    assert_eq!(s.generation, 9);
    assert!(!player.calls().iter().any(|c| c == "load 9"), "no reload");
}

#[tokio::test]
async fn editing_the_queue_drops_the_preload() {
    let (mut s, player, _) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 0);
    s.preload = Some(9);
    s.remove_from_queue(0);
    assert!(s.preload.is_none());
    assert!(player.calls().contains(&"cancel_preload".to_owned()));
    assert_eq!(
        s.queue
            .upcoming()
            .map(|t| t.title.to_string())
            .collect::<Vec<_>>(),
        ["t2"]
    );
}

/// The next song is got ready once, and the window learns its cover; a
/// queue edit that changes the next song starts over for the new one.
#[tokio::test]
async fn the_next_song_is_got_ready_while_one_plays() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 0);
    s.queue_changed();
    let first = s.next_prep.as_ref().map(|(id, _)| id.clone());
    assert_eq!(first.as_deref(), Some(&*tracks("t", 3)[1].video_id));
    // The playing song's own lookups come in too.
    for _ in 0..5 {
        if s.view().upcoming.is_some() {
            break;
        }
        s.next_event().await;
    }
    let (id, cover) = s.view().upcoming.expect("the next song's cover");
    assert_eq!(
        (id, cover),
        (tracks("t", 3)[1].video_id.clone(), Cover::Video)
    );

    s.remove_from_queue(0);
    let now = s.next_prep.as_ref().map(|(id, _)| id.clone());
    assert_eq!(now.as_deref(), Some(&*tracks("t", 3)[2].video_id));
    assert!(s.view().upcoming.is_none(), "not the next song any more");
}

#[tokio::test]
async fn sleep_at_end_of_track_stops_instead_of_advancing() {
    let (mut s, _, events) = session(Resolves::Hang).await;
    s.play(tracks("t", 3), 0);
    s.set_sleep(None);
    events
        .send(PlayerEvent::Ended {
            generation: s.generation,
        })
        .unwrap();
    s.next_event().await;
    assert_eq!(current(&s), "t0", "stayed on the finished track");
    assert!(s.sleep.is_none());
}

#[tokio::test]
async fn plays_are_recorded_in_history() {
    let (mut s, player, _) = session(Resolves::Hang).await;
    s.play(tracks("t", 2), 1);
    player.at(Duration::from_secs(1));
    s.track_started(None);
    let history = s.library().history().unwrap();
    assert_eq!(history[0].title.as_ref(), "t1");
}

/// The youtube.com sign-in alone is enough for likes and playlist edits:
/// they go through YouTube Music's own endpoints, no OAuth client needed.
#[tokio::test]
async fn the_youtube_sign_in_can_edit_the_library() {
    use crate::youtube_session::{Cookies, InMemory, YouTubeSession};

    let (mut s, _, _) = session(Resolves::Fail).await;
    s.deps.youtube = YouTubeSession::none();
    assert!(!s.can_edit(), "no account at all");
    assert!(s.status.as_ref().is_some_and(|st| st.is_error));

    let cookies_file = std::env::temp_dir().join(format!("yarek-edit-test-{}", std::process::id()));
    let youtube = YouTubeSession::load(InMemory::default(), cookies_file.clone());
    youtube
        .sign_in(Cookies::from([
            ("SAPISID".to_owned(), "secret".to_owned()),
            ("SID".to_owned(), "secret".to_owned()),
        ]))
        .unwrap();
    s.deps.youtube = youtube;
    assert!(s.can_edit());
    std::fs::remove_file(cookies_file).ok();
}

/// Downloads can be stopped while they run, and the lot deleted afterwards.
#[tokio::test]
async fn downloads_stop_and_can_be_deleted() {
    let (mut s, _, _) = session(Resolves::Fail).await;
    s.download(tracks("d", 3).to_vec());
    assert_eq!(s.downloading.len(), 3, "queued for download");

    s.cancel_downloads();
    assert!(s.downloading.is_empty(), "nothing left to download");
    settle(&mut s).await;
    let status = s.status.as_ref().unwrap();
    assert!(
        !status.is_error && status.text.contains("Stopped"),
        "{}",
        status.text
    );

    // Nothing was downloaded, so deleting them all is a no-op that still
    // reports itself.
    s.remove_all_downloads();
    settle(&mut s).await;
    let status = s.status.as_ref().unwrap();
    assert!(status.text.starts_with("Deleted 0"), "{}", status.text);
}

/// A kept list downloads one song at a time in its own order, songs added
/// to it later join in, and letting it go says so; a kept song can't be
/// deleted on its own (it would only come back).
#[tokio::test]
async fn kept_lists_download_in_order_and_follow_their_playlist() {
    let library = Arc::new(Library::open_in_memory().unwrap());
    let songs = tracks("k", 3);
    library
        .replace_library(&[(
            Playlist {
                id: "PLkeep".into(),
                title: "Keep".into(),
                item_count: 3,
                etag: None,
            },
            songs.clone(),
        )])
        .unwrap();
    let (mut s, _, _) = session_with(Resolves::Fail, library.clone()).await;
    let list = crate::storage::OfflineList {
        id: "PLkeep".into(),
        title: "Keep".into(),
        thumbnail: None,
    };
    s.keep_offline(list, None);
    s.next_event().await;
    assert_eq!(s.downloading.len(), 3, "the whole list is queued");
    let waiting: Vec<_> = s
        .download_queue
        .iter()
        .map(|t| t.title.to_string())
        .collect();
    assert_eq!(waiting, ["k1", "k2"], "k0 runs, the rest wait in order");

    s.remove_download(songs[0].video_id.clone());
    assert!(s.status.as_ref().unwrap().text.contains("kept offline"));

    // Downloads aren't available in tests: each fails, the next starts.
    settle(&mut s).await;
    assert!(s.downloading.is_empty());

    // A song added to the playlist is downloaded too (an edit, a sync).
    let added = tracks("n", 1)[0].clone();
    library.add_track("PLkeep", &added, false).unwrap();
    s.fill_offline();
    assert!(s.downloading.contains(&added.video_id));
    s.cancel_downloads();
    s.fill_offline();
    assert!(s.downloading.is_empty(), "stopped: kept lists wait");
    settle(&mut s).await;

    s.unkeep_offline("PLkeep", "Keep".into());
    settle(&mut s).await;
    let status = s.status.as_ref().unwrap();
    assert!(
        status.text.contains("no longer kept offline"),
        "{}",
        status.text
    );
    assert!(library.offline_lists().unwrap().is_empty());
}

/// Watching the clip of nothing says so instead of opening a window.
#[tokio::test]
async fn watching_needs_a_playing_song() {
    let (mut s, _, _) = session(Resolves::Fail).await;
    s.watch_video();
    assert!(!s.watching);
    let status = s.status.as_ref().unwrap();
    assert!(status.is_error && status.text.contains("Nothing is playing"));
}

/// Moving a song in a playlist that was never synced moves it here (there
/// is no YouTube id for the entry yet) and says so.
#[tokio::test]
async fn songs_move_in_a_playlist_and_history_entries_go() {
    use crate::{api::models::Playlist, storage::SyncedPlaylist};

    let library = Arc::new(crate::storage::Library::open_in_memory().unwrap());
    let playlist = Playlist {
        id: "PLmine".into(),
        title: "Mine".into(),
        item_count: 3,
        etag: None,
    };
    library
        .replace_synced(&[SyncedPlaylist {
            playlist: playlist.clone(),
            tracks: tracks("m", 3),
            item_ids: Vec::new(),
        }])
        .unwrap();
    let (mut s, _, _) = session_with(Resolves::Fail, library.clone()).await;

    s.move_in_playlist(playlist, 2, 0);
    let ids: Vec<_> = library
        .tracks("PLmine")
        .unwrap()
        .iter()
        .map(|t| t.video_id.to_string())
        .collect();
    assert_eq!(ids, ["m0000000002", "m0000000000", "m0000000001"]);
    let changes = s.next_event().await;
    assert_eq!(changes.playlist.as_deref(), Some("PLmine"));

    library.add_history(&tracks("h", 2)[0]).unwrap();
    library.add_history(&tracks("h", 2)[1]).unwrap();
    s.remove_from_history("h0000000000".into());
    let changes = s.next_event().await;
    assert!(changes.history);
    assert_eq!(library.history().unwrap().len(), 1);
    s.clear_history();
    assert!(s.next_event().await.history);
    assert!(library.history().unwrap().is_empty());
}

/// Saving the queue needs an account; without one it says so.
#[tokio::test]
async fn saving_the_queue_needs_an_account() {
    let (mut s, _, _) = session(Resolves::Hang).await;
    s.deps.youtube = crate::youtube_session::YouTubeSession::none();
    s.play(tracks("q", 3), 0);
    s.save_queue_as_playlist("Road mix");
    let status = s.status.as_ref().unwrap();
    assert!(status.is_error, "{}", status.text);
}

/// YouTube answering as to a stranger must not empty the library: the
/// window goes to its sign-in screen and says why.
#[tokio::test]
async fn an_expired_sign_in_keeps_the_library() {
    let library = seeded_library();
    let before = library.playlists().unwrap().len();
    let (mut s, _, _) = session_with(Resolves::Fail, library.clone()).await;
    assert!(s.youtube_signed_in());
    s.deps.youtube.set_expired(true);
    s.syncing = true;
    s.tx.send(Background::Synced(
        Err(crate::catalog::SignInExpired.into()),
    ))
    .unwrap();
    s.next_event().await;
    assert!(!s.syncing && !s.youtube_signed_in() && !s.view().youtube_signed_in);
    let status = s.status.as_ref().unwrap();
    assert!(
        status.is_error && status.text.contains("expired"),
        "{}",
        status.text
    );
    assert_eq!(library.playlists().unwrap().len(), before);
}

/// A like YouTube refuses for stale cookies (HTTP 401) says the sign-in
/// expired and brings the sign-in screen, not a bare "HTTP 401" (2026-12-03).
#[tokio::test]
async fn a_like_refused_for_an_expired_sign_in_asks_to_sign_in() {
    let (mut s, _, _) = session(Resolves::Fail).await;
    s.deps.youtube.set_expired(true);
    s.tx.send(Background::Rated {
        track: tracks("l", 1)[0].clone(),
        rating: Rating::Like,
        result: Err(crate::catalog::SignInExpired.into()),
    })
    .unwrap();
    let changes = s.next_event().await;
    assert!(changes.account && !s.view().youtube_signed_in);
    let status = s.status.as_ref().unwrap();
    assert!(
        status.is_error && status.text.contains("expired"),
        "{}",
        status.text
    );
}
