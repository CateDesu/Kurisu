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
) -> Result<()> {
    store_binding(
        db,
        path,
        LibraryBinding {
            media_id,
            episode_offset,
            scope: Some(scope),
        },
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
    )
}

fn store_binding(db: &Db, path: &str, binding: LibraryBinding) -> Result<()> {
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
    bindings.retain(|saved, _| !same_path(&resolved_path(&local_path(saved)), &resolved));
    bindings.insert(path.to_string(), binding);
    db.set_setting(BINDINGS_KEY, &serde_json::to_string(&bindings)?)
}

pub fn unbind_media(db: &Db, media_id: i64) -> Result<()> {
    let _guard = BINDINGS_LOCK.lock();
    let mut bindings = get_bindings(db)?;
    bindings.retain(|_, binding| binding.media_id != media_id);
    db.set_setting(BINDINGS_KEY, &serde_json::to_string(&bindings)?)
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

fn binding_paths(bindings: &std::collections::HashMap<String, LibraryBinding>) -> Vec<BindingPath> {
    bindings
        .iter()
        .filter_map(|(path, binding)| {
            let resolved = resolved_path(&local_path(path));
            let wrong_type = binding.scope.is_some_and(|scope| {
                resolved.metadata().is_ok_and(|metadata| match scope {
                    LibraryBindingScope::File => !metadata.is_file(),
                    LibraryBindingScope::Folder => !metadata.is_dir(),
                })
            });
            (!wrong_type).then(|| (path.clone(), resolved, *binding))
        })
        .collect()
}

#[cfg(test)]
fn bound_live(
    bindings: &std::collections::HashMap<String, i64>,
    path: &str,
    live: impl Fn(i64) -> bool,
) -> Option<i64> {
    let bindings = bindings
        .iter()
        .map(|(path, id)| (path.clone(), (*id).into()))
        .collect();
    bound_path_id(&binding_paths(&bindings), path, live).map(|b| b.media_id)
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

pub(crate) struct BindingPaths(Vec<BindingPath>);

impl BindingPaths {
    pub(crate) fn new(bindings: &HashMap<String, LibraryBinding>) -> Self {
        Self(binding_paths(bindings))
    }

    pub(crate) fn bound_match<'a>(
        &self,
        matchers: &'a [Matcher],
        path: &str,
    ) -> Option<(&'a Matcher, LibraryBinding)> {
        match_bound_path(
            matchers,
            &self.0,
            path,
            &resolved_path(&local_path(path)),
            resolved_path,
        )
        .map(|(matcher, binding)| (matcher, binding.2))
    }
}

#[cfg(test)]
pub(crate) fn bound_match<'a>(
    matchers: &'a [Matcher],
    bindings: &std::collections::HashMap<String, LibraryBinding>,
    path: &str,
) -> Option<(&'a Matcher, LibraryBinding)> {
    BindingPaths::new(bindings).bound_match(matchers, path)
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

/// Bound candidates start with the filename used by Library.
pub(crate) fn resolve_bound_episode(
    matched: &Matcher,
    candidates: &[&str],
    binding: Option<LibraryBinding>,
) -> Option<i64> {
    let episode = if binding.is_some() && matched.episodes != Some(1) {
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
        .checked_add(binding.map_or(0, |b| b.episode_offset))
        .filter(|episode| {
            *episode > 0
                && matched
                    .episodes
                    .filter(|total| *total > 0)
                    .is_none_or(|total| *episode <= total)
        })
}

struct CachedMatch {
    resolved: PathBuf,
    binding: Option<LibraryBinding>,
    media_id: Option<i64>,
    matched: Option<String>,
    episode: Option<i64>,
}

#[derive(Default)]
pub struct ScanCache {
    matchers: Weak<Vec<Matcher>>,
    bindings: Vec<BindingPath>,
    year: i32,
    files: HashMap<String, CachedMatch>,
    #[cfg(test)]
    recognized: usize,
}

impl ScanCache {
    #[cfg(test)]
    pub(crate) fn recognized_count(&self) -> usize {
        self.recognized
    }

    /// Call from spawn_blocking.
    pub(crate) fn scan(
        &mut self,
        folders: &[String],
        matchers: &Arc<Vec<Matcher>>,
        bindings: &HashMap<String, LibraryBinding>,
    ) -> LibraryScan {
        let mut bindings = binding_paths(bindings);
        bindings.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let same_matchers = self
            .matchers
            .upgrade()
            .is_some_and(|previous| Arc::ptr_eq(&previous, matchers));
        // Recent years are release metadata.
        let year = chrono::Utc::now().year();
        if !same_matchers || self.bindings != bindings || self.year != year {
            self.files.clear();
        }
        self.matchers = Arc::downgrade(matchers);
        self.bindings = bindings;
        self.year = year;
        self.scan_paths(folders, matchers)
    }

    fn scan_paths(&mut self, folders: &[String], matchers: &[Matcher]) -> LibraryScan {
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
            );
        }

        let mut candidates = Vec::with_capacity(paths.len());
        let mut retained = HashMap::with_capacity(paths.len());
        let mut parents = HashMap::<PathBuf, PathBuf>::new();
        for (path, direct_from_root) in paths {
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
                .remove(&path)
                .filter(|cached| cached.resolved == resolved && cached.binding == binding);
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
                let episode = matched.and_then(|m| resolve_bound_episode(m, &[base], binding));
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
        self.files = retained;
        LibraryScan { files, unreadable }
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
    .scan_paths(folders, matchers)
}

fn collect_videos(
    root: &Path,
    depth: usize,
    binding_scopes: &[(PathBuf, &Path, Option<LibraryBindingScope>)],
    mut visit_video: impl FnMut(String, bool),
    unreadable: &mut Vec<UnreadableFolder>,
) {
    let resolved_root = resolved_path(root);
    let mut pending =
        std::collections::VecDeque::from([(root.to_path_buf(), depth, Vec::new(), None)]);
    let mut visited = HashMap::<_, SeenPaths>::new();
    while let Some((dir, depth, mut ancestors, parent_scope)) = pending.pop_front() {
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
}

#[cfg(test)]
thread_local! {
    static TRAVERSAL_METADATA_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn followed_file_type(path: &std::path::Path) -> std::io::Result<std::fs::FileType> {
    #[cfg(test)]
    TRAVERSAL_METADATA_READS.set(TRAVERSAL_METADATA_READS.get() + 1);
    std::fs::metadata(path).map(|metadata| metadata.file_type())
}

#[cfg(test)]
mod tests {
    use super::{add_folder, bound_live, folders_overlap, get_folders, scan_paths};
    use crate::db::Db;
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

    #[test]
    fn traversal_preserves_sorted_order_and_filters_hidden_and_nonvideo_files() {
        let dir = cache_folder("traversal-order");
        for folder in ["b-dir", "a-dir", "nested.mkv", ".hidden-dir"] {
            std::fs::create_dir(dir.join(folder)).unwrap();
        }
        for path in [
            "z.mkv",
            "a.MP4",
            "notes.txt",
            ".hidden.mkv",
            "a-dir/z.mkv",
            "a-dir/a.mkv",
            "b-dir/b.mkv",
            "nested.mkv/c.MKV",
            ".hidden-dir/hidden.mkv",
        ] {
            std::fs::write(dir.join(path), []).unwrap();
        }
        let before = super::TRAVERSAL_METADATA_READS.get();
        let mut paths = Vec::new();
        let mut unreadable = Vec::new();
        super::collect_videos(&dir, 0, &[], |path, _| paths.push(path), &mut unreadable);
        assert_eq!(
            paths,
            [
                "a.MP4",
                "z.mkv",
                "a-dir/a.mkv",
                "a-dir/z.mkv",
                "b-dir/b.mkv",
                "nested.mkv/c.MKV",
            ]
            .map(|path| path
                .split('/')
                .fold(dir.clone(), |base, part| base.join(part)))
            .map(|path| path.to_str().unwrap().to_owned())
        );
        assert!(unreadable.is_empty());
        assert_eq!(super::TRAVERSAL_METADATA_READS.get(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn traversal_follows_symlink_types_and_reports_broken_targets_once() {
        use std::os::unix::fs::symlink;
        let dir = cache_folder("traversal-links");
        let root = dir.join("scan");
        let target = dir.join("target");
        std::fs::create_dir_all(root.join("f-dir")).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(dir.join("target.txt"), []).unwrap();
        std::fs::write(dir.join("target.mkv"), []).unwrap();
        std::fs::write(target.join("ep.MKV"), []).unwrap();
        std::fs::write(root.join("f-dir/ep02.mkv"), []).unwrap();
        symlink(dir.join("target.txt"), root.join("a.MP4")).unwrap();
        symlink(dir.join("target.mkv"), root.join("b.txt")).unwrap();
        symlink(&target, root.join("c.mkv")).unwrap();
        symlink(dir.join("missing"), root.join("d.mkv")).unwrap();
        symlink(&root, root.join("e-loop")).unwrap();
        symlink(dir.join("missing"), root.join(".hidden")).unwrap();
        let before = super::TRAVERSAL_METADATA_READS.get();
        let mut paths = Vec::new();
        let mut unreadable = Vec::new();
        super::collect_videos(&root, 0, &[], |path, _| paths.push(path), &mut unreadable);
        assert_eq!(
            paths,
            ["a.MP4", "c.mkv/ep.MKV", "f-dir/ep02.mkv"].map(|path| root
                .join(path)
                .to_str()
                .unwrap()
                .to_owned())
        );
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].path, root.join("d.mkv").to_str().unwrap());
        assert!(!unreadable[0].error.is_empty());
        assert_eq!(super::TRAVERSAL_METADATA_READS.get() - before, 5);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn traversal_large_directory_uses_no_explicit_metadata_for_ordinary_entries() {
        let dir = cache_folder("traversal-work");
        for file in 0..1000 {
            let extension = if file % 2 == 0 { "mkv" } else { "txt" };
            std::fs::write(dir.join(format!("{file:04}.{extension}")), []).unwrap();
        }
        let before = super::TRAVERSAL_METADATA_READS.get();
        let mut paths = Vec::new();
        let mut unreadable = Vec::new();
        super::collect_videos(&dir, 0, &[], |path, _| paths.push(path), &mut unreadable);
        assert_eq!(paths.len(), 500);
        assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(unreadable.is_empty());
        assert_eq!(super::TRAVERSAL_METADATA_READS.get(), before);
        println!("traversal: 1000 ordinary entries, 500 videos, 0 explicit metadata reads");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_cache_reuses_matches_while_discovering_and_removing_files() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "Some Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let dir = cache_folder("files");
        let old = dir.join("Some Show - 01.mkv");
        let unmatched = dir.join("Unknown - 01.mkv");
        std::fs::write(&old, []).unwrap();
        std::fs::write(&unmatched, []).unwrap();
        let folders = vec![dir.to_str().unwrap().to_string()];
        let mut cache = super::ScanCache::default();
        let bindings = HashMap::new();

        let first = cache.scan(&folders, &matchers, &bindings);
        let second = cache.scan(&folders, &matchers, &bindings);
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(second).unwrap()
        );
        assert_eq!(cache.recognized, 2);

        std::fs::rename(&old, dir.join("Some Show - 02.mkv")).unwrap();
        let scan = cache.scan(&folders, &matchers, &bindings);
        assert_eq!(scan.files.len(), 2);
        assert_eq!(scan.files[0].episode, Some(2));
        assert_eq!(cache.recognized, 3);
        assert_eq!(cache.files.len(), 2);

        std::fs::remove_file(&unmatched).unwrap();
        assert_eq!(cache.scan(&folders, &matchers, &bindings).files.len(), 1);
        assert_eq!(cache.files.len(), 1);
        assert_eq!(cache.recognized, 3);

        std::fs::remove_dir_all(&dir).unwrap();
        let missing = cache.scan(&folders, &matchers, &bindings);
        assert!(missing.files.is_empty());
        assert_eq!(missing.unreadable.len(), 1);
        assert!(cache.files.is_empty());
    }

    #[test]
    fn scan_cache_follows_title_total_status_and_account_changes() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "Old Title", 12, "CURRENT");
        let dir = cache_folder("matchers");
        std::fs::write(dir.join("Some Show - 03.mkv"), []).unwrap();
        let folders = vec![dir.to_str().unwrap().to_string()];
        let mut cache = super::ScanCache::default();
        let mut snapshots = Vec::new();
        let mut scan = || {
            let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
            snapshots.push(matchers);
            cache
                .scan(&folders, snapshots.last().unwrap(), &HashMap::new())
                .files
                .remove(0)
        };
        assert_eq!(scan().media_id, None);

        seed_cached_show(&db, 1, "Some Show", 12, "CURRENT");
        let renamed = scan();
        assert_eq!((renamed.media_id, renamed.episode), (Some(1), Some(3)));
        seed_cached_show(&db, 1, "Some Show", 2, "CURRENT");
        assert_eq!(scan().episode, None);

        seed_cached_show(&db, 1, "Some Show", 12, "PAUSED");
        seed_cached_show(&db, 2, "Some Show", 12, "CURRENT");
        assert_eq!(scan().media_id, Some(2));
        db.clear_entries().unwrap();
        assert_eq!(scan().media_id, None);
        seed_cached_show(&db, 3, "Some Show", 12, "CURRENT");
        assert_eq!(scan().media_id, Some(3));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_cache_follows_binding_offsets_and_unlinks() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "Some Show", 12, "CURRENT");
        seed_cached_show(&db, 2, "Another Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let dir = cache_folder("bindings");
        let path = dir.join("ep13.mkv").to_str().unwrap().to_string();
        std::fs::write(&path, []).unwrap();
        let folders = vec![dir.to_str().unwrap().to_string()];
        let mut cache = super::ScanCache::default();
        let mut bindings = HashMap::new();
        assert_eq!(
            cache.scan(&folders, &matchers, &bindings).files[0].media_id,
            None
        );

        bindings.insert(path.clone(), super::LibraryBinding::from(1));
        let linked = cache.scan(&folders, &matchers, &bindings).files.remove(0);
        assert!(linked.bound);
        assert_eq!((linked.media_id, linked.episode), (Some(1), None));
        bindings.get_mut(&path).unwrap().episode_offset = -12;
        assert_eq!(
            cache.scan(&folders, &matchers, &bindings).files[0].episode,
            Some(1)
        );
        bindings.get_mut(&path).unwrap().media_id = 2;
        assert_eq!(
            cache.scan(&folders, &matchers, &bindings).files[0].media_id,
            Some(2)
        );
        bindings.clear();
        let unlinked = cache.scan(&folders, &matchers, &bindings).files.remove(0);
        assert!(!unlinked.bound);
        assert_eq!(unlinked.media_id, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scan_keeps_recognized_episode_when_a_file_alias_is_added() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        seed_cached_show(&db, 6, "Another Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let dir = cache_folder("recognized-alias");
        let file = dir.join("Some Show - 03.mkv");
        std::fs::write(&file, []).unwrap();
        let folders = [dir.to_str().unwrap().into()];
        let mut cache = super::ScanCache::default();
        let first = cache.scan(&folders, &matchers, &HashMap::new());
        assert_eq!(first.files[0].episode, Some(3));
        std::os::unix::fs::symlink(&file, dir.join("A.mkv")).unwrap();
        let second = cache.scan(&folders, &matchers, &HashMap::new());
        let named_alias = dir.join("Another Show - 04.mkv");
        std::os::unix::fs::symlink(&file, &named_alias).unwrap();
        let third = cache.scan(&folders, &matchers, &HashMap::new());
        super::bind_path(&db, named_alias.to_str().unwrap(), 6, -2).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let linked = cache.scan(&folders, &matchers, &bindings);
        std::fs::remove_dir_all(&dir).unwrap();
        for scan in [second, third] {
            assert_eq!(scan.files.len(), 1);
            let found = &scan.files[0];
            assert_eq!(
                (
                    found.path.as_str(),
                    found.media_id,
                    found.episode,
                    found.bound
                ),
                (file.to_str().unwrap(), Some(5), Some(3), false)
            );
        }
        assert_eq!(linked.files.len(), 1);
        let found = &linked.files[0];
        assert_eq!(
            (
                found.path.as_str(),
                found.media_id,
                found.episode,
                found.bound
            ),
            (named_alias.to_str().unwrap(), Some(6), Some(2), true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn implicit_directory_alias_does_not_replace_the_canonical_scan_path() {
        use std::os::unix::fs::symlink;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let dir = cache_folder("implicit-directory-alias");
        let root = dir.join("root");
        let root_alias = dir.join("root-alias");
        let real = root.join("shows/season");
        std::fs::create_dir_all(&real).unwrap();
        let file = real.join("Some Show - 03.mkv");
        std::fs::write(&file, []).unwrap();
        symlink(&root, &root_alias).unwrap();
        let alias = root.join("alias");
        let scans = [&root, &root_alias].map(|folder| {
            let folders = [folder.to_str().unwrap().into()];
            let mut cache = super::ScanCache::default();
            let before = cache.scan(&folders, &matchers, &HashMap::new());
            symlink(&real, &alias).unwrap();
            let after = cache.scan(&folders, &matchers, &HashMap::new());
            std::fs::remove_file(&alias).unwrap();
            (
                folder.join(file.strip_prefix(&root).unwrap()),
                [before, after],
            )
        });
        std::fs::remove_dir_all(&dir).unwrap();
        for (expected, scans) in scans {
            for scan in scans {
                assert_eq!(scan.files.len(), 1);
                assert_eq!(scan.files[0].path, expected.to_str().unwrap());
                assert_eq!(scan.files[0].episode, Some(3));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_file_alias_keeps_its_unnumbered_release() {
        use std::os::unix::fs::symlink;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let dir = cache_folder("explicit-unnumbered-alias");
        let file = dir.join("Some Show - 03.mkv");
        let alias = dir.join("Some Show - NCOP 01.mkv");
        std::fs::write(&file, []).unwrap();
        symlink(&file, &alias).unwrap();
        super::bind_path(&db, alias.to_str().unwrap(), 5, 0).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let scan = scan_paths(&[dir.to_str().unwrap().into()], &matchers, &bindings);
        let url = reqwest::Url::from_file_path(&alias).unwrap();
        let (matched, binding) = super::bound_match(&matchers, &bindings, url.as_str()).unwrap();
        let playback_episode = super::resolve_bound_episode(
            matched,
            &[&crate::recognize::basename(url.as_str())],
            Some(binding),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(playback_episode, None);
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].path, alias.to_str().unwrap());
        assert_eq!(scan.files[0].media_id, Some(5));
        assert_eq!(scan.files[0].episode, playback_episode);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_file_numbering_survives_an_aliased_scan_root() {
        use std::os::unix::fs::symlink;

        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        seed_cached_show(&db, 6, "Another Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let dir = cache_folder("explicit-file-through-root-alias");
        let root = dir.join("root");
        let root_alias = dir.join("root-alias");
        std::fs::create_dir(&root).unwrap();
        symlink(&root, &root_alias).unwrap();
        let file = root.join("Episode 13.mkv");
        let alias = root.join("Episode 14.mkv");
        std::fs::write(&file, []).unwrap();
        symlink(&file, &alias).unwrap();
        super::bind_path(&db, alias.to_str().unwrap(), 5, -12).unwrap();
        let bindings = super::get_bindings(&db).unwrap();

        let path = root_alias.join(alias.file_name().unwrap());
        let url = reqwest::Url::from_file_path(&path).unwrap();
        let (matched, binding) = super::bound_match(&matchers, &bindings, url.as_str()).unwrap();
        let playback_episode = super::resolve_bound_episode(
            matched,
            &[&crate::recognize::basename(url.as_str())],
            Some(binding),
        );
        let scan = scan_paths(&[root_alias.to_str().unwrap().into()], &matchers, &bindings);
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].path, path.to_str().unwrap());
        assert_eq!(scan.files[0].episode, Some(2));
        assert_eq!(scan.files[0].episode, playback_episode);

        let other = root.join("A.mkv");
        std::fs::write(&other, []).unwrap();
        super::bind_path(&db, other.to_str().unwrap(), 6, -11).unwrap();
        std::fs::remove_file(&other).unwrap();
        symlink(&file, &other).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let exact = super::binding_for_exact(&db, url.as_str()).unwrap();
        let effective = super::effective_binding(&db, url.as_str(), &matchers).unwrap();
        let playback = super::bound_match(&matchers, &bindings, url.as_str()).map(|(_, b)| b);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(exact, Some(binding));
        assert_eq!(effective, exact);
        assert_eq!(playback, exact);
    }

    #[cfg(unix)]
    #[test]
    fn same_folder_link_keeps_the_more_specific_target_binding() {
        use std::os::unix::fs::symlink;
        let dir = cache_folder("specific-target-binding");
        let season = dir.join("season");
        std::fs::create_dir(&season).unwrap();
        let file = season.join("Episode 13.mkv");
        let alias = dir.join("Episode 13.mkv");
        std::fs::write(&file, []).unwrap();
        symlink(&file, &alias).unwrap();
        let bindings = HashMap::from([
            (dir.to_str().unwrap().into(), 1),
            (season.to_str().unwrap().into(), 2),
        ]);
        let binding = bound_live(&bindings, alias.to_str().unwrap(), |_| true);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(binding, Some(2));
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
        super::bind_scoped_path(&db, url.as_str(), Folder, 5, -12).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let scan = scan_paths(&[folder.to_str().unwrap().into()], &matchers, &bindings);
        let url = reqwest::Url::from_file_path(directory_alias.join("Episode 13.mkv")).unwrap();
        let playback =
            super::bound_match(&matchers, &bindings, url.as_str()).map(|(matched, binding)| {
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
        super::bind_scoped_path(&db, linked.to_str().unwrap(), File, 6, -11).unwrap();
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

    #[cfg(unix)]
    #[test]
    fn directory_alias_keeps_its_linked_scope_without_revisiting_cycles() {
        use std::os::unix::fs::symlink;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let dir = cache_folder("aliased-directory-scope");
        let archive = dir.join("A-Archive");
        let show = dir.join("Z-Show");
        std::fs::create_dir(&archive).unwrap();
        std::fs::create_dir(&show).unwrap();
        std::fs::write(archive.join("Episode 13.mkv"), []).unwrap();
        symlink(&archive, show.join("Season")).unwrap();
        symlink(&show, archive.join("loop")).unwrap();
        super::bind_path(&db, show.to_str().unwrap(), 5, -12).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let scan = scan_paths(&[dir.to_str().unwrap().into()], &matchers, &bindings);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), 1);
        let file = &scan.files[0];
        assert_eq!(
            file.path,
            show.join("Season/Episode 13.mkv").to_str().unwrap()
        );
        assert_eq!(
            (file.media_id, file.episode, file.bound),
            (Some(5), Some(1), true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_keeps_the_route_bound_through_a_different_directory_alias() {
        use std::os::unix::fs::symlink;

        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let dir = cache_folder("resolved-directory-scope");
        let root = dir.join("library");
        let first = root.join("a");
        let bound = root.join("b");
        let target = dir.join("target");
        for folder in [&first, &bound, &target] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(target.join("Episode 13.mkv"), []).unwrap();
        symlink(&target, first.join("linked")).unwrap();
        symlink(&target, bound.join("linked")).unwrap();
        symlink(&root, target.join("loop")).unwrap();
        let binding_alias = dir.join("binding-alias");
        symlink(&bound, &binding_alias).unwrap();
        super::bind_path(&db, binding_alias.to_str().unwrap(), 5, -12).unwrap();

        let bindings = super::get_bindings(&db).unwrap();
        let scan = scan_paths(&[root.to_str().unwrap().into()], &matchers, &bindings);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), 1);
        let file = &scan.files[0];
        assert_eq!(
            file.path,
            bound.join("linked/Episode 13.mkv").to_str().unwrap()
        );
        assert_eq!(
            (file.media_id, file.episode, file.bound),
            (Some(5), Some(1), true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_keeps_the_route_entering_a_subfolder_of_a_bound_directory() {
        use std::os::unix::fs::symlink;

        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let dir = cache_folder("bound-subfolder-route");
        let root = dir.join("library");
        let unbound = dir.join("unbound");
        let bound = dir.join("bound");
        let season = bound.join("season");
        let target = dir.join("target");
        for folder in [&root, &unbound, &season, &target] {
            std::fs::create_dir_all(folder).unwrap();
        }
        symlink(&unbound, root.join("a")).unwrap();
        symlink(&season, root.join("b")).unwrap();
        symlink(&target, unbound.join("linked")).unwrap();
        symlink(&target, season.join("linked")).unwrap();
        symlink(&root, target.join("loop")).unwrap();
        std::fs::write(target.join("Episode 13.mkv"), []).unwrap();
        super::bind_path(&db, bound.to_str().unwrap(), 5, -12).unwrap();

        let path = root.join("b/linked/Episode 13.mkv");
        let url = reqwest::Url::from_file_path(&path).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let playback =
            super::bound_match(&matchers, &bindings, url.as_str()).map(|(matched, binding)| {
                (
                    matched.media_id,
                    super::resolve_bound_episode(matched, &["Episode 13"], Some(binding)),
                )
            });
        let details = super::effective_binding(&db, path.to_str().unwrap(), &matchers).unwrap();
        let scan = scan_paths(&[root.to_str().unwrap().into()], &matchers, &bindings);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), 1);
        let file = &scan.files[0];
        assert_eq!(file.path, path.to_str().unwrap());
        assert_eq!(
            (file.media_id, file.episode, file.bound),
            (Some(5), Some(1), true)
        );
        assert_eq!(playback, Some((5, Some(1))));
        assert_eq!(
            details,
            Some(super::LibraryBinding {
                media_id: 5,
                episode_offset: -12,
                scope: None,
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_cache_refreshes_folder_scope_when_the_file_target_stays_the_same() {
        use std::os::unix::fs::symlink;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 5, "Some Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let dir = cache_folder("aliased-directory-retarget");
        let target = dir.join("video.mkv");
        let linked = dir.join("linked");
        let other = dir.join("other");
        let alias = dir.join("alias");
        std::fs::write(&target, []).unwrap();
        for folder in [&linked, &other] {
            std::fs::create_dir(folder).unwrap();
            symlink(&target, folder.join("Episode 13.mkv")).unwrap();
        }
        symlink(&linked, &alias).unwrap();
        super::bind_path(&db, linked.to_str().unwrap(), 5, -12).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let folders = [alias.to_str().unwrap().into()];
        let mut cache = super::ScanCache::default();
        let before = cache.scan(&folders, &matchers, &bindings);
        std::fs::remove_file(&alias).unwrap();
        symlink(&other, &alias).unwrap();
        let after = cache.scan(&folders, &matchers, &bindings);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(before.files.len(), 1);
        assert_eq!(after.files.len(), 1);
        assert_eq!(before.files[0].path, after.files[0].path);
        assert_eq!(before.files[0].episode, Some(1));
        assert_eq!(after.files[0].media_id, None);
    }

    #[cfg(unix)]
    #[test]
    fn scan_cache_follows_file_and_binding_symlink_targets() {
        use std::os::unix::fs::symlink;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "Some Show", 12, "CURRENT");
        let matchers = std::sync::Arc::new(crate::recognize::build_matchers(&db));
        let dir = cache_folder("symlinks");
        let root = dir.join("scan");
        std::fs::create_dir(&root).unwrap();
        let first = dir.join("first.mkv");
        let second = dir.join("second.mkv");
        std::fs::write(&first, []).unwrap();
        std::fs::write(&second, []).unwrap();
        let path = root.join("ep01.mkv");
        let binding = dir.join("binding.mkv");
        symlink(&first, &path).unwrap();
        symlink(&first, &binding).unwrap();
        let folders = vec![root.to_str().unwrap().to_string()];
        let bindings = HashMap::from([(
            binding.to_str().unwrap().to_string(),
            super::LibraryBinding::from(1),
        )]);
        let mut cache = super::ScanCache::default();
        assert_eq!(
            cache.scan(&folders, &matchers, &bindings).files[0].media_id,
            Some(1)
        );

        std::fs::remove_file(&path).unwrap();
        symlink(&second, &path).unwrap();
        assert_eq!(
            cache.scan(&folders, &matchers, &bindings).files[0].media_id,
            None
        );
        std::fs::remove_file(&binding).unwrap();
        symlink(&second, &binding).unwrap();
        assert_eq!(
            cache.scan(&folders, &matchers, &bindings).files[0].media_id,
            Some(1)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn television_bonus_clips_stay_unnumbered_in_bound_and_unbound_scans() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            format: Some("TV".into()),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let dir = cache_folder("television-bonus");
        for filename in [
            "Some Show NCOP01.mkv",
            "Some Show Trailer01.mkv",
            "Some Show - 01 - Dawn - NCOP.mkv",
            "Some Show - 01 - Next Episode Preview.mkv",
            "Some Show - 01.mkv",
        ] {
            std::fs::write(dir.join(filename), []).unwrap();
        }
        let matchers = crate::recognize::build_matchers(&db);
        let folders = [dir.to_str().unwrap().into()];
        let bindings = HashMap::from([(dir.to_str().unwrap().into(), 1.into())]);
        for bindings in [&HashMap::new(), &bindings] {
            let scan = scan_paths(&folders, &matchers, bindings);
            assert!(scan.unreadable.is_empty());
            assert_eq!(scan.files.len(), 5);
            for file in &scan.files {
                assert_eq!(
                    file.episode,
                    file.path.ends_with("Some Show - 01.mkv").then_some(1),
                    "{}",
                    file.path
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn adversarial_movie_bonus_scan_preserves_the_feature_and_real_ova() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        for (id, title) in [(1, "Some Movie"), (2, "Some Show OVA")] {
            db.upsert_media(&crate::models::Media {
                id,
                title_english: Some(title.into()),
                episodes: Some(1),
                ..Default::default()
            })
            .unwrap();
            db.upsert_entry(&crate::models::ListEntry {
                media_id: id,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        }
        let dir = std::env::temp_dir().join(format!("kurisu-bonus-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut bindings = HashMap::new();
        for (filename, id) in [
            ("Some Movie.mkv", 1),
            ("Some Movie [OVA].mkv", 1),
            ("Some Movie_OAD1.mkv", 1),
            ("Some Movie [SP01].mkv", 1),
            ("OP1.mkv", 1),
            ("Some Movie [ED1].mkv", 1),
            ("Some Movie [OST].mkv", 1),
            ("Some Show OVA.mkv", 2),
        ] {
            let path = dir.join(filename);
            std::fs::write(&path, []).unwrap();
            bindings.insert(path.to_str().unwrap().to_string(), id.into());
        }
        let scan = scan_paths(
            &[dir.to_str().unwrap().into()],
            &crate::recognize::build_matchers(&db),
            &bindings,
        );
        std::fs::remove_dir_all(&dir).unwrap();
        println!(
            "bonus scan evidence: {}",
            serde_json::to_string(&scan).unwrap()
        );
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), 8);
        for file in &scan.files {
            let feature =
                file.path.ends_with("Some Movie.mkv") || file.path.ends_with("Some Show OVA.mkv");
            assert_eq!(file.episode, feature.then_some(1), "{}", file.path);
        }
    }

    #[test]
    fn adversarial_bound_packs_cannot_borrow_an_embedded_single_episode() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = crate::recognize::build_matchers(&db);
        for filename in [
            "Some_Show_01-12.mkv",
            "Some Show_01-12.mkv",
            "Some_Show_E01-E12.mkv",
            "Some_Show_01-12_1080p.mkv",
            "Some Show - 01-12.mkv",
            "[01-12].mkv",
            "E01-E12.mkv",
        ] {
            assert_eq!(
                super::resolve_bound_episode(
                    &matchers[0],
                    &[filename, "Some Show - Episode 1"],
                    Some(1.into())
                ),
                None,
                "{filename} inherited an episode from embedded metadata"
            );
        }
        assert_eq!(
            super::resolve_bound_episode(
                &matchers[0],
                &["video.mkv", "Some Show - Episode 1"],
                Some(1.into())
            ),
            Some(1)
        );
        assert_eq!(
            super::resolve_bound_episode(
                &matchers[0],
                &["Some Show E03 - 1-2-3 Go!.mkv", "Some Show - Episode 1"],
                Some(1.into())
            ),
            Some(3)
        );
    }

    #[test]
    fn adversarial_library_scan_leaves_packs_and_fractional_movies_unnumbered() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        for (id, title, total) in [(1, "Some Show", 12), (2, "Some Movie", 1)] {
            db.upsert_media(&crate::models::Media {
                id,
                title_english: Some(title.into()),
                episodes: Some(total),
                ..Default::default()
            })
            .unwrap();
            db.upsert_entry(&crate::models::ListEntry {
                media_id: id,
                status: "CURRENT".into(),
                ..Default::default()
            })
            .unwrap();
        }
        let dir =
            std::env::temp_dir().join(format!("kurisu-release-numbering-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut bindings = HashMap::new();
        for (name, id) in [
            ("Some Show - 01-12.mkv", 1),
            ("Some Show - 01.mkv", 1),
            ("Some Movie - 12.5.mkv", 2),
            ("Some Movie.mkv", 2),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, []).unwrap();
            bindings.insert(path.to_str().unwrap().to_string(), id.into());
        }
        let scan = scan_paths(
            &[dir.to_str().unwrap().into()],
            &crate::recognize::build_matchers(&db),
            &bindings,
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), 4);
        for file in &scan.files {
            let numbered =
                file.path.ends_with("Some Movie.mkv") || file.path.ends_with("Some Show - 01.mkv");
            assert_eq!(file.episode, numbered.then_some(1), "{}", file.path);
        }
        println!(
            "library scan evidence: {}",
            serde_json::to_string(&scan).unwrap()
        );
    }

    #[test]
    fn numbering_details_preserve_inherited_offsets_and_file_overrides() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "Some Show", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let root = std::env::temp_dir().join("kurisu-inherited-numbering");
        let folder = root.join("season");
        let file = folder.join("episode13.mkv");
        super::bind_path(&db, root.to_str().unwrap(), 1, -12).unwrap();
        assert_eq!(
            super::effective_binding(&db, file.to_str().unwrap(), &matchers)
                .unwrap()
                .unwrap()
                .episode_offset,
            -12
        );
        super::bind_path(&db, folder.to_str().unwrap(), 1, -24).unwrap();
        assert_eq!(
            super::effective_binding(&db, file.to_str().unwrap(), &matchers)
                .unwrap()
                .unwrap()
                .episode_offset,
            -24
        );
        super::bind_path(&db, file.to_str().unwrap(), 1, -36).unwrap();
        let url = reqwest::Url::from_file_path(&file).unwrap();
        assert_eq!(
            super::effective_binding(&db, url.as_str(), &matchers)
                .unwrap()
                .unwrap()
                .episode_offset,
            -36
        );
        db.delete_entry(1).unwrap();
        assert_eq!(
            super::effective_binding(&db, file.to_str().unwrap(), &matchers).unwrap(),
            None
        );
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
        super::bind_path(&db, "/anime/first", 1, 3).unwrap();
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
        super::unbind_media(&db, 1).unwrap();
        assert_eq!(super::get_bindings(&db).unwrap().len(), 1);
    }

    #[test]
    fn unbound_numeric_titles_ignore_title_text_in_metadata() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "86", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        for filename in [
            "[86ABCDEF] 86 - 03 (1080p).mkv",
            "[86 Fansubs] 86 - 03 [86ABCDEF].mkv",
            "[SubsPlease] 86 - 03 (1080p) [86ABCDEF].mkv",
            "86 - 03.mkv",
            "86 - Episode 03.mkv",
        ] {
            let path = format!("/synthetic/{filename}");
            let matched = crate::recognize::match_title(&matchers, "", &path).unwrap();
            assert_eq!(matched.media_id, 1, "{filename}");
            let base = crate::recognize::basename(&path);
            assert_eq!(
                super::resolve_bound_episode(matched, &[&base], None),
                Some(3),
                "{filename}"
            );
        }
    }

    #[test]
    fn bound_numeric_titles_preserve_identical_absolute_episode_numbers() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        seed_cached_show(&db, 1, "86", 12, "CURRENT");
        let matchers = crate::recognize::build_matchers(&db);
        let matched = &matchers[0];
        let binding = super::LibraryBinding {
            media_id: 1,
            episode_offset: -85,
            scope: None,
        };
        assert_eq!(
            super::resolve_bound_episode(matched, &["86 - 86"], Some(binding)),
            Some(1)
        );
        assert_eq!(
            super::resolve_bound_episode(matched, &["86 - 87"], Some(binding)),
            Some(2)
        );
        for filename in [
            "[86] - 86",
            "[86] - 86 (1080p)",
            "[86] - 086",
            "[86ABCDEF] [86] - 086",
        ] {
            assert_eq!(
                super::resolve_bound_episode(matched, &[filename], Some(binding)),
                Some(1),
                "{filename}"
            );
        }
    }

    #[test]
    fn bound_episode_offsets_agree_for_library_files_and_playback_urls() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 2,
            title_english: Some("Some Show 2nd Season".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 2,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = crate::recognize::build_matchers(&db);
        let dir = std::env::temp_dir().join(format!("kurisu-offset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for episode in [13, 24, 25] {
            std::fs::write(dir.join(format!("Some Show - {episode}.mkv")), []).unwrap();
        }
        super::bind_path(&db, dir.to_str().unwrap(), 2, -12).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let scan = scan_paths(&[dir.to_str().unwrap().into()], &matchers, &bindings);
        assert_eq!(
            scan.files.iter().map(|f| f.episode).collect::<Vec<_>>(),
            vec![Some(1), Some(12), None]
        );
        let file = dir.join("Some Show - 13.mkv");
        let url = reqwest::Url::from_file_path(&file).unwrap().to_string();
        let (matched, binding) = super::bound_match(&matchers, &bindings, &url).unwrap();
        assert_eq!(
            super::resolve_bound_episode(matched, &["Some Show - 13.mkv"], Some(binding)),
            Some(1)
        );
        assert_eq!(
            super::resolve_bound_episode(matched, &["Some Show - 13.mkv"], None),
            None
        );
        super::bind_path(&db, file.to_str().unwrap(), 2, -1).unwrap();
        let bindings = super::get_bindings(&db).unwrap();
        let (matched, binding) = super::bound_match(&matchers, &bindings, &url).unwrap();
        assert_eq!(
            super::resolve_bound_episode(matched, &["Some Show - 13.mkv"], Some(binding)),
            Some(12)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bound_numbering_prefers_the_filename_over_embedded_episode_titles() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            episodes: Some(12),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = crate::recognize::build_matchers(&db);
        let binding = Some(super::LibraryBinding {
            media_id: 1,
            episode_offset: -12,
            scope: None,
        });
        for filename in ["Some Show - 13.mkv", "ep13.mkv"] {
            assert_eq!(
                super::resolve_bound_episode(&matchers[0], &[filename], binding),
                Some(1)
            );
            assert_eq!(
                super::resolve_bound_episode(
                    &matchers[0],
                    &[filename, "Some Show - Episode 24"],
                    binding
                ),
                Some(1),
                "{filename}"
            );
        }
        assert_eq!(
            super::resolve_bound_episode(
                &matchers[0],
                &["video.mkv", "Some Show - Episode 13"],
                binding
            ),
            Some(1)
        );
        assert_eq!(
            super::resolve_bound_episode(
                &matchers[0],
                &["ep25.mkv", "Some Show - Episode 13"],
                binding
            ),
            None
        );
    }

    #[test]
    fn deeply_nested_files_are_reported_when_the_scan_limit_is_reached() {
        let dir = std::env::temp_dir().join(format!("kurisu-scan-depth-{}", std::process::id()));
        let mut nested = dir.clone();
        for _ in 0..=super::MAX_DEPTH {
            nested = nested.join("nested");
        }
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("ep01.mkv"), []).unwrap();
        std::fs::write(dir.join("ep02.mkv"), []).unwrap();
        let scan = scan_paths(&[dir.to_str().unwrap().into()], &[], &HashMap::new());
        assert_eq!(scan.files.len(), 1);
        assert!(scan
            .unreadable
            .iter()
            .any(|warning| warning.path == nested.to_str().unwrap()
                && warning.error.contains("maximum depth")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn nested_filesystem_errors_do_not_hide_successful_scan_results() {
        let dir =
            std::env::temp_dir().join(format!("kurisu-scan-nested-error-{}", std::process::id()));
        let nested = dir.join("season");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("ep01.mkv"), []).unwrap();
        let broken = nested.join("unmounted");
        std::os::unix::fs::symlink(nested.join("missing"), &broken).unwrap();
        let scan = scan_paths(&[dir.to_str().unwrap().into()], &[], &HashMap::new());
        assert_eq!(scan.files.len(), 1);
        assert!(scan
            .unreadable
            .iter()
            .any(|warning| warning.path == broken.to_str().unwrap() && !warning.error.is_empty()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn binding_prefix_matching() {
        let mut b = HashMap::new();
        b.insert("/a/Show".to_string(), 1_i64);
        b.insert("/a/Show/Specials".to_string(), 2);
        b.insert("/a/file.mkv".to_string(), 3);
        let live = |_| true;
        assert_eq!(bound_live(&b, "/a/file.mkv", live), Some(3));
        assert_eq!(bound_live(&b, "/a/Show/ep01.mkv", live), Some(1));
        assert_eq!(bound_live(&b, "/a/Show/Specials/sp1.mkv", live), Some(2));
        assert_eq!(bound_live(&b, "/a/Show 2/ep01.mkv", live), None);
        #[cfg(windows)]
        assert_eq!(bound_live(&b, "/a/Show\\ep01.mkv", live), Some(1));
        #[cfg(unix)]
        assert_eq!(bound_live(&b, "/a/Show\\ep01.mkv", live), None);
        assert_eq!(bound_live(&b, "/other/x.mkv", live), None);
    }

    #[test]
    fn playback_bindings_accept_file_urls_and_plain_paths() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_media(&crate::models::Media {
            id: 1,
            title_english: Some("Some Show".into()),
            ..Default::default()
        })
        .unwrap();
        db.upsert_entry(&crate::models::ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            ..Default::default()
        })
        .unwrap();
        let matchers = crate::recognize::build_matchers(&db);
        let folder = std::env::temp_dir().join("kurisu-bound-show");
        let file = folder.join("ep05.mkv");
        let url = reqwest::Url::from_file_path(&file).unwrap().to_string();
        let bindings = HashMap::from([(
            folder.to_str().unwrap().to_string(),
            super::LibraryBinding::from(1),
        )]);
        for path in [file.to_str().unwrap(), url.as_str()] {
            let (matched, _) = super::bound_match(&matchers, &bindings, path).unwrap();
            assert_eq!(matched.media_id, 1);
            assert_eq!(
                crate::recognize::resolve_episode(matched, &[&crate::recognize::basename(path)]),
                Some(5)
            );
        }
        assert!(super::bound_match(&[], &bindings, &url).is_none());
    }

    #[test]
    fn dead_binding_shadows_nothing() {
        let mut b = HashMap::new();
        b.insert("/a/Show/ep01.mkv".to_string(), 9_i64);
        b.insert("/a/Show".to_string(), 1_i64);
        let live = |id: i64| id != 9;
        assert_eq!(bound_live(&b, "/a/Show/ep01.mkv", live), Some(1));
        assert_eq!(bound_live(&b, "/a/Show/ep01.mkv", |_| false), None);
    }

    #[test]
    fn folder_overlap_detection() {
        assert!(folders_overlap("/anime", "/anime"));
        assert!(folders_overlap("/anime/", "/anime"));
        assert!(folders_overlap("/anime", "/anime/seasonal"));
        assert!(folders_overlap("/anime/seasonal", "/anime"));
        assert!(!folders_overlap("/anime", "/anime2"));
        assert!(!folders_overlap("/anime", "/other"));
    }

    #[test]
    fn add_folder_rejects_overlaps() {
        let root = cache_folder("folder-overlap");
        let anime = root.join("anime");
        let seasonal = anime.join("seasonal");
        let other = root.join("anime2");
        std::fs::create_dir_all(&seasonal).unwrap();
        std::fs::create_dir(&other).unwrap();
        let anime = anime.to_str().unwrap();
        let other = other.to_str().unwrap();
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        add_folder(&db, anime).unwrap();
        add_folder(&db, anime).unwrap();
        assert!(add_folder(&db, seasonal.to_str().unwrap()).is_err());
        assert!(add_folder(&db, &format!("{anime}/")).is_err());
        assert!(add_folder(&db, root.to_str().unwrap()).is_err());
        add_folder(&db, other).unwrap();
        assert_eq!(get_folders(&db).unwrap(), vec![anime, other]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folder_edits_preserve_unreadable_saved_settings() {
        for saved in [
            rusqlite::types::Value::Text("[invalid".into()),
            rusqlite::types::Value::Blob(b"unreadable".to_vec()),
        ] {
            for add in [true, false] {
                let db = Db::open(std::path::Path::new(":memory:")).unwrap();
                db.0.lock()
                    .execute(
                        "INSERT INTO settings (key, value) VALUES (?, ?)",
                        rusqlite::params![super::FOLDERS_KEY, saved],
                    )
                    .unwrap();
                assert!(get_folders(&db).is_err());
                let result = if add {
                    add_folder(&db, "/anime")
                } else {
                    super::remove_folder(&db, "/anime")
                };
                let retained: rusqlite::types::Value =
                    db.0.lock()
                        .query_row(
                            "SELECT value FROM settings WHERE key = ?",
                            [super::FOLDERS_KEY],
                            |row| row.get(0),
                        )
                        .unwrap();
                assert_eq!(retained, saved);
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn binding_edits_preserve_unreadable_saved_settings() {
        for saved in [
            rusqlite::types::Value::Text("{invalid".into()),
            rusqlite::types::Value::Blob(b"unreadable".to_vec()),
        ] {
            for bind in [true, false] {
                let db = Db::open(std::path::Path::new(":memory:")).unwrap();
                db.0.lock()
                    .execute(
                        "INSERT INTO settings (key, value) VALUES (?, ?)",
                        rusqlite::params![super::BINDINGS_KEY, saved],
                    )
                    .unwrap();
                assert!(super::get_bindings(&db).is_err());
                assert!(super::binding_for_exact(&db, "/anime").is_err());
                assert!(super::effective_binding(&db, "/anime", &[]).is_err());
                let result = if bind {
                    super::bind_path(&db, "/anime", 1, 0)
                } else {
                    super::unbind_media(&db, 1)
                };
                let retained: rusqlite::types::Value =
                    db.0.lock()
                        .query_row(
                            "SELECT value FROM settings WHERE key = ?",
                            [super::BINDINGS_KEY],
                            |row| row.get(0),
                        )
                        .unwrap();
                assert_eq!(retained, saved);
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn scan_dedups_overlapping_folders() {
        let dir = cache_folder("scan with spaces");
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.join("ep00.mkv"), []).unwrap();
        std::fs::write(nested.join("ep01.mkv"), []).unwrap();
        let folders = vec![
            nested.to_string_lossy().into_owned(),
            reqwest::Url::from_directory_path(&dir).unwrap().to_string(),
        ];
        let scan = scan_paths(&folders, &[], &HashMap::new());
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(scan.files.len(), 2);
        assert!(scan.files[0].path.ends_with("ep00.mkv"));
        assert!(scan.files[1].path.ends_with("ep01.mkv"));
        assert!(scan.unreadable.is_empty());
    }

    #[test]
    fn case_distinct_library_paths_keep_separate_bindings_and_scan_results() {
        let root = cache_folder("case-distinct");
        let upper = root.join("Season");
        let lower = root.join("season");
        std::fs::create_dir(&upper).unwrap();
        if let Err(error) = std::fs::create_dir(&lower) {
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        let paths = [
            upper.join("Ep01.mkv"),
            upper.join("ep01.mkv"),
            lower.join("Ep01.mkv"),
        ];
        for path in &paths {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
        }
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let folders = [upper, lower].map(|path| path.to_str().unwrap().to_owned());
        for folder in &folders {
            add_folder(&db, folder).unwrap();
        }
        seed_cached_show(&db, 1, "First Show", 12, "CURRENT");
        seed_cached_show(&db, 2, "Second Show", 12, "CURRENT");
        super::bind_path(&db, &folders[0], 1, 0).unwrap();
        super::bind_path(&db, &folders[1], 2, 0).unwrap();
        for (path, offset) in paths[..2].iter().zip([1, 2]) {
            super::bind_path(&db, path.to_str().unwrap(), 1, offset).unwrap();
            assert_eq!(
                super::binding_for_exact(&db, path.to_str().unwrap())
                    .unwrap()
                    .unwrap()
                    .episode_offset,
                offset
            );
        }
        let bindings = super::get_bindings(&db).unwrap();
        assert_eq!(bindings.len(), 4);
        let scan = scan_paths(&folders, &crate::recognize::build_matchers(&db), &bindings);
        assert!(scan.unreadable.is_empty());
        assert_eq!(scan.files.len(), 3);
        for (path, (id, episode)) in paths.iter().zip([(1, 2), (1, 3), (2, 1)]) {
            let file = scan
                .files
                .iter()
                .find(|file| file.path == path.to_str().unwrap())
                .unwrap();
            assert!(file.bound);
            assert_eq!((file.media_id, file.episode), (Some(id), Some(episode)));
        }
        std::fs::remove_dir_all(root).unwrap();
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
    fn scan_reports_unreadable_roots() {
        let dir = std::env::temp_dir().join(format!("kurisu-scan-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ep01.mkv"), []).unwrap();
        let gone = dir.join("not-mounted");
        let folders = vec![
            dir.to_string_lossy().into_owned(),
            gone.to_string_lossy().into_owned(),
        ];
        let scan = scan_paths(&folders, &[], &HashMap::new());
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.unreadable.len(), 1);
        assert!(scan.unreadable[0].path.ends_with("not-mounted"));
        assert!(!scan.unreadable[0].error.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn scan_dedups_aliased_roots() {
        let dir = std::env::temp_dir().join(format!("kurisu-scan-alias-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("ep01.mkv"), []).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let folders = vec![
            real.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
        ];
        let scan = scan_paths(&folders, &[], &HashMap::new());
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(scan.files.len(), 1);
        assert!(scan.files[0].path.ends_with("ep01.mkv"));
        assert!(scan.unreadable.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn bindings_follow_directory_aliases() {
        let dir = std::env::temp_dir().join(format!("kurisu-binding-alias-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("ep05.mkv"), []).unwrap();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let bindings = HashMap::from([(real.to_str().unwrap().to_string(), 1)]);
        let found = bound_live(&bindings, alias.join("ep05.mkv").to_str().unwrap(), |_| {
            true
        });
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, Some(1));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_bindings_keep_file_precedence_and_replace_aliases() {
        let dir =
            std::env::temp_dir().join(format!("kurisu-binding-replace-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let file = real.join("ep05.mkv");
        std::fs::write(&file, []).unwrap();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let alias_file = alias.join("ep05.mkv");
        let text = |path: &std::path::Path| path.to_str().unwrap().to_string();
        let bindings = HashMap::from([(text(&alias), 1), (text(&file), 2)]);
        assert_eq!(bound_live(&bindings, &text(&alias_file), |_| true), Some(2));

        let legacy = HashMap::from([(text(&file), 2), (text(&alias_file), 3)]);
        assert_eq!(bound_live(&legacy, &text(&file), |_| true), Some(2));
        assert_eq!(bound_live(&legacy, &text(&alias_file), |_| true), Some(3));
        let url = reqwest::Url::from_file_path(&file).unwrap().to_string();
        assert_eq!(bound_live(&legacy, &url, |_| true), Some(2));

        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        super::bind_path(&db, &text(&real), 1, 0).unwrap();
        super::bind_path(&db, &text(&file), 2, 0).unwrap();
        assert_eq!(
            super::binding_for_exact(&db, &text(&alias_file)).unwrap(),
            Some(2.into())
        );
        super::bind_path(&db, &text(&alias_file), 3, 0).unwrap();
        assert_eq!(
            super::binding_for_exact(&db, &text(&file)).unwrap(),
            Some(3.into())
        );
        assert_eq!(super::get_bindings(&db).unwrap().len(), 2);
        super::bind_path(&db, &text(&alias), 4, 0).unwrap();
        assert_eq!(
            super::binding_for_exact(&db, &text(&real)).unwrap(),
            Some(4.into())
        );
        assert_eq!(super::get_bindings(&db).unwrap().len(), 2);
        assert_eq!(
            bound_live(
                &super::get_bindings(&db)
                    .unwrap()
                    .into_iter()
                    .map(|(path, b)| (path, b.media_id))
                    .collect(),
                &text(&file),
                |_| true
            ),
            Some(3)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_cycles_are_skipped_before_collecting_files() {
        let dir = std::env::temp_dir().join(format!("kurisu-scan-cycle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ep05.mkv"), []).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
        let mut paths = Vec::new();
        super::collect_videos(&dir, 0, &[], |path, _| paths.push(path), &mut Vec::new());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            paths,
            vec![dir.join("ep05.mkv").to_str().unwrap().to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn add_folder_rejects_symlink_alias() {
        let dir = std::env::temp_dir().join(format!("kurisu-add-alias-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        add_folder(&db, &real.to_string_lossy()).unwrap();
        assert!(add_folder(&db, &link.to_string_lossy()).is_err());
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let dotted = dir.join("sub").join("..").join("real");
        assert!(add_folder(&db, &dotted.to_string_lossy()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("kurisu-scan-nonutf8-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join(std::ffi::OsStr::from_bytes(b"ep01-\xff.mkv"));
        std::fs::write(&bad, []).unwrap();
        std::fs::write(dir.join("ep02.mkv"), []).unwrap();
        let folders = vec![dir.to_string_lossy().into_owned()];
        let scan = scan_paths(&folders, &[], &HashMap::new());
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(scan.files.len(), 1);
        assert!(scan.files[0].path.ends_with("ep02.mkv"));
        assert!(scan.unreadable.is_empty());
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
