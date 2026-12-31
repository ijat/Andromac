//! The FUSE side: translates requests to [`Engine`] calls and mounts the volume.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, Mode, MountOption, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, ReplyXattr, Request, SecurityContext, Session, SessionUnmounter, SetAttr,
    TimeOrNow, WriteFlags, XattrFlags,
};

use crate::engine::{Attr, Engine};

const TTL: Duration = Duration::from_secs(1);
const BLOCK: u32 = 4096;

pub struct PhoneFs {
    engine: Arc<Engine>,
    uid: u32,
    gid: u32,
}

impl PhoneFs {
    fn attr(&self, a: &Attr) -> FileAttr {
        FileAttr {
            ino: INodeNo(a.ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: a.mtime,
            mtime: a.mtime,
            ctime: a.mtime,
            crtime: a.mtime,
            kind: if a.dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: match (a.dir, a.writable) {
                (true, true) => 0o700,
                (true, false) => 0o500,
                (false, true) => 0o600,
                (false, false) => 0o400,
            },
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        }
    }
}

fn utf8(name: &OsStr) -> Result<&str, Errno> {
    name.to_str().ok_or(Errno::EINVAL)
}

fn writes(flags: OpenFlags) -> bool {
    flags.acc_mode() != OpenAccMode::O_RDONLY
}

fn empty(reply: ReplyEmpty, r: Result<(), Errno>) {
    match r {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

fn xattr(reply: ReplyXattr, size: u32, data: &[u8]) {
    if size == 0 {
        reply.size(data.len() as u32);
    } else if data.len() > size as usize {
        reply.error(Errno::ERANGE);
    } else {
        reply.data(data);
    }
}

impl Filesystem for PhoneFs {
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match utf8(name).and_then(|n| self.engine.lookup(parent.0, n)) {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.engine.getattr(ino.0) {
            Ok(a) => reply.attr(&TTL, &self.attr(&a)),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        // Mode, owner and flags do not exist on the phone; refusing them would fail every copy.
        let run = || {
            if let Some(size) = changes.size {
                self.engine.truncate(ino.0, size)?;
            }
            if let Some(t) = changes.mtime {
                let t = match t {
                    TimeOrNow::SpecificTime(t) => t,
                    TimeOrNow::Now => SystemTime::now(),
                };
                self.engine.set_mtime(ino.0, t)?;
            }
            self.engine.getattr(ino.0)
        };
        match run() {
            Ok(a) => reply.attr(&TTL, &self.attr(&a)),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        match utf8(name).and_then(|n| self.engine.mkdir(parent.0, n)) {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        empty(
            reply,
            utf8(name).and_then(|n| self.engine.unlink(parent.0, n)),
        );
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        empty(
            reply,
            utf8(name).and_then(|n| self.engine.rmdir(parent.0, n)),
        );
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if flags.contains(RenameFlags::RENAME_SWAP) {
            return reply.error(Errno::ENOTSUP);
        }
        let excl = flags.contains(RenameFlags::RENAME_EXCL);
        let run = || {
            let (a, b) = (utf8(name)?, utf8(newname)?);
            self.engine.rename(parent.0, a, newparent.0, b, excl)
        };
        empty(reply, run());
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let write = writes(flags);
        let run = || {
            self.engine.open(ino.0, write)?;
            if write
                && flags.0 & libc::O_TRUNC != 0
                && let Err(e) = self.engine.truncate(ino.0, 0)
            {
                self.engine.release(ino.0, true);
                return Err(e);
            }
            Ok(())
        };
        match run() {
            Ok(()) => reply.opened(FileHandle(write.into()), FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        match utf8(name).and_then(|n| self.engine.create(parent.0, n)) {
            Ok(a) => reply.created(
                &TTL,
                &self.attr(&a),
                Generation(0),
                FileHandle(1),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.engine.read(ino.0, offset, size) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.engine.write(ino.0, offset, data) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        }
    }

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.engine.release(ino.0, fh.0 == 1);
        reply.ok();
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        // Offsets: 1 and 2 are "." and "..", a child's is its inode + 2.
        let (parent, entries) = match self.engine.readdir(ino.0, offset.saturating_sub(2)) {
            Ok(v) => v,
            Err(e) => return reply.error(e),
        };
        let dots = [(1, ino.0, "."), (2, parent, "..")];
        for (at, i, name) in dots {
            if offset < at && reply.add(INodeNo(i), at, FileType::Directory, name) {
                return reply.ok();
            }
        }
        for (i, dir, name) in entries {
            let kind = if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            if reply.add(INodeNo(i), i + 2, kind, &name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let (total, free) = self.engine.space();
        let (b, f) = (total / u64::from(BLOCK), free / u64::from(BLOCK));
        reply.statfs(b, f, f, 1 << 32, 1 << 31, BLOCK, 255, BLOCK);
    }

    fn access(&self, _: &Request, _: INodeNo, _: AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }

    fn setxattr(
        &self,
        _: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        _: XattrFlags,
        position: u32,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let run = || {
            let name = utf8(name)?.to_owned();
            if position != 0 || value.len() > 1 << 20 {
                return Err(Errno::E2BIG);
            }
            self.engine.xattrs(ino.0, |x| {
                x.insert(name, value.to_vec());
            })
        };
        empty(reply, run());
    }

    fn getxattr(&self, _: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let found = utf8(name).and_then(|n| self.engine.xattrs(ino.0, |x| x.get(n).cloned()));
        match found {
            Ok(Some(v)) => xattr(reply, size, &v),
            Ok(None) => reply.error(Errno::NO_XATTR),
            Err(e) => reply.error(e),
        }
    }

    fn listxattr(&self, _: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let names = self.engine.xattrs(ino.0, |x| {
            x.keys()
                .flat_map(|k| k.bytes().chain([0]))
                .collect::<Vec<u8>>()
        });
        match names {
            Ok(v) => xattr(reply, size, &v),
            Err(e) => reply.error(e),
        }
    }

    fn removexattr(&self, _: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let r = utf8(name)
            .and_then(|n| self.engine.xattrs(ino.0, |x| x.remove(n)))
            .and_then(|v| v.map(|_| ()).ok_or(Errno::NO_XATTR));
        empty(reply, r);
    }
}

/// A mounted volume.
pub struct Mounted {
    pub path: PathBuf,
    unmounter: SessionUnmounter,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn dev(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    path.symlink_metadata().ok().map(|m| m.dev())
}

/// Nothing is there, or only the empty folder of a mount that never completed.
fn usable(path: &Path) -> bool {
    match path.symlink_metadata() {
        Err(e) => e.kind() == io::ErrorKind::NotFound,
        Ok(m) => {
            m.is_dir()
                && dev(path) == dev(Path::new("/Volumes"))
                && path.read_dir().is_ok_and(|mut d| d.next().is_none())
        }
    }
}

/// Mounts `engine` as `/Volumes/<name>`, or with a number added when that is taken.
pub fn mount(engine: Arc<Engine>, name: &str) -> io::Result<Mounted> {
    let clean: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_".contains(*c))
        .take(40)
        .collect();
    let clean = match clean.trim() {
        "" => "Android",
        c => c,
    };
    let (label, path) = (1..)
        .map(|n| match n {
            1 => clean.to_owned(),
            n => format!("{clean} {n}"),
        })
        .map(|l| (l.clone(), Path::new("/Volumes").join(l)))
        .find(|(_, p)| usable(p))
        .ok_or(io::ErrorKind::AlreadyExists)?;
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("andromac".into()),
        MountOption::CUSTOM(format!("volname={label}")),
        MountOption::NoExec,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    // Several, so one slow read does not hold up the rest of Finder.
    config.n_threads = Some(6);
    let ids = std::env::home_dir()
        .ok_or(io::ErrorKind::NotFound)?
        .metadata()?;
    let fs = PhoneFs {
        engine,
        uid: std::os::unix::fs::MetadataExt::uid(&ids),
        gid: std::os::unix::fs::MetadataExt::gid(&ids),
    };
    let mut session = Session::new(fs, &path, &config)?;
    let unmounter = session.unmount_callable();
    let thread = std::thread::Builder::new()
        .name("fuse".into())
        .spawn(move || {
            if let Err(e) = session.run() {
                eprintln!("mount ended: {e}");
            }
        })?;
    let mut mounted = Mounted {
        path,
        unmounter,
        thread: Some(thread),
    };
    // The session starts before the volume is attached: wait until the path leads to it.
    for _ in 0..150 {
        let at = dev(&mounted.path);
        if at.is_some() && at != dev(Path::new("/Volumes")) {
            return Ok(mounted);
        }
        if mounted.ended() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    mounted.force();
    Err(io::Error::other("the volume did not appear"))
}

impl Mounted {
    /// Whether the volume was unmounted, by us or with Finder's eject button.
    pub fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Fails with `EBUSY` while a file on it is open.
    pub fn unmount(&mut self) -> io::Result<()> {
        if !self.ended() {
            self.unmounter.unmount()?;
        }
        self.wait();
        Ok(())
    }

    /// Unmounts even with open files.
    pub fn force(&mut self) {
        if self.unmounter.unmount().is_err()
            && let Ok(mut c) = Command::new("/sbin/umount")
                .arg("-f")
                .arg(&self.path)
                .spawn()
        {
            for _ in 0..50 {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        self.wait();
    }

    fn wait(&mut self) {
        for _ in 0..50 {
            if self.ended() {
                if let Some(t) = self.thread.take() {
                    let _ = t.join();
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
