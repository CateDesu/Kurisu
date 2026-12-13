use super::*;

fn mutation(entry: serde_json::Value) -> (u16, serde_json::Value) {
    (200, json!({"data":{"SaveMediaListEntry":entry}}))
}

fn lookup(total: Option<i64>, entry: serde_json::Value) -> (u16, serde_json::Value) {
    (
        200,
        json!({"data":{"Media":{"id":1,"episodes":total,"mediaListEntry":entry}}}),
    )
}

fn entry(status: &str, progress: i64) -> serde_json::Value {
    let mut entry = remote(progress);
    entry["status"] = json!(status);
    entry
}

#[tokio::test]
async fn a_finale_merged_into_a_pending_score_restores_the_newer_rewatch() {
    for (prior_status, prior_progress) in [("REPEATING", 11), ("COMPLETED", 12)] {
        for cold in [false, true] {
            assert_finale_after_score_uses_the_latest_rewatch(cold, prior_status, prior_progress)
                .await;
        }
    }
}

async fn assert_finale_after_score_uses_the_latest_rewatch(
    cold: bool,
    prior_status: &str,
    prior_progress: i64,
) {
    let mut snapshot = entry("REPEATING", 11);
    snapshot["repeat"] = json!(4);
    snapshot["updatedAt"] = json!(101);
    let mut replies = vec![(503, json!({"errors":[{"message":"Offline"}]}))];
    if cold {
        replies.push(lookup(Some(12), snapshot.clone()));
    } else {
        replies.extend([
            (
                500,
                json!({"errors":[{"status":500,"message":"Entry temporarily unavailable"}]}),
            ),
            (
                200,
                json!({"data":{"MediaListCollection":{"user":{"id":7},
                    "hasNextChunk":false,"lists":[{"entries":[snapshot]}]}}}),
            ),
            (200, viewer("POINT_100")),
        ]);
    }
    replies.push(lookup(Some(13), snapshot));
    let (api, mut requests) = anilist::mock_api(replies).await;
    let state = Arc::new(state(api, Db::open(Path::new(":memory:")).unwrap()));
    seed(&state);
    let mut base = state.db.get_entry(1).unwrap().unwrap();
    base.status = prior_status.into();
    base.progress = prior_progress;
    base.repeat = 2;
    base.updated_at = Some(100);
    state.db.upsert_entry(&base).unwrap();
    crate::commands::save_entry_inner(&state, 1, None, None, Some(0.0), None)
        .await
        .unwrap();
    let saved = if cold {
        state.db.clear_entries().unwrap();
        crate::commands::save_entry_inner(&state, 1, None, Some(12), None, None).await
    } else {
        let entries = crate::commands::sync_my_list(&state).await.unwrap();
        assert_eq!((entries[0].repeat, entries[0].updated_at), (4, Some(101)));
        crate::commands::set_progress_inner(&state, 1, 12, Some(11)).await
    }
    .unwrap();
    assert_eq!((saved.status.as_str(), saved.repeat), ("COMPLETED", 5));
    state.db.cache_episode_total(1, Some(13)).unwrap();
    let saved = crate::commands::get_entry(1, &state)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (saved.status.as_str(), saved.progress, saved.repeat),
        ("REPEATING", 12, 4),
        "cold={cold}, prior_status={prior_status}"
    );

    let pending = sync_pending_changes(&state).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].conflict);
    assert_eq!(pending[0].progress, Some(12));
    let queries = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(queries.len(), if cold { 3 } else { 5 });
    assert!(queries[0]["query"]
        .as_str()
        .unwrap()
        .starts_with("mutation"));
    assert!(queries[1..]
        .iter()
        .all(|request| request["query"].as_str().unwrap().starts_with("query")));
}

#[tokio::test]
async fn an_adjusted_finale_requires_review_for_episode_based_progress() {
    for (replay, playback) in [(false, false), (true, false), (false, true), (true, true)] {
        let before = entry("CURRENT", 11);
        let adjusted = entry("COMPLETED", 13);
        let mut replies = Vec::new();
        if replay {
            replies.push((503, json!({"errors":[{"message":"Offline"}]})));
        }
        if replay || playback {
            replies.push(lookup(Some(12), before));
        }
        replies.extend([mutation(adjusted.clone()), lookup(Some(13), adjusted)]);
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        let mut base = state.db.get_entry(1).unwrap().unwrap();
        base.progress = 11;
        state.db.upsert_entry(&base).unwrap();

        let saved = if playback {
            crate::commands::watcher_set_progress(&state, 1, 12, Some("test-session"))
                .await
                .unwrap()
                .unwrap()
        } else {
            crate::commands::save_entry_inner(&state, 1, None, Some(12), None, None)
                .await
                .unwrap()
        };
        assert_eq!(saved.progress, 12, "replay={replay}, playback={playback}");
        if replay {
            flush_background(&state).await.unwrap();
        }
        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
        assert!(pending.conflict);
        assert_eq!(pending.patch.progress, Some(12));
        assert_eq!(state.db.episode_total(1).unwrap(), Some(13));
        assert_eq!(current_entry(&state, 1).unwrap().unwrap().progress, 12);
        let requests = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(requests[requests.len() - 2]["variables"]["progress"], 12);
        assert_eq!(requests.last().unwrap()["variables"]["mediaId"], 1);
    }
}

#[tokio::test]
async fn a_partial_completion_readback_error_allows_the_next_queued_edit() {
    for (errors, returned_entry) in [
        (
            json!([{"message":"Episode total unavailable","path":["Media","episodes"]}]),
            entry("COMPLETED", 13),
        ),
        (
            json!([
                {"message":"Episode total unavailable","path":["Media","episodes"]},
                {"message":"Entry unavailable","path":["Media","mediaListEntry"]}
            ]),
            serde_json::Value::Null,
        ),
    ] {
        let mut replies = vec![
            lookup(Some(12), remote(3)),
            mutation(entry("COMPLETED", 13)),
            (
                200,
                json!({
                    "data":{"Media":{"id":1,"episodes":null,"mediaListEntry":returned_entry}},
                    "errors":errors
                }),
            ),
        ];
        replies.extend(batch_replies(2).into_iter().skip(2));
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed_pending_batch(&state, 2);
        stage(
            &state,
            1,
            Patch {
                progress: Some(12),
                status: Some("COMPLETED".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(flush_background(&state)
            .await
            .unwrap_err()
            .contains("did not confirm"));
        assert_eq!(retry_after(&state.db, 7).unwrap(), Some(1));
        assert_eq!(state.db.episode_total(1).unwrap(), Some(12));
        let pending = state.db.pending(7).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].patch.progress, Some(12));
        assert!(!pending[0].conflict);
        assert_eq!(state.db.get_entry(2).unwrap().unwrap().progress, 4);
        for (field, id) in [
            ("mediaId", 1),
            ("id", 22),
            ("mediaId", 1),
            ("mediaId", 2),
            ("id", 23),
        ] {
            assert_eq!(requests.try_recv().unwrap()["variables"][field], id);
        }
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn merged_playback_and_offline_confirmation_only_replay_the_watched_episode() {
    for (confirm, episode) in [(false, 12), (true, 12), (true, 13)] {
        let mut base = entry("REPEATING", 10);
        base["repeat"] = json!(2);
        let mut saved = base.clone();
        saved["progress"] = json!(12);
        let (api, mut requests) = anilist::mock_api(vec![
            (503, json!({"errors":[{"message":"Offline"}]})),
            lookup(Some(13), base.clone()),
            mutation(saved),
        ])
        .await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        state
            .db
            .upsert_entry(&remote_entry(1, serde_json::from_value(base).unwrap()))
            .unwrap();

        if confirm {
            state.emit(crate::EventKind::TrackingPrompt(crate::TrackingPrompt {
                media_id: 1,
                episode,
                progress: 10,
                title: "Test show".into(),
                raw_title: format!("Test show {episode}"),
            }));
            let event = state.retained_tracking_prompt().unwrap();
            crate::commands::confirm_tracking_prompt(event, 12, &state)
                .await
                .unwrap();
            assert!(state.retained_tracking_prompt().is_none());
        } else {
            crate::commands::set_progress_inner(&state, 1, 11, Some(10))
                .await
                .unwrap();
            crate::commands::watcher_set_progress(&state, 1, 12, Some("test-session"))
                .await
                .unwrap()
                .unwrap();
        }
        let local = state.db.get_entry(1).unwrap().unwrap();
        let before_sync = if episode == 12 {
            ("COMPLETED", 12, 3)
        } else {
            ("REPEATING", 12, 2)
        };
        assert_eq!(
            (local.status.as_str(), local.progress, local.repeat),
            before_sync
        );

        assert!(sync_pending_changes(&state).await.unwrap().is_empty());
        let first = requests.try_recv().unwrap();
        if confirm {
            assert_eq!(first["variables"]["mediaId"], 1);
            assert!(first["query"].as_str().unwrap().contains("mediaListEntry"));
        } else {
            assert_eq!(first["variables"]["progress"], 11);
        }
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert_eq!(
            requests.try_recv().unwrap()["variables"],
            json!({"id":22,"progress":12,"scoreFormat":"POINT_100"})
        );
        let local = state.db.get_entry(1).unwrap().unwrap();
        assert_eq!(
            (local.status.as_str(), local.progress, local.repeat),
            ("REPEATING", 12, 2)
        );
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn editing_flagged_legacy_completion_after_total_returns_drops_unverified_values() {
    for (edit, expected) in [
        ((Some("PAUSED"), None, None), ("PAUSED", None, None)),
        ((None, Some(5), None), ("CURRENT", Some(5), None)),
        ((None, None, Some(4)), ("COMPLETED", Some(24), Some(4))),
        (
            (Some("COMPLETED"), None, None),
            ("COMPLETED", Some(24), None),
        ),
    ] {
        assert_flagged_legacy_completion_replay(Some(24), edit, expected).await;
    }
}

async fn assert_flagged_legacy_completion_replay(
    total: Option<i64>,
    edit: (Option<&str>, Option<i64>, Option<i64>),
    expected: (&str, Option<i64>, Option<i64>),
) {
    let case = format!("episode total {total:?}, edit {edit:?}");
    let (status, progress, repeat) = edit;
    let (expected_status, expected_progress, expected_repeat) = expected;
    let projected_progress = expected_progress.unwrap_or(3);
    let projected_repeat = expected_repeat.unwrap_or(2);
    let assert_lookup = |request: serde_json::Value| {
        let query = request["query"].as_str().unwrap();
        assert!(query.trim_start().starts_with("query"), "{case}: {query}");
        assert!(query.contains("episodes"), "{case}: {query}");
        assert_eq!(request["variables"]["mediaId"], 1, "{case}");
    };
    let mut before = entry("REPEATING", 3);
    before["repeat"] = json!(2);
    let mut after = entry(expected_status, projected_progress);
    after["repeat"] = json!(projected_repeat);
    let (api, mut requests) = anilist::mock_api(vec![
        lookup(None, before.clone()),
        lookup(total, before),
        mutation(after),
    ])
    .await;
    let state = state(api, Db::open(Path::new(":memory:")).unwrap());
    seed(&state);
    state
        .db
        .upsert_entry(&ListEntry {
            status: "REPEATING".into(),
            repeat: 2,
            ..state.db.get_entry(1).unwrap().unwrap()
        })
        .unwrap();
    stage(
        &state,
        1,
        Patch {
            status: Some("COMPLETED".into()),
            progress: Some(12),
            repeat: Some(3),
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();

    flush_unlocked(&state).await.unwrap();
    assert_lookup(requests.try_recv().unwrap());
    assert!(requests.try_recv().is_err(), "{case}");
    assert_eq!(
        summaries(&state).unwrap()[0].error.as_deref(),
        Some(LEGACY_COMPLETION_UNKNOWN),
        "{case}"
    );

    if let Some(total) = total {
        state.db.cache_episode_total(1, Some(total)).unwrap();
    }
    let edited = crate::commands::save_entry_inner(
        &state,
        1,
        status.map(str::to_owned),
        progress,
        None,
        repeat,
    )
    .await
    .unwrap();
    let displayed = summaries(&state).unwrap().remove(0);
    assert!(!displayed.conflict, "{case}");
    assert_eq!(displayed.error, None, "{case}");
    assert_eq!(
        (edited.status.as_str(), edited.progress, edited.repeat),
        (expected_status, projected_progress, projected_repeat),
        "{case}"
    );
    assert_eq!(
        (displayed.progress, displayed.repeat),
        (expected_progress, expected_repeat),
        "{case}"
    );

    flush_unlocked(&state).await.unwrap();
    assert_lookup(requests.try_recv().unwrap());
    let write = requests.try_recv().unwrap();
    let mut variables = json!({"id":22,"status":expected_status,"scoreFormat":"POINT_100"});
    if let Some(progress) = expected_progress {
        variables["progress"] = json!(progress);
    }
    if let Some(repeat) = expected_repeat {
        variables["repeat"] = json!(repeat);
    }
    assert_eq!(write["variables"], variables, "{case}");
    assert!(requests.try_recv().is_err(), "{case}");
    assert!(state.db.pending(7).unwrap().is_empty(), "{case}");
}

#[tokio::test]
async fn historical_completion_baseline_uses_progress_from_the_same_entry_version() {
    for (updated_at, expected) in [(100, 3), (101, 12)] {
        let (api, _) = anilist::mock_api(vec![]).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        let mut base = state.db.get_entry(1).unwrap().unwrap();
        base.updated_at = Some(100);
        let old = json!({"media_id":1,"base":base,"patch":{"status":"COMPLETED",
            "progress":12,"completion_baseline":{"id":22,"updated_at":updated_at,
            "status":"CURRENT","repeat":0}},"error":null,"conflict":false});
        state
            .db
            .0
            .lock()
            .execute(
                "INSERT INTO pending_change (account_id, media_id, payload) VALUES (7, 1, ?)",
                [old.to_string()],
            )
            .unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                status: "COMPLETED".into(),
                progress: 12,
                updated_at: Some(updated_at),
                ..base
            })
            .unwrap();
        state.db.cache_episode_total(1, None).unwrap();
        let displayed = current_entry(&state, 1).unwrap().unwrap();
        assert_eq!(displayed.progress, expected, "snapshot at {updated_at}");
        let edited =
            crate::commands::save_entry_inner(&state, 1, Some("PAUSED".into()), None, None, None)
                .await
                .unwrap();
        assert_eq!(edited.progress, expected, "snapshot at {updated_at}");
        assert_eq!(summaries(&state).unwrap()[0].progress, None);
    }
}

#[tokio::test]
async fn a_corrected_statusless_clamp_reopens_only_the_matching_completion() {
    for change in [
        "none",
        "null total",
        "rewatch",
        "new total",
        "id",
        "status",
        "progress",
        "repeat",
        "score",
        "untouched score",
        "deleted",
        "paused reply",
    ] {
        let mut reply = entry(
            if change == "paused reply" {
                "PAUSED"
            } else {
                "COMPLETED"
            },
            12,
        );
        if matches!(change, "score" | "untouched score") {
            reply["score"] = json!(70);
        }
        let mut fresh = reply.clone();
        match change {
            "id" => fresh["id"] = json!(23),
            "status" => fresh["status"] = json!("PAUSED"),
            "progress" => fresh["progress"] = json!(8),
            "repeat" => fresh["repeat"] = json!(1),
            "score" | "untouched score" => fresh["score"] = json!(20),
            "deleted" => fresh = serde_json::Value::Null,
            _ => {}
        }
        let total = match change {
            "null total" => None,
            "new total" => Some(24),
            _ => Some(12),
        };
        let can_reopen = matches!(
            change,
            "none" | "null total" | "rewatch" | "untouched score"
        );
        let original = if change == "rewatch" {
            "REPEATING"
        } else {
            "CURRENT"
        };
        let mut replies = vec![mutation(reply), lookup(total, fresh)];
        if can_reopen {
            let mut saved = entry(original, 10);
            if change == "untouched score" {
                saved["score"] = json!(20);
            }
            replies.push(mutation(saved));
        }
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        state
            .db
            .0
            .lock()
            .execute("UPDATE media SET episodes = NULL WHERE id=1", [])
            .unwrap();
        let mut base = state.db.get_entry(1).unwrap().unwrap();
        base.progress = 11;
        base.status = original.into();
        if matches!(change, "score" | "untouched score") {
            base.score = Some(70.0);
        }
        state.db.upsert_entry(&base).unwrap();

        let edit = |progress, score| {
            crate::commands::save_entry_inner(&state, 1, None, Some(progress), score, None)
        };
        assert_eq!(edit(13, None).await.unwrap().progress, 13);
        assert!(state.db.pending(7).unwrap()[0].conflict);
        assert_eq!(
            requests.try_recv().unwrap()["variables"],
            json!({"id":22,"progress":13,"scoreFormat":"POINT_100"})
        );
        assert_eq!(
            edit(10, (change == "score").then_some(0.0))
                .await
                .unwrap()
                .progress,
            10
        );
        let pending = sync_pending_changes(&state).await.unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        if can_reopen {
            assert!(pending.is_empty(), "{change}");
            if change == "untouched score" {
                assert_eq!(state.db.get_entry(1).unwrap().unwrap().score, Some(20.0));
            }
            assert_eq!(
                requests.try_recv().unwrap()["variables"],
                json!({"id":22,"status":original,"progress":10,"scoreFormat":"POINT_100"})
            );
        } else {
            assert!(pending[0].conflict, "{change}");
            let error = pending[0].error.as_deref().unwrap();
            if change == "id" {
                assert_eq!(error, ENTRY_REPLACED);
                assert_eq!(state.db.get_entry(1).unwrap().unwrap().id, Some(23));
                assert_eq!(edit(9, None).await.unwrap_err(), ENTRY_REPLACED);
            } else {
                assert!(error.contains("AniList changed while"), "{change}");
                assert_eq!(edit(9, None).await.unwrap().progress, 9);
            }
        }
        sync_pending_changes(&state).await.unwrap();
        assert!(requests.try_recv().is_err(), "{change}");
    }
}

#[tokio::test]
async fn reselecting_current_after_an_overshoot_rechecks_the_saved_progress() {
    let completed = entry("COMPLETED", 12);
    let (api, mut requests) = anilist::mock_api(vec![
        mutation(completed.clone()),
        lookup(Some(12), completed.clone()),
        lookup(Some(24), completed),
        mutation(remote(13)),
    ])
    .await;
    let state = state(api, Db::open(Path::new(":memory:")).unwrap());
    seed(&state);
    let edit = |progress| {
        crate::commands::save_entry_inner(&state, 1, Some("CURRENT".into()), progress, None, None)
    };
    edit(Some(12)).await.unwrap();
    assert_eq!(requests.try_recv().unwrap()["variables"]["progress"], 12);
    edit(Some(13)).await.unwrap();
    let pending = sync_pending_changes(&state).await.unwrap();
    assert_eq!(pending[0].error.as_deref(), Some(PROGRESS_EXCEEDS_TOTAL));
    assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
    sync_pending_changes(&state).await.unwrap();
    assert!(requests.try_recv().is_err());

    edit(None).await.unwrap();
    assert!(sync_pending_changes(&state).await.unwrap().is_empty());
    assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
    assert_eq!(
        requests.try_recv().unwrap()["variables"],
        json!({"id":22,"status":"CURRENT","progress":13,"scoreFormat":"POINT_100"})
    );
    sync_pending_changes(&state).await.unwrap();
    assert!(requests.try_recv().is_err());
}

async fn wait_for_read_completion(state: &AppState, waiting: usize, context: &str) {
    assert!(waiting >= 2, "{context} expected active intent receiver");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while state.auth_intent.receiver_count() >= waiting {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{context} timed out"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_incompatible_score_write_stays_conflicted_after_postflight_failure() {
    let expected_refusal =
        "AniList did not confirm the requested score or rewatch count. Review this saved change.";
    let session_expired = "Your AniList session expired or was revoked. Please sign in again.";
    let auth_replaced = "A newer sign-in or sign-out replaced this attempt.";
    for mode in [
        "viewer_replaced",
        "total_replaced",
        "viewer_401",
        "viewer_503",
        "viewer_400",
        "viewer_other_account",
    ] {
        let mut completed = entry("COMPLETED", 13);
        completed["score"] = json!(70);
        let mut replies = vec![
            (200, viewer("POINT_100")),
            lookup(Some(12), remote(3)),
            (200, viewer("POINT_100")),
        ];
        match mode {
            "total_replaced" => {
                replies.push(mutation(completed.clone()));
                replies.push(lookup(Some(13), completed));
            }
            "viewer_401" => {
                replies.push(mutation(remote(3)));
                replies.push((
                    401,
                    json!({"errors":[{"message":"Invalid token","status":401}]}),
                ));
                replies.push((200, viewer("POINT_100")));
            }
            "viewer_503" => {
                replies.push(mutation(remote(3)));
                replies.push((503, json!({"errors":[{"message":"Unavailable"}]})));
            }
            "viewer_400" => {
                replies.push(mutation(remote(3)));
                replies.push((
                    400,
                    json!({"errors":[{"message":"Invalid Viewer request","status":400}]}),
                ));
            }
            "viewer_other_account" => {
                let mut other = viewer("POINT_100");
                other["data"]["Viewer"]["id"] = json!(8);
                replies.push(mutation(remote(3)));
                replies.push((200, other));
            }
            _ => {
                replies.push(mutation(remote(3)));
                replies.push((200, viewer("POINT_5")));
            }
        }
        let gated = matches!(mode, "viewer_replaced" | "total_replaced");
        let gate = Arc::new(tokio::sync::Semaphore::new(if gated { 4 } else { 10 }));
        let (api, mut requests) = anilist::mock_api_gated(replies, Some(gate.clone())).await;
        let state = Arc::new(state(api, Db::open(Path::new(":memory:")).unwrap()));
        seed(&state);
        stage(
            &state,
            1,
            Patch {
                status: (mode == "total_replaced").then(|| "COMPLETED".into()),
                score: Some(80.0),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let mut events = state.events.subscribe();

        if gated {
            let observe = async {
                for _ in 0..5 {
                    requests.recv().await.unwrap();
                }
                if mode == "total_replaced" {
                    let guard = state.entry_lock.lock().await;
                    let waiting = state.auth_intent.receiver_count();
                    gate.add_permits(1);
                    wait_for_read_completion(&state, waiting, "total_replaced lookup").await;
                    state.cancel_login();
                    drop(guard);
                } else {
                    state.cancel_login();
                    gate.add_permits(1);
                }
            };
            let (result, ()) = tokio::join!(flush_background(&state), observe);
            assert_eq!(result.unwrap_err(), auth_replaced, "{mode}");
            assert!(events.try_recv().is_err(), "{mode}");
        } else if mode == "viewer_401" {
            let auth_expired = async {
                loop {
                    if let crate::EventKind::AuthExpired = events.recv().await.unwrap().kind {
                        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
                        assert!(pending.conflict);
                        assert_eq!(pending.error.as_deref(), Some(expected_refusal));
                        assert_eq!(pending.retry_error.as_deref(), Some(session_expired));
                        break;
                    }
                }
            };
            let (result, ()) = tokio::join!(flush_background(&state), auth_expired);
            assert_eq!(result.unwrap_err(), session_expired);
            assert!(!state.anilist.lock().has_token());
            crate::commands::login_with_token("renewed-session".into(), &state, None)
                .await
                .unwrap();
        } else if mode == "viewer_other_account" {
            assert_eq!(
                flush_background(&state).await.unwrap_err(),
                "Account changed"
            );
            let notified = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                matches!(
                    event.kind,
                    crate::EventKind::PendingChanged(Some(ref ids)) if ids == &[1]
                )
            });
            assert!(notified, "{mode}");
        } else {
            assert!(flush_background(&state).await.is_err(), "{mode}");
        }

        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
        assert!(pending.conflict, "{mode}");
        assert_eq!(pending.error.as_deref(), Some(expected_refusal), "{mode}");
        assert_eq!(
            pending.retry_error.is_some(),
            matches!(mode, "viewer_401" | "viewer_503" | "viewer_400"),
            "{mode}"
        );
        assert_eq!(pending.patch.score, Some(80.0), "{mode}");
        while requests.try_recv().is_ok() {}
        flush_background(&state).await.unwrap();
        assert!(requests.try_recv().is_err(), "{mode}");
    }
}

#[tokio::test]
async fn status_only_manual_edit_after_offline_playback_finale_unwinds_auto_repeat() {
    for mode in [
        "clean_base",
        "list_synced",
        "prior_manual_repeat",
        "explicit_manual_repeat",
        "legacy_playback_flag",
    ] {
        for next_status in ["PAUSED", "DROPPED", "PLANNING", "CURRENT"] {
            let mut remote_base = entry("REPEATING", 11);
            remote_base["repeat"] = json!(4);
            remote_base["updatedAt"] = json!(100);
            let mut remote_synced = entry("REPEATING", 11);
            remote_synced["repeat"] = json!(6);
            remote_synced["updatedAt"] = json!(101);
            let expected_repeat = match mode {
                "list_synced" => 6,
                "explicit_manual_repeat" => 9,
                _ => 4,
            };
            let mut saved = entry(next_status, 12);
            saved["repeat"] = json!(expected_repeat);
            let replies = match mode {
                "prior_manual_repeat" => vec![
                    (503, json!({"errors":[{"message":"Offline"}]})),
                    lookup(Some(12), remote(3)),
                    mutation(saved),
                ],
                "list_synced" => vec![
                    lookup(Some(12), remote_base.clone()),
                    (503, json!({"errors":[{"message":"Offline"}]})),
                    lookup(Some(12), remote_synced.clone()),
                    lookup(Some(12), remote_synced),
                    mutation(saved),
                ],
                _ => vec![
                    lookup(Some(12), remote_base.clone()),
                    (503, json!({"errors":[{"message":"Offline"}]})),
                    lookup(Some(12), remote_base),
                    mutation(saved),
                ],
            };
            let (api, mut requests) = anilist::mock_api(replies).await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed(&state);

            if mode == "prior_manual_repeat" {
                crate::commands::save_entry_inner(
                    &state,
                    1,
                    Some("REPEATING".into()),
                    Some(11),
                    None,
                    Some(4),
                )
                .await
                .unwrap();
            } else {
                let mut base = state.db.get_entry(1).unwrap().unwrap();
                base.status = "REPEATING".into();
                base.progress = 11;
                base.repeat = 4;
                base.updated_at = Some(100);
                state.db.upsert_entry(&base).unwrap();
            }

            let watched =
                crate::commands::watcher_set_progress(&state, 1, 12, Some("test-session"))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(
                (watched.status.as_str(), watched.progress, watched.repeat),
                ("COMPLETED", 12, 5),
                "{mode} -> {next_status}"
            );

            if mode == "list_synced" {
                let mut refreshed = state.db.get_entry(1).unwrap().unwrap();
                refreshed.status = "REPEATING".into();
                refreshed.progress = 11;
                refreshed.repeat = 6;
                refreshed.updated_at = Some(101);
                state.db.replace_list_snapshot(&[refreshed]).unwrap();
                overlay(&state).unwrap();
            } else if mode == "explicit_manual_repeat" {
                crate::commands::save_entry_inner(&state, 1, None, None, None, Some(9))
                    .await
                    .unwrap();
            } else if mode == "legacy_playback_flag" {
                let mut pending = state.db.pending_change(7, 1).unwrap().unwrap();
                pending.patch.playback = None;
                pending.playback = true;
                state.db.put_pending(7, &pending).unwrap();
            }

            let edited = crate::commands::save_entry_inner(
                &state,
                1,
                Some(next_status.into()),
                None,
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                (edited.status.as_str(), edited.progress, edited.repeat),
                (next_status, 12, expected_repeat),
                "{mode} -> {next_status}"
            );
            assert_eq!(
                state.db.get_entry(1).unwrap().unwrap().repeat,
                expected_repeat,
                "{mode} -> {next_status}"
            );
            let expected_patch_repeat = match mode {
                "prior_manual_repeat" => Some(4),
                "explicit_manual_repeat" => Some(9),
                _ => None,
            };
            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
            assert_eq!(
                pending.patch.repeat, expected_patch_repeat,
                "{mode} -> {next_status}"
            );

            if mode == "list_synced" {
                let remaining = sync_pending_changes(&state).await.unwrap();
                assert_eq!(remaining.len(), 1, "{mode} -> {next_status}");
                assert!(remaining[0].conflict, "{mode} -> {next_status}");
                resolve_pending_inner(1, true, &state).await.unwrap();
                assert!(state.db.pending(7).unwrap().is_empty());
            } else {
                assert!(
                    sync_pending_changes(&state).await.unwrap().is_empty(),
                    "{mode} -> {next_status}"
                );
            }
            let recorded = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
            let vars = &recorded.last().unwrap()["variables"];
            assert_eq!(
                vars["status"],
                json!(next_status),
                "{mode} -> {next_status}"
            );
            assert_eq!(vars["progress"], json!(12), "{mode} -> {next_status}");
            assert_eq!(
                vars.get("repeat").cloned(),
                expected_patch_repeat.map(|r| json!(r)),
                "{mode} -> {next_status}: {vars}"
            );
        }
    }
}
