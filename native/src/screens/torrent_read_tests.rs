use std::io::Write;

use gpui::TestAppContext;
use kurisu_core::User;

use super::super::fixture_server::{child_gate, serve, serve_endpoints};
use super::super::workspace_tests::fixture;
use super::*;

const GATE_ENV: &str = "KURISU_TORRENT_READ_TEST_GATE";

fn serve_torrents() {
    let mut feeds = HashMap::new();
    let mut searches = Vec::new();
    let mut held = None;
    let mut held_feed = None;
    let thread = std::thread::current();
    serve(
        thread.name().unwrap(),
        GATE_ENV,
        "KURISU_FIXTURE_RSS",
        |request, child| {
            let mut stream = request.stream;
            let url = reqwest::Url::parse(&format!(
                "http://{}{}",
                stream.local_addr().unwrap(),
                request.target
            ))
            .unwrap();
            let (status, body) = if url.path() == "/" {
                let pairs: HashMap<_, _> = url.query_pairs().collect();
                let query = pairs["q"].as_ref();
                let filter = pairs["f"].as_ref();
                searches.push((query.to_owned(), filter.to_owned()));
                if query == "pending" && filter == "0" {
                    held = Some(stream);
                    std::fs::write(&child.gate, []).unwrap();
                    return;
                }
                if query == "empty" {
                    ("200 OK", "<rss><channel/></rss>".into())
                } else if query == "failed" {
                    ("503 Service Unavailable", String::new())
                } else {
                    ("200 OK", release(query, filter == "2"))
                }
            } else {
                let round = feeds.entry(url.path().to_owned()).or_insert(0);
                *round += 1;
                match (*round, url.path()) {
                    (1, name) => (
                        "200 OK",
                        release(name, false)
                            .replace(&format!("<guid>{name}</guid>"), "<guid>same-guid</guid>"),
                    ),
                    (2, "/first") => ("200 OK", release("/new", false)),
                    (2 | 3, "/second") => ("200 OK", "<rss><channel><item>".into()),
                    (3, "/first") => ("200 OK", "<html>Unavailable</html>".into()),
                    (4, _) => ("503 Service Unavailable", String::new()),
                    (5, _) => ("200 OK", "<rss><channel/></rss>".into()),
                    (6, "/second") => (
                        "200 OK",
                        feed(&[release_item("Recovered URL", "reused", "")]),
                    ),
                    (7, "/second") => {
                        if held_feed.is_some() {
                            std::fs::write(child.gate.with_extension("feed"), []).unwrap();
                        }
                        ("200 OK", release("shared", true))
                    }
                    (6, "/first") => (
                        "200 OK",
                        feed(&[
                            release_item("First hash", "shared", FIRST_HASH)
                                .replace("<guid>First hash</guid>", ""),
                            release_item("Duplicate hash", "reused", FIRST_HASH),
                            release_item("Second hash", "shared", SECOND_HASH)
                                .replace("<guid>Second hash</guid>", ""),
                            release_item("Shared URL without hash", "shared", ""),
                        ]),
                    ),
                    (7, "/first") => {
                        held_feed = Some(stream);
                        if feeds.get("/second") == Some(&7) {
                            std::fs::write(child.gate.with_extension("feed"), []).unwrap();
                        }
                        return;
                    }
                    (8, "/second") => ("503 Service Unavailable", String::new()),
                    (9, "/second") => ("200 OK", release("replacement", true)),
                    _ => panic!("unexpected feed request {url}"),
                }
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            )
            .unwrap();
        },
    );
    assert!(held.is_some());
    assert!(held_feed.is_some());
    assert_eq!(
        searches,
        [
            ("initial", "0"),
            ("initial", "2"),
            ("pending", "0"),
            ("pending", "2"),
            ("pending", "2"),
            ("empty", "2"),
            ("failed", "2"),
            ("previous-account", "2"),
        ]
        .map(|(query, filter)| (query.into(), filter.into()))
    );
    assert_eq!(
        feeds,
        HashMap::from([("/first".into(), 7), ("/second".into(), 9)])
    );
}

fn release(name: &str, trusted: bool) -> String {
    format!(
        "<rss xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel><item>\
         <title>{name}</title><link>https://example.invalid/{name}.torrent</link>\
         <guid>{name}</guid><nyaa:trusted>{trusted}</nyaa:trusted>\
         </item></channel></rss>"
    )
}

const FIRST_HASH: &str = "abcdef0123456789abcdef0123456789abcdef01";
const SECOND_HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn release_item(name: &str, link: &str, hash: &str) -> String {
    format!(
        "<item><title>{name}</title><link>https://example.invalid/{link}.torrent</link>\
         <guid>{name}</guid><nyaa:trusted>true</nyaa:trusted><nyaa:infoHash>{hash}</nyaa:infoHash></item>"
    )
}

fn feed(items: &[String]) -> String {
    format!(
        "<rss xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel>{}</channel></rss>",
        items.concat()
    )
}

#[gpui::test]
fn torrent_reads_apply_saved_filters_and_keep_a_snapshot_on_total_failure(tc: &mut TestAppContext) {
    let Some(gate) = child_gate(GATE_ENV) else {
        serve_torrents();
        return;
    };
    let (core, runtime, dir) = fixture();
    let origin = std::env::var("KURISU_FIXTURE_RSS").unwrap();
    runtime.block_on(async {
        core.set_preference(
            "kurisu.torrents.filters".into(),
            Some(r#"{"category":"1_0","release":"2"}"#.into()),
        )
        .await
        .unwrap();
        core.remove_rss_feed(core.get_rss_feeds().await.unwrap().remove(0))
            .await
            .unwrap();
        for feed in ["first", "second"] {
            core.add_rss_feed(format!("{origin}/{feed}")).await.unwrap();
        }
    });
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            assert!(Instant::now() < deadline, "torrent read timed out");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    let await_jobs = |jobs: &[tokio::task::AbortHandle]| {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                while jobs.iter().any(|job| !job.is_finished()) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
    };
    view.update_in(cx, |w, _, _| {
        w.profile = Some(User {
            id: 7,
            ..Default::default()
        });
        w.route = Route::Torrents;
    });
    for query in ["initial", "pending"] {
        view.update_in(cx, |w, window, cx| {
            w.torrents.prefs_loaded = false;
            w.torrents.release = "0".into();
            w.search_torrents(Some(query.into()), window, cx);
        });
        if query == "initial" {
            wait(cx, &|cx| view.read_with(cx, |w, _| w.torrents.searched));
            view.read_with(cx, |w, _| {
                assert_eq!(w.torrents.results[0].trusted, Some(false))
            });
        } else {
            wait(cx, &|_| gate.is_file());
            view.read_with(cx, |w, _| assert!(w.torrents.searching));
        }
        let old_job = view.update_in(cx, |w, window, cx| {
            let old_job = w.read_aborts["torrents-search"][0].clone();
            w.load_torrent_preferences(window, cx);
            old_job
        });
        wait(cx, &|cx| {
            view.read_with(cx, |w, _| {
                w.torrents.prefs_loaded && !w.torrents.searching && old_job.is_finished()
            })
        });
        view.read_with(cx, |w, _| {
            assert!(w.torrents.error.is_empty(), "{}", w.torrents.error);
            assert_eq!(w.torrents.release, "2");
            assert_eq!(w.torrents.results[0].trusted, Some(true));
            assert!(matches!(
                w.torrents.rows.get(1),
                Some(TorrentDisplayRow::SearchRelease(_))
            ));
        });
    }
    let (item, search) = view.update_in(cx, |w, window, cx| {
        let item = w.torrents.results[0].clone();
        assert!(!item.seen);
        w.search_torrents(Some("pending".into()), window, cx);
        (item, w.read_aborts["torrents-search"][0].clone())
    });
    await_jobs(&[search]);
    view.update_in(cx, |w, window, cx| {
        w.mark_torrent_item_seen(item, window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |w, _| {
        assert!(w.torrents.searched && w.torrents.results[0].seen);
    });
    view.update(cx, |w, _| w.torrents.entries_loaded = true);
    let mut snapshot = None;
    for round in 1..=5 {
        view.update_in(cx, |w, window, cx| w.refresh_torrent_feed(true, window, cx));
        wait(cx, &|cx| view.read_with(cx, |w, _| !w.torrents.loading));
        view.read_with(cx, |w, _| {
            let titles: Vec<_> = w
                .torrents
                .items
                .iter()
                .map(|item| item.title.as_str())
                .collect();
            match round {
                1 => {
                    assert_eq!(titles, ["/first", "/second"]);
                    assert!(matches!(
                        w.torrents.rows.last(),
                        Some(TorrentDisplayRow::Unmatched(2))
                    ));
                }
                2 => {
                    assert_eq!(titles, ["/new"]);
                    assert_eq!(w.torrents.failures.len(), 1);
                    assert!(w.torrents.failures[0].url.ends_with("/second"));
                    assert!(w.torrents.failures[0].error.contains("unexpected end"));
                    assert!(matches!(
                        w.torrents.rows.last(),
                        Some(TorrentDisplayRow::Unmatched(1))
                    ));
                    snapshot = Some(w.torrents.rows.clone());
                }
                3 => {
                    assert_eq!(titles, ["/new"]);
                    assert!(Arc::ptr_eq(snapshot.as_ref().unwrap(), &w.torrents.rows));
                    assert!(
                        w.torrents
                            .feed_error
                            .contains("/first: response was not an RSS feed")
                    );
                    assert!(
                        w.torrents
                            .feed_error
                            .contains("unexpected end of RSS document")
                    );
                    assert!(w.torrents.refreshed.is_none());
                }
                4 => {
                    assert_eq!(titles, ["/new"]);
                    assert!(Arc::ptr_eq(snapshot.as_ref().unwrap(), &w.torrents.rows));
                    assert_eq!(
                        w.torrents
                            .feed_error
                            .matches("503 Service Unavailable")
                            .count(),
                        2
                    );
                }
                5 => {
                    assert!(titles.is_empty());
                    assert!(w.torrents.feed_error.is_empty());
                    assert!(w.torrents.failures.is_empty());
                    assert!(w.torrents.error.contains("503 Service Unavailable"));
                }
                _ => unreachable!(),
            }
        });
        if round == 3 {
            let feed_error = view.read_with(cx, |w, _| w.torrents.feed_error.clone());
            view.update_in(cx, |w, window, cx| {
                w.search_torrents(Some("empty".into()), window, cx);
                assert_eq!(w.torrents.feed_error, feed_error);
            });
            wait(cx, &|cx| view.read_with(cx, |w, _| w.torrents.searched));
            view.read_with(cx, |w, _| {
                assert!(w.torrents.results.is_empty());
                assert_eq!(w.torrents.feed_error, feed_error);
                snapshot = Some(w.torrents.rows.clone());
            });
        } else if round == 4 {
            view.update_in(cx, |w, window, cx| {
                w.search_torrents(Some("failed".into()), window, cx);
            });
            wait(cx, &|cx| view.read_with(cx, |w, _| !w.torrents.searching));
            view.read_with(cx, |w, _| {
                assert!(w.torrents.error.contains("503 Service Unavailable"));
                assert_eq!(
                    w.torrents
                        .feed_error
                        .matches("503 Service Unavailable")
                        .count(),
                    2
                );
            });
        }
    }
    view.update_in(cx, |w, window, cx| {
        w.load_torrent_feeds(window, cx);
        w.refresh_torrent_feed(true, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| w.torrents.feeds_loaded && !w.torrents.loading)
    });
    view.update_in(cx, |w, window, cx| {
        assert_eq!(w.torrents.items.len(), 5);
        assert_eq!(w.torrents.items[0].seen_guid, w.torrents.items[1].seen_guid);
        assert_ne!(w.torrents.items[0].seen_guid, w.torrents.items[2].seen_guid);
        assert_eq!(w.torrents.items[0].link, w.torrents.items[2].link);
        assert_eq!(w.torrents.items[0].guid, w.torrents.items[2].guid);
        assert_eq!(w.torrents.items[1].link, w.torrents.items[4].link);
        assert!(matches!(
            w.torrents.rows.last(),
            Some(TorrentDisplayRow::Unmatched(3))
        ));
        let mut items = w.torrents.items.clone();
        for item in &mut items {
            item.media_id = Some(42);
        }
        let entries = [ListEntry {
            media_id: 42,
            ..Default::default()
        }];
        let groups = display_groups(&entries, &items, "1_0", "2", false);
        let titles: Vec<_> = groups[0]
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(titles, ["First hash", "Second hash", "Recovered URL"]);

        let mut found = groups[0].items[0].clone();
        found.guid = found.seen_guid.clone().unwrap();
        let mut choices = ChoiceState::new("fixture".into());
        choices.choices = Some(ShowTorrents {
            episodes: vec![found],
            ..Default::default()
        });
        let mut rows = Vec::new();
        append_choice_rows(&mut rows, &groups[0], Some(&choices), &HashSet::new());
        let titles: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                TorrentDisplayRow::ChoiceRelease { item, .. } => Some(item.title.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(titles, ["First hash", "Second hash", "Recovered URL"]);
        let release_keys: HashSet<_> = rows
            .iter()
            .filter(|row| matches!(row, TorrentDisplayRow::ChoiceRelease { .. }))
            .map(TorrentDisplayRow::key)
            .collect();
        assert_eq!(release_keys.len(), 3);

        let first = w.torrents.items[0].clone();
        w.mark_torrent_item_seen(first, window, cx);
        assert!(w.torrents.items[0].seen && w.torrents.items[1].seen);
        assert!(!w.torrents.items[2].seen);
        w.refresh_torrent_feed(true, window, cx);
    });
    wait(cx, &|cx| {
        gate.with_extension("feed").is_file() && view.read_with(cx, |w, _| w.active_writes == 0)
    });
    let db = kurisu_core::Db::open(&dir.0.join("kurisu.db")).unwrap();
    let seen = db.rss_seen_set().unwrap();
    view.read_with(cx, |w, _| {
        let first = &w.torrents.items[0];
        let second = &w.torrents.items[2];
        assert!(seen.contains(first.seen_guid.as_ref().unwrap()));
        assert!(!seen.contains(second.seen_guid.as_ref().unwrap()));
        assert!(!seen.contains(&second.guid));
    });
    let old_refresh = view.update_in(cx, |w, window, cx| {
        let old_refresh = w.read_aborts["torrents-feed-items"][0].clone();
        w.ask_remove_torrent_feed(&format!("{origin}/first"), window, cx);
        w.remove_torrent_feed(window, cx);
        assert!(w.torrents.removing);
        old_refresh
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.removing && !w.torrents.loading && old_refresh.is_finished()
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(w.torrents.feeds, [format!("{origin}/second")]);
        assert_eq!(w.torrents.items.len(), 1);
        assert!(
            w.torrents.items[0]
                .guid
                .starts_with(&format!("{origin}/second"))
        );
        assert!(w.torrents.feed_error.contains("503 Service Unavailable"));
        assert!(!w.torrents.feed_error.contains("/first"));
    });

    let previous_account = view.update_in(cx, |w, window, cx| {
        w.search_torrents(Some("previous-account".into()), window, cx);
        w.refresh_torrent_feed(true, window, cx);
        [
            w.read_aborts["torrents-search"][0].clone(),
            w.read_aborts["torrents-feed-items"][0].clone(),
        ]
    });
    await_jobs(&previous_account);
    view.update_in(cx, |w, window, cx| w.set_profile(None, window, cx));
    cx.run_until_parked();
    view.read_with(cx, |w, _| {
        assert!(w.profile.is_none());
        assert!(w.torrents.results.is_empty() && w.torrents.items.is_empty());
        assert!(!w.torrents.searching && !w.torrents.loading);
        assert!(w.torrents.error.is_empty() && w.torrents.feed_error.is_empty());
        assert_eq!(w.torrents.release, "2");
    });
}

fn seeded_entry(id: i64, title: &str, progress: i64, status: &str) -> ListEntry {
    ListEntry {
        media_id: id,
        status: status.into(),
        progress,
        media: Some(kurisu_core::models::Media {
            id,
            title_english: Some(title.into()),
            episodes: Some(12),
            format: Some("TV".into()),
            status: Some("FINISHED".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn open_seeded_torrent_core(
    entries: &[ListEntry],
) -> (
    kurisu_core::Core,
    tokio::runtime::Runtime,
    super::super::workspace_tests::FixtureDir,
    kurisu_core::Db,
) {
    let (dir, runtime, db) = super::super::workspace_tests::database_fixture();
    db.set_setting("anilist_token", "test-session").unwrap();
    db.set_setting("anilist_user_id", "7").unwrap();
    db.set_setting("rss_feeds", "[]").unwrap();
    for entry in entries {
        if let Some(media) = &entry.media {
            db.upsert_media(media).unwrap();
        }
        db.upsert_entry(entry).unwrap();
    }
    let core = kurisu_core::Core::open(
        dir.0.clone(),
        runtime.handle().clone(),
        Arc::new(super::super::workspace_tests::TestPlatform),
    )
    .unwrap();
    (core, runtime, dir, db)
}

#[gpui::test]
fn competing_matcher_changes_invalidate_cached_and_inflight_show_choices(tc: &mut TestAppContext) {
    const CHOICE_GATE_ENV: &str = "KURISU_CHOICE_MATCHER_GATE";
    let Some(gate) = child_gate(CHOICE_GATE_ENV) else {
        let mut bare_requests = 0usize;
        let mut held = None;
        let thread = std::thread::current();
        serve(
            thread.name().unwrap(),
            CHOICE_GATE_ENV,
            "KURISU_FIXTURE_RSS",
            |request, child| {
                let mut stream = request.stream;
                let url = reqwest::Url::parse(&format!(
                    "http://{}{}",
                    stream.local_addr().unwrap(),
                    request.target
                ))
                .unwrap();
                let pairs: HashMap<_, _> = url.query_pairs().collect();
                let query = pairs.get("q").map_or("", |q| q.as_ref());
                let body = if query == "Shared Alias" {
                    bare_requests += 1;
                    if bare_requests == 2 {
                        held = Some(stream);
                        std::fs::write(&child.gate, []).unwrap();
                        return;
                    }
                    release("[Sub] Shared Alias - 05 [1080p]", false)
                } else {
                    "<rss><channel/></rss>".into()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            },
        );
        assert!(held.is_some());
        assert_eq!(bare_requests, 3);
        return;
    };

    let show_a = seeded_entry(1, "Shared Alias", 4, "CURRENT");
    let show_c = seeded_entry(3, "Unrelated Show", 1, "CURRENT");
    let (core, runtime, _dir, db) = open_seeded_torrent_core(&[show_a.clone(), show_c.clone()]);
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            assert!(Instant::now() < deadline, "choice invalidation timed out");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            ..Default::default()
        });
        w.route = Route::Torrents;
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.load_torrent_entries(window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });
    view.update_in(cx, |w, window, cx| w.toggle_show_choices(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents
                .choices
                .get(&1)
                .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });
    let cached_request = view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1]
                .choices
                .as_ref()
                .unwrap()
                .episodes
                .len(),
            1
        );
        w.torrents.choices[&1].request
    });

    // Progress-only changes on another show must preserve A's cached choice.
    let mut updated_c = show_c.clone();
    updated_c.progress = 2;
    db.upsert_entry(&updated_c).unwrap();
    view.update_in(cx, |w, window, cx| w.load_torrent_entries(window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| !w.torrents.entries_loading)
    });
    view.read_with(cx, |w, _| {
        let choice = &w.torrents.choices[&1];
        assert!(!choice.loading);
        assert_eq!(choice.request, cached_request);
    });

    // Adding competing show B must invalidate A's cached choice.
    let show_b = seeded_entry(2, "Shared Alias", 0, "CURRENT");
    db.upsert_media(show_b.media.as_ref().unwrap()).unwrap();
    db.upsert_entry(&show_b).unwrap();
    view.update_in(cx, |w, window, cx| w.load_torrent_entries(window, cx));
    wait(cx, &|_| gate.is_file());
    let (inflight_request, inflight_abort) = view.read_with(cx, |w, _| {
        let choice = &w.torrents.choices[&1];
        assert!(choice.loading);
        assert_ne!(choice.request, cached_request);
        (choice.request, choice.abort.clone().unwrap())
    });

    // Updating competing show B while A's choice is in flight must abort and refetch.
    let mut completed_b = show_b;
    completed_b.status = "COMPLETED".into();
    db.upsert_entry(&completed_b).unwrap();
    view.update_in(cx, |w, window, cx| w.load_torrent_entries(window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && w.torrents
                    .choices
                    .get(&1)
                    .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });
    view.read_with(cx, |w, _| {
        assert!(inflight_abort.is_finished());
        let choice = &w.torrents.choices[&1];
        assert_ne!(choice.request, inflight_request);
        assert_eq!(choice.choices.as_ref().unwrap().episodes.len(), 1);
    });
}

#[gpui::test]
fn off_route_list_edits_reload_torrents_entries_and_choices_on_return(tc: &mut TestAppContext) {
    const ROUTE_GATE_ENV: &str = "KURISU_OFF_ROUTE_TORRENTS_GATE";
    let Some(_gate) = child_gate(ROUTE_GATE_ENV) else {
        let mut bare_requests = 0usize;
        let thread = std::thread::current();
        serve(
            thread.name().unwrap(),
            ROUTE_GATE_ENV,
            "KURISU_FIXTURE_RSS",
            |request, _| {
                let mut stream = request.stream;
                let url = reqwest::Url::parse(&format!(
                    "http://{}{}",
                    stream.local_addr().unwrap(),
                    request.target
                ))
                .unwrap();
                let pairs: HashMap<_, _> = url.query_pairs().collect();
                let query = pairs.get("q").map_or("", |q| q.as_ref());
                let body = if query == "Route Show" {
                    bare_requests += 1;
                    if bare_requests == 1 {
                        release("[Sub] Route Show - 05 [1080p]", false)
                    } else {
                        release("[Sub] Route Show - 06 [1080p]", false)
                    }
                } else {
                    "<rss><channel/></rss>".into()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            },
        );
        assert_eq!(bare_requests, 2);
        return;
    };

    let show_a = seeded_entry(1, "Route Show", 4, "CURRENT");
    let (core, runtime, _dir, db) = open_seeded_torrent_core(std::slice::from_ref(&show_a));
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            assert!(Instant::now() < deadline, "off-route torrents timed out");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            ..Default::default()
        });
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });
    view.update_in(cx, |w, window, cx| w.toggle_show_choices(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents
                .choices
                .get(&1)
                .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Route Show - 05 [1080p]"
        );
    });

    // Leave Torrents, mutate local list progress and add a show, then return without Refresh.
    let mut advanced_a = show_a;
    advanced_a.progress = 5;
    let show_b = seeded_entry(2, "Added Off Route", 0, "CURRENT");
    db.upsert_entry(&advanced_a).unwrap();
    db.upsert_media(show_b.media.as_ref().unwrap()).unwrap();
    db.upsert_entry(&show_b).unwrap();
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::MyList, window, cx);
        w.cancel_reads("list");
        w.list.apply_one(advanced_a.clone(), 0);
        w.list.apply_one(show_b.clone(), 0);
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && w.torrents.entries.len() == 2
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(6))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Route Show - 06 [1080p]"
        );
        assert!(w.torrents.rows.iter().any(|row| {
            matches!(row, TorrentDisplayRow::Show(group) if group.entry.media_id == 2)
        }));
    });

    // An off-route queue_list_refresh also marks Torrents entries stale for return.
    let show_c = seeded_entry(3, "Queued Off Route", 0, "CURRENT");
    db.upsert_media(show_c.media.as_ref().unwrap()).unwrap();
    db.upsert_entry(&show_c).unwrap();
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::MyList, window, cx);
        w.cancel_reads("list");
        w.queue_list_refresh(None, window, cx);
        assert!(w.torrents.entries_reload_pending);
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading && w.torrents.entries.len() == 3
        })
    });
    view.read_with(cx, |w, _| {
        assert!(w.torrents.rows.iter().any(|row| {
            matches!(row, TorrentDisplayRow::Show(group) if group.entry.media_id == 3)
        }));
    });
}

#[gpui::test]
fn stale_core_generation_ignores_in_flight_torrent_callbacks_and_releases_barrier(
    tc: &mut TestAppContext,
) {
    const STALE_GATE_ENV: &str = "KURISU_STALE_TORRENTS_GATE";
    let Some(gate) = child_gate(STALE_GATE_ENV) else {
        let mut held: Vec<(String, std::net::TcpStream)> = Vec::new();
        let thread = std::thread::current();
        serve(
            thread.name().unwrap(),
            STALE_GATE_ENV,
            "KURISU_FIXTURE_RSS",
            |request, child| {
                let mut stream = request.stream;
                let url = reqwest::Url::parse(&format!(
                    "http://{}{}",
                    stream.local_addr().unwrap(),
                    request.target
                ))
                .unwrap();
                if url.path() == "/release" {
                    for (_, mut held_stream) in held.drain(..) {
                        let _ = write!(
                            held_stream,
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    return;
                }
                let pairs: HashMap<_, _> = url.query_pairs().collect();
                let query = pairs.get("q").map_or("", |q| q.as_ref());
                if query == "Stale Show" || query == "stale-search" {
                    held.push((query.to_owned(), stream));
                    if held.iter().any(|(q, _)| q == "Stale Show")
                        && held.iter().any(|(q, _)| q == "stale-search")
                    {
                        std::fs::write(&child.gate, []).unwrap();
                    }
                    return;
                }
                let body = "<rss><channel/></rss>";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            },
        );
        return;
    };

    let show_a = seeded_entry(1, "Stale Show", 4, "CURRENT");
    let (core, runtime, _dir, db) = open_seeded_torrent_core(&[show_a]);
    let (view, cx) = tc.add_window_view(|window, cx| {
        Workspace::new_with_session_restore(core.clone(), window, cx, false)
    });
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            assert!(Instant::now() < deadline, "stale torrents test timed out");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            ..Default::default()
        });
        w.route = Route::Torrents;
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.enter_torrents(window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });

    // Phase 1: choices, search, and entries reads in flight across Core generation advance.
    let (choice_job, search_job) = view.update_in(cx, |w, window, cx| {
        w.toggle_show_choices(1, window, cx);
        w.search_torrents(Some("stale-search".into()), window, cx);
        (
            w.torrents.choices[&1].abort.clone().unwrap(),
            w.read_aborts["torrents-search"][0].clone(),
        )
    });
    wait(cx, &|_| gate.is_file());
    db.upsert_entry(&seeded_entry(2, "Foreign Entry", 0, "CURRENT"))
        .unwrap();
    let entries_job = view.update_in(cx, |w, window, cx| {
        w.load_torrent_entries(window, cx);
        w.read_aborts["torrents-entries"][0].clone()
    });
    while !entries_job.is_finished() {
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }
    assert_eq!(core.generation(), 0);
    let next_gen = core.begin_login_intent();
    assert_ne!(next_gen, 0);
    let origin = std::env::var("KURISU_FIXTURE_RSS").unwrap();
    let address = origin.strip_prefix("http://").unwrap();
    let mut trigger = std::net::TcpStream::connect(address).unwrap();
    trigger
        .write_all(b"GET /release HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    let _ = std::io::Read::read_to_end(&mut trigger, &mut response);
    while !choice_job.is_finished() || !search_job.is_finished() {
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }
    for _ in 0..16 {
        cx.run_until_parked();
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
    }
    view.update_in(cx, |w, window, cx| {
        assert_eq!(w.torrents.entries.len(), 1);
        assert!(w.torrents.results.is_empty());
        assert!(w.torrents.error.is_empty(), "{}", w.torrents.error);
        assert!(w.torrents.entries_error.is_empty());
        assert!(w.torrents.choices[&1].error.is_empty());
        assert!(!w.torrents.entries_reload_pending);

        // Superseded Core generation also rejects new entry calls without pending reload flags.
        w.torrents.entries_loading = false;
        w.torrents.loading = false;
        w.torrents.searching = false;
        w.torrents.feeds_loading = false;
        w.torrents.prefs_loaded = false;
        w.load_torrent_preferences(window, cx);
        w.load_torrent_entries(window, cx);
        w.load_torrent_feeds(window, cx);
        w.refresh_torrent_feed(true, window, cx);
        w.search_torrents(Some("blocked".into()), window, cx);
        w.load_show_choices(1, true, window, cx);
        assert!(!w.torrents.entries_loading);
        assert!(!w.torrents.entries_reload_pending);
        assert!(!w.torrents.feeds_loading);
        assert!(!w.torrents.loading);
        assert!(!w.torrents.searching);

        // Phase 2: feed edit in flight across Core generation advance releases close barrier cleanly.
        w.generation = next_gen;
        w.torrents.prefs_loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents
            .feed_input
            .as_ref()
            .unwrap()
            .update(cx, |input, cx| {
                input.set_value(format!("{origin}/stale-feed"), cx)
            });
        w.add_torrent_feed(window, cx);
        assert_eq!(w.active_writes, 1);
        w.request_close(super::super::CloseIntent::Window, window, cx);
        assert!(!w.close_ready);
        assert_ne!(core.begin_login_intent(), next_gen);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| w.active_writes == 0 && w.close_ready)
    });
    for _ in 0..8 {
        cx.run_until_parked();
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
    }
    view.read_with(cx, |w, _| {
        assert!(w.torrents.feeds.is_empty());
        assert!(w.torrents.error.is_empty(), "{}", w.torrents.error);
        assert!(
            !w.torrents.loading,
            "stale feed write restarted feed refresh"
        );
    });
}

#[gpui::test]
fn sync_list_on_torrents_route_reloads_entries_and_choices(tc: &mut TestAppContext) {
    const SYNC_GATE_ENV: &str = "KURISU_SYNC_TORRENTS_GATE";
    let Some(_gate) = child_gate(SYNC_GATE_ENV) else {
        let mut bare_requests = 0usize;
        let mut sync_rounds = 0usize;
        let thread = std::thread::current();
        serve_endpoints(
            thread.name().unwrap(),
            SYNC_GATE_ENV,
            &["KURISU_FIXTURE_GRAPHQL", "KURISU_FIXTURE_RSS"],
            |mut request, _| {
                if request.target.starts_with("/?") {
                    let url = reqwest::Url::parse(&format!(
                        "http://{}{}",
                        request.stream.local_addr().unwrap(),
                        request.target
                    ))
                    .unwrap();
                    let pairs: HashMap<_, _> = url.query_pairs().collect();
                    let query = pairs.get("q").map_or("", |q| q.as_ref());
                    let body = if query == "Sync Show" {
                        bare_requests += 1;
                        if bare_requests == 1 {
                            release("[Sub] Sync Show - 05 [1080p]", false)
                        } else {
                            release("[Sub] Sync Show - 06 [1080p]", false)
                        }
                    } else {
                        "<rss><channel/></rss>".into()
                    };
                    write!(
                        request.stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    return;
                }
                let body = request.json();
                let query = body["query"].as_str().unwrap_or("");
                if query.contains("MediaListCollection") {
                    sync_rounds += 1;
                    let media = |id: i64, title: &str| {
                        serde_json::json!({
                            "id": id,
                            "idMal": null,
                            "title": {"english": title, "romaji": title, "native": null},
                            "coverImage": null,
                            "episodes": 12,
                            "format": "TV",
                            "status": "FINISHED",
                            "averageScore": null,
                            "season": null,
                            "seasonYear": null,
                            "description": null,
                            "nextAiringEpisode": null
                        })
                    };
                    let mut entries = vec![
                        serde_json::json!({
                            "id": 11,
                            "mediaId": 1,
                            "status": "CURRENT",
                            "progress": 5,
                            "score": 0,
                            "repeat": 0,
                            "updatedAt": 100,
                            "media": media(1, "Sync Show")
                        }),
                        serde_json::json!({
                            "id": 12,
                            "mediaId": 2,
                            "status": "CURRENT",
                            "progress": 0,
                            "score": 0,
                            "repeat": 0,
                            "updatedAt": 101,
                            "media": media(2, "Synced Competing")
                        }),
                    ];
                    if sync_rounds >= 2 {
                        entries.push(serde_json::json!({
                            "id": 13,
                            "mediaId": 3,
                            "status": "CURRENT",
                            "progress": 0,
                            "score": 0,
                            "repeat": 0,
                            "updatedAt": 102,
                            "media": media(3, "Synced Epoch Show")
                        }));
                    }
                    if sync_rounds >= 3 {
                        entries.push(serde_json::json!({
                            "id": 14,
                            "mediaId": 4,
                            "status": "CURRENT",
                            "progress": 0,
                            "score": 0,
                            "repeat": 0,
                            "updatedAt": 103,
                            "media": media(4, "Synced Off Route Show")
                        }));
                    }
                    request
                        .reply_json(
                            200,
                            serde_json::json!({
                                "data": {
                                    "MediaListCollection": {
                                        "user": {"id": 7},
                                        "hasNextChunk": false,
                                        "lists": [{"entries": entries}]
                                    }
                                }
                            }),
                        )
                        .unwrap();
                } else if query.contains("Viewer") {
                    request
                        .reply_json(
                            200,
                            serde_json::json!({
                                "data": {
                                    "Viewer": {
                                        "id": 7,
                                        "name": "Alice",
                                        "mediaListOptions": {"scoreFormat": "POINT_100"}
                                    }
                                }
                            }),
                        )
                        .unwrap();
                } else {
                    panic!("unexpected GraphQL query: {query}");
                }
            },
        );
        assert_eq!(sync_rounds, 3);
        assert_eq!(bare_requests, 4);
        return;
    };

    let show_a = seeded_entry(1, "Sync Show", 4, "CURRENT");
    let (core, runtime, _dir, db) = open_seeded_torrent_core(std::slice::from_ref(&show_a));
    db.replace_account(
        "test-session",
        &User {
            id: 7,
            name: "Alice".into(),
            score_format: Some("POINT_100".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            if Instant::now() >= deadline {
                view.read_with(cx, |w, _| {
                    panic!(
                        "sync_list torrents test timed out: syncing={} sync_error={:?} entries_len={} entries_loading={} entries_error={:?} choice_loading={:?} choice_err={:?} next_ep={:?}",
                        w.list.syncing,
                        w.list.sync_error,
                        w.torrents.entries.len(),
                        w.torrents.entries_loading,
                        w.torrents.entries_error,
                        w.torrents.choices.get(&1).map(|c| c.loading),
                        w.torrents.choices.get(&1).map(|c| c.error.as_str()),
                        w.torrents.choices.get(&1).and_then(|c| c.choices.as_ref().map(|f| f.next_episode)),
                    );
                });
            }
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            name: "Alice".into(),
            score_format: Some("POINT_100".into()),
            ..Default::default()
        });
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });
    view.update_in(cx, |w, window, cx| w.toggle_show_choices(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents
                .choices
                .get(&1)
                .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Sync Show - 05 [1080p]"
        );
    });

    // Direct sync_list completion on Route::Torrents reloads entries, rows, and expanded choices.
    view.update_in(cx, |w, window, cx| w.sync_list(window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.list.syncing
                && !w.torrents.entries_loading
                && w.torrents.entries.len() == 2
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(6))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Sync Show - 06 [1080p]"
        );
        assert!(w.torrents.rows.iter().any(|row| {
            matches!(row, TorrentDisplayRow::Show(group) if group.entry.media_id == 2)
        }));
    });

    // Epoch-diverged sync_list completion on Route::Torrents reloads entries and expanded choices.
    let choices_before_epoch = view.read_with(cx, |w, _| w.torrents.choices[&1].request);
    view.update_in(cx, |w, window, cx| {
        w.sync_list(window, cx);
        w.list_epoch += 1;
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.list.syncing
                && !w.list.loading
                && !w.torrents.entries_loading
                && w.torrents.entries.len() == 3
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    choice.request != choices_before_epoch
                        && !choice.loading
                        && choice.fetched_at.is_some()
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert!(w.torrents.rows.iter().any(|row| {
            matches!(row, TorrentDisplayRow::Show(group) if group.entry.media_id == 3)
        }));
    });

    // Off-route epoch-diverged sync_list marks Torrents pending even before load_list finishes.
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let (rev_before_off_route, choices_before_off_route) = view.update_in(cx, |w, window, cx| {
        let rev = w.list.revision();
        let req = w.torrents.choices[&1].request;
        w.switch_route(Route::MyList, window, cx);
        w.list_response_gate = Some(gate_rx);
        w.sync_list(window, cx);
        w.list_epoch += 1;
        (rev, req)
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| !w.list.syncing && w.list.loading)
    });
    view.read_with(cx, |w, _| {
        assert_eq!(w.list.revision(), rev_before_off_route);
        assert!(w.torrents.entries_reload_pending);
        assert!(!w.torrents.entries_loading);
        assert_eq!(w.torrents.choices[&1].request, choices_before_off_route);
        assert!(!w.torrents.choices[&1].loading);
    });
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::Torrents, window, cx)
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && !w.torrents.entries_reload_pending
                && w.torrents.entries.len() == 4
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    choice.request == choices_before_off_route + 1
                        && !choice.loading
                        && choice.fetched_at.is_some()
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert!(w.torrents.rows.iter().any(|row| {
            matches!(row, TorrentDisplayRow::Show(group) if group.entry.media_id == 4)
        }));
    });
    let _ = gate_tx.send(());
    wait(cx, &|cx| view.read_with(cx, |w, _| !w.list.loading));
}

#[gpui::test]
fn save_progress_remote_conflict_on_torrents_route_reloads_entries_and_choices(
    tc: &mut TestAppContext,
) {
    const CONFLICT_GATE_ENV: &str = "KURISU_PROGRESS_CONFLICT_TORRENTS_GATE";
    let Some(_gate) = child_gate(CONFLICT_GATE_ENV) else {
        let mut bare_requests = 0usize;
        let mut lookups = 0usize;
        let thread = std::thread::current();
        serve_endpoints(
            thread.name().unwrap(),
            CONFLICT_GATE_ENV,
            &["KURISU_FIXTURE_GRAPHQL", "KURISU_FIXTURE_RSS"],
            |mut request, _| {
                if request.target.starts_with("/?") {
                    let url = reqwest::Url::parse(&format!(
                        "http://{}{}",
                        request.stream.local_addr().unwrap(),
                        request.target
                    ))
                    .unwrap();
                    let pairs: HashMap<_, _> = url.query_pairs().collect();
                    let query = pairs.get("q").map_or("", |q| q.as_ref());
                    let body = if query == "Conflict Show" {
                        bare_requests += 1;
                        match bare_requests {
                            1 => release("[Sub] Conflict Show - 05 [1080p]", false),
                            2 => release("[Sub] Conflict Show - 07 [1080p]", false),
                            _ => release("[Sub] Conflict Show - 09 [1080p]", false),
                        }
                    } else {
                        "<rss><channel/></rss>".into()
                    };
                    write!(
                        request.stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    return;
                }
                let body = request.json();
                let query = body["query"].as_str().unwrap_or("");
                if query.contains("Viewer") {
                    request
                        .reply_json(
                            200,
                            serde_json::json!({
                                "data": {
                                    "Viewer": {
                                        "id": 7,
                                        "name": "Alice",
                                        "mediaListOptions": {"scoreFormat": "POINT_100"}
                                    }
                                }
                            }),
                        )
                        .unwrap();
                } else if query.contains("mediaListEntry") {
                    lookups += 1;
                    let remote_progress = if lookups == 1 { 6 } else { 8 };
                    request
                        .reply_json(
                            200,
                            serde_json::json!({
                                "data": {
                                    "Media": {
                                        "id": 1,
                                        "episodes": 12,
                                        "mediaListEntry": {
                                            "id": 11,
                                            "mediaId": 1,
                                            "status": "CURRENT",
                                            "progress": remote_progress,
                                            "score": 0,
                                            "repeat": 0,
                                            "updatedAt": 200 + lookups as i64
                                        }
                                    }
                                }
                            }),
                        )
                        .unwrap();
                } else {
                    panic!("unexpected GraphQL query: {query}");
                }
            },
        );
        assert_eq!(lookups, 2);
        assert_eq!(bare_requests, 3);
        return;
    };

    let mut show_a = seeded_entry(1, "Conflict Show", 4, "CURRENT");
    show_a.id = Some(11);
    let (core, runtime, _dir, db) = open_seeded_torrent_core(std::slice::from_ref(&show_a));
    db.replace_account(
        "test-session",
        &User {
            id: 7,
            name: "Alice".into(),
            score_format: Some("POINT_100".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            if Instant::now() >= deadline {
                view.read_with(cx, |w, _| {
                    panic!(
                        "progress conflict torrents test timed out: entries_progress={:?} entries_loading={} active_writes={} next_ep={:?}",
                        w.torrents.entries.first().map(|e| e.progress),
                        w.torrents.entries_loading,
                        w.active_writes,
                        w.torrents
                            .choices
                            .get(&1)
                            .and_then(|c| c.choices.as_ref().map(|f| f.next_episode)),
                    );
                });
            }
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            name: "Alice".into(),
            score_format: Some("POINT_100".into()),
            ..Default::default()
        });
        w.list.replace(vec![show_a.clone()], 0);
        w.list.synced_at = Some(super::super::now_seconds());
        w.last_sync_attempt = Some(Instant::now());
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.step_progress(1, 1, window, cx);
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });
    view.update_in(cx, |w, window, cx| w.toggle_show_choices(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents
                .choices
                .get(&1)
                .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(w.torrents.entries[0].progress, 4);
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Conflict Show - 05 [1080p]"
        );
    });

    // A remote conflict on save_progress breaks without emitting EpisodeUpdated.
    view.update_in(cx, |w, window, cx| w.save_progress(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.active_writes == 0
                && !w.torrents.entries_loading
                && w.torrents.entries.first().map(|entry| entry.progress) == Some(6)
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(7))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Conflict Show - 07 [1080p]"
        );
    });

    // An off-route remote conflict bumps list.revision so returning to Torrents reloads.
    let (rev_before_off_route, choices_before_off_route) = view.update_in(cx, |w, window, cx| {
        let review = w.progress.review(w.generation, 1).unwrap();
        w.resolve_progress_review(&review, false, window, cx);
        w.switch_route(Route::MyList, window, cx);
        let rev = w.list.revision();
        let req = w.torrents.choices[&1].request;
        w.step_progress(1, 1, window, cx);
        w.save_progress(1, window, cx);
        (rev, req)
    });
    wait(cx, &|cx| view.read_with(cx, |w, _| w.active_writes == 0));
    view.read_with(cx, |w, _| {
        assert_ne!(w.list.revision(), rev_before_off_route);
        assert!(!w.torrents.entries_loading);
        assert_eq!(w.torrents.entries[0].progress, 6);
        assert_eq!(w.torrents.choices[&1].request, choices_before_off_route);
        assert!(!w.torrents.choices[&1].loading);
    });
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::Torrents, window, cx)
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && w.torrents.entries.first().map(|entry| entry.progress) == Some(8)
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(9))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Conflict Show - 09 [1080p]"
        );
    });
}

#[gpui::test]
fn torrents_entries_completion_skips_off_route_and_superseded_choice_fetches(
    tc: &mut TestAppContext,
) {
    const QUIET_GATE_ENV: &str = "KURISU_QUIET_TORRENTS_GATE";
    let Some(_gate) = child_gate(QUIET_GATE_ENV) else {
        let mut bare_requests = 0usize;
        let thread = std::thread::current();
        serve(
            thread.name().unwrap(),
            QUIET_GATE_ENV,
            "KURISU_FIXTURE_RSS",
            |mut request, _| {
                let url = reqwest::Url::parse(&format!(
                    "http://{}{}",
                    request.stream.local_addr().unwrap(),
                    request.target
                ))
                .unwrap();
                let pairs: HashMap<_, _> = url.query_pairs().collect();
                let query = pairs.get("q").map_or("", |q| q.as_ref());
                let body = if query == "Quiet Show" {
                    bare_requests += 1;
                    match bare_requests {
                        1 => release("[Sub] Quiet Show - 05 [1080p]", false),
                        2 => release("[Sub] Quiet Show - 07 [1080p]", false),
                        3 => release("[Sub] Quiet Show - 09 [1080p]", false),
                        _ => release("[Sub] Quiet Show - 10 [1080p]", false),
                    }
                } else {
                    "<rss><channel/></rss>".into()
                };
                write!(
                    request.stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            },
        );
        assert_eq!(bare_requests, 4);
        return;
    };

    let show_a = seeded_entry(1, "Quiet Show", 4, "CURRENT");
    let (core, runtime, _dir, db) = open_seeded_torrent_core(std::slice::from_ref(&show_a));
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            assert!(Instant::now() < deadline, "quiet torrents test timed out");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            ..Default::default()
        });
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });
    view.update_in(cx, |w, window, cx| w.toggle_show_choices(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents
                .choices
                .get(&1)
                .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });
    let initial_choice_request = view.read_with(cx, |w, _| w.torrents.choices[&1].request);

    // Off-route completion with entries_reload_pending stays deferred without fetching choices.
    let mut progress_5 = show_a.clone();
    progress_5.progress = 5;
    db.upsert_entry(&progress_5).unwrap();
    let off_route_job = view.update_in(cx, |w, window, cx| {
        w.load_torrent_entries(window, cx);
        w.read_aborts["torrents-entries"][0].clone()
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !off_route_job.is_finished() {
        assert!(Instant::now() < deadline, "off_route_job timed out");
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }
    let mut progress_6 = show_a.clone();
    progress_6.progress = 6;
    db.upsert_entry(&progress_6).unwrap();
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::MyList, window, cx);
        w.cancel_reads("list");
        w.queue_list_refresh(Some(vec![1]), window, cx);
        assert!(w.torrents.entries_reload_pending);
    });
    for _ in 0..16 {
        cx.run_until_parked();
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
    }
    view.read_with(cx, |w, _| {
        assert!(!w.torrents.entries_loading);
        assert!(w.torrents.entries_reload_pending);
        assert_eq!(w.torrents.entries[0].progress, 5);
        assert_eq!(w.torrents.choices[&1].request, initial_choice_request);
        assert!(!w.torrents.choices[&1].loading);
    });

    // Returning to Torrents reloads once and updates expanded choices to episode 7.
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::Torrents, window, cx)
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && !w.torrents.entries_reload_pending
                && w.torrents.entries[0].progress == 6
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(7))
                })
        })
    });

    // On-route superseded completion skips stale choice fetches until the queued reload lands.
    let choice_request_before_superseded = view.read_with(cx, |w, _| {
        assert_eq!(w.torrents.choices[&1].request, initial_choice_request + 1);
        w.torrents.choices[&1].request
    });
    let mut progress_7 = show_a.clone();
    progress_7.progress = 7;
    db.upsert_entry(&progress_7).unwrap();
    let superseded_job = view.update_in(cx, |w, window, cx| {
        w.load_torrent_entries(window, cx);
        w.read_aborts["torrents-entries"][0].clone()
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !superseded_job.is_finished() {
        assert!(Instant::now() < deadline, "superseded_job timed out");
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }
    let mut progress_8 = show_a.clone();
    progress_8.progress = 8;
    db.upsert_entry(&progress_8).unwrap();
    view.update_in(cx, |w, window, cx| {
        w.load_torrent_entries(window, cx);
        assert!(w.torrents.entries_reload_pending);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && !w.torrents.entries_reload_pending
                && w.torrents.entries[0].progress == 8
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(9))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(
            w.torrents.choices[&1].request,
            choice_request_before_superseded + 1
        );
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Quiet Show - 09 [1080p]"
        );
    });

    // Off-route completion without a pending reload still skips choice fetches until return.
    let choice_request_before_quiet_off_route =
        view.read_with(cx, |w, _| w.torrents.choices[&1].request);
    let mut progress_9 = show_a;
    progress_9.progress = 9;
    db.upsert_entry(&progress_9).unwrap();
    let quiet_off_route_job = view.update_in(cx, |w, window, cx| {
        w.load_torrent_entries(window, cx);
        w.read_aborts["torrents-entries"][0].clone()
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !quiet_off_route_job.is_finished() {
        assert!(Instant::now() < deadline, "quiet_off_route_job timed out");
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
    }
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::MyList, window, cx);
        w.cancel_reads("list");
        assert!(!w.torrents.entries_reload_pending);
    });
    for _ in 0..16 {
        cx.run_until_parked();
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
    }
    let entries_request_before_return = view.read_with(cx, |w, _| {
        assert!(!w.torrents.entries_loading);
        assert!(!w.torrents.entries_reload_pending);
        assert_eq!(w.torrents.entries[0].progress, 9);
        assert_eq!(
            w.torrents.choices[&1].request,
            choice_request_before_quiet_off_route
        );
        assert!(!w.torrents.choices[&1].loading);
        w.torrents.entries_request
    });
    view.update_in(cx, |w, window, cx| {
        w.switch_route(Route::Torrents, window, cx)
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(10))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(w.torrents.entries_request, entries_request_before_return);
        assert_eq!(
            w.torrents.choices[&1].request,
            choice_request_before_quiet_off_route + 1
        );
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Quiet Show - 10 [1080p]"
        );
    });
}

#[gpui::test]
fn deferred_torrents_resume_with_replay_list_reloads_entries_before_choices(
    tc: &mut TestAppContext,
) {
    const RESUME_GATE_ENV: &str = "KURISU_RESUME_TORRENTS_GATE";
    let Some(_gate) = child_gate(RESUME_GATE_ENV) else {
        let mut bare_requests = 0usize;
        let thread = std::thread::current();
        serve(
            thread.name().unwrap(),
            RESUME_GATE_ENV,
            "KURISU_FIXTURE_RSS",
            |mut request, _| {
                let url = reqwest::Url::parse(&format!(
                    "http://{}{}",
                    request.stream.local_addr().unwrap(),
                    request.target
                ))
                .unwrap();
                let pairs: HashMap<_, _> = url.query_pairs().collect();
                let query = pairs.get("q").map_or("", |q| q.as_ref());
                let body = if query == "Resume Show" {
                    bare_requests += 1;
                    if bare_requests == 1 {
                        release("[Sub] Resume Show - 05 [1080p]", false)
                    } else {
                        release("[Sub] Resume Show - 07 [1080p]", false)
                    }
                } else {
                    "<rss><channel/></rss>".into()
                };
                write!(
                    request.stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            },
        );
        assert_eq!(bare_requests, 2);
        return;
    };

    let show_a = seeded_entry(1, "Resume Show", 4, "CURRENT");
    let (core, runtime, _dir, db) = open_seeded_torrent_core(std::slice::from_ref(&show_a));
    let (view, cx) = tc
        .add_window_view(|window, cx| Workspace::new_with_session_restore(core, window, cx, false));
    let wait = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if done(cx) {
                break;
            }
            assert!(Instant::now() < deadline, "resume torrents test timed out");
            runtime.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    };
    view.update_in(cx, |w, window, cx| {
        w.profile = Some(User {
            id: 7,
            ..Default::default()
        });
        w.torrents.loaded = true;
        w.torrents.feeds_loaded = true;
        w.torrents.prefs_loaded = true;
        w.switch_route(Route::Torrents, window, cx);
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents.entries_loaded && !w.torrents.entries_loading
        })
    });
    view.update_in(cx, |w, window, cx| w.toggle_show_choices(1, window, cx));
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            w.torrents
                .choices
                .get(&1)
                .is_some_and(|choice| !choice.loading && choice.fetched_at.is_some())
        })
    });

    // Resuming a deferred Torrents route with replay_list must reload entries before choices.
    let mut progress_6 = show_a;
    progress_6.progress = 6;
    db.upsert_entry(&progress_6).unwrap();
    let choice_request_before_resume = view.update_in(cx, |w, window, cx| {
        w.request_close(super::super::CloseIntent::Window, window, cx);
        assert!(w.close_ready);
        w.torrents.choices.clear();
        w.list_refresh_deferred = true;
        w.switch_route(Route::MyList, window, cx);
        w.switch_route(Route::Torrents, window, cx);
        assert!(w.route_entry_deferred);
        assert!(w.torrents.entries_loaded);
        assert!(!w.torrents.entries_loading);
        assert!(!w.torrents.entries_reload_pending);
        assert_eq!(w.torrents.list_revision, w.list.revision());
        let before = w.torrents.choice_request;
        w.resume_after_close_visibility(true, window, cx);
        w.cancel_reads("list");
        before
    });
    wait(cx, &|cx| {
        view.read_with(cx, |w, _| {
            !w.torrents.entries_loading
                && !w.torrents.entries_reload_pending
                && w.torrents.entries.first().map(|entry| entry.progress) == Some(6)
                && w.torrents.choices.get(&1).is_some_and(|choice| {
                    !choice.loading
                        && choice
                            .choices
                            .as_ref()
                            .is_some_and(|found| found.next_episode == Some(7))
                })
        })
    });
    view.read_with(cx, |w, _| {
        assert_eq!(w.torrents.choice_request, choice_request_before_resume + 1);
        assert_eq!(
            w.torrents.choices[&1].request,
            choice_request_before_resume + 1
        );
        assert_eq!(
            w.torrents.choices[&1].choices.as_ref().unwrap().episodes[0].title,
            "[Sub] Resume Show - 07 [1080p]"
        );
    });
}
