//! The file tree of one phone, and every change made to it.
//!
//! Writes never touch the phone's file directly. They go to a staged copy on the Mac; once the last
//! writer has closed and things are quiet, the upload thread sends the whole file under a temporary
//! name, checks its size, and only then deletes the old object and renames the new one. The staged
//! copy is removed last, so a complete version exists somewhere at every moment.
//!
//! Locks, always taken in this order: `staging` -> `ops` -> `tree`. `ops` serialises changes to the
//! phone's folder structure. `tree` is never held across a call to the phone.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use fuser::Errno;
use mtp_rs::mtp::{Error as MtpError, NewObjectInfo, ObjectHandle, ObjectInfo, UploadPacing};
use mtp_rs::{MtpDevice, Storage};
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use unicode_normalization::UnicodeNormalization;

pub const ROOT: u64 = 1;
/// How long a folder listing is trusted.
const LIST_TTL: Duration = Duration::from_secs(20);
/// macOS closes a new file and opens it again before the first write, so an upload waits this long.
const QUIET: Duration = Duration::from_millis(1500);
const CHUNK: usize = 512 * 1024;
const READ_AHEAD: u32 = 8 * 1024 * 1024;
const READ_MIN: u32 = 256 * 1024;
const MAX_TRIES: u32 = 4;
const TEMP_PREFIX: &str = ".andromac-";

type Res<T> = Result<T, Errno>;
/// (inode, is a folder, name)
type Entry = (u64, bool, String);

/// An object on the phone, with enough to find it again when the phone gives it another handle.
#[derive(Clone)]
struct Remote {
    handle: ObjectHandle,
    folder: Option<ObjectHandle>,
    name: String,
}

struct Staged {
    id: String,
    file: Arc<File>,
    dirty: bool,
    /// The last writer closed: the copy is complete and may be uploaded after a crash.
    closed: bool,
}

struct Node {
    parent: u64,
    name: String,
    dir: bool,
    size: u64,
    mtime: SystemTime,
    storage: usize,
    handle: Option<ObjectHandle>,
    /// Where `handle` is on the phone, which a waiting rename has not changed yet.
    at: (Option<ObjectHandle>, String),
    /// Other objects this file replaces (it was renamed over them); deleted when it is uploaded.
    old: Vec<Remote>,
    /// Finder's own bookkeeping: kept on the Mac, never sent.
    local: bool,
    staged: Option<Staged>,
    generation: u64,
    changed: Instant,
    writers: u32,
    children: HashMap<String, u64>,
    listed: Option<Instant>,
    xattrs: HashMap<String, Vec<u8>>,
    unlinked: bool,
    sent: u64,
    uploading: bool,
    tries: u32,
    retry_at: Option<Instant>,
    error: Option<String>,
}

impl Node {
    fn new(parent: u64, name: &str, dir: bool, storage: usize) -> Self {
        Self {
            parent,
            name: name.to_owned(),
            dir,
            size: 0,
            mtime: SystemTime::now(),
            storage,
            handle: None,
            at: (None, String::new()),
            old: Vec::new(),
            local: false,
            staged: None,
            generation: 0,
            changed: Instant::now(),
            writers: 0,
            children: HashMap::new(),
            listed: None,
            xattrs: HashMap::new(),
            unlinked: false,
            sent: 0,
            uploading: false,
            tries: 0,
            retry_at: None,
            error: None,
        }
    }

    fn found(&mut self, handle: ObjectHandle, folder: Option<ObjectHandle>, name: &str) {
        self.handle = Some(handle);
        self.at = (folder, name.to_owned());
    }

    /// Everything on the phone that this file's next upload replaces.
    fn remotes(&self) -> Vec<Remote> {
        let own = self.handle.map(|handle| Remote {
            handle,
            folder: self.at.0,
            name: self.at.1.clone(),
        });
        self.old.iter().cloned().chain(own).collect()
    }

    fn dirty(&self) -> bool {
        !self.local && !self.unlinked && self.staged.as_ref().is_some_and(|s| s.dirty)
    }
}

struct Tree {
    nodes: HashMap<u64, Node>,
    next: u64,
    /// Our temporary objects on the phone, hidden from listings.
    temps: HashSet<String>,
}

/// The journal entry beside a staged copy.
#[derive(Serialize, Deserialize)]
struct Meta {
    storage: String,
    folder: Vec<String>,
    name: String,
    /// The phone already had this file, so the upload is meant to replace it.
    replaces: bool,
    closed: bool,
}

#[derive(Clone, Debug)]
pub struct Attr {
    pub ino: u64,
    pub dir: bool,
    pub size: u64,
    pub mtime: SystemTime,
    pub writable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Transfer {
    pub ino: u64,
    pub name: String,
    pub size: u64,
    pub sent: u64,
    pub error: Option<String>,
}

#[derive(Default)]
struct ReadCache {
    start: u64,
    data: Vec<u8>,
    next: u64,
}

pub struct Engine {
    rt: Runtime,
    device: MtpDevice,
    storages: Vec<Storage>,
    writable: bool,
    tree: Mutex<Tree>,
    ops: Mutex<()>,
    staging: Mutex<()>,
    dir: PathBuf,
    reads: Mutex<HashMap<u64, Arc<Mutex<ReadCache>>>>,
    counter: AtomicU64,
    gone: AtomicBool,
    stop: AtomicBool,
    notices: Mutex<Vec<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Android's shared storage ignores case, and macOS sends decomposed Unicode.
fn key(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// Files macOS scatters over every volume.
fn is_noise(name: &str) -> bool {
    name.starts_with("._")
        || matches!(
            name,
            ".DS_Store"
                | ".Spotlight-V100"
                | ".fseventsd"
                | ".TemporaryItems"
                | ".DocumentRevisions-V100"
                | ".metadata_never_index"
                | ".hidden"
                | ".localized"
                | ".apdisk"
                | ".VolumeIcon.icns"
        )
}

/// A name from the phone that is safe to show as one path component.
fn safe_remote_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// A name Android accepts.
fn check_new_name(name: &str) -> Res<()> {
    let bad = |c: char| c.is_control() || "\\/:*?\"<>|".contains(c);
    if !safe_remote_name(name) || name.contains(bad) || name.starts_with(TEMP_PREFIX) {
        return Err(Errno::EINVAL);
    }
    if name.len() > 255 || name.encode_utf16().count() > 254 {
        return Err(Errno::ENAMETOOLONG);
    }
    Ok(())
}

fn with_suffix(name: &str, suffix: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} {suffix}.{ext}"),
        _ => format!("{name} {suffix}"),
    }
}

fn free_name(children: &HashMap<String, u64>, name: &str, word: &str) -> String {
    (2..)
        .map(|n| with_suffix(name, &format!("({word}{n})")))
        .find(|c| !children.contains_key(&key(c)))
        .unwrap_or_else(|| name.to_owned())
}

/// The phone sends wall-clock time without a zone; it is taken as this Mac's.
fn modified(o: &ObjectInfo) -> SystemTime {
    let local = |d: &mtp_rs::mtp::DateTime| {
        let two = |n: u8| i8::try_from(n).ok();
        jiff::civil::DateTime::new(
            i16::try_from(d.year).ok()?,
            two(d.month)?,
            two(d.day)?,
            two(d.hour)?,
            two(d.minute)?,
            two(d.second)?,
            0,
        )
        .and_then(|t| t.to_zoned(jiff::tz::TimeZone::system()))
        .ok()
    };
    o.modified
        .as_ref()
        .and_then(local)
        .map_or(SystemTime::UNIX_EPOCH, |z| z.timestamp().into())
}

impl Engine {
    /// `staging` is this phone's own folder on the Mac; leftovers in it are picked up again.
    pub fn new(rt: Runtime, device: MtpDevice, staging: PathBuf) -> Result<Arc<Self>, String> {
        let storages = rt
            .block_on(device.storages())
            .map_err(|e| format!("Could not read the phone's storage: {e}"))?;
        if storages.is_empty() {
            return Err("The phone shows no storage. Unlock it and choose File transfer.".into());
        }
        // Copies of the user's files wait in here: nobody else may read them.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&staging)
            .and_then(|()| fs::set_permissions(&staging, Permissions::from_mode(0o700)))
            .map_err(|e| format!("{}: {e}", staging.display()))?;
        let caps = device.capabilities();
        let writable = caps.can_upload && caps.can_delete && caps.can_rename;
        let mut root = Node::new(ROOT, "", true, 0);
        root.listed = Some(Instant::now());
        let mut nodes = HashMap::new();
        let mut next = ROOT + 1;
        for (i, s) in storages.iter().enumerate() {
            let raw = s.info().description.replace(['/', ':', '\0'], "-");
            let mut name = if safe_remote_name(&raw) {
                raw
            } else {
                format!("Storage {}", i + 1)
            };
            if root.children.contains_key(&key(&name)) {
                name = free_name(&root.children, &name, "");
            }
            root.children.insert(key(&name), next);
            nodes.insert(next, Node::new(ROOT, &name, true, i));
            next += 1;
        }
        nodes.insert(ROOT, root);
        let seed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let engine = Arc::new(Self {
            rt,
            device,
            storages,
            writable,
            tree: Mutex::new(Tree {
                nodes,
                next,
                temps: HashSet::new(),
            }),
            ops: Mutex::new(()),
            staging: Mutex::new(()),
            dir: staging,
            reads: Mutex::default(),
            counter: AtomicU64::new(seed),
            gone: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            notices: Mutex::default(),
        });
        engine.recover();
        let up = engine.clone();
        std::thread::Builder::new()
            .name("upload".into())
            .spawn(move || up.upload_loop())
            .map_err(|e| e.to_string())?;
        Ok(engine)
    }

    // ---- for the app -------------------------------------------------------------------------

    /// Files not on the phone yet, failed ones included.
    pub fn transfers(&self) -> Vec<Transfer> {
        let tree = lock(&self.tree);
        let mut v: Vec<_> = tree
            .nodes
            .iter()
            .filter(|(_, n)| n.dirty())
            .map(|(ino, n)| Transfer {
                ino: *ino,
                name: n.name.clone(),
                size: n.size,
                sent: if n.uploading { n.sent } else { 0 },
                error: n.error.clone(),
            })
            .collect();
        v.sort_by_key(|t| (t.sent == 0, t.ino));
        v
    }

    pub fn notices(&self) -> Vec<String> {
        lock(&self.notices).clone()
    }

    pub fn retry(&self, ino: u64) {
        if let Some(n) = lock(&self.tree).nodes.get_mut(&ino) {
            n.error = None;
            n.tries = 0;
            n.retry_at = None;
        }
    }

    /// Copies a file that would not upload to `folder`, under a name that is free there.
    pub fn save_copy(&self, ino: u64, folder: &Path) -> io::Result<PathBuf> {
        let (from, name) = {
            let tree = lock(&self.tree);
            let n = tree.nodes.get(&ino).ok_or(io::ErrorKind::NotFound)?;
            let s = n.staged.as_ref().ok_or(io::ErrorKind::NotFound)?;
            (self.dir.join(&s.id).join("data"), n.name.clone())
        };
        copy_to_free_name(&from, folder, &name)
    }

    pub fn disconnect(&self) {
        self.gone.store(true, Ordering::Relaxed);
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    /// Ends the upload thread. Unsent files stay staged for the next mount.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// (capacity, free) over all storages.
    pub fn space(&self) -> (u64, u64) {
        self.storages.iter().fold((0, 0), |(c, f), s| {
            (
                c.saturating_add(s.info().total_capacity),
                f.saturating_add(s.info().free_space),
            )
        })
    }

    // ---- helpers -----------------------------------------------------------------------------

    fn call<T>(&self, f: impl Future<Output = Result<T, MtpError>>) -> Result<T, MtpError> {
        if self.is_gone() {
            return Err(MtpError::Disconnected);
        }
        let r = self.rt.block_on(f);
        if matches!(
            r,
            Err(MtpError::Disconnected | MtpError::NoDevice | MtpError::DeviceReset)
        ) {
            self.disconnect();
        }
        r
    }

    fn errno(e: MtpError) -> Errno {
        match e {
            MtpError::NotFound | MtpError::StaleHandle => Errno::ENOENT,
            MtpError::AccessDenied | MtpError::PermissionDenied => Errno::EACCES,
            MtpError::Unsupported => Errno::ENOTSUP,
            MtpError::StorageFull => Errno::ENOSPC,
            MtpError::AlreadyExists => Errno::EEXIST,
            MtpError::NameTooLong { .. } => Errno::ENAMETOOLONG,
            _ => Errno::EIO,
        }
    }

    fn can_write(&self, storage: usize) -> bool {
        self.writable && self.storages[storage].info().is_writable
    }

    fn attr_of(&self, ino: u64, n: &Node) -> Attr {
        Attr {
            ino,
            dir: n.dir,
            size: n.size,
            mtime: n.mtime,
            writable: ino != ROOT && self.can_write(n.storage),
        }
    }

    /// A folder that new entries may go into: (its handle, storage, whether it is Mac-only).
    fn target_dir(&self, ino: u64) -> Res<(Option<ObjectHandle>, usize, bool)> {
        let tree = lock(&self.tree);
        let n = tree.nodes.get(&ino).ok_or(Errno::ENOENT)?;
        if !n.dir {
            return Err(Errno::ENOTDIR);
        }
        if ino == ROOT {
            return Err(Errno::EPERM);
        }
        if !self.can_write(n.storage) {
            return Err(Errno::EROFS);
        }
        Ok((n.handle, n.storage, n.local))
    }

    // ---- listing and attributes --------------------------------------------------------------

    fn list(&self, ino: u64, max_age: Duration) -> Res<()> {
        let fresh = |t: &Tree| -> Res<bool> {
            let n = t.nodes.get(&ino).ok_or(Errno::ENOENT)?;
            if !n.dir {
                return Err(Errno::ENOTDIR);
            }
            Ok(ino == ROOT || n.local || n.listed.is_some_and(|t| t.elapsed() < max_age))
        };
        if fresh(&lock(&self.tree))? {
            return Ok(());
        }
        let _ops = lock(&self.ops);
        if fresh(&lock(&self.tree))? {
            return Ok(());
        }
        self.list_with_ops(ino)
    }

    /// Reads the folder from the phone and merges it into the tree. The caller holds `ops`.
    fn list_with_ops(&self, ino: u64) -> Res<()> {
        let (handle, storage) = {
            let tree = lock(&self.tree);
            let n = tree.nodes.get(&ino).ok_or(Errno::ENOENT)?;
            (n.handle, n.storage)
        };
        let mut found = self
            .call(self.storages[storage].collect_objects(handle))
            .map_err(Self::errno)?
            .objects;
        for o in &mut found {
            if o.size == u64::from(u32::MAX)
                && let Ok(full) = self.call(self.storages[storage].get_object_info(o.handle))
            {
                o.size = full.size;
            }
        }
        let mut tree = lock(&self.tree);
        let Tree { nodes, next, temps } = &mut *tree;
        let mut children = std::mem::take(&mut nodes.get_mut(&ino).ok_or(Errno::ENOENT)?.children);
        let by_handle: HashMap<ObjectHandle, u64> = children
            .values()
            .filter_map(|c| nodes[c].handle.map(|h| (h, *c)))
            .collect();
        let mut seen = HashSet::new();
        for o in &found {
            if !safe_remote_name(&o.filename) || temps.contains(&o.filename) {
                continue;
            }
            let k = key(&o.filename);
            let known = by_handle.get(&o.handle).copied().or_else(|| {
                children
                    .get(&k)
                    .copied()
                    .filter(|c| !seen.contains(c) && nodes[c].dir == o.is_folder())
            });
            if let Some(c) = known {
                let n = nodes.get_mut(&c).ok_or(Errno::EIO)?;
                if n.handle.is_none()
                    && let Some(old) = n.old.iter_mut().find(|r| {
                        r.handle == o.handle || (r.folder == handle && r.name == o.filename)
                    })
                {
                    // The file this one was saved over; it goes when the upload is through.
                    old.handle = o.handle;
                    continue;
                }
                let ours_is_new = n.handle.is_none() && n.staged.is_some();
                if !ours_is_new {
                    seen.insert(c);
                    n.found(o.handle, handle, &o.filename);
                    if n.staged.is_none() {
                        n.size = o.size;
                        if o.modified.is_some() {
                            n.mtime = modified(o);
                        }
                    }
                    continue;
                }
                // The phone made a file with the name of one still waiting here: keep both.
                n.name = free_name(&children, &n.name, "Mac ");
                n.generation += 1;
                let renamed = key(&n.name);
                children.remove(&k);
                children.insert(renamed, c);
            }
            let name = if children.contains_key(&k) {
                free_name(&children, &o.filename, "")
            } else {
                o.filename.clone()
            };
            let mut n = Node::new(ino, &name, o.is_folder(), storage);
            n.found(o.handle, handle, &o.filename);
            n.size = o.size;
            n.mtime = modified(o);
            nodes.insert(*next, n);
            children.insert(key(&name), *next);
            seen.insert(*next);
            *next += 1;
        }
        children.retain(|_, c| {
            let n = &nodes[c];
            let keep = seen.contains(c) || n.local || n.staged.is_some() || n.writers > 0;
            if !keep {
                nodes.remove(c);
            }
            keep
        });
        let n = nodes.get_mut(&ino).ok_or(Errno::ENOENT)?;
        n.children = children;
        n.listed = Some(Instant::now());
        Ok(())
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Res<Attr> {
        self.list(parent, LIST_TTL)?;
        let tree = lock(&self.tree);
        let p = tree.nodes.get(&parent).ok_or(Errno::ENOENT)?;
        let ino = *p.children.get(&key(name)).ok_or(Errno::ENOENT)?;
        Ok(self.attr_of(ino, &tree.nodes[&ino]))
    }

    pub fn getattr(&self, ino: u64) -> Res<Attr> {
        let tree = lock(&self.tree);
        Ok(self.attr_of(ino, tree.nodes.get(&ino).ok_or(Errno::ENOENT)?))
    }

    /// Children with an inode above `after`, in inode order, so a listing can go on where it
    /// stopped even when the folder changed meanwhile.
    pub fn readdir(&self, ino: u64, after: u64) -> Res<(u64, Vec<Entry>)> {
        if after == 0 {
            self.list(ino, LIST_TTL)?;
        }
        let tree = lock(&self.tree);
        let n = tree.nodes.get(&ino).ok_or(Errno::ENOENT)?;
        if !n.dir {
            return Err(Errno::ENOTDIR);
        }
        let mut v: Vec<_> = n
            .children
            .values()
            .filter(|c| **c > after)
            .map(|c| (*c, tree.nodes[c].dir, tree.nodes[c].name.clone()))
            .collect();
        v.sort_by_key(|e| e.0);
        Ok((n.parent, v))
    }

    pub fn set_mtime(&self, ino: u64, t: SystemTime) -> Res<()> {
        lock(&self.tree)
            .nodes
            .get_mut(&ino)
            .ok_or(Errno::ENOENT)?
            .mtime = t;
        Ok(())
    }

    /// Extended attributes live in memory: refusing them makes macOS write `._` files instead.
    pub fn xattrs<T>(
        &self,
        ino: u64,
        f: impl FnOnce(&mut HashMap<String, Vec<u8>>) -> T,
    ) -> Res<T> {
        let mut tree = lock(&self.tree);
        Ok(f(&mut tree
            .nodes
            .get_mut(&ino)
            .ok_or(Errno::ENOENT)?
            .xattrs))
    }

    // ---- reading -----------------------------------------------------------------------------

    pub fn read(&self, ino: u64, offset: u64, size: u32) -> Res<Vec<u8>> {
        for attempt in 0..2 {
            let (handle, storage, parent, len) = {
                let tree = lock(&self.tree);
                let n = tree.nodes.get(&ino).ok_or(Errno::ENOENT)?;
                if n.dir {
                    return Err(Errno::EISDIR);
                }
                if offset >= n.size {
                    return Ok(Vec::new());
                }
                let len = u64::from(size).min(n.size - offset) as usize;
                if let Some(s) = &n.staged {
                    let file = s.file.clone();
                    drop(tree);
                    let mut buf = vec![0; len];
                    let got = read_full(&file, &mut buf, offset).map_err(|_| Errno::EIO)?;
                    buf.truncate(got);
                    return Ok(buf);
                }
                (n.handle.ok_or(Errno::EIO)?, n.storage, n.parent, len)
            };
            match self.read_remote(ino, handle, storage, offset, len) {
                Err(MtpError::StaleHandle | MtpError::NotFound) if attempt == 0 => {
                    let _ops = lock(&self.ops);
                    self.list_with_ops(parent)?;
                }
                r => return r.map_err(Self::errno),
            }
        }
        Err(Errno::EIO)
    }

    fn read_remote(
        &self,
        ino: u64,
        handle: ObjectHandle,
        storage: usize,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, MtpError> {
        let cache = {
            let mut all = lock(&self.reads);
            if all.len() > 8 && !all.contains_key(&ino) {
                all.clear();
            }
            all.entry(ino).or_default().clone()
        };
        let mut c = lock(&cache);
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let at = offset + out.len() as u64;
            let end = c.start + c.data.len() as u64;
            if at < c.start || at >= end {
                // Ahead only when reading straight through: Finder peeks at many file heads.
                let want = if at == c.next && at != 0 {
                    READ_AHEAD
                } else {
                    READ_MIN.max((len - out.len()) as u32)
                };
                let data = self.call(self.storages[storage].read_range(handle, at, want))?;
                if data.is_empty() {
                    break;
                }
                c.start = at;
                c.next = at + data.len() as u64;
                c.data = data;
            }
            let from = (at - c.start) as usize;
            let n = (c.data.len() - from).min(len - out.len());
            out.extend_from_slice(&c.data[from..from + n]);
        }
        Ok(out)
    }

    fn forget_reads(&self, ino: u64) {
        lock(&self.reads).remove(&ino);
    }

    // ---- staging -----------------------------------------------------------------------------

    fn new_stage(&self, dirty: bool) -> Res<Staged> {
        let id = format!("{:x}", self.counter.fetch_add(1, Ordering::Relaxed));
        let dir = self.dir.join(&id);
        fs::create_dir_all(&dir).map_err(|_| Errno::EIO)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join("data"))
            .map_err(|_| Errno::EIO)?;
        Ok(Staged {
            id,
            file: Arc::new(file),
            dirty,
            closed: false,
        })
    }

    fn drop_stage(&self, s: &Staged) {
        let _ = fs::remove_dir_all(self.dir.join(&s.id));
    }

    /// Writes the journal entry of `ino`, or removes it when the file is Mac-only.
    fn save_meta(&self, tree: &Tree, ino: u64) -> Res<()> {
        let n = &tree.nodes[&ino];
        let Some(s) = &n.staged else { return Ok(()) };
        let dir = self.dir.join(&s.id);
        if n.local {
            let _ = fs::remove_file(dir.join("meta.json"));
            return Ok(());
        }
        let mut folder = Vec::new();
        let mut at = n.parent;
        while let Some(p) = tree.nodes.get(&at).filter(|p| p.parent != ROOT) {
            folder.push(p.name.clone());
            at = p.parent;
        }
        folder.reverse();
        // The folder is gone from the phone: keep the last entry, which still says where it was.
        let storage = tree.nodes.get(&at).ok_or(Errno::ENOENT)?;
        let meta = Meta {
            storage: storage.name.clone(),
            folder,
            name: n.name.clone(),
            replaces: n.handle.is_some() || !n.old.is_empty(),
            closed: s.closed,
        };
        let write = || -> io::Result<()> {
            fs::write(dir.join("meta.tmp"), serde_json::to_vec(&meta)?)?;
            fs::rename(dir.join("meta.tmp"), dir.join("meta.json"))
        };
        write().map_err(|_| Errno::EIO)
    }

    /// Makes sure `ino` has a staged copy, with the phone's content unless it is being emptied.
    /// The caller holds `staging`.
    fn stage(&self, ino: u64, keep: bool) -> Res<()> {
        let (handle, storage, size) = {
            let tree = lock(&self.tree);
            let n = tree.nodes.get(&ino).ok_or(Errno::ENOENT)?;
            if n.dir {
                return Err(Errno::EISDIR);
            }
            if !self.can_write(n.storage) {
                return Err(Errno::EROFS);
            }
            if n.staged.is_some() {
                return Ok(());
            }
            (n.handle, n.storage, n.size)
        };
        let s = self.new_stage(false)?;
        let copy = || -> Res<()> {
            let handle = handle.ok_or(Errno::EIO)?;
            let mut at = 0;
            while at < size {
                let want = (size - at).min(READ_AHEAD.into()) as u32;
                let data = self
                    .call(self.storages[storage].read_range(handle, at, want))
                    .map_err(Self::errno)?;
                if data.is_empty() {
                    return Err(Errno::EIO);
                }
                s.file.write_all_at(&data, at).map_err(|_| Errno::ENOSPC)?;
                at += data.len() as u64;
            }
            Ok(())
        };
        if keep && let Err(e) = copy() {
            self.drop_stage(&s);
            return Err(e);
        }
        let mut tree = lock(&self.tree);
        let n = tree.nodes.get_mut(&ino).ok_or(Errno::ENOENT)?;
        n.staged = Some(s);
        // From here on the copy is whole (or meant to be empty), so it may be journaled.
        self.save_meta(&tree, ino)
    }

    /// Changes a staged copy. Holding `tree` for the local write keeps the upload thread from
    /// ever seeing half of it.
    fn change(
        &self,
        ino: u64,
        keep: bool,
        f: impl FnOnce(&File, &mut u64) -> io::Result<()>,
    ) -> Res<()> {
        let _staging = lock(&self.staging);
        self.stage(ino, keep)?;
        let mut tree = lock(&self.tree);
        let n = tree.nodes.get_mut(&ino).ok_or(Errno::ENOENT)?;
        let s = n.staged.as_mut().ok_or(Errno::EIO)?;
        s.dirty = true;
        let reopened = std::mem::replace(&mut s.closed, false);
        n.generation += 1;
        n.changed = Instant::now();
        n.mtime = SystemTime::now();
        n.error = None;
        n.tries = 0;
        n.retry_at = None;
        let file = s.file.clone();
        let mut size = n.size;
        if reopened {
            self.save_meta(&tree, ino)?;
        }
        let r = f(&file, &mut size);
        tree.nodes.get_mut(&ino).ok_or(Errno::ENOENT)?.size = size;
        drop(tree);
        self.forget_reads(ino);
        r.map_err(|e| Errno::from_i32(e.raw_os_error().unwrap_or(libc::EIO)))
    }

    pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Res<()> {
        self.change(ino, true, |file, size| {
            file.write_all_at(data, offset)?;
            *size = (*size).max(offset + data.len() as u64);
            Ok(())
        })
    }

    pub fn truncate(&self, ino: u64, to: u64) -> Res<()> {
        if self.getattr(ino)?.size == to {
            return Ok(());
        }
        self.change(ino, to > 0, |file, size| {
            file.set_len(to)?;
            *size = to;
            Ok(())
        })
    }

    pub fn open(&self, ino: u64, write: bool) -> Res<()> {
        let mut tree = lock(&self.tree);
        let n = tree.nodes.get_mut(&ino).ok_or(Errno::ENOENT)?;
        if write {
            if !self.can_write(n.storage) {
                return Err(Errno::EROFS);
            }
            n.writers += 1;
        }
        Ok(())
    }

    pub fn release(&self, ino: u64, write: bool) {
        let mut tree = lock(&self.tree);
        if let Some(n) = tree.nodes.get_mut(&ino)
            && write
        {
            n.writers = n.writers.saturating_sub(1);
            n.changed = Instant::now();
            if n.unlinked && n.writers == 0 {
                tree.nodes.remove(&ino);
            }
        }
    }

    // ---- structure ---------------------------------------------------------------------------

    pub fn create(&self, parent: u64, name: &str) -> Res<Attr> {
        check_new_name(name)?;
        self.list(parent, LIST_TTL)?;
        let _ops = lock(&self.ops);
        let (_, storage, local) = self.target_dir(parent)?;
        let s = self.new_stage(true)?;
        let mut tree = lock(&self.tree);
        if tree.nodes[&parent].children.contains_key(&key(name)) {
            self.drop_stage(&s);
            return Err(Errno::EEXIST);
        }
        let ino = tree.next;
        tree.next += 1;
        let mut n = Node::new(parent, name, false, storage);
        n.local = local || is_noise(name);
        n.staged = Some(s);
        n.writers = 1;
        tree.nodes.insert(ino, n);
        tree.nodes
            .get_mut(&parent)
            .ok_or(Errno::ENOENT)?
            .children
            .insert(key(name), ino);
        self.save_meta(&tree, ino)?;
        Ok(self.attr_of(ino, &tree.nodes[&ino]))
    }

    pub fn mkdir(&self, parent: u64, name: &str) -> Res<Attr> {
        check_new_name(name)?;
        if name == ".Trashes" {
            // Without a Trash, Finder offers to delete at once instead of "moving" to one.
            return Err(Errno::EPERM);
        }
        self.list(parent, LIST_TTL)?;
        let _ops = lock(&self.ops);
        let (handle, storage, local) = self.target_dir(parent)?;
        if lock(&self.tree).nodes[&parent]
            .children
            .contains_key(&key(name))
        {
            return Err(Errno::EEXIST);
        }
        let local = local || is_noise(name);
        let made = if local {
            None
        } else {
            Some(
                self.call(self.storages[storage].create_folder(handle, name))
                    .map_err(Self::errno)?,
            )
        };
        let mut tree = lock(&self.tree);
        let ino = tree.next;
        tree.next += 1;
        let mut n = Node::new(parent, name, true, storage);
        n.local = local;
        n.handle = made;
        n.listed = Some(Instant::now());
        tree.nodes.insert(ino, n);
        tree.nodes
            .get_mut(&parent)
            .ok_or(Errno::ENOENT)?
            .children
            .insert(key(name), ino);
        Ok(self.attr_of(ino, &tree.nodes[&ino]))
    }

    fn child(&self, parent: u64, name: &str) -> Res<u64> {
        let tree = lock(&self.tree);
        let p = tree.nodes.get(&parent).ok_or(Errno::ENOENT)?;
        p.children.get(&key(name)).copied().ok_or(Errno::ENOENT)
    }

    /// Deletes one object. A handle the phone no longer knows is looked up again by name, so a
    /// file is never taken for deleted while it is still there.
    fn delete_remote(&self, storage: usize, r: &Remote) -> Result<(), MtpError> {
        let s = &self.storages[storage];
        match self.call(s.delete(r.handle)) {
            Err(MtpError::StaleHandle | MtpError::NotFound) => {
                let there = self.call(s.collect_objects(r.folder))?.objects;
                match there.iter().find(|o| o.filename == r.name) {
                    Some(o) => self.call(s.delete(o.handle)),
                    None => Ok(()),
                }
            }
            r => r,
        }
    }

    pub fn unlink(&self, parent: u64, name: &str) -> Res<()> {
        self.list(parent, LIST_TTL)?;
        let _ops = lock(&self.ops);
        self.target_dir(parent)?;
        let ino = self.child(parent, name)?;
        let (storage, doomed) = {
            let tree = lock(&self.tree);
            let n = &tree.nodes[&ino];
            if n.dir {
                return Err(Errno::EISDIR);
            }
            (n.storage, n.remotes())
        };
        for r in &doomed {
            self.delete_remote(storage, r).map_err(Self::errno)?;
        }
        self.detach(parent, ino);
        Ok(())
    }

    /// Takes a file out of the tree and drops its staged copy.
    fn detach(&self, parent: u64, ino: u64) {
        let mut tree = lock(&self.tree);
        if let Some(p) = tree.nodes.get_mut(&parent) {
            p.children.retain(|_, c| *c != ino);
        }
        if let Some(n) = tree.nodes.get_mut(&ino) {
            n.unlinked = true;
            n.generation += 1;
            n.handle = None;
            if let Some(s) = &n.staged {
                self.drop_stage(s);
            }
            if n.writers == 0 {
                tree.nodes.remove(&ino);
            }
        }
        drop(tree);
        self.forget_reads(ino);
    }

    pub fn rmdir(&self, parent: u64, name: &str) -> Res<()> {
        self.list(parent, LIST_TTL)?;
        let _ops = lock(&self.ops);
        self.target_dir(parent)?;
        let ino = self.child(parent, name)?;
        self.rmdir_with_ops(parent, ino)
    }

    fn rmdir_with_ops(&self, parent: u64, ino: u64) -> Res<()> {
        let (handle, storage, local) = {
            let tree = lock(&self.tree);
            let n = &tree.nodes[&ino];
            if !n.dir {
                return Err(Errno::ENOTDIR);
            }
            (n.handle, n.storage, n.local)
        };
        if !local {
            // MTP deletes a folder with everything in it, so ask the phone, not the cache.
            let handle = handle.ok_or(Errno::EIO)?;
            let inside = self
                .call(self.storages[storage].collect_objects(Some(handle)))
                .map_err(Self::errno)?;
            if !inside.objects.is_empty() || !inside.skipped.is_empty() {
                return Err(Errno::ENOTEMPTY);
            }
        }
        {
            let tree = lock(&self.tree);
            if tree.nodes[&ino]
                .children
                .values()
                .any(|c| local || !tree.nodes[c].local)
            {
                return Err(Errno::ENOTEMPTY);
            }
        }
        if let Some(h) = handle {
            self.call(self.storages[storage].delete(h))
                .map_err(Self::errno)?;
        }
        let inner: Vec<u64> = lock(&self.tree).nodes[&ino]
            .children
            .values()
            .copied()
            .collect();
        for c in inner {
            self.detach(ino, c);
        }
        self.detach(parent, ino);
        Ok(())
    }

    pub fn rename(&self, from: u64, name: &str, to: u64, new: &str, excl: bool) -> Res<()> {
        check_new_name(new)?;
        self.list(from, LIST_TTL)?;
        self.list(to, LIST_TTL)?;
        let _ops = lock(&self.ops);
        self.target_dir(from)?;
        let (to_handle, to_storage, to_local) = self.target_dir(to)?;
        let ino = self.child(from, name)?;
        let to_local = to_local || is_noise(new);

        // A folder must not move into itself.
        {
            let tree = lock(&self.tree);
            let mut at = to;
            while at != ROOT {
                if at == ino {
                    return Err(Errno::EINVAL);
                }
                at = tree.nodes.get(&at).ok_or(Errno::ENOENT)?.parent;
            }
        }
        let (dir, handle, storage, local, pending) = {
            let tree = lock(&self.tree);
            let n = &tree.nodes[&ino];
            (n.dir, n.handle, n.storage, n.local, n.staged.is_some())
        };
        // Finder copies and deletes instead when told the volumes differ.
        if storage != to_storage || (to_local && !local) || (dir && local != to_local) {
            return Err(Errno::EXDEV);
        }
        let target = self.child(to, new).ok().filter(|t| *t != ino);
        if let Some(t) = target {
            if excl {
                return Err(Errno::EEXIST);
            }
            let t_dir = lock(&self.tree).nodes[&t].dir;
            match (dir, t_dir) {
                (false, true) => return Err(Errno::EISDIR),
                (true, false) => return Err(Errno::ENOTDIR),
                (true, true) => self.rmdir_with_ops(to, t)?,
                (false, false) => {}
            }
        }
        let target = target.filter(|_| !dir);

        if pending {
            // Not on the phone in this form yet: the upload does the replacing.
            let mut tree = lock(&self.tree);
            if let Some(t) = target {
                let old = tree.nodes[&t].remotes();
                tree.nodes
                    .get_mut(&ino)
                    .ok_or(Errno::ENOENT)?
                    .old
                    .extend(old);
            }
            let n = tree.nodes.get_mut(&ino).ok_or(Errno::ENOENT)?;
            n.generation += 1;
            n.changed = Instant::now();
            if let Some(s) = &mut n.staged {
                s.dirty = true;
            }
        } else if let Some(h) = handle {
            // The source stays complete on the phone under one name or the other.
            let s = &self.storages[storage];
            if from != to && name != new && self.child(from, new).is_ok_and(|c| c != ino) {
                return Err(Errno::EXDEV);
            }
            if let Some(t) = target {
                let doomed = lock(&self.tree).nodes[&t].remotes();
                for d in &doomed {
                    self.delete_remote(storage, d).map_err(Self::errno)?;
                }
            }
            if name != new {
                self.call(s.rename(h, new)).map_err(Self::errno)?;
            }
            if from != to {
                let dest = to_handle.unwrap_or(ObjectHandle::ROOT);
                if let Err(e) = self.call(s.move_object(h, dest, None)) {
                    if name != new {
                        let _ = self.call(s.rename(h, name));
                    }
                    return Err(Self::errno(e));
                }
            }
        }
        if let Some(t) = target {
            self.detach(to, t);
        }
        let mut tree = lock(&self.tree);
        tree.nodes
            .get_mut(&from)
            .ok_or(Errno::ENOENT)?
            .children
            .retain(|_, c| *c != ino);
        tree.nodes
            .get_mut(&to)
            .ok_or(Errno::ENOENT)?
            .children
            .insert(key(new), ino);
        let n = tree.nodes.get_mut(&ino).ok_or(Errno::ENOENT)?;
        n.name = new.to_owned();
        n.parent = to;
        if !pending && let Some(h) = handle {
            n.found(h, to_handle, new);
        }
        n.local = to_local;
        // Journal entries hold paths, and a folder takes its waiting files along.
        let waiting: Vec<u64> = tree
            .nodes
            .iter()
            .filter(|(_, n)| n.staged.is_some() && !n.unlinked)
            .map(|(i, _)| *i)
            .collect();
        for i in waiting {
            // The rename is done; an entry that cannot be written shows up when its file is sent.
            let _ = self.save_meta(&tree, i);
        }
        Ok(())
    }

    // ---- uploading ---------------------------------------------------------------------------

    fn upload_loop(&self) {
        while !self.stop.load(Ordering::Relaxed) && !self.is_gone() {
            let next = {
                let tree = lock(&self.tree);
                tree.nodes
                    .iter()
                    .filter(|(_, n)| {
                        n.dirty()
                            && n.writers == 0
                            && n.error.is_none()
                            && n.changed.elapsed() >= QUIET
                            && n.retry_at.is_none_or(|t| Instant::now() >= t)
                    })
                    .map(|(i, _)| *i)
                    .min()
            };
            let Some(ino) = next else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            let r = self.upload(ino);
            let mut tree = lock(&self.tree);
            if let Some(n) = tree.nodes.get_mut(&ino) {
                n.uploading = false;
                n.sent = 0;
                if let Err(e) = r {
                    n.tries += 1;
                    n.retry_at = Some(Instant::now() + Duration::from_secs(2 << n.tries));
                    if n.tries >= MAX_TRIES || matches!(e, MtpError::StorageFull) {
                        n.error = Some(e.to_string());
                    }
                }
            }
        }
    }

    /// Sends one file. `Ok` also when it changed underneath: it is still dirty then, and is picked
    /// up again.
    fn upload(&self, ino: u64) -> Result<(), MtpError> {
        let io_err = |e: io::Error| MtpError::Io {
            message: e.to_string(),
        };
        let (generation, name, parent, dest, storage, file, size, id, retry) = {
            let mut tree = lock(&self.tree);
            let Some(n) = tree.nodes.get_mut(&ino) else {
                return Ok(());
            };
            n.uploading = true;
            n.sent = 0;
            let Some(s) = n.staged.as_mut() else {
                return Ok(());
            };
            s.closed = true;
            let (file, id) = (s.file.clone(), s.id.clone());
            let r = (
                n.generation,
                n.name.clone(),
                n.parent,
                n.storage,
                n.size,
                n.tries > 0,
            );
            tree.temps.insert(format!("{TEMP_PREFIX}{id}.tmp"));
            self.save_meta(&tree, ino).map_err(|_| MtpError::Io {
                message: "its folder is gone, or this Mac's disk is full".into(),
            })?;
            let dest = tree.nodes.get(&r.2).and_then(|p| p.handle);
            (r.0, r.1, r.2, dest, r.3, file, r.4, id, r.5)
        };
        file.sync_all().map_err(io_err)?;
        let s = &self.storages[storage];
        let temp = format!("{TEMP_PREFIX}{id}.tmp");
        let changed = || {
            lock(&self.tree)
                .nodes
                .get(&ino)
                .is_none_or(|n| n.unlinked || n.generation != generation)
                || self.stop.load(Ordering::Relaxed)
        };
        if retry {
            // An earlier try may have left its temporary object; the staged copy is still whole.
            for o in self.call(s.collect_objects(dest))?.objects {
                if o.filename == temp {
                    self.call(s.delete(o.handle))?;
                }
            }
        }

        let mut info = NewObjectInfo::file(&name, size);
        info.filename = temp;
        let discard = |partial: Option<ObjectHandle>| {
            if let Some(h) = partial {
                let _ = self.call(s.delete(h));
            }
        };
        let sent = self.rt.block_on(async {
            let pacing = UploadPacing::MaxWindowTime(Duration::from_secs(2));
            let mut up = s.start_upload(dest, info, pacing).await?;
            let mut at = 0;
            while at < size {
                if changed() {
                    return Ok(Err(up.cancel().await));
                }
                let mut buf = vec![0; (size - at).min(CHUNK as u64) as usize];
                if read_full(&file, &mut buf, at).ok() != Some(buf.len()) {
                    return Ok(Err(up.cancel().await));
                }
                at += buf.len() as u64;
                up.write_chunk(Bytes::from(buf)).await?;
                if let Some(n) = lock(&self.tree).nodes.get_mut(&ino) {
                    n.sent = at;
                }
            }
            up.finish().await.map(Ok)
        });
        let new = match sent {
            Ok(Ok(h)) => h,
            Ok(Err(partial)) => {
                discard(partial);
                return Ok(());
            }
            Err(e) => {
                discard(e.partial);
                if matches!(e.source, MtpError::Disconnected | MtpError::NoDevice) {
                    self.disconnect();
                }
                return Err(e.source);
            }
        };
        let stored = self.call(s.get_object_info(new))?.size;
        if stored != size {
            discard(Some(new));
            return Err(MtpError::Io {
                message: format!("the phone stored {stored} of {size} bytes"),
            });
        }

        // The new content is safe on the phone. Swap it in.
        let _ops = lock(&self.ops);
        let stale = lock(&self.tree)
            .nodes
            .get(&parent)
            .and_then(|p| p.listed)
            .is_none_or(|t| t.elapsed() > LIST_TTL);
        if stale {
            self.list_with_ops(parent)
                .map_err(|_| MtpError::StaleHandle)?;
        }
        if changed() {
            discard(Some(new));
            return Ok(());
        }
        let doomed = lock(&self.tree).nodes[&ino].remotes();
        for r in &doomed {
            self.delete_remote(storage, r)?;
            if let Some(n) = lock(&self.tree).nodes.get_mut(&ino) {
                n.old.retain(|o| o.handle != r.handle);
                if n.handle == Some(r.handle) {
                    n.handle = None;
                }
            }
        }
        self.call(s.rename(new, &name))?;

        let mut tree = lock(&self.tree);
        tree.temps.remove(&format!("{TEMP_PREFIX}{id}.tmp"));
        let Some(n) = tree.nodes.get_mut(&ino) else {
            return Ok(());
        };
        n.found(new, dest, &name);
        n.old.clear();
        if n.generation == generation
            && let Some(s) = n.staged.take()
        {
            self.drop_stage(&s);
        } else {
            self.save_meta(&tree, ino).ok();
        }
        drop(tree);
        self.forget_reads(ino);
        Ok(())
    }

    // ---- recovery ----------------------------------------------------------------------------

    /// Picks up staged files a crash or an unplugged cable left behind.
    fn recover(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for dir in entries.flatten().map(|e| e.path()) {
            let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            let meta = fs::read(dir.join("meta.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Meta>(&b).ok())
                .filter(|m| safe_remote_name(&m.name));
            let Some(meta) = meta else {
                // Never journaled: Finder's own files, or an edit that had not begun.
                if dir.join("data").exists() {
                    let _ = fs::remove_dir_all(&dir);
                }
                continue;
            };
            let r = if meta.closed {
                self.adopt(&id, &dir, &meta)
            } else {
                Err("it was still being written".into())
            };
            if let Err(why) = r {
                let saved = std::env::home_dir()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                    .and_then(|h| {
                        let name = with_suffix(&meta.name, "(recovered)");
                        copy_to_free_name(&dir.join("data"), &h.join("Downloads"), &name)
                    });
                let text = match saved {
                    Ok(_) => {
                        let _ = fs::remove_dir_all(&dir);
                        format!(
                            "\u{201c}{}\u{201d} never reached the phone ({why}). A copy is in Downloads.",
                            meta.name
                        )
                    }
                    Err(_) => format!(
                        "\u{201c}{}\u{201d} never reached the phone ({why}). It is kept in {}.",
                        meta.name,
                        dir.display()
                    ),
                };
                lock(&self.notices).push(text);
            }
        }
    }

    fn adopt(&self, id: &str, dir: &Path, meta: &Meta) -> Result<(), String> {
        let missing = |_| "its folder is gone".to_owned();
        let mut at = self.lookup(ROOT, &meta.storage).map_err(missing)?.ino;
        for part in &meta.folder {
            at = self.lookup(at, part).map_err(missing)?.ino;
        }
        self.list(at, LIST_TTL).map_err(missing)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("data"))
            .map_err(|e| e.to_string())?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let staged = Staged {
            id: id.to_owned(),
            file: Arc::new(file),
            dirty: true,
            closed: true,
        };
        let mut tree = lock(&self.tree);
        let children = &tree.nodes[&at].children;
        let there = children.get(&key(&meta.name)).copied();
        let ino = match there {
            Some(i) if meta.replaces && !tree.nodes[&i].dir && tree.nodes[&i].staged.is_none() => i,
            _ => {
                let name = match there {
                    Some(_) => free_name(children, &meta.name, "Mac "),
                    None => meta.name.clone(),
                };
                let storage = tree.nodes[&at].storage;
                let i = tree.next;
                tree.next += 1;
                tree.nodes.insert(i, Node::new(at, &name, false, storage));
                let p = tree.nodes.get_mut(&at).ok_or("its folder is gone")?;
                p.children.insert(key(&name), i);
                i
            }
        };
        let n = tree.nodes.get_mut(&ino).ok_or("its folder is gone")?;
        n.size = size;
        n.staged = Some(staged);
        // Makes the upload clear out the temporary object of the interrupted try.
        n.tries = 1;
        tree.temps.insert(format!("{TEMP_PREFIX}{id}.tmp"));
        Ok(())
    }

    /// Ends the MTP session. Call it after the volume is unmounted.
    pub fn close(self: Arc<Self>) {
        self.stop();
        for _ in 0..100 {
            if Arc::strong_count(&self) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Ok(e) = Arc::try_unwrap(self)
            && !e.is_gone()
        {
            let Engine {
                rt,
                device,
                storages,
                ..
            } = e;
            drop(storages);
            let _ = rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), device.close()).await
            });
        }
    }
}

fn read_full(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], offset + got as u64)? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

fn copy_to_free_name(from: &Path, folder: &Path, name: &str) -> io::Result<PathBuf> {
    let mut to = folder.join(name);
    let mut n = 2;
    while to.symlink_metadata().is_ok() {
        to = folder.join(with_suffix(name, &format!("({n})")));
        n += 1;
    }
    fs::copy(from, &to)?;
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_the_phone_cannot_leave_their_folder() {
        for bad in ["", ".", "..", "a/b", "/etc", "a\0b"] {
            assert!(!safe_remote_name(bad), "{bad:?}");
        }
        assert!(safe_remote_name("a b.txt"));
        assert!(check_new_name("what?.txt").is_err());
        assert!(check_new_name("caf\u{e9}.txt").is_ok());
    }

    #[test]
    fn a_folder_that_vanishes_does_not_take_a_waiting_file_along() {
        use mtp_rs::virtual_device::{VirtualDeviceConfig, VirtualStorageConfig};
        let (phone, staging) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir(phone.path().join("Trip")).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let config = VirtualDeviceConfig {
            storages: vec![VirtualStorageConfig {
                description: "S".into(),
                capacity: 1 << 30,
                backing_dir: phone.path().into(),
                read_only: false,
            }],
            ..Default::default()
        };
        let device = rt
            .block_on(MtpDevice::builder().open_virtual(config))
            .unwrap();
        let e = Engine::new(rt, device, staging.path().into()).unwrap();
        assert_eq!(
            staging.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let s = e.lookup(ROOT, "S").unwrap().ino;
        let trip = e.lookup(s, "Trip").unwrap().ino;
        let f = e.create(trip, "a.txt").unwrap().ino;
        e.write(f, 0, b"kept").unwrap();
        fs::remove_dir(phone.path().join("Trip")).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        {
            let _ops = lock(&e.ops);
            e.list_with_ops(s).unwrap();
        }
        e.release(f, true);
        let start = Instant::now();
        while lock(&e.tree).nodes[&f].tries == 0 {
            assert!(start.elapsed() < Duration::from_secs(10), "never tried");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Not sent anywhere else, and still here to be saved.
        assert_eq!(fs::read_dir(phone.path()).unwrap().count(), 0);
        let copy = e.save_copy(f, staging.path()).unwrap();
        assert_eq!(fs::read(copy).unwrap(), b"kept");
        e.close();
    }

    #[test]
    fn keys_match_across_case_and_unicode_form() {
        assert_eq!(key("CAFE\u{301}.txt"), key("caf\u{e9}.TXT"));
        assert_eq!(with_suffix("a.tar", "(2)"), "a (2).tar");
        assert_eq!(with_suffix(".nomedia", "(2)"), ".nomedia (2)");
    }
}
