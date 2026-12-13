use super::covers::CoverOwner;
use super::*;
use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use kurisu_core::models::ListEntry;

use crate::screens::workspace_tests::fixture;

fn stage05_entries(count: i64) -> Vec<ListEntry> {
    (1..=count)
        .map(|id| ListEntry {
            media_id: id,
            status: "CURRENT".into(),
            progress: 3,
            media: Some(Media {
                id,
                title_english: Some(format!(
                    "Series {id:05} {}",
                    "夜空 Long Title ".repeat(if id % 7 == 0 { 100 } else { 0 })
                )),
                episodes: Some(24),
                cover_medium: (id % 13 != 0).then(|| format!("invalid-{id}")),
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect()
}

fn stage05_visible(w: &Workspace) -> HashSet<(i64, u32, u32)> {
    let viewport = w.list_widget.viewport_bounds();
    w.list
        .visible()
        .iter()
        .enumerate()
        .filter_map(|(i, id)| {
            w.list
                .entry(*id)
                .and_then(|entry| entry.media.as_ref())
                .and_then(|media| media.cover_medium.as_ref())?;
            w.list_widget.bounds_for_item(i + 1).and_then(|bounds| {
                (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top())
                    .then_some((*id, 46, 63))
            })
        })
        .collect()
}

fn frames(cx: &mut VisualTestContext, count: usize) -> usize {
    let mut callbacks = 0;
    for _ in 0..count {
        callbacks += cx.update(|window, app| {
            window.draw(app).clear(app);
            window.simulate_next_frame(app)
        });
        cx.run_until_parked();
    }
    callbacks
}

fn seed(w: &Entity<Workspace>, cx: &mut VisualTestContext, count: i64) {
    w.update_in(cx, |w, _, cx| {
        w.auth_intent += 1;
        w.profile = Some(User {
            id: 47,
            ..Default::default()
        });
        w.list.replace(stage05_entries(count), 0);
        w.reset_list_widget();
        cx.notify();
    });
    cx.run_until_parked();
    frames(cx, 4);
}

fn exact(w: &Entity<Workspace>, cx: &mut VisualTestContext, label: &str) {
    w.read_with(cx, |w, _| {
        let expected = stage05_visible(w);
        let actual = w.cover_regions.get(&CoverOwner::Route(Route::MyList))
            .map(|r| r.audit_visible().clone()).unwrap_or_default();
        eprintln!("{label}: top={:?} expected={expected:?} actual={actual:?} revision={} reconciled={} pending={}", w.list_widget.logical_scroll_top(), w.list_cover_revision, w.list_cover_reconciled, w.list_cover_refresh_scheduled);
        assert_eq!(actual, expected, "Measured visible owners: {label}");
        if let Some(region) = w.cover_regions.get(&CoverOwner::Route(Route::MyList)) {
            assert!(region.audit_nearby().len() <= 20);
            assert!(region.audit_nearby().is_disjoint(region.audit_visible()));
        }
        assert!(!w.list_cover_refresh_scheduled, "Reconciliation did not settle");
    });
}

#[gpui::test]
fn ownership_membership_bursts_and_idle(cx: &mut TestAppContext) {
    let (core, _runtime, _dir) = fixture();
    let (w, cx) = cx.add_window_view(|window, cx| Workspace::new(core, window, cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    for count in [2, 250, 2000, 10000] {
        seed(&w, cx, count);
        exact(&w, cx, "initial");
        w.update_in(cx, |w, _, cx| {
            for index in 0..64 {
                w.list.set_query(
                    if index % 2 == 0 {
                        "missing".into()
                    } else {
                        "Series".into()
                    },
                    0,
                );
                w.reset_list_widget();
            }
            cx.notify();
        });
        cx.run_until_parked();
        let callbacks = frames(cx, 5);
        exact(&w, cx, "64 membership revisions");
        assert!(callbacks <= 3, "Burst callback count {callbacks}");
        assert_eq!(frames(cx, 20), 0, "Idle list schedules more callbacks");
        for status in ["COMPLETED", "CURRENT"] {
            w.update_in(cx, |w, _, cx| {
                w.list.set_filter(status, 0);
                w.reset_list_widget();
                cx.notify();
            });
            cx.run_until_parked();
            frames(cx, 4);
            exact(&w, cx, status);
        }
        for sort in SortKey::ALL {
            w.update_in(cx, |w, _, cx| {
                w.list.set_sort(sort, 0);
                w.reset_list_widget();
                cx.notify();
            });
            cx.run_until_parked();
            frames(cx, 4);
            exact(&w, cx, "sort");
        }
    }
}
