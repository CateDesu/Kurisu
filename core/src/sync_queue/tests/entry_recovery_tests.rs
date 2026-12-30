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

fn entry_fixture(mut api: anilist::AniList) -> (crate::commands::TestDirectory, crate::Core) {
    let dir = crate::commands::TestDirectory::new();
    let core = crate::Core::from_db(
        Db::open(Path::new(":memory:")).unwrap(),
        dir.0.clone(),
        tokio::runtime::Handle::current(),
        Arc::new(crate::core_tests::TestPlatform),
    );
    api.record_viewer(7);
    *core.state().anilist.lock() = api;
    seed(core.state());
    (dir, core)
}

fn playback_fixture(
    mode: &str,
    api: anilist::AniList,
) -> (crate::commands::TestDirectory, crate::Core) {
    let (dir, core) = entry_fixture(api);
    crate::TrackingConfig {
        mode: mode.into(),
        prompt_seconds: 1,
        auto_ask: false,
        ..Default::default()
    }
    .save(&core.state().db)
    .unwrap();
    std::fs::write(dir.0.join("episode04.mkv"), []).unwrap();
    (dir, core)
}

#[tokio::test]
async fn acknowledged_playback_records_history_even_when_queue_cleanup_fails() {
    for mode in ["auto", "prompt", "off"] {
        let (api, mut requests) =
            anilist::mock_api(vec![lookup(Some(12), remote(3)), mutation(remote(4))]).await;
        let (dir, core) = playback_fixture(mode, api);
        let state = core.state();
        fail_pending_acknowledgement(state);
        let mut events = core.subscribe();
        crate::playback::tests::qualified_tick(&core, &dir.0.join("episode04.mkv"), 1, 4).await;
        if mode == "auto" {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !matches!(
                    events.recv().await.unwrap().kind,
                    crate::EventKind::WatchHistoryUpdated(1)
                ) {}
            })
            .await
            .unwrap();
        } else {
            let result = if mode == "prompt" {
                let prompt = state.retained_tracking_prompt().unwrap();
                core.confirm_tracking_prompt(prompt, 4).await
            } else {
                let save =
                    core.set_detected_progress(1, 4, 3, Some(7), crate::EntryIdentity::Remote(22));
                core.detected_watch.lock().take();
                save.await.map(drop)
            };
            assert!(result
                .unwrap_err()
                .contains("fixture acknowledgement failure"));
        }
        assert!(state.retained_tracking_prompt().is_none());
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 4);
        assert!(state.db.pending(7).unwrap()[0].needs_cleanup_only());
        assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
        state
            .db
            .0
            .lock()
            .execute_batch("DROP TRIGGER fail_pending_ack")
            .unwrap();
        flush_background(state).await.unwrap();
        assert!(state.db.pending(7).unwrap().is_empty());
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 22);
        assert!(requests.try_recv().is_err());
        assert_eq!(state.db.watch_history(7, 10, None).unwrap().len(), 1);
    }
}

#[tokio::test]
async fn qualified_playback_follows_only_the_confirmed_creation_key() {
    for (mode, replaced) in [
        ("prompt", false),
        ("off", false),
        ("prompt", true),
        ("off", true),
    ] {
        let (api, mut requests) = anilist::mock_api(vec![
            lookup(Some(12), serde_json::Value::Null),
            mutation(remote(3)),
            lookup(Some(12), remote(3)),
            mutation(remote(4)),
        ])
        .await;
        let (dir, core) = playback_fixture(mode, api);
        let state = core.state();
        state.db.delete_entry(1).unwrap();
        let (_, queued, _) = stage(
            state,
            1,
            Patch {
                status: Some("CURRENT".into()),
                progress: Some(3),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let offered = local_entry(state, &queued).unwrap().identity();
        assert!(matches!(offered, crate::EntryIdentity::Queued(_)));
        crate::playback::tests::qualified_tick(&core, &dir.0.join("episode04.mkv"), 1, 4).await;
        if replaced {
            let mut different = queued;
            different.patch.creation_key = Some("another-creation".into());
            state.db.put_pending(7, &different).unwrap();
            local_entry(state, &different).unwrap();
        }
        flush_unlocked(state).await.unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert_eq!(requests.try_recv().unwrap()["variables"]["progress"], 3);
        let current = state.db.get_entry(1).unwrap().unwrap();
        assert_eq!(current.identity(), crate::EntryIdentity::Remote(22));
        assert_eq!(offered.matches(&current), !replaced);
        if mode == "prompt" {
            let prompt = state.retained_tracking_prompt().unwrap();
            let result = core.confirm_tracking_prompt(prompt, 4).await;
            assert_eq!(result.is_ok(), !replaced, "{result:?}");
        } else {
            if replaced {
                assert!(core
                    .set_detected_progress(1, 4, 3, Some(7), offered)
                    .await
                    .is_err());
                assert!(requests.try_recv().is_err());
            }
            let save = core.set_detected_progress(1, 4, 3, Some(7), current.identity());
            core.detected_watch.lock().take();
            assert!(save.await.unwrap().is_continue());
        }
        if mode != "prompt" || !replaced {
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            let write = requests.try_recv().unwrap();
            assert_eq!(write["variables"]["id"], 22);
            assert_eq!(write["variables"]["progress"], 4);
        }
        assert!(requests.try_recv().is_err());
        assert_eq!(
            state.db.watch_history(7, 10, None).unwrap().len(),
            usize::from(!replaced)
        );
    }
}

#[tokio::test]
async fn conflict_send_requires_review_of_each_remote_entry_and_absence() {
    for (reviewed, latest, refreshed_cache) in [
        (Some(22), Some(44), false),
        (Some(33), Some(44), false),
        (Some(33), Some(44), true),
        (Some(22), None, false),
        (None, Some(44), false),
    ] {
        let snapshot = |id: Option<i64>| {
            let mut entry = remote(6);
            entry["id"] = json!(id);
            lookup(Some(12), id.map_or(serde_json::Value::Null, |_| entry))
        };
        let mut saved = remote(5);
        saved["id"] = json!(latest.unwrap_or(55));
        let mut replies = vec![snapshot(reviewed), snapshot(latest), mutation(saved)];
        if !refreshed_cache {
            replies.insert(1, snapshot(latest));
        }
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        stage(
            &state,
            1,
            Patch {
                progress: Some(5),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let before = sync_pending_changes(&state).await.unwrap().remove(0);
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        assert!(before.conflict);
        assert_eq!(before.target_entry_id, reviewed);
        if refreshed_cache {
            let mut replacement = state.db.get_entry(1).unwrap().unwrap();
            replacement.id = latest;
            replacement.progress = 6;
            state.db.replace_list_snapshot(&[replacement]).unwrap();
            overlay(&state).unwrap();
        }
        assert_eq!(
            resolve_displayed_pending_change(true, &before, &state)
                .await
                .unwrap_err(),
            PENDING_CHANGED
        );
        if !refreshed_cache {
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        }
        assert!(requests.try_recv().is_err());
        let pending = state.db.pending_change(7, 1).unwrap().unwrap();
        assert_eq!(pending.base.unwrap().id, Some(22));
        assert_eq!(pending.patch.review_target.unwrap().entry_id, latest);
        overlay(&state).unwrap();
        let cached = state.db.get_entry(1).unwrap();
        assert_eq!(
            cached.map(|entry| (entry.id, entry.progress)),
            latest.map(|id| (Some(id), 6))
        );
        let after = summaries(&state).unwrap().remove(0);
        assert_eq!(after.target_entry_id, latest);
        assert_ne!(before.revision, after.revision);
        assert_eq!(after.progress, before.progress);
        assert!(after.conflict);
        let wrong = PendingChange {
            target_entry_id: reviewed,
            ..after.clone()
        };
        for stale in [&before, &wrong] {
            assert!(!after.matches_action(stale, true));
            assert_eq!(
                resolve_displayed_pending_change(true, stale, &state)
                    .await
                    .unwrap_err(),
                PENDING_CHANGED
            );
        }
        assert!(requests.try_recv().is_err());
        resolve_displayed_pending_change(true, &after, &state)
            .await
            .unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        let write = requests.try_recv().unwrap();
        assert!(write["query"].as_str().unwrap().starts_with("mutation"));
        assert_eq!(write["variables"]["progress"], 5);
        assert_eq!(write["variables"]["id"], json!(latest));
        if latest.is_none() {
            assert_eq!(write["variables"]["mediaId"], 1);
        }
        assert!(requests.try_recv().is_err());
        assert!(summaries(&state).unwrap().is_empty());
    }
}

#[tokio::test]
async fn replacement_allows_only_the_required_score_correction_until_reviewed() {
    for (unknown, cached, corrected) in [
        (false, 2.0, 4.0),
        (false, 4.0, 4.0),
        (true, 2.0, 4.0),
        (false, 2.0, 0.0),
    ] {
        let mut fresh = remote(3);
        fresh["id"] = json!(33);
        fresh["score"] = json!(cached);
        let mut saved = fresh.clone();
        saved["score"] = json!(corrected);
        saved["progress"] = json!(5);
        let mut replies = vec![lookup(Some(12), fresh), mutation(saved)];
        if corrected != 0.0 {
            replies.insert(0, (200, viewer("POINT_5")));
            replies.push((200, viewer("POINT_5")));
        }
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        let mut entry = state.db.get_entry(1).unwrap().unwrap();
        entry.score = Some(70.0);
        state.db.upsert_entry(&entry).unwrap();
        let (_, mut queued, _) = stage(
            &state,
            1,
            Patch {
                score: Some(90.0),
                progress: Some(5),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        if unknown {
            queued.score_format = None;
            state.db.put_pending(7, &queued).unwrap();
        }
        refresh_score_reentry_cache(&state, "POINT_5", cached);
        entry.id = Some(33);
        entry.score = Some(cached);
        state.db.upsert_entry(&entry).unwrap();
        overlay(&state).unwrap();
        let first = summaries(&state).unwrap().remove(0);
        let error = first.error.as_deref().unwrap();
        assert!(error.contains(ENTRY_REPLACED) && error.contains(SCORE_FORMAT_ERROR));
        assert_eq!(first.score, None);
        assert!(first.needs_score_correction);
        let edit = |progress, score| {
            crate::commands::save_entry_inner(&state, 1, None, progress, score, None)
        };
        assert_eq!(edit(Some(6), None).await.unwrap_err(), ENTRY_REPLACED);
        edit(None, Some(corrected)).await.unwrap();
        let review = sync_pending_changes(&state).await.unwrap().remove(0);
        assert!(review.conflict);
        assert!(!review.needs_score_correction);
        assert_eq!(review.error.as_deref(), Some(ENTRY_REPLACED));
        assert_eq!((review.progress, review.score), (Some(5), Some(corrected)));
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().score, Some(cached));
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 3);
        assert_eq!(
            resolve_displayed_pending_change(true, &first, &state)
                .await
                .unwrap_err(),
            PENDING_CHANGED
        );
        assert!(requests.try_recv().is_err());
        resolve_displayed_pending_change(true, &review, &state)
            .await
            .unwrap();
        let writes = std::iter::from_fn(|| requests.try_recv().ok())
            .filter(|request| request["query"].as_str().unwrap().starts_with("mutation"))
            .collect::<Vec<_>>();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0]["variables"],
            json!({"id":33,"score":corrected,"progress":5,"scoreFormat":"POINT_5"})
        );
        assert!(summaries(&state).unwrap().is_empty());
    }
}

#[tokio::test]
async fn replacement_progress_correction_preserves_the_remote_snapshot_until_resolution() {
    let mut fresh = remote(3);
    fresh["id"] = json!(33);
    let (api, mut requests) = anilist::mock_api(vec![lookup(Some(12), fresh)]).await;
    let state = state(api, Db::open(Path::new(":memory:")).unwrap());
    seed(&state);
    let (_, original, _) = stage(
        &state,
        1,
        Patch {
            progress: Some(15),
            repeat: Some(2),
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let mut entry = state.db.get_entry(1).unwrap().unwrap();
    entry.id = Some(33);
    state.db.upsert_entry(&entry).unwrap();
    overlay(&state).unwrap();
    let first = summaries(&state).unwrap().remove(0);
    let error = first.error.as_deref().unwrap();
    assert!(error.contains(ENTRY_REPLACED) && error.contains(PROGRESS_EXCEEDS_TOTAL));
    assert!(first.needs_progress_correction);
    let edit =
        |progress| crate::commands::save_entry_inner(&state, 1, None, Some(progress), None, None);
    assert_eq!(edit(14).await.unwrap_err(), PROGRESS_EXCEEDS_TOTAL);
    assert_eq!(
        crate::commands::save_entry_inner(&state, 1, None, Some(12), None, Some(8))
            .await
            .unwrap_err(),
        ENTRY_REPLACED
    );
    assert_eq!(summaries(&state).unwrap()[0].revision, first.revision);
    edit(12).await.unwrap();
    let finale = summaries(&state).unwrap().remove(0);
    assert_eq!(finale.status.as_deref(), Some("COMPLETED"));
    assert_eq!((finale.progress, finale.repeat), (Some(12), Some(2)));
    assert_eq!(finale.error.as_deref(), Some(ENTRY_REPLACED));
    state.db.put_pending(7, &original).unwrap();
    overlay(&state).unwrap();
    let previous = summaries(&state).unwrap().remove(0);
    edit(3).await.unwrap();
    let equal = summaries(&state).unwrap().remove(0);
    assert_ne!(previous.revision, equal.revision);
    assert!(equal.conflict && !equal.needs_progress_correction);
    assert_eq!(equal.error.as_deref(), Some(ENTRY_REPLACED));
    assert_eq!((equal.progress, equal.repeat), (Some(3), Some(2)));
    state.db.put_pending(7, &original).unwrap();
    overlay(&state).unwrap();
    edit(10).await.unwrap();
    assert_eq!(edit(9).await.unwrap_err(), ENTRY_REPLACED);
    let review = sync_pending_changes(&state).await.unwrap().remove(0);
    assert!(review.conflict && requests.try_recv().is_err());
    assert_eq!(review.error.as_deref(), Some(ENTRY_REPLACED));
    assert_eq!((review.progress, review.repeat), (Some(10), Some(2)));
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 3);
    resolve_displayed_pending_change(false, &review, &state)
        .await
        .unwrap();
    assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
    assert!(requests.try_recv().is_err());
    assert!(summaries(&state).unwrap().is_empty());
}

#[tokio::test]
async fn forced_replacement_completion_allows_only_reviewed_progress_correction() {
    fn writes(
        requests: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        std::iter::from_fn(|| requests.try_recv().ok())
            .filter(|r| r["query"].as_str().unwrap().starts_with("mutation"))
            .map(|r| r["variables"].clone())
            .collect()
    }

    for (status, target) in [
        ("CURRENT", Some(33)),
        ("REPEATING", Some(33)),
        ("CURRENT", None),
        ("CURRENT", Some(44)),
    ] {
        let snapshot = |id, status, progress| json!({"id":id, "mediaId":1, "status":status, "progress":progress, "score":80.0, "repeat":2});
        let profile = (200, viewer("POINT_100"));
        let replacement = lookup(Some(12), snapshot(33, "CURRENT", 3));
        let latest = lookup(
            Some(12),
            target.map_or(json!(null), |id| snapshot(id, "COMPLETED", 12)),
        );
        let mut replies = vec![
            profile.clone(),
            (503, json!({"errors":[{"message":"Offline"}]})),
            profile.clone(),
            replacement.clone(),
            profile.clone(),
            profile.clone(),
            replacement,
            mutation(snapshot(33, "COMPLETED", 12)),
            profile.clone(),
            latest.clone(),
        ];
        if target != Some(44) {
            replies.extend([
                profile.clone(),
                latest,
                mutation(snapshot(target.unwrap_or(55), status, 3)),
                profile,
            ]);
        }
        let (api, mut requests) = anilist::mock_api(replies).await;
        let (_dir, core) = entry_fixture(api);
        let queued = core
            .update_entry(1, Some(status.into()), Some(12), Some(80.0), Some(2))
            .await
            .unwrap();
        assert_eq!(queued.id, Some(22));
        let first = core.sync_pending_changes().await.unwrap().remove(0);
        assert_eq!(first.target_entry_id, Some(33));
        assert!(first.conflict && !first.needs_progress_correction);
        let refusal = anilist::IncompatibleEntryWrite::MESSAGE;
        assert_eq!(
            core.resolve_pending_change(true, &first).await.unwrap_err(),
            refusal
        );
        let rejected = core.get_pending_changes().await.unwrap().remove(0);
        assert_ne!(rejected.revision, first.revision);
        assert_eq!(rejected.target_entry_id, Some(33));
        assert!(rejected.needs_progress_correction);
        assert!(rejected
            .error
            .as_deref()
            .unwrap()
            .contains(FORCED_COMPLETION));
        let retry = core
            .resolve_pending_change(true, &rejected)
            .await
            .unwrap_err();
        assert_eq!(
            retry,
            if target == Some(33) {
                refusal
            } else {
                PENDING_CHANGED
            }
        );
        let sent = writes(&mut requests);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["id"], 22);
        assert_eq!(
            sent[1],
            json!({"id":33,"status":status,"progress":12,"score":80.0,"repeat":2,"scoreFormat":"POINT_100"})
        );

        let review = core.get_pending_changes().await.unwrap().remove(0);
        assert_eq!(review.target_entry_id, target);
        assert_eq!(review.needs_progress_correction, target != Some(44));
        let edit = |id, before, status: Option<&str>, progress, repeat| {
            core.update_editor_entry(
                1,
                crate::EntryEditTarget {
                    account_id: Some(7),
                    identity: crate::EntryIdentity::Remote(id),
                },
                status.map(str::to_owned),
                Some(progress),
                None,
                repeat,
                before,
                Some("POINT_100".into()),
            )
        };
        match target {
            Some(44) => {
                assert!(edit(33, 12, None, 3, None).await.is_err());
                assert_eq!(
                    edit(44, 12, None, 3, None).await.unwrap_err(),
                    ENTRY_REPLACED
                );
                assert_eq!(
                    core.get_pending_changes().await.unwrap()[0].revision,
                    review.revision
                );
                assert!(requests.try_recv().is_err());
                continue;
            }
            Some(_) => {
                assert!(edit(33, 3, None, 12, None).await.is_err());
                assert!(edit(33, 3, Some("PAUSED"), 3, None).await.is_err());
                assert!(edit(33, 3, None, 3, Some(4)).await.is_err());
                if status == "REPEATING" {
                    let mut cached = core.get_entry(1).await.unwrap().unwrap();
                    cached.progress = 12;
                    cached.status = "COMPLETED".into();
                    core.state().db.replace_list_snapshot(&[cached]).unwrap();
                    edit(33, 12, Some("CURRENT"), 3, None).await.unwrap();
                } else {
                    core.state().db.cache_episode_total(1, Some(13)).unwrap();
                    assert!(
                        !core.get_pending_changes().await.unwrap()[0].needs_progress_correction
                    );
                    assert_eq!(
                        edit(33, 3, None, 3, None).await.unwrap_err(),
                        ENTRY_REPLACED
                    );
                    core.state().db.cache_episode_total(1, Some(12)).unwrap();
                    edit(33, 3, None, 3, None).await.unwrap();
                }
                let before = if status == "REPEATING" { 12 } else { 3 };
                assert_eq!(
                    edit(33, before, None, 4, None).await.unwrap_err(),
                    ENTRY_REPLACED
                );
            }
            None => {
                assert_eq!(
                    review.absent_correction.as_ref().unwrap().episodes,
                    Some(11)
                );
                assert!(core
                    .correct_absent_pending_change(&rejected, Some(3), None)
                    .await
                    .is_err());
                core.correct_absent_pending_change(&review, Some(3), None)
                    .await
                    .unwrap();
                assert!(core.get_entry(1).await.unwrap().is_none());
            }
        }
        let corrected = core.sync_pending_changes().await.unwrap().remove(0);
        assert!(corrected.conflict && !corrected.needs_progress_correction);
        assert!(corrected.absent_correction.is_none());
        assert_eq!(corrected.target_entry_id, target);
        assert_ne!(corrected.revision, review.revision);
        assert_eq!(corrected.status.as_deref(), Some(status));
        assert_eq!(
            (corrected.progress, corrected.score, corrected.repeat),
            (Some(3), Some(80.0), Some(2))
        );
        assert_eq!(
            core.resolve_pending_change(true, &review)
                .await
                .unwrap_err(),
            PENDING_CHANGED
        );
        assert!(requests.try_recv().is_err());
        core.resolve_pending_change(true, &corrected).await.unwrap();
        let sent = writes(&mut requests);
        let mut expected =
            json!({"status":status,"progress":3,"score":80.0,"repeat":2,"scoreFormat":"POINT_100"});
        if let Some(id) = target {
            expected["id"] = json!(id);
        } else {
            expected["mediaId"] = json!(1);
        }
        assert_eq!(sent, [expected]);
        assert!(core.get_pending_changes().await.unwrap().is_empty());
    }
}

fn removed_replacement(state: &AppState, score: Option<f64>) -> PendingChange {
    seed(state);
    stage(
        state,
        1,
        Patch {
            progress: Some(15),
            repeat: Some(2),
            score,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    if score.is_some() {
        refresh_score_reentry_cache(state, "POINT_5", 2.0);
    }
    let mut entry = state.db.get_entry(1).unwrap().unwrap();
    entry.id = Some(33);
    state.db.replace_list_snapshot(&[entry]).unwrap();
    overlay(state).unwrap();
    let replaced = summaries(state).unwrap().remove(0);
    assert_eq!(replaced.target_entry_id, Some(33));
    assert!(replaced.absent_correction.is_none());
    state.db.replace_list_snapshot(&[]).unwrap();
    overlay(state).unwrap();
    let removed = summaries(state).unwrap().remove(0);
    assert_eq!(removed.target_entry_id, None);
    assert_ne!(removed.revision, replaced.revision);
    assert_eq!(
        removed.absent_correction.as_ref().unwrap().episodes,
        Some(12)
    );
    assert!(removed.conflict && removed.needs_progress_correction);
    assert!(state.db.get_entry(1).unwrap().is_none());
    removed
}

#[tokio::test]
async fn absent_correction_is_local_until_a_fresh_send_rechecks_the_target() {
    for new_target in [false, true] {
        let mut saved = entry("COMPLETED", 12);
        saved["id"] = json!(55);
        saved["repeat"] = json!(2);
        let mut replacement = remote(4);
        replacement["id"] = json!(44);
        let replies = if new_target {
            vec![lookup(Some(12), replacement)]
        } else {
            vec![lookup(Some(12), json!(null)), mutation(saved)]
        };
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        let removed = removed_replacement(&state, None);
        for (progress, score) in [
            (None, None),
            (Some(13), None),
            (Some(-1), None),
            (Some(8), Some(4.0)),
        ] {
            assert!(
                correct_absent_pending_change(&removed, progress, score, &state)
                    .await
                    .is_err()
            );
        }
        let mut events = state.events.subscribe();
        correct_absent_pending_change(&removed, Some(12), None, &state)
            .await
            .unwrap();
        assert!(
            matches!(events.try_recv().unwrap().kind, crate::EventKind::PendingChanged(Some(ids)) if ids == [1])
        );
        assert!(events.try_recv().is_err());
        overlay(&state).unwrap();
        let review = sync_pending_changes(&state).await.unwrap().remove(0);
        assert!(review.conflict && !review.needs_progress_correction);
        assert!(review.absent_correction.is_none());
        assert_ne!(review.revision, removed.revision);
        assert_eq!(review.status.as_deref(), Some("COMPLETED"));
        assert_eq!((review.progress, review.repeat), (Some(12), Some(2)));
        assert!(review.error.as_deref().unwrap().contains("adds it again"));
        assert!(state.db.get_entry(1).unwrap().is_none());
        assert_eq!(
            resolve_displayed_pending_change(true, &removed, &state)
                .await
                .unwrap_err(),
            PENDING_CHANGED
        );
        assert!(requests.try_recv().is_err());
        let result = resolve_displayed_pending_change(true, &review, &state).await;
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
        if new_target {
            assert_eq!(result.unwrap_err(), PENDING_CHANGED);
            let next = summaries(&state).unwrap().remove(0);
            assert!(next.conflict && next.absent_correction.is_none());
            assert_eq!(next.target_entry_id, Some(44));
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 4);
        } else {
            result.unwrap();
            assert_eq!(
                requests.try_recv().unwrap()["variables"],
                json!({
                    "mediaId":1, "progress":12, "status":"COMPLETED", "repeat":2, "scoreFormat":"POINT_100"
                })
            );
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().id, Some(55));
            assert!(summaries(&state).unwrap().is_empty());
        }
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn absent_correction_requires_current_review_and_only_changes_needed_fields() {
    let (api, mut requests) = anilist::mock_api(vec![]).await;
    let state = state(api, Db::open(Path::new(":memory:")).unwrap());
    let removed = removed_replacement(&state, Some(90.0));
    assert_eq!(
        removed
            .absent_correction
            .as_ref()
            .unwrap()
            .score_format
            .as_deref(),
        Some("POINT_5")
    );
    assert!(removed.needs_score_correction);
    for stale in [
        PendingChange {
            account_id: 8,
            ..removed.clone()
        },
        PendingChange {
            target_entry_id: Some(33),
            ..removed.clone()
        },
        PendingChange {
            revision: "stale".into(),
            ..removed.clone()
        },
    ] {
        assert_eq!(
            correct_absent_pending_change(&stale, Some(3), None, &state)
                .await
                .unwrap_err(),
            PENDING_CHANGED
        );
    }
    for invalid in [f64::NAN, -1.0, 4.5, 6.0] {
        assert!(
            correct_absent_pending_change(&removed, None, Some(invalid), &state)
                .await
                .is_err()
        );
    }
    correct_absent_pending_change(&removed, Some(3), None, &state)
        .await
        .unwrap();
    let score_only = summaries(&state).unwrap().remove(0);
    assert_eq!(score_only.progress, Some(3));
    assert!(score_only.needs_score_correction && !score_only.needs_progress_correction);
    assert_eq!(
        correct_absent_pending_change(&removed, None, Some(4.0), &state)
            .await
            .unwrap_err(),
        PENDING_CHANGED
    );
    assert!(
        correct_absent_pending_change(&score_only, Some(4), Some(4.0), &state)
            .await
            .is_err()
    );
    let mut user = state.db.cached_user().unwrap().unwrap();
    user.score_format = Some("POINT_10".into());
    state.db.replace_account("test-session", &user).unwrap();
    assert_eq!(
        correct_absent_pending_change(&score_only, None, Some(4.0), &state)
            .await
            .unwrap_err(),
        PENDING_CHANGED
    );
    let fresh = summaries(&state).unwrap().remove(0);
    correct_absent_pending_change(&fresh, None, Some(8.0), &state)
        .await
        .unwrap();
    let review = sync_pending_changes(&state).await.unwrap().remove(0);
    assert!(review.conflict && review.absent_correction.is_none());
    assert_eq!(
        (review.progress, review.score, review.repeat),
        (Some(3), Some(8.0), Some(2))
    );
    assert!(state.db.get_entry(1).unwrap().is_none());
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn absent_correction_rejects_a_new_cached_target_even_before_overlay() {
    let (api, mut requests) = anilist::mock_api(vec![]).await;
    let state = state(api, Db::open(Path::new(":memory:")).unwrap());
    let removed = removed_replacement(&state, None);
    let replacement = ListEntry {
        id: Some(44),
        media_id: 1,
        status: "CURRENT".into(),
        progress: 7,
        ..Default::default()
    };
    state.db.replace_list_snapshot(&[replacement]).unwrap();
    assert_eq!(
        correct_absent_pending_change(&removed, Some(3), None, &state)
            .await
            .unwrap_err(),
        PENDING_CHANGED
    );
    let unchanged = summaries(&state).unwrap().remove(0);
    assert_eq!(unchanged.revision, removed.revision);
    assert_eq!(unchanged.progress, Some(15));
    assert!(unchanged.absent_correction.is_none());
    assert_eq!(state.db.get_entry(1).unwrap().unwrap().progress, 7);
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn damaged_queue_row_is_isolated_during_overlay_and_both_sync_paths() {
    let typo = r#"{"media_id":2,"patch":{"status":"CURRNET","progress":8},"conflict":false}"#;
    for (mode, payload) in ["manual", "background", "full list"]
        .into_iter()
        .flat_map(|mode| [(mode, "{broken"), (mode, typo)])
    {
        let mut replies = batch_replies(3);
        let restore = replies[2].clone();
        replies.drain(2..4);
        if mode == "full list" {
            let entries = (1..=4)
                .map(|id| {
                    let mut entry = remote(if id == 2 { 3 } else { 4 });
                    entry["id"] = json!(id + 21);
                    entry["mediaId"] = json!(id);
                    entry
                })
                .collect::<Vec<_>>();
            replies.extend([
                (
                    200,
                    json!({"data":{"MediaListCollection":{"user":{"id":7},
                    "hasNextChunk":false,"lists":[{"entries":entries}]}}}),
                ),
                (200, viewer("POINT_100")),
            ]);
        }
        if mode == "manual" {
            replies.push((503, json!({"errors":[{"message":"Offline"}]})));
        }
        replies.push(restore);
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = Arc::new(state(api, Db::open(Path::new(":memory:")).unwrap()));
        seed_pending_batch(&state, 4);
        let mut other = state.db.pending_change(7, 4).unwrap().unwrap();
        other.record_conflict("Review".into());
        state.db.put_pending(7, &other).unwrap();
        state
            .db
            .0
            .lock()
            .execute("UPDATE list_entry SET progress=3 WHERE media_id != 2", [])
            .unwrap();
        state
            .db
            .0
            .lock()
            .execute(
                "UPDATE pending_change SET payload=? WHERE media_id=2",
                [payload],
            )
            .unwrap();
        let entries = crate::commands::local_entries(&state).await.unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(state.db.get_entry(2).unwrap().unwrap().status, "CURRENT");
        let updates = crate::commands::local_entry_updates(vec![1, 2, 3], 7, &state)
            .await
            .unwrap();
        assert_eq!(
            updates
                .iter()
                .map(|entry| entry.as_ref().unwrap().progress)
                .collect::<Vec<_>>(),
            [4, 4, 4]
        );
        assert_eq!(state.db.pending_background_ids(7, Some(1)).unwrap(), [3, 1]);
        let changes = summaries(&state).unwrap();
        assert_eq!(changes.len(), 4);
        let damaged = &changes[1];
        assert!(damaged.damaged && damaged.conflict && damaged.media_id == 2);
        assert!(!damaged.needs_score_correction);
        assert!(damaged
            .error
            .as_deref()
            .unwrap()
            .contains("Keep AniList version"));
        assert!(resolve_displayed_pending_change(true, damaged, &state)
            .await
            .is_err());
        assert!(
            crate::commands::save_entry_inner(&state, 2, None, Some(6), None, None)
                .await
                .is_err()
        );
        match mode {
            "background" => flush_background(&state).await.unwrap(),
            "full list" => assert_eq!(
                crate::commands::sync_my_list(&state).await.unwrap().len(),
                4
            ),
            _ => assert_eq!(sync_pending_changes(&state).await.unwrap().len(), 2),
        }
        for media_id in [1, 3] {
            assert_eq!(
                requests.try_recv().unwrap()["variables"]["mediaId"],
                media_id
            );
            assert_eq!(
                requests.try_recv().unwrap()["variables"]["id"],
                media_id + 21
            );
            assert!(state.db.pending_change(7, media_id).unwrap().is_none());
        }
        if mode == "full list" {
            for field in ["MediaListCollection", "Viewer"] {
                assert!(requests.try_recv().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .contains(field));
            }
        }
        let raw: String = state
            .db
            .0
            .lock()
            .query_row(
                "SELECT payload FROM pending_change WHERE account_id=7 AND media_id=2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, payload);
        assert_eq!(summaries(&state).unwrap().len(), 2);
        if mode == "manual" {
            assert!(resolve_displayed_pending_change(false, damaged, &state)
                .await
                .is_err());
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 2);
            assert_eq!(summaries(&state).unwrap()[0].revision, damaged.revision);
        }
        if mode != "full list" {
            assert_eq!(state.db.get_entry(2).unwrap().unwrap().progress, 4);
        }
        resolve_displayed_pending_change(false, damaged, &state)
            .await
            .unwrap();
        assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 2);
        assert!(state.db.pending_change(7, 2).unwrap().is_none());
        assert_eq!(state.db.get_entry(2).unwrap().unwrap().progress, 3);
        assert_eq!(summaries(&state).unwrap()[0].revision, changes[3].revision);
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn full_sync_preserves_damaged_completion_payloads_and_skips_replay() {
    let entries = (1..=3)
        .map(|id| {
            let mut entry = remote(3);
            entry["id"] = json!(id + 21);
            entry["mediaId"] = json!(id);
            entry
        })
        .collect::<Vec<_>>();
    let (api, mut requests) = anilist::mock_api(vec![
        (
            200,
            json!({"data":{"MediaListCollection":{"user":{"id":7},
            "hasNextChunk":false,"lists":[{"entries":entries}]}}}),
        ),
        (200, viewer("POINT_100")),
    ])
    .await;
    let state = Arc::new(state(api, Db::open(Path::new(":memory:")).unwrap()));
    seed(&state);
    let mut raw = Vec::new();
    for id in [1, 2, 3] {
        let mut payload = json!({"media_id":id, "patch":{"status":"COMPLETED","progress":12},
            "conflict":false, "base":state.db.get_entry(1).unwrap()});
        match id {
            1 => payload["patch"]["completion_baseline"] = json!("bad"),
            2 => payload["media_id"] = json!(1),
            _ => {}
        }
        let bytes = serde_json::to_string_pretty(&payload).unwrap();
        state
            .db
            .0
            .lock()
            .execute(
                "INSERT INTO pending_change (account_id, media_id, payload) VALUES (7, ?, ?)",
                rusqlite::params![id, bytes],
            )
            .unwrap();
        raw.push((id, bytes));
    }
    assert!(summaries(&state).unwrap().iter().all(|item| item.damaged));
    crate::commands::sync_my_list(&state).await.unwrap();
    for (id, expected) in raw {
        let saved: Vec<u8> = state.db.0.lock().query_row(
            "SELECT CAST(payload AS BLOB) FROM pending_change WHERE account_id=7 AND media_id=?",
            [id], |row| row.get(0),
        ).unwrap();
        assert_eq!(saved, expected.as_bytes());
    }
    assert!(summaries(&state).unwrap().iter().all(|item| item.damaged));
    assert!(state.db.pending_background_ids(7, None).unwrap().is_empty());
    flush_background(&state).await.unwrap();
    for field in ["MediaListCollection", "Viewer"] {
        assert!(requests.try_recv().unwrap()["query"]
            .as_str()
            .unwrap()
            .contains(field));
    }
    assert!(requests.try_recv().is_err());
}

#[test]
fn pending_status_validation_covers_replay_fallbacks_and_legacy_aliases() {
    for patch in [
        json!({"automatic_completion":{"status":"CURRNET"}}),
        json!({"playback":{"episode":7,"prior_status":"CURRNET","manual_status":false,"manual_repeat":false}}),
        json!({"completion_baseline":{"id":22,"status":"CURRNET","repeat":2}}),
        json!({"review_status":{"status":"CURRNET"}}),
    ] {
        let raw = json!({"media_id":1,"patch":patch,"conflict":false});
        assert!(parse_pending(1, raw.to_string().as_bytes()).is_err());
    }
    for (alias, expected) in [("watching", "CURRENT"), ("PLAN_TO_WATCH", "PLANNING")] {
        let raw = json!({"media_id":1,"patch":{"status":alias},"conflict":false});
        let parsed = parse_pending(1, raw.to_string().as_bytes()).unwrap();
        assert_eq!(parsed.patch.status.as_deref(), Some(expected));
    }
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
