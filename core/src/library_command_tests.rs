use super::*;
use library::LibraryBindingScope::{File, Folder};
use std::sync::{atomic::AtomicUsize, atomic::Ordering};

struct Fixture {
    state: AppState,
    root: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "kurisu-library-commands-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let state = AppState {
            anilist: Mutex::new(AniList::new()),
            db: Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap()),
            user: Mutex::new(None),
            auth_intent: tokio::sync::watch::channel(0).0,
            entry_lock: Default::default(),
            remote_lock: Default::default(),
            matchers: Mutex::new(Arc::new(vec![])),
            library_cache: Default::default(),
            events: tokio::sync::broadcast::channel(128).0,
            last_auth_expired: Mutex::new(None),
            last_now_playing: Mutex::new(None),
            last_tracking_prompt: Mutex::new(None),
        };
        Self { state, root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_str().unwrap().into()
    }

    fn account(&self, id: i64) {
        let user = User {
            id,
            name: format!("User {id}"),
            ..Default::default()
        };
        let token = format!("session-{id}");
        self.state.db.replace_account(&token, &user).unwrap();
        self.state.anilist.lock().set_token(Some(token));
        *self.state.user.lock() = Some(user);
    }

    fn entry(&self, id: i64) {
        self.state
            .db
            .upsert_media(&Media {
                id,
                title_english: Some(format!("Fixture Show {id}")),
                ..Default::default()
            })
            .unwrap();
        self.entry_without_media(id);
        self.state.refresh_matchers();
    }

    fn entry_without_media(&self, id: i64) {
        self.state
            .db
            .upsert_entry(&ListEntry {
                media_id: id,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

#[tokio::test]
async fn folder_and_binding_commands_preserve_validation_and_offsets() {
    let fixture = Fixture::new();
    let state = &fixture.state;
    let folder = fixture.path("season");
    let file = fixture.path("season/episode13.mkv");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(&file, []).unwrap();
    let root = fixture.root.to_str().unwrap().to_owned();
    assert!(get_library_folders_inner(state).await.unwrap().is_empty());
    assert_eq!(
        add_library_folder_inner(root.clone(), state).await.unwrap(),
        std::slice::from_ref(&root)
    );
    assert_eq!(
        add_library_folder_inner(root.clone(), state).await.unwrap(),
        std::slice::from_ref(&root)
    );
    assert_eq!(
        add_library_folder_inner(file.clone(), state)
            .await
            .unwrap_err(),
        format!("folder overlaps existing library folder: {root}")
    );
    assert_eq!(
        bind_library_path(folder.clone(), 1, None, Folder, state)
            .await
            .unwrap_err(),
        "only shows on your list can be linked"
    );
    fixture.entry(1);
    assert_eq!(
        bind_library_path(folder.clone(), 1, None, Folder, state)
            .await
            .unwrap_err(),
        "only shows on your list can be linked"
    );
    fixture.account(7);
    fixture.entry(1);
    assert_eq!(
        bind_library_path(folder.clone(), 1, Some(10000), Folder, state)
            .await
            .unwrap_err(),
        "episode offset must be between -9999 and 9999"
    );
    bind_library_path(folder.clone(), 1, Some(-12), Folder, state)
        .await
        .unwrap();
    assert_eq!(
        library_binding_for_inner(folder.clone(), state)
            .await
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        library_binding_for_inner(file.clone(), state)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        library_binding_details_inner(file.clone(), state)
            .await
            .unwrap(),
        Some(library::LibraryBinding {
            media_id: 1,
            episode_offset: -12,
            scope: Some(Folder),
        })
    );
    bind_library_path(file.clone(), 1, None, File, state)
        .await
        .unwrap();
    let file_url = reqwest::Url::from_file_path(&file).unwrap().to_string();
    assert_eq!(
        library_binding_for_inner(file_url.clone(), state)
            .await
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        library_binding_details_inner(file_url, state)
            .await
            .unwrap(),
        Some(library::LibraryBinding {
            media_id: 1,
            episode_offset: 0,
            scope: Some(File),
        })
    );
    state.db.delete_entry(1).unwrap();
    assert_eq!(
        library_binding_details_inner(file.clone(), state)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        library_binding_for_inner(file.clone(), state)
            .await
            .unwrap(),
        Some(1)
    );
    unbind_library_media_inner(1, state).await.unwrap();
    assert_eq!(library_binding_for_inner(file, state).await.unwrap(), None);
    assert!(remove_library_folder_inner(root, state)
        .await
        .unwrap()
        .is_empty());
    assert!(get_library_folders_inner(state).await.unwrap().is_empty());
}

#[tokio::test]
async fn numbering_uses_the_same_live_binding_as_scan_and_preserves_inactive_links() {
    let fixture = Fixture::new();
    fixture.account(7);
    fixture.entry(5);
    fixture.entry_without_media(6);
    let state = &fixture.state;
    let folder = fixture.root.to_str().unwrap();
    let path = fixture.path("Episode 13.mkv");
    std::fs::write(&path, []).unwrap();
    add_library_folder(folder.into(), state).await.unwrap();
    library::bind_path(&state.db, folder, 5, -12).unwrap();
    library::bind_path(&state.db, &path, 6, -11).unwrap();

    let scan = scan_library(state).await.unwrap();
    let file = &scan.files[0];
    assert_eq!((file.media_id, file.episode), (Some(5), Some(1)));
    assert_eq!(
        library_binding_details(path.clone(), state).await.unwrap(),
        Some(library::LibraryBinding {
            media_id: 5,
            episode_offset: -12,
            scope: None,
        })
    );
    assert_eq!(
        library_binding_for(path.clone(), state).await.unwrap(),
        Some(6)
    );

    fixture.entry(6);
    let scan = scan_library(state).await.unwrap();
    let file = &scan.files[0];
    assert_eq!((file.media_id, file.episode), (Some(6), Some(2)));
    assert_eq!(
        library_binding_details(path, state).await.unwrap(),
        Some(library::LibraryBinding {
            media_id: 6,
            episode_offset: -11,
            scope: None,
        })
    );
}
