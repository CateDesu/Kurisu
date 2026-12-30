use anyhow::{anyhow, Result};
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crate::db::Db;
use crate::models::{LibraryFile, LibraryScan, UnreadableFolder};
use crate::recognize::{match_file_stem, resolve_playback_episode, Matcher, VIDEO_EXTS};

const FOLDERS_KEY: &str = "library_folders";
const BINDINGS_KEY: &str = "library_bindings";
const BINDING_REVISION_KEY: &str = "library_binding_revision";
const MAX_DEPTH: usize = 8;
static FOLDERS_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static BINDINGS_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

pub fn get_folders(db: &Db) -> Result<Vec<String>> {
    Ok(db
        .get_setting(FOLDERS_KEY)?
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

fn save_folders(db: &Db, folders: &[String]) -> Result<()> {
    db.set_setting(FOLDERS_KEY, &serde_json::to_string(folders)?)
}

pub fn add_folder(db: &Db, path: &str) -> Result<Vec<String>> {
    let _guard = FOLDERS_LOCK.lock();
    let mut folders = get_folders(db)?;
    if folders.iter().any(|f| f == path) {
        return Ok(folders);
    }
    // Reject overlapping roots to avoid scanning the same files twice.
    if let Some(existing) = folders.iter().find(|f| folders_overlap(f, path)) {
        return Err(anyhow!(
            "folder overlaps existing library folder: {existing}"
        ));
    }
    folders.push(path.to_string());
    save_folders(db, &folders)?;
    Ok(folders)
}

fn folders_overlap(a: &str, b: &str) -> bool {
    let a = resolved_path(&local_path(a));
    let b = resolved_path(&local_path(b));
    path_starts_with(&a, &b) || path_starts_with(&b, &a)
}

pub fn remove_folder(db: &Db, path: &str) -> Result<Vec<String>> {
    let _guard = FOLDERS_LOCK.lock();
    let mut folders = get_folders(db)?;
    folders.retain(|f| f != path);
    save_folders(db, &folders)?;
    Ok(folders)
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LibraryBindingScope {
    File,
    Folder,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct LibraryBinding {
    pub media_id: i64,
    pub episode_offset: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<LibraryBindingScope>,
}

impl<'de> Deserialize<'de> for LibraryBinding {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum SavedBinding {
            Legacy(i64),
            Current {
                media_id: i64,
                #[serde(default)]
                episode_offset: i64,
                #[serde(default)]
                scope: Option<LibraryBindingScope>,
            },
        }
        Ok(match SavedBinding::deserialize(deserializer)? {
            SavedBinding::Legacy(media_id) => Self {
                media_id,
                episode_offset: 0,
                scope: None,
            },
            SavedBinding::Current {
                media_id,
                episode_offset,
                scope,
            } => Self {
                media_id,
                episode_offset,
                scope,
            },
        })
    }
}

impl From<i64> for LibraryBinding {
    fn from(media_id: i64) -> Self {
        Self {
            media_id,
            episode_offset: 0,
            scope: None,
        }
    }
}

pub fn get_bindings(db: &Db) -> Result<HashMap<String, LibraryBinding>> {
    Ok(db
        .get_setting(BINDINGS_KEY)?
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

pub(crate) fn binding_revision(db: &Db) -> Result<u64> {
    Ok(db
        .get_setting(BINDING_REVISION_KEY)?
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(0))
}

// BINDINGS_LOCK serializes the read and the transaction.
fn save_bindings(db: &Db, bindings: &HashMap<String, LibraryBinding>) -> Result<()> {
    let revision = binding_revision(db)?
        .checked_add(1)
        .ok_or_else(|| anyhow!("binding revision exhausted"))?;
    db.set_settings(&[
        (BINDINGS_KEY, &serde_json::to_string(bindings)?),
        (BINDING_REVISION_KEY, &revision.to_string()),
    ])
}

pub fn library_binding_folder(file: &str, roots: &[String]) -> Option<String> {
    let file = local_path(file);
    let folder = file.parent()?;
    if !folder_binding_allowed(folder, &resolved_path(folder), roots) {
        return None;
    }
    folder.to_str().map(str::to_owned)
}

fn folder_binding_allowed(folder: &Path, resolved: &Path, roots: &[String]) -> bool {
    folder.parent().is_some()
        && resolved.parent().is_some()
        && !roots.iter().any(|root| {
            let root = local_path(root);
            path_starts_with(&root, folder) || path_starts_with(&resolved_path(&root), resolved)
        })
}

pub fn bind_scoped_path(
    db: &Db,
    path: &str,
    scope: LibraryBindingScope,
    media_id: i64,
    episode_offset: i64,
    expected_owner: Option<i64>,
) -> Result<()> {
    store_binding(
        db,
        path,
        LibraryBinding {
            media_id,
            episode_offset,
            scope: Some(scope),
        },
        expected_owner,
    )
}

#[cfg(test)]
pub fn bind_path(db: &Db, path: &str, media_id: i64, episode_offset: i64) -> Result<()> {
    store_binding(
        db,
        path,
        LibraryBinding {
            media_id,
            episode_offset,
            scope: None,
        },
        None,
    )
}

fn store_binding(
    db: &Db,
    path: &str,
    binding: LibraryBinding,
    expected_owner: Option<i64>,
) -> Result<()> {
    if !(-9999..=9999).contains(&binding.episode_offset) {
        return Err(anyhow!("episode offset must be between -9999 and 9999"));
    }
    let _guard = BINDINGS_LOCK.lock();
    let mut bindings = get_bindings(db)?;
    let _folders =
        (binding.scope == Some(LibraryBindingScope::Folder)).then(|| FOLDERS_LOCK.lock());
    let local = local_path(path);
    let resolved = resolved_path(&local);
    match binding.scope {
        Some(LibraryBindingScope::File) if !resolved.is_file() => {
            return Err(anyhow!(
                "This file is no longer available. Rescan the Library and try again."
            ));
        }
        Some(LibraryBindingScope::Folder) => {
            if !resolved.is_dir() {
                return Err(anyhow!(
                    "This folder is no longer available. Rescan the Library and try again."
                ));
            }
            if !folder_binding_allowed(&local, &resolved, &get_folders(db)?) {
                return Err(anyhow!(
                    "Choose a show folder inside the Library or link a single file."
                ));
            }
        }
        _ => {}
    }
    let mut found = false;
    let mut changed = false;
    bindings.retain(|saved, owner| {
        let exact = same_path(&resolved_path(&local_path(saved)), &resolved);
        if exact {
            found = true;
            changed |= owner.media_id != expected_owner.unwrap_or(binding.media_id);
        }
        !exact
    });
    if binding.scope.is_some() && (changed || (expected_owner.is_some() && !found)) {
        return Err(anyhow!(
            "This link has changed or belongs to another show. Review it before relinking."
        ));
    }
    bindings.insert(path.to_string(), binding);
    save_bindings(db, &bindings)
}

pub fn unbind_media(db: &Db, media_id: i64) -> Result<()> {
    let _guard = BINDINGS_LOCK.lock();
    let mut bindings = get_bindings(db)?;
    bindings.retain(|_, binding| binding.media_id != media_id);
    save_bindings(db, &bindings)
}

pub fn binding_for_exact(db: &Db, path: &str) -> Result<Option<LibraryBinding>> {
    let local = local_path(path);
    let resolved = resolved_path(&local);
    Ok(get_bindings(db)?
        .into_iter()
        .filter(|(saved, _)| same_path(&resolved_path(&local_path(saved)), &resolved))
        .max_by_key(|(saved, _)| {
            (
                same_directory_entry(&local, &local_path(saved), resolved_path),
                std::cmp::Reverse(saved.clone()),
            )
        })
        .map(|(_, binding)| binding))
}

pub fn effective_binding(
    db: &Db,
    path: &str,
    matchers: &[Matcher],
) -> Result<Option<LibraryBinding>> {
    Ok(bound_path_id(
        &binding_paths(&get_bindings(db)?),
        path,
        |id| {
            matchers.iter().any(|matcher| matcher.media_id == id)
                && db.get_entry(id).ok().flatten().is_some()
        },
    ))
}

type BindingPath = (String, PathBuf, LibraryBinding);

fn resolved_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    #[cfg(windows)]
    // A missing file can still inherit its folder's binding.
    for parent in path.ancestors().skip(1) {
        if let Ok(canonical) = parent.canonicalize() {
            return canonical.join(path.strip_prefix(parent).unwrap());
        }
    }
    path.to_path_buf()
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a == b || (path_eq_ignore_case(a, b) && same_windows_file(a, b).unwrap_or(false))
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn same_directory_entry(a: &Path, b: &Path, mut resolve: impl FnMut(&Path) -> PathBuf) -> bool {
    same_path(a, b)
        || a.file_name().is_some()
            && a.file_name() == b.file_name()
            && a.parent().zip(b.parent()).is_some_and(|(a, b)| {
                let a = resolve(a);
                same_path(&a, &resolve(b))
            })
}

fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    #[cfg(windows)]
    {
        path.starts_with(prefix)
            || case_variant_prefix(path, prefix)
                .is_some_and(|parent| same_windows_file(parent, prefix).unwrap_or(false))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(prefix)
    }
}

fn is_direct_path(local: &Path, resolved: &Path) -> bool {
    let is_direct = local == resolved || (local.is_relative() && resolved.ends_with(local));
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut local_parts = local.components();
        let mut resolved_parts = resolved.components();
        let device_prefix = match (local_parts.next(), resolved_parts.next()) {
            (Some(Component::Prefix(a)), Some(Component::Prefix(b))) => {
                match (a.kind(), b.kind()) {
                    (Prefix::Disk(a), Prefix::VerbatimDisk(b)) => a.eq_ignore_ascii_case(&b),
                    (Prefix::UNC(a, b), Prefix::VerbatimUNC(c, d)) => {
                        os_str_eq_ignore_case(a, c) && os_str_eq_ignore_case(b, d)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        is_direct
            || path_eq_ignore_case(local, resolved)
            || (device_prefix
                && path_eq_ignore_case(local_parts.as_path(), resolved_parts.as_path()))
    }
    #[cfg(not(windows))]
    {
        is_direct
    }
}

#[cfg(any(windows, test))]
fn fold_utf16_iter(units: impl IntoIterator<Item = u16>) -> impl Iterator<Item = u32> {
    char::decode_utf16(units).flat_map(|decoded| {
        let (valid, surrogate) = match decoded {
            Ok(ch) => (Some(ch), None),
            Err(err) => (None, Some(u32::from(err.unpaired_surrogate()))),
        };
        valid
            .into_iter()
            .flat_map(char::to_lowercase)
            .flat_map(char::to_uppercase)
            .map(u32::from)
            .chain(surrogate)
    })
}

#[cfg(any(windows, test))]
fn fold_os_str(value: &std::ffi::OsStr, out: &mut Vec<u32>) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        out.extend(fold_utf16_iter(value.encode_wide()));
    }
    #[cfg(not(windows))]
    {
        for chunk in value.as_encoded_bytes().utf8_chunks() {
            out.extend(fold_utf16_iter(chunk.valid().encode_utf16()));
            out.extend(
                chunk
                    .invalid()
                    .iter()
                    .map(|byte| 0x0011_0100 + u32::from(*byte)),
            );
        }
    }
}

#[cfg(any(windows, test))]
fn os_str_eq_ignore_case(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        fold_utf16_iter(a.encode_wide()).eq(fold_utf16_iter(b.encode_wide()))
    }
    #[cfg(not(windows))]
    {
        let mut left = Vec::new();
        let mut right = Vec::new();
        fold_os_str(a, &mut left);
        fold_os_str(b, &mut right);
        left == right
    }
}

#[cfg(any(windows, test))]
fn folded_path_key(path: &Path) -> Vec<u32> {
    use std::path::{Component, Prefix};
    const ROOT: u32 = 0x0011_0000;
    const CUR: u32 = 0x0011_0001;
    const PARENT: u32 = 0x0011_0002;
    const NORMAL: u32 = 0x0011_0003;
    const PREFIX_VERBATIM: u32 = 0x0011_0004;
    const PREFIX_VERBATIM_UNC: u32 = 0x0011_0005;
    const PREFIX_VERBATIM_DISK: u32 = 0x0011_0006;
    const PREFIX_DEVICE_NS: u32 = 0x0011_0007;
    const PREFIX_UNC: u32 = 0x0011_0008;
    const PREFIX_DISK: u32 = 0x0011_0009;
    const PREFIX_SEP: u32 = 0x0011_000A;

    let mut key = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Verbatim(name) => {
                    key.push(PREFIX_VERBATIM);
                    fold_os_str(name, &mut key);
                }
                Prefix::VerbatimUNC(server, share) => {
                    key.push(PREFIX_VERBATIM_UNC);
                    fold_os_str(server, &mut key);
                    key.push(PREFIX_SEP);
                    fold_os_str(share, &mut key);
                }
                Prefix::VerbatimDisk(disk) => {
                    key.push(PREFIX_VERBATIM_DISK);
                    key.push(u32::from(disk.to_ascii_uppercase()));
                }
                Prefix::DeviceNS(device) => {
                    key.push(PREFIX_DEVICE_NS);
                    fold_os_str(device, &mut key);
                }
                Prefix::UNC(server, share) => {
                    key.push(PREFIX_UNC);
                    fold_os_str(server, &mut key);
                    key.push(PREFIX_SEP);
                    fold_os_str(share, &mut key);
                }
                Prefix::Disk(disk) => {
                    key.push(PREFIX_DISK);
                    key.push(u32::from(disk.to_ascii_uppercase()));
                }
            },
            Component::RootDir => key.push(ROOT),
            Component::CurDir => key.push(CUR),
            Component::ParentDir => key.push(PARENT),
            Component::Normal(part) => {
                key.push(NORMAL);
                fold_os_str(part, &mut key);
            }
        }
    }
    key
}

#[cfg(any(windows, test))]
fn component_eq_ignore_case(a: std::path::Component<'_>, b: std::path::Component<'_>) -> bool {
    use std::path::{Component, Prefix};
    match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => match (a.kind(), b.kind()) {
            (Prefix::Verbatim(a), Prefix::Verbatim(b))
            | (Prefix::DeviceNS(a), Prefix::DeviceNS(b)) => os_str_eq_ignore_case(a, b),
            (Prefix::VerbatimUNC(a_s, a_sh), Prefix::VerbatimUNC(b_s, b_sh))
            | (Prefix::UNC(a_s, a_sh), Prefix::UNC(b_s, b_sh)) => {
                os_str_eq_ignore_case(a_s, b_s) && os_str_eq_ignore_case(a_sh, b_sh)
            }
            (Prefix::VerbatimDisk(a), Prefix::VerbatimDisk(b))
            | (Prefix::Disk(a), Prefix::Disk(b)) => a.eq_ignore_ascii_case(&b),
            _ => false,
        },
        (Component::RootDir, Component::RootDir)
        | (Component::CurDir, Component::CurDir)
        | (Component::ParentDir, Component::ParentDir) => true,
        (Component::Normal(a), Component::Normal(b)) => os_str_eq_ignore_case(a, b),
        _ => false,
    }
}

#[cfg(any(windows, test))]
fn path_eq_ignore_case(a: &Path, b: &Path) -> bool {
    let mut left = a.components();
    let mut right = b.components();
    loop {
        match (left.next(), right.next()) {
            (Some(a), Some(b)) => {
                if !component_eq_ignore_case(a, b) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(any(windows, test))]
fn case_variant_prefix<'a>(path: &'a Path, prefix: &Path) -> Option<&'a Path> {
    let depth = path
        .components()
        .count()
        .checked_sub(prefix.components().count())?;
    path.ancestors()
        .nth(depth)
        .filter(|parent| *parent != prefix && path_eq_ignore_case(parent, prefix))
}

#[cfg(windows)]
fn same_windows_file(a: &Path, b: &Path) -> Option<bool> {
    let left = open_identity_handle(a, false)?;
    let right = open_identity_handle(b, false)?;
    // Hold both handles open until both IDs are read for BY_HANDLE_FILE_INFORMATION stability.
    Some(handle_identity(&left)? == handle_identity(&right)?)
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowsFileIdentity {
    Id128(u64, [u8; 16]),
    Id64(u32, u64),
}

#[cfg(any(windows, test))]
fn select_windows_identity(
    file_id: Option<(u64, [u8; 16])>,
    legacy: impl FnOnce() -> Option<(u32, u32, u32)>,
) -> Option<WindowsFileIdentity> {
    if let Some((volume, id)) = file_id.filter(|(_, id)| *id != [0; 16] && *id != [0xFF; 16]) {
        return Some(WindowsFileIdentity::Id128(volume, id));
    }
    let (volume, high, low) = legacy().filter(|(_, high, low)| {
        (*high != 0 || *low != 0) && (*high != u32::MAX || *low != u32::MAX)
    })?;
    Some(WindowsFileIdentity::Id64(
        volume,
        (u64::from(high) << 32) | u64::from(low),
    ))
}

#[cfg(windows)]
pub(crate) type FileIdentity = WindowsFileIdentity;

#[cfg(windows)]
fn by_handle_identity(file: &std::fs::File) -> Option<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The file owns the handle and the buffer matches BY_HANDLE_FILE_INFORMATION.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
    Some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

#[cfg(windows)]
fn open_identity_handle(path: &Path, require_file: bool) -> Option<std::fs::File> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES};

    let mut options = OpenOptions::new();
    options
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0);
    let file = options.open(path).ok()?;
    if require_file && !file.metadata().ok()?.is_file() {
        return None;
    }
    Some(file)
}

#[cfg(windows)]
fn handle_identity(file: &std::fs::File) -> Option<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

    fn file_id(file: &std::fs::File) -> Option<(u64, [u8; 16])> {
        let mut info = FILE_ID_INFO::default();
        // The file owns the handle and the buffer is sized for FileIdInfo.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .ok()?;
        Some((info.VolumeSerialNumber, info.FileId.Identifier))
    }

    // Fall back from FileIdInfo for FAT32, exFAT and SMB volumes.
    select_windows_identity(file_id(file), || by_handle_identity(file))
}

#[cfg(windows)]
fn path_identity(path: &Path, require_file: bool) -> Option<FileIdentity> {
    let file = open_identity_handle(path, require_file)?;
    handle_identity(&file)
}

#[cfg(windows)]
pub(crate) fn file_identity(path: &Path) -> Option<FileIdentity> {
    path_identity(path, true)
}

#[cfg(not(windows))]
pub(crate) type FileIdentity = (u64, u64);

#[cfg(unix)]
pub(crate) fn file_identity(path: &Path) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = path.metadata().ok()?;
    metadata
        .is_file()
        .then_some((metadata.dev(), metadata.ino()))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_identity(_: &Path) -> Option<FileIdentity> {
    None
}

#[cfg(windows)]
#[derive(Default)]
struct SeenPaths(HashMap<Vec<u32>, Vec<PathBuf>>);

#[cfg(windows)]
impl SeenPaths {
    fn insert(&mut self, path: PathBuf) -> bool {
        // Case variants share a bucket, but may name different files.
        let key = folded_path_key(&path);
        let paths = self.0.entry(key).or_default();
        if paths.iter().any(|other| same_path(other, &path)) {
            return false;
        }
        paths.push(path);
        true
    }
}

#[cfg(not(windows))]
type SeenPaths = std::collections::HashSet<PathBuf>;

fn local_path(path: &str) -> PathBuf {
    reqwest::Url::parse(path)
        .ok()
        .filter(|url| url.scheme() == "file")
        .and_then(|url| url.to_file_path().ok())
        .unwrap_or_else(|| PathBuf::from(path))
}

fn binding_paths(bindings: &HashMap<String, LibraryBinding>) -> Vec<BindingPath> {
    binding_paths_cancellable(bindings, &|| false).unwrap()
}

fn binding_paths_cancellable(
    bindings: &HashMap<String, LibraryBinding>,
    cancelled: &dyn Fn() -> bool,
) -> Option<Vec<BindingPath>> {
    let mut paths = Vec::with_capacity(bindings.len());
    for (path, binding) in bindings {
        if cancelled() {
            return None;
        }
        let resolved = resolved_path(&local_path(path));
        let wrong_type = binding.scope.is_some_and(|scope| {
            resolved.metadata().is_ok_and(|metadata| match scope {
                LibraryBindingScope::File => !metadata.is_file(),
                LibraryBindingScope::Folder => !metadata.is_dir(),
            })
        });
        if !wrong_type {
            paths.push((path.clone(), resolved, *binding));
        }
    }
    Some(paths)
}

fn bound_path_id(
    bindings: &[BindingPath],
    path: &str,
    live: impl Fn(i64) -> bool,
) -> Option<LibraryBinding> {
    let resolved = resolved_path(&local_path(path));
    bound_resolved_path(bindings, path, &resolved, live, resolved_path).map(|binding| binding.2)
}

fn bound_resolved_path<'a>(
    bindings: &'a [BindingPath],
    path: &str,
    resolved: &Path,
    live: impl Fn(i64) -> bool,
    mut resolve_parent: impl FnMut(&Path) -> PathBuf,
) -> Option<&'a BindingPath> {
    if bindings.is_empty() {
        return None;
    }
    let local = local_path(path);
    let best = |identity: &Path, exact: bool, ancestor: bool, resolve_parent: &mut _| {
        bindings
            .iter()
            .filter(|(_, prefix, binding)| {
                let matches = if binding.scope == Some(LibraryBindingScope::File) {
                    !ancestor && same_path(identity, prefix)
                } else if exact {
                    same_path(identity, prefix)
                } else {
                    path_starts_with(identity, prefix)
                };
                matches && live(binding.media_id)
            })
            .max_by_key(|(source, prefix, _)| {
                let source_path = local_path(source);
                (
                    prefix.components().count(),
                    local.starts_with(&source_path)
                        || exact
                            && same_directory_entry(&local, &source_path, &mut *resolve_parent),
                    std::cmp::Reverse(source.as_str()),
                )
            })
    };
    if local != resolved {
        if let Some(binding) = best(resolved, true, false, &mut resolve_parent) {
            return Some(binding);
        }
        let parents = local.ancestors().skip(1);
        // After '..', earlier lexical parents may be outside the actual route.
        let crossed_parent = parents.clone().find(|parent| parent.ends_with(".."));
        let resolved_parent = crossed_parent.map(&mut resolve_parent);
        let above = resolved_parent
            .as_deref()
            .filter(|parent| !parent.ends_with(".."))
            .into_iter()
            .flat_map(Path::ancestors);
        for parent in parents
            .take_while(|parent| Some(*parent) != crossed_parent)
            .chain(above)
        {
            let identity = resolve_parent(parent);
            if let Some(binding) = best(&identity, false, true, &mut resolve_parent) {
                if !path_starts_with(resolved, &binding.1) {
                    return Some(binding);
                }
                break;
            }
        }
    }
    best(resolved, false, false, &mut resolve_parent)
}

#[derive(Clone, Copy)]
pub(crate) struct EpisodeBinding<'a> {
    offset: i64,
    file_source: Option<&'a str>,
}

fn episode_binding<'a>(
    (source, path, binding): &'a BindingPath,
    resolved: &Path,
) -> EpisodeBinding<'a> {
    EpisodeBinding {
        offset: binding.episode_offset,
        file_source: (binding.scope != Some(LibraryBindingScope::Folder)
            && same_path(path, resolved))
        .then_some(source),
    }
}

pub(crate) struct BindingPaths(Vec<BindingPath>);

impl BindingPaths {
    pub(crate) fn new(bindings: &HashMap<String, LibraryBinding>) -> Self {
        Self(binding_paths(bindings))
    }

    pub(crate) fn bound_match<'a>(
        &self,
        matchers: &'a [Matcher],
        path: &str,
    ) -> Option<(&'a Matcher, EpisodeBinding<'_>)> {
        let resolved = resolved_path(&local_path(path));
        match_bound_path(matchers, &self.0, path, &resolved, resolved_path)
            .map(|(matcher, binding)| (matcher, episode_binding(binding, &resolved)))
    }
}

fn match_bound_path<'a, 'b>(
    matchers: &'a [Matcher],
    bindings: &'b [BindingPath],
    path: &str,
    resolved: &Path,
    resolve_parent: impl FnMut(&Path) -> PathBuf,
) -> Option<(&'a Matcher, &'b BindingPath)> {
    let binding = bound_resolved_path(
        bindings,
        path,
        resolved,
        |id| matchers.iter().any(|m| m.media_id == id),
        resolve_parent,
    )?;
    let matched = matchers.iter().find(|m| m.media_id == binding.2.media_id)?;
    Some((matched, binding))
}

/// A file offset belongs to the saved filename, even when a player reports its target.
pub(crate) fn resolve_bound_episode(
    matched: &Matcher,
    candidates: &[&str],
    binding: Option<EpisodeBinding<'_>>,
) -> Option<i64> {
    let episode = if let Some(source) = binding.and_then(|binding| binding.file_source) {
        let stem = crate::recognize::basename(source);
        crate::recognize::resolve_file_playback_episode(matched, &stem, candidates)
    } else if binding.is_some() && matched.episodes != Some(1) {
        if candidates.first().is_some_and(|candidate| {
            crate::recognize::excluded_playback_release(matched, candidate)
        }) {
            return None;
        }
        candidates
            .iter()
            .find_map(|candidate| resolve_playback_episode(matched, &[*candidate], true))
    } else {
        resolve_playback_episode(matched, candidates, binding.is_some())
    };
    episode?
        .checked_add(binding.map_or(0, |b| b.offset))
        .filter(|episode| {
            *episode > 0
                && matched
                    .episodes
                    .filter(|total| *total > 0)
                    .is_none_or(|total| *episode <= total)
        })
}

#[derive(Clone)]
struct CachedMatch {
    resolved: PathBuf,
    binding: Option<LibraryBinding>,
    media_id: Option<i64>,
    matched: Option<String>,
    episode: Option<i64>,
}

#[derive(Clone, Default)]
pub struct ScanCache {
    matchers: Weak<Vec<Matcher>>,
    bindings: Vec<BindingPath>,
    year: i32,
    files: Arc<HashMap<String, CachedMatch>>,
    #[cfg(test)]
    recognized: usize,
}

impl ScanCache {
    #[cfg(test)]
    pub(crate) fn recognized_count(&self) -> usize {
        self.recognized
    }

    #[cfg(test)]
    pub(crate) fn scan(
        &mut self,
        folders: &[String],
        matchers: &Arc<Vec<Matcher>>,
        bindings: &HashMap<String, LibraryBinding>,
    ) -> LibraryScan {
        self.scan_cancellable(folders, matchers, bindings, &|| false)
            .unwrap()
    }

    pub(crate) fn scan_cancellable(
        &mut self,
        folders: &[String],
        matchers: &Arc<Vec<Matcher>>,
        bindings: &HashMap<String, LibraryBinding>,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<LibraryScan> {
        if cancelled() {
            return None;
        }
        let mut bindings = binding_paths_cancellable(bindings, cancelled)?;
        bindings.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let same_matchers = self
            .matchers
            .upgrade()
            .is_some_and(|previous| Arc::ptr_eq(&previous, matchers));
        // Recent years are release metadata.
        let year = chrono::Utc::now().year();
        if !same_matchers || self.bindings != bindings || self.year != year {
            self.files = Default::default();
        }
        self.matchers = Arc::downgrade(matchers);
        self.bindings = bindings;
        self.year = year;
        self.scan_paths(folders, matchers, cancelled)
    }

    fn scan_paths(
        &mut self,
        folders: &[String],
        matchers: &[Matcher],
        cancelled: &dyn Fn() -> bool,
    ) -> Option<LibraryScan> {
        let mut paths = HashMap::<String, bool>::new();
        let mut unreadable = Vec::new();
        let scopes: Vec<_> = self
            .bindings
            .iter()
            .filter(|(_, _, binding)| matchers.iter().any(|m| m.media_id == binding.media_id))
            .map(|(source, resolved, binding)| {
                (local_path(source), resolved.as_path(), binding.scope)
            })
            .collect();
        for folder in folders {
            collect_videos(
                &local_path(folder),
                0,
                &scopes,
                |path, direct| *paths.entry(path).or_default() |= direct,
                &mut unreadable,
                cancelled,
            )?;
        }

        let mut candidates = Vec::with_capacity(paths.len());
        let mut retained = HashMap::with_capacity(paths.len());
        let mut parents = HashMap::<PathBuf, PathBuf>::new();
        for (path, direct_from_root) in paths {
            if cancelled() {
                return None;
            }
            let local = Path::new(&path);
            let resolved = resolved_path(local);
            let direct = is_direct_path(local, &resolved);
            let mut resolve_parent = |parent: &Path| {
                if let Some(resolved) = parents.get(parent) {
                    return resolved.clone();
                }
                let resolved = resolved_path(parent);
                parents.insert(parent.to_path_buf(), resolved.clone());
                resolved
            };
            let bound = match_bound_path(
                matchers,
                &self.bindings,
                &path,
                &resolved,
                &mut resolve_parent,
            );
            let binding = bound.map(|(_, binding)| binding.2);
            let explicit = bound.is_some_and(|(_, (source, _, _))| {
                same_directory_entry(local, &local_path(source), resolve_parent)
            });
            let cached = self
                .files
                .get(&path)
                .filter(|cached| cached.resolved == resolved && cached.binding == binding)
                .cloned();
            let recognized = cached.unwrap_or_else(|| {
                #[cfg(test)]
                {
                    self.recognized += 1;
                }
                let base = local
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("");
                let matched = bound
                    .map(|(m, _)| m)
                    .or_else(|| match_file_stem(matchers, base));
                let episode = matched.and_then(|m| {
                    resolve_bound_episode(
                        m,
                        &[base],
                        bound.map(|(_, binding)| episode_binding(binding, &resolved)),
                    )
                });
                CachedMatch {
                    resolved,
                    binding,
                    media_id: matched.map(|m| m.media_id),
                    matched: matched.map(|m| m.display.clone()),
                    episode,
                }
            });
            let quality = (
                binding.is_some(),
                explicit,
                recognized.episode.is_some(),
                recognized.media_id.is_some(),
                direct,
                direct_from_root,
            );
            candidates.push((std::cmp::Reverse(quality), path.clone()));
            retained.insert(path, recognized);
        }
        // Choose the most useful path to each file before sorting the display.
        candidates.sort_unstable();
        let mut seen = SeenPaths::default();
        let mut files = Vec::with_capacity(candidates.len());
        for (_, path) in candidates {
            if cancelled() {
                return None;
            }
            let recognized = &retained[&path];
            if seen.insert(recognized.resolved.clone()) {
                files.push(LibraryFile {
                    path,
                    media_id: recognized.media_id,
                    matched: recognized.matched.clone(),
                    episode: recognized.episode,
                    bound: recognized.binding.is_some(),
                });
            }
        }
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        self.files = Arc::new(retained);
        Some(LibraryScan { files, unreadable })
    }
}

#[cfg(test)]
fn scan_paths(
    folders: &[String],
    matchers: &[Matcher],
    bindings: &HashMap<String, LibraryBinding>,
) -> LibraryScan {
    ScanCache {
        bindings: binding_paths(bindings),
        ..Default::default()
    }
    .scan_paths(folders, matchers, &|| false)
    .unwrap()
}

fn collect_videos(
    root: &Path,
    depth: usize,
    binding_scopes: &[(PathBuf, &Path, Option<LibraryBindingScope>)],
    mut visit_video: impl FnMut(String, bool),
    unreadable: &mut Vec<UnreadableFolder>,
    cancelled: &dyn Fn() -> bool,
) -> Option<()> {
    if cancelled() {
        return None;
    }
    let resolved_root = resolved_path(root);
    let mut pending =
        std::collections::VecDeque::from([(root.to_path_buf(), depth, Vec::new(), None)]);
    let mut visited = HashMap::<_, SeenPaths>::new();
    while let Some((dir, depth, mut ancestors, parent_scope)) = pending.pop_front() {
        if cancelled() {
            return None;
        }
        let resolved = if dir == root {
            resolved_root.clone()
        } else {
            resolved_path(&dir)
        };
        if ancestors
            .iter()
            .any(|parent: &PathBuf| same_path(parent, &resolved))
        {
            continue;
        }
        if depth > MAX_DEPTH {
            unreadable.push(UnreadableFolder {
                path: dir.to_string_lossy().into_owned(),
                error: format!("scan stopped at the maximum depth of {MAX_DEPTH} folders"),
            });
            continue;
        }
        // A resolved ancestor's binding can apply even after a link leaves that folder.
        let resolved_scope = binding_scopes
            .iter()
            .enumerate()
            .filter(|(_, (_, path, scope))| {
                *scope != Some(LibraryBindingScope::File) && path_starts_with(&resolved, path)
            })
            .max_by_key(|(_, (_, path, _))| path.components().count())
            .map(|(index, _)| index)
            .or(parent_scope);
        let lexical_scope: Vec<_> = binding_scopes
            .iter()
            .enumerate()
            .filter(|(_, (source, _, _))| {
                path_starts_with(&dir, source) || path_starts_with(source, &dir)
            })
            .map(|(index, _)| index)
            .collect();
        let direct = resolved
            .strip_prefix(&resolved_root)
            .is_ok_and(|relative| dir.strip_prefix(root).is_ok_and(|local| local == relative));
        if !visited
            .entry((lexical_scope, resolved_scope, direct))
            .or_default()
            .insert(resolved.clone())
        {
            continue;
        }
        ancestors.push(resolved);
        let read = match std::fs::read_dir(&dir) {
            Ok(read) => read,
            Err(error) => {
                unreadable.push(UnreadableFolder {
                    path: dir.to_string_lossy().into_owned(),
                    error: error.to_string(),
                });
                continue;
            }
        };
        let mut entries = Vec::new();
        for entry in read {
            if cancelled() {
                return None;
            }
            match entry {
                Ok(entry) => entries.push(entry),
                Err(error) => unreadable.push(UnreadableFolder {
                    path: dir.to_string_lossy().into_owned(),
                    error: error.to_string(),
                }),
            }
        }
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if cancelled() {
                return None;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let (file_type, followed_link) = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => (Ok(kind), false),
                _ => (followed_file_type(&path), true),
            };
            let file_type = match file_type {
                Ok(kind) => kind,
                Err(error) => {
                    unreadable.push(UnreadableFolder {
                        path: path.to_string_lossy().into_owned(),
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            if file_type.is_dir() {
                pending.push_back((path, depth + 1, ancestors.clone(), resolved_scope));
            } else if file_type.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| VIDEO_EXTS.contains(&e.to_lowercase().as_str()))
                    .unwrap_or(false)
            {
                // Lossy paths cannot be reopened reliably and may collide.
                match path.to_str() {
                    Some(p) => visit_video(p.to_owned(), direct && !followed_link),
                    None => log::warn!(
                        "library scan skipping non UTF-8 file: {}",
                        path.to_string_lossy()
                    ),
                }
            }
        }
    }
    Some(())
}

fn followed_file_type(path: &std::path::Path) -> std::io::Result<std::fs::FileType> {
    std::fs::metadata(path).map(|metadata| metadata.file_type())
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::add_folder;
    use super::scan_paths;
    use crate::db::Db;
    #[cfg(windows)]
    use std::collections::HashMap;

    fn cache_folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kurisu-cache-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_cached_show(db: &Db, id: i64, title: &str, episodes: i64, status: &str) {
        db.upsert_media(&crate::models::Media {
            id,
            title_english: Some(title.into()),
            episodes: Some(episodes),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: id,
            status: status.into(),
            ..Default::default()
        })
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn folder_binding_covers_outbound_file_links_for_library_and_playback() {
        use super::LibraryBindingScope::{File, Folder};
        use std::os::unix::fs::symlink;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        seed_cached_show(&db, 6, "Another Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let dir = cache_folder("outbound-alias");
        let folder = dir.join("show");
        std::fs::create_dir(&folder).unwrap();
        let target = dir.join("outside.mkv");
        let linked = folder.join("Episode 13.mkv");
        let regular = folder.join("Episode 14.mkv");
        std::fs::write(&target, []).unwrap();
        std::fs::write(&regular, []).unwrap();
        symlink(&target, &linked).unwrap();
        let directory_alias = dir.join("alias");
        symlink(&folder, &directory_alias).unwrap();
        symlink(&folder, folder.join("loop")).unwrap();
        let url = reqwest::Url::from_directory_path(&directory_alias).unwrap();
        super::bind_scoped_path(&db, url.as_str(), Folder, 5, -12, None).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let scan = scan_paths(&[folder.to_str().unwrap().into()], &matchers, &bindings);
        let url = reqwest::Url::from_file_path(directory_alias.join("Episode 13.mkv")).unwrap();
        let playback = super::BindingPaths::new(&bindings)
            .bound_match(&matchers, url.as_str())
            .map(|(matched, binding)| {
                (
                    matched.media_id,
                    super::resolve_bound_episode(matched, &["Episode 13.mkv"], Some(binding)),
                )
            });
        let details = super::effective_binding(&db, linked.to_str().unwrap(), &matchers).unwrap();
        let nested = folder.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let dotted = nested.join("../Episode 13.mkv");
        let dotted_details =
            super::effective_binding(&db, dotted.to_str().unwrap(), &matchers).unwrap();
        let outside = super::effective_binding(&db, target.to_str().unwrap(), &matchers).unwrap();
        let outside_alias = dir.join("unbound.mkv");
        symlink(&target, &outside_alias).unwrap();
        let dotted_outside = folder.join("../unbound.mkv");
        let dotted_outside_binding =
            super::effective_binding(&db, dotted_outside.to_str().unwrap(), &matchers).unwrap();
        super::bind_scoped_path(&db, linked.to_str().unwrap(), File, 6, -11, None).unwrap();
        let override_binding = super::effective_binding(&db, url.as_str(), &matchers).unwrap();
        let exact_target =
            super::effective_binding(&db, target.to_str().unwrap(), &matchers).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(scan.unreadable.is_empty());
        assert_eq!(
            scan.files
                .iter()
                .map(|f| (f.media_id, f.episode, f.bound))
                .collect::<Vec<_>>(),
            [(Some(5), Some(1), true), (Some(5), Some(2), true)]
        );
        assert_eq!(playback, Some((5, Some(1))));
        assert_eq!(dotted_details, details);
        assert_eq!(
            details,
            Some(super::LibraryBinding {
                media_id: 5,
                episode_offset: -12,
                scope: Some(Folder),
            })
        );
        assert_eq!(outside, None);
        assert_eq!(dotted_outside_binding, None);
        assert_eq!(
            override_binding,
            Some(super::LibraryBinding {
                media_id: 6,
                episode_offset: -11,
                scope: Some(File),
            })
        );
        assert_eq!(exact_target, override_binding);
    }

    #[test]
    fn saved_bindings_accept_legacy_ids_and_persist_episode_offsets() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.set_setting(
            super::BINDINGS_KEY,
            r#"{"/anime/first":1,"/anime/second":{"media_id":2,"episode_offset":-12}}"#,
        )
        .unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        assert_eq!(bindings["/anime/first"], 1.into());
        assert_eq!(bindings["/anime/second"].episode_offset, -12);
        assert_eq!(super::binding_revision(&db).unwrap(), 0);
        super::bind_path(&db, "/anime/first", 1, 3).unwrap();
        assert_eq!(super::binding_revision(&db).unwrap(), 1);
        assert_eq!(
            super::binding_for_exact(&db, "/anime/first")
                .unwrap()
                .unwrap()
                .episode_offset,
            3
        );
        assert_eq!(
            super::get_bindings(&db).unwrap()["/anime/second"].episode_offset,
            -12
        );
        assert!(super::bind_path(&db, "/anime/first", 1, i64::MAX).is_err());
        assert_eq!(super::binding_revision(&db).unwrap(), 1);
        super::unbind_media(&db, 1).unwrap();
        assert_eq!(super::binding_revision(&db).unwrap(), 2);
        assert_eq!(super::get_bindings(&db).unwrap().len(), 1);
    }

    #[test]
    fn unicode_case_variant_paths_share_folded_key() {
        use std::path::Path;

        for (left, right) in [
            ("/anime/Café/Ep01.mkv", "/anime/café/ep01.mkv"),
            ("/anime/Café/", "/anime/café"),
            ("/anime/./Café//Ep01.mkv", "/anime/café/ep01.mkv"),
            ("/anime/ÜBER/Ep01.mkv", "/anime/über/ep01.mkv"),
            ("/anime/Straße/Ep01.mkv", "/anime/straße/ep01.mkv"),
            ("/anime/ẞ/Ep01.mkv", "/anime/ß/ep01.mkv"),
            ("/anime/Привет/Ep01.mkv", "/anime/привет/ep01.mkv"),
            ("/anime/ΟΣ/Ep01.mkv", "/anime/ος/ep01.mkv"),
            ("/anime/ΟΣ/Ep01.mkv", "/anime/Οσ/ep01.mkv"),
            ("/anime/\u{212A}/Ep01.mkv", "/anime/k/ep01.mkv"),
            ("/anime/\u{017F}/Ep01.mkv", "/anime/S/ep01.mkv"),
            ("/anime/\u{00B5}/Ep01.mkv", "/anime/\u{039C}/ep01.mkv"),
            ("/anime/\u{10400}/Ep01.mkv", "/anime/\u{10428}/ep01.mkv"),
        ] {
            let left = Path::new(left);
            let right = Path::new(right);
            assert_eq!(
                super::folded_path_key(left),
                super::folded_path_key(right),
                "{left:?} vs {right:?}"
            );
            assert!(super::path_eq_ignore_case(left, right));
        }

        for (left, right) in [
            ("/anime/Café/Ep01.mkv", "/anime/Cafe/Ep01.mkv"),
            ("/anime/über/Ep01.mkv", "/anime/uber/Ep01.mkv"),
            ("/anime/\u{0130}/Ep01.mkv", "/anime/I/Ep01.mkv"),
            ("/ab/c", "/a/bc"),
        ] {
            let left = Path::new(left);
            let right = Path::new(right);
            assert_ne!(super::folded_path_key(left), super::folded_path_key(right));
            assert!(!super::path_eq_ignore_case(left, right));
        }

        assert_eq!(
            super::case_variant_prefix(Path::new("/anime/Café/Ep01.mkv"), Path::new("/anime/café")),
            Some(Path::new("/anime/Café"))
        );
        assert_eq!(
            super::case_variant_prefix(
                Path::new("/anime/Café/Ep01.mkv"),
                Path::new("/anime/café/")
            ),
            Some(Path::new("/anime/Café"))
        );
        assert_eq!(
            super::case_variant_prefix(
                Path::new("/anime/Café/./Ep01.mkv"),
                Path::new("/anime/café/")
            ),
            Some(Path::new("/anime/Café"))
        );
        assert_eq!(
            super::case_variant_prefix(Path::new("/anime/café/Ep01.mkv"), Path::new("/anime/café")),
            None
        );
        assert_eq!(
            super::case_variant_prefix(Path::new("/anime/Cafe/Ep01.mkv"), Path::new("/anime/café")),
            None
        );

        let upper_with_surrogate: Vec<u32> = super::fold_utf16_iter([0xD800, 'É' as u16]).collect();
        let lower_with_surrogate: Vec<u32> = super::fold_utf16_iter([0xD800, 'é' as u16]).collect();
        let other_surrogate: Vec<u32> = super::fold_utf16_iter([0xD801, 'é' as u16]).collect();
        let replacement_char: Vec<u32> = super::fold_utf16_iter([0xFFFD, 'é' as u16]).collect();
        assert_eq!(upper_with_surrogate, lower_with_surrogate);
        assert_ne!(lower_with_surrogate, other_surrogate);
        assert_ne!(lower_with_surrogate, replacement_char);

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let upper = Path::new(OsStr::from_bytes(b"/anime/Caf\xc3\xa9-\xff"));
            let lower = Path::new(OsStr::from_bytes(b"/anime/caf\xc3\xa9-\xff"));
            let other = Path::new(OsStr::from_bytes(b"/anime/caf\xc3\xa9-\xfe"));
            let replaced = Path::new("/anime/café-\u{FFFD}");
            assert_eq!(super::folded_path_key(upper), super::folded_path_key(lower));
            assert!(super::path_eq_ignore_case(upper, lower));
            assert_ne!(super::folded_path_key(lower), super::folded_path_key(other));
            assert!(!super::path_eq_ignore_case(lower, other));
            assert_ne!(
                super::folded_path_key(lower),
                super::folded_path_key(replaced)
            );
            assert!(!super::path_eq_ignore_case(lower, replaced));
        }

        #[cfg(windows)]
        {
            for (left, right) in [
                (r"C:\Anime\Café", "c:/anime/café/"),
                (r"\\?\C:\Anime\Café", r"\\?\c:\anime\café\"),
                (r"\\Server\Share\Café", "//server/share/café/"),
            ] {
                let left = Path::new(left);
                let right = Path::new(right);
                assert_eq!(super::folded_path_key(left), super::folded_path_key(right));
                assert!(super::path_eq_ignore_case(left, right));
            }
            assert_eq!(
                super::case_variant_prefix(
                    Path::new(r"C:\Anime\Café\Ep01.mkv"),
                    Path::new("C:/Anime/café/")
                ),
                Some(Path::new(r"C:\Anime\Café"))
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_aliases_match_legacy_keys_and_deduplicate_scans() {
        for (index, (folder_name, alias_name)) in [("Season", "sEaSoN"), ("Café", "café")]
            .into_iter()
            .enumerate()
        {
            let root = cache_folder(&format!("case-alias-{index}"));
            let folder = root.join(folder_name);
            let alias = root.join(alias_name);
            std::fs::create_dir(&folder).unwrap();
            if !alias.is_dir() {
                std::fs::remove_dir_all(root).unwrap();
                continue;
            }
            let file = folder.join("Ep01.mkv");
            std::fs::write(&file, []).unwrap();
            let missing = alias.join("Ep02.mkv");
            let url = reqwest::Url::from_file_path(&alias).unwrap().to_string();
            let db = Db::open(std::path::Path::new(":memory:")).unwrap();
            seed_cached_show(&db, 1, "First Show", 12, "CURRENT");
            db.set_setting(
                super::BINDINGS_KEY,
                &serde_json::json!({ (url): 1 }).to_string(),
            )
            .unwrap();
            for path in [folder.as_path(), &folder.canonicalize().unwrap()] {
                assert_eq!(
                    super::binding_for_exact(&db, path.to_str().unwrap()).unwrap(),
                    Some(1.into())
                );
            }
            assert_eq!(
                super::effective_binding(
                    &db,
                    missing.to_str().unwrap(),
                    &crate::recognize::build_matchers(&db)
                )
                .unwrap(),
                Some(1.into())
            );
            add_folder(&db, folder.to_str().unwrap()).unwrap();
            assert!(add_folder(&db, alias.to_str().unwrap()).is_err());
            let folders = [
                folder.to_str().unwrap().into(),
                alias.to_str().unwrap().into(),
            ];
            let scan = scan_paths(
                &folders,
                &crate::recognize::build_matchers(&db),
                &super::get_bindings(&db).unwrap(),
            );
            assert!(scan.unreadable.is_empty());
            assert_eq!(scan.files.len(), 1);
            assert_eq!(scan.files[0].media_id, Some(1));
            super::bind_path(&db, folder.to_str().unwrap(), 1, 2).unwrap();
            assert_eq!(super::get_bindings(&db).unwrap().len(), 1);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn scan_cache_refreshes_case_variant_bindings_after_a_file_is_replaced() {
        let root = cache_folder("case-cache");
        let upper = root.join("Ep01.mkv");
        let lower = root.join("ep01.mkv");
        std::fs::write(&lower, []).unwrap();
        if let Err(error) = std::fs::hard_link(&lower, &upper) {
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "First Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let folders = [root.to_str().unwrap().into()];
        let bindings = HashMap::from([(lower.to_str().unwrap().into(), 1.into())]);
        let mut cache = super::ScanCache::default();
        let scan = cache.scan(&folders, &matchers, &bindings);
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].path, upper.to_str().unwrap());
        assert!(scan.files[0].bound);

        std::fs::remove_file(&upper).unwrap();
        std::fs::write(&upper, []).unwrap();
        let scan = cache.scan(&folders, &matchers, &bindings);
        assert_eq!(scan.files.len(), 2);
        assert_eq!(scan.files[0].path, upper.to_str().unwrap());
        assert!(!scan.files[0].bound);
        assert!(scan.files[1].bound);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_identity_prefers_file_id_info_and_falls_back_to_legacy_handle_id() {
        let mut id128 = [0u8; 16];
        id128[0] = 7;
        assert_eq!(
            super::select_windows_identity(Some((9, id128)), || panic!(
                "fallback must not run when FileIdInfo succeeds"
            )),
            Some(super::WindowsFileIdentity::Id128(9, id128))
        );
        assert_eq!(
            super::select_windows_identity(None, || Some((11, 2, 3))),
            Some(super::WindowsFileIdentity::Id64(11, (2u64 << 32) | 3))
        );
        assert_eq!(
            super::select_windows_identity(Some((9, [0; 16])), || Some((11, 0, 5))),
            Some(super::WindowsFileIdentity::Id64(11, 5))
        );
        assert_eq!(
            super::select_windows_identity(None, || Some((11, 0, 0))),
            None
        );
        assert_eq!(
            super::select_windows_identity(Some((9, [0xFF; 16])), || Some((11, 0, 5))),
            Some(super::WindowsFileIdentity::Id64(11, 5))
        );
        assert_eq!(
            super::select_windows_identity(Some((9, [0xFF; 16])), || {
                Some((11, u32::MAX, u32::MAX))
            }),
            None
        );
        assert_eq!(
            super::select_windows_identity(None, || Some((11, u32::MAX, u32::MAX))),
            None
        );
        let mut partial_ff = [0xFFu8; 16];
        partial_ff[15] = 0xFE;
        assert_eq!(
            super::select_windows_identity(Some((9, partial_ff)), || panic!(
                "fallback must not run for valid non-sentinel FileIdInfo"
            )),
            Some(super::WindowsFileIdentity::Id128(9, partial_ff))
        );
        assert_eq!(
            super::select_windows_identity(None, || Some((11, u32::MAX, 0))),
            Some(super::WindowsFileIdentity::Id64(
                11,
                u64::from(u32::MAX) << 32
            ))
        );
        assert_eq!(
            super::select_windows_identity(None, || Some((11, 0, u32::MAX))),
            Some(super::WindowsFileIdentity::Id64(11, u64::from(u32::MAX)))
        );
        assert_eq!(super::select_windows_identity(None, || None), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_file_identity_rejects_directories_and_identifies_files() {
        let dir = cache_folder("win-file-id");
        let file = dir.join("Show - 01.mkv");
        let other = dir.join("Show - 02.mkv");
        let missing = dir.join("Missing.mkv");
        std::fs::write(&file, b"a").unwrap();
        std::fs::write(&other, b"b").unwrap();

        let dir_id = super::file_identity(&dir);
        let file_id = super::file_identity(&file);
        let other_id = super::file_identity(&other);
        let same_dir = super::same_windows_file(&dir, &dir);
        let same_file = super::same_windows_file(&file, &file);
        let distinct_files = super::same_windows_file(&file, &other);
        let missing_left = super::same_windows_file(&missing, &file);
        let missing_right = super::same_windows_file(&file, &missing);
        let held = std::fs::File::open(&file).unwrap();
        let same_while_held = super::same_windows_file(&file, &file);
        drop(held);
        let legacy_a = super::select_windows_identity(None, || {
            super::by_handle_identity(&std::fs::File::open(&file).unwrap())
        });
        let legacy_b = super::select_windows_identity(None, || {
            super::by_handle_identity(&std::fs::File::open(&file).unwrap())
        });
        let legacy_other = super::select_windows_identity(None, || {
            super::by_handle_identity(&std::fs::File::open(&other).unwrap())
        });
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(dir_id, None, "directories must not have a file identity");
        assert!(file_id.is_some());
        assert_ne!(file_id, other_id);
        assert_eq!(same_dir, Some(true));
        assert_eq!(same_file, Some(true));
        assert_eq!(distinct_files, Some(false));
        assert_eq!(missing_left, None);
        assert_eq!(missing_right, None);
        assert_eq!(same_while_held, Some(true));
        assert!(legacy_a.is_some());
        assert_eq!(legacy_a, legacy_b);
        assert_ne!(legacy_a, legacy_other);
    }
}
