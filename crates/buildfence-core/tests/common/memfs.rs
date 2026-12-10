//! An in-memory filesystem with a virtual clock, for deterministic capture tests.
//!
//! * Every operation advances the virtual clock by `op_cost`, so operations happen at distinct,
//!   known instants.
//! * Timestamps are the virtual time truncated to `granularity`, like a real filesystem clock.
//! * Hooks run a mutation right before the n-th occurrence of an operation on a path, so any
//!   interleaving of capture and writer can be scripted exactly.
//! * Every mutation is logged with its time, so an oracle can decide whether a captured state
//!   existed at some single instant.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use buildfence_core::{Digest, FileKind, FileStat, FileTime, SourceFile, SourceFs};

/// Operations a hook can be attached to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Op {
    Lstat,
    Canonicalize,
    Open,
    Fstat,
    Read,
    Sleep,
}

pub const ALL_HOOKABLE: [Op; 5] = [Op::Lstat, Op::Open, Op::Fstat, Op::Read, Op::Sleep];

type Action = Box<dyn FnMut(&mut MemState)>;

struct Hook {
    op: Op,
    path: PathBuf,
    /// `None`: every occurrence.
    nth: Option<usize>,
    action: Action,
}

struct Inode {
    content: Vec<u8>,
    mtime: Duration,
    ctime: Duration,
}

enum Node {
    File(u64),
    Symlink {
        target: PathBuf,
        ino: u64,
        ctime: Duration,
    },
}

/// Mutable state; hooks receive it to perform writes.
pub struct MemState {
    pub now: Duration,
    pub granularity: Duration,
    pub op_cost: Duration,
    pub read_chunk: usize,
    nodes: BTreeMap<PathBuf, Node>,
    inodes: HashMap<u64, Inode>,
    next_ino: u64,
    history: Vec<(Duration, PathBuf, Option<Digest>)>,
    counts: HashMap<(Op, PathBuf), usize>,
    hooks: Vec<Hook>,
    pub sleeps: Vec<Duration>,
}

/// Virtual start time: a realistic date, deliberately not on a second boundary.
pub const START: Duration = Duration::new(1_700_000_000, 123_456_789);

impl MemState {
    fn stamp(&self) -> Duration {
        let g = self.granularity.as_nanos().max(1);
        Duration::from_nanos((self.now.as_nanos() / g * g) as u64)
    }

    fn record(&mut self, path: &Path, content: Option<&[u8]>) {
        let digest = content.map(Digest::of_bytes);
        self.history.push((self.now, path.to_path_buf(), digest));
    }

    fn new_inode(&mut self, content: &[u8]) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        let t = self.stamp();
        self.inodes.insert(
            ino,
            Inode {
                content: content.to_vec(),
                mtime: t,
                ctime: t,
            },
        );
        ino
    }

    /// Writes in place (same inode), or creates the file.
    pub fn write(&mut self, path: &str, content: &[u8]) {
        let path = PathBuf::from(path);
        let t = self.stamp();
        match self.nodes.get(&path) {
            Some(Node::File(ino)) => {
                let inode = self.inodes.get_mut(ino).unwrap();
                inode.content = content.to_vec();
                inode.mtime = t;
                inode.ctime = t;
            }
            _ => {
                let ino = self.new_inode(content);
                self.nodes.insert(path.clone(), Node::File(ino));
            }
        }
        self.record(&path, Some(content));
    }

    /// Replaces the file with a new inode, like `rename(tmp, path)`.
    pub fn replace(&mut self, path: &str, content: &[u8]) {
        let path = PathBuf::from(path);
        let ino = self.new_inode(content);
        self.nodes.insert(path.clone(), Node::File(ino));
        self.record(&path, Some(content));
    }

    pub fn remove(&mut self, path: &str) {
        let path = PathBuf::from(path);
        self.nodes.remove(&path);
        self.record(&path, None);
    }

    pub fn symlink(&mut self, path: &str, target: &str) {
        let path = PathBuf::from(path);
        let ino = self.next_ino;
        self.next_ino += 1;
        let ctime = self.stamp();
        self.nodes.insert(
            path.clone(),
            Node::Symlink {
                target: PathBuf::from(target),
                ino,
                ctime,
            },
        );
        self.record(&path, None);
    }

    pub fn advance(&mut self, by: Duration) {
        self.now += by;
    }

    pub fn content(&self, path: &str) -> Option<Vec<u8>> {
        match self.nodes.get(Path::new(path)) {
            Some(Node::File(ino)) => Some(self.inodes[ino].content.clone()),
            _ => None,
        }
    }

    fn is_dir(&self, path: &Path) -> bool {
        path == Path::new("/") || self.nodes.keys().any(|k| k != path && k.starts_with(path))
    }

    fn file_time(t: Duration) -> FileTime {
        FileTime::new(t.as_secs() as i64, i64::from(t.subsec_nanos()))
    }

    fn inode_stat(&self, ino: u64) -> FileStat {
        let inode = &self.inodes[&ino];
        FileStat {
            kind: FileKind::File,
            dev: 1,
            ino,
            size: inode.content.len() as u64,
            mtime: Self::file_time(inode.mtime),
            ctime: Self::file_time(inode.ctime),
            mode: 0o100644,
        }
    }

    fn lstat(&self, path: &Path) -> io::Result<FileStat> {
        match self.nodes.get(path) {
            Some(Node::File(ino)) => Ok(self.inode_stat(*ino)),
            Some(Node::Symlink { target, ino, ctime }) => Ok(FileStat {
                kind: FileKind::Symlink,
                dev: 1,
                ino: *ino,
                size: target.as_os_str().len() as u64,
                mtime: Self::file_time(*ctime),
                ctime: Self::file_time(*ctime),
                mode: 0o120777,
            }),
            None if self.is_dir(path) => Ok(FileStat {
                kind: FileKind::Dir,
                dev: 1,
                ino: 0,
                size: 0,
                mtime: FileTime::default(),
                ctime: FileTime::default(),
                mode: 0o040755,
            }),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    /// The file inode a path leads to, following one final symlink.
    fn target_inode(&self, path: &Path) -> io::Result<u64> {
        match self.nodes.get(path) {
            Some(Node::File(ino)) => Ok(*ino),
            Some(Node::Symlink { target, .. }) => match self.nodes.get(target) {
                Some(Node::File(ino)) => Ok(*ino),
                _ => Err(io::ErrorKind::NotFound.into()),
            },
            None if self.is_dir(path) => Err(io::Error::other("is a directory")),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn content_at(&self, path: &Path, t: Duration) -> Option<Digest> {
        self.history
            .iter()
            .rfind(|(when, p, _)| p == path && *when <= t)
            .and_then(|(_, _, digest)| *digest)
    }
}

/// The in-memory filesystem.
pub struct MemFs {
    state: Mutex<MemState>,
}

impl MemFs {
    pub fn new(granularity: Duration) -> Self {
        Self {
            state: Mutex::new(MemState {
                now: START,
                granularity,
                op_cost: Duration::from_micros(1),
                read_chunk: 4,
                nodes: BTreeMap::new(),
                inodes: HashMap::new(),
                next_ino: 100,
                history: Vec::new(),
                counts: HashMap::new(),
                hooks: Vec::new(),
                sleeps: Vec::new(),
            }),
        }
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut MemState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    /// Runs `action` right before the `nth` (1-based) `op` on `path`.
    pub fn hook(
        &self,
        op: Op,
        path: &str,
        nth: usize,
        action: impl FnMut(&mut MemState) + 'static,
    ) {
        self.add_hook(op, path, Some(nth), Box::new(action));
    }

    /// Runs `action` right before every `op` on `path`.
    pub fn hook_every(&self, op: Op, path: &str, action: impl FnMut(&mut MemState) + 'static) {
        self.add_hook(op, path, None, Box::new(action));
    }

    fn add_hook(&self, op: Op, path: &str, nth: Option<usize>, action: Action) {
        self.with(|s| {
            s.hooks.push(Hook {
                op,
                path: PathBuf::from(path),
                nth,
                action,
            })
        });
    }

    pub fn virtual_now(&self) -> Duration {
        self.with(|s| s.now)
    }

    pub fn sleeps(&self) -> Vec<Duration> {
        self.with(|s| s.sleeps.clone())
    }

    /// Mutations (writes, replacements, removals) logged in `(from, to]`.
    pub fn mutations_between(&self, from: Duration, to: Duration) -> usize {
        self.with(|s| {
            s.history
                .iter()
                .filter(|(t, _, _)| *t > from && *t <= to)
                .count()
        })
    }

    /// The earliest instant in `[from, to]` at which every path had the given content.
    pub fn consistent_instant(
        &self,
        captured: &BTreeMap<PathBuf, Digest>,
        from: Duration,
        to: Duration,
    ) -> Option<Duration> {
        let s = self.state.lock().unwrap();
        let mut candidates = vec![from];
        candidates.extend(
            s.history
                .iter()
                .map(|(t, _, _)| *t)
                .filter(|t| *t >= from && *t <= to),
        );
        candidates.into_iter().find(|t| {
            captured
                .iter()
                .all(|(p, d)| s.content_at(p, *t) == Some(*d))
        })
    }

    /// Advances the clock, counts the operation and runs matching hooks, then returns the
    /// locked state for the operation itself.
    fn enter(&self, op: Op, path: &Path) -> MutexGuard<'_, MemState> {
        let mut s = self.state.lock().unwrap();
        let cost = s.op_cost;
        s.now += cost;
        let count = {
            let c = s.counts.entry((op, path.to_path_buf())).or_insert(0);
            *c += 1;
            *c
        };
        let mut hooks = std::mem::take(&mut s.hooks);
        for hook in &mut hooks {
            if hook.op == op && hook.path == path && hook.nth.is_none_or(|n| n == count) {
                (hook.action)(&mut s);
            }
        }
        hooks.append(&mut s.hooks);
        s.hooks = hooks;
        s
    }
}

struct MemFile<'a> {
    fs: &'a MemFs,
    path: PathBuf,
    ino: u64,
    pos: usize,
}

impl Read for MemFile<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let s = self.fs.enter(Op::Read, &self.path);
        let content = &s.inodes[&self.ino].content;
        if self.pos >= content.len() {
            return Ok(0);
        }
        let n = (content.len() - self.pos).min(buf.len()).min(s.read_chunk);
        buf[..n].copy_from_slice(&content[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl SourceFile for MemFile<'_> {
    fn stat(&self) -> io::Result<FileStat> {
        let s = self.fs.enter(Op::Fstat, &self.path);
        Ok(s.inode_stat(self.ino))
    }
}

impl SourceFs for MemFs {
    fn lstat(&self, path: &Path) -> io::Result<FileStat> {
        self.enter(Op::Lstat, path).lstat(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let s = self.enter(Op::Canonicalize, path);
        match s.nodes.get(path) {
            Some(Node::File(_)) => Ok(path.to_path_buf()),
            Some(Node::Symlink { target, .. }) if s.nodes.contains_key(target) => {
                Ok(target.clone())
            }
            Some(Node::Symlink { .. }) => Err(io::ErrorKind::NotFound.into()),
            None if s.is_dir(path) => Ok(path.to_path_buf()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile + '_>> {
        let ino = self.enter(Op::Open, path).target_inode(path)?;
        Ok(Box::new(MemFile {
            fs: self,
            path: path.to_path_buf(),
            ino,
            pos: 0,
        }))
    }

    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + self.virtual_now()
    }

    fn sleep(&self, duration: Duration) {
        self.with(|s| {
            s.now += duration;
            s.sleeps.push(duration);
        });
        drop(self.enter(Op::Sleep, Path::new("")));
    }
}

/// Reads every file once, in order, with no checks: what milestone 1 did. Used to show that a
/// scripted interleaving really is hazardous.
pub fn naive_capture(fs: &MemFs, paths: &[PathBuf]) -> BTreeMap<PathBuf, Digest> {
    let mut sorted = paths.to_vec();
    sorted.sort();
    sorted
        .into_iter()
        .map(|p| {
            let mut file = fs.open(&p).unwrap();
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).unwrap();
            (p, Digest::of_bytes(&buf))
        })
        .collect()
}
