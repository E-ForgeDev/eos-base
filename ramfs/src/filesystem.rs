use std::collections::BTreeMap;
use std::convert::TryInto;
use std::{fs, iter, time};

use std::os::unix::io::AsRawFd;

use indexmap::IndexMap;
use syscall::error::{EACCES, EIO, ENFILE, ENOENT};
use syscall::{Error, Result, TimeSpec, MODE_DIR};

use super::scheme::current_perm;

#[derive(Debug)]
pub struct File {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: usize,
    pub parent: Inode,

    pub open_handles: usize,

    pub atime: TimeSpec,
    pub ctime: TimeSpec,
    pub mtime: TimeSpec,

    pub data: FileData,
}

#[derive(Clone, Debug)]
pub struct Inode(pub usize);

#[derive(Debug)]
pub enum FileData {
    File(Vec<u8>),
    Directory(IndexMap<String, Inode>),
}
impl FileData {
    pub fn size(&self) -> usize {
        match self {
            &Self::File(ref data) => data.len(),
            &Self::Directory(_) => 0,
        }
    }
}

pub struct Filesystem {
    pub files: BTreeMap<usize, File>,
    pub memory_file: fs::File,
    pub last_inode_number: usize,
}
impl Filesystem {
    pub const DEFAULT_BLOCK_SIZE: u32 = 4096;
    pub const ROOT_INODE: usize = 1;

    pub fn new() -> Result<Self> {
        Ok(Self {
            files: iter::once((Self::ROOT_INODE, Self::create_root_inode())).collect(),
            memory_file: fs::File::open("/scheme/memory").or(Err(Error::new(EIO)))?,
            last_inode_number: Self::ROOT_INODE,
        })
    }
    fn create_root_inode() -> File {
        let cur_time = current_time();
        File {
            atime: cur_time,
            ctime: cur_time,
            mtime: cur_time,

            mode: MODE_DIR | 0o755,
            nlink: 1,
            open_handles: 0,

            uid: 0,
            gid: 0,

            data: FileData::Directory(IndexMap::new()),
            parent: Inode(Self::ROOT_INODE),
        }
    }
    pub fn get_block_size(&self) -> Result<u32> {
        Ok(libredox::call::fstatvfs(self.memory_file.as_raw_fd() as usize)?.f_bsize as u32)
    }
    pub fn block_size(&self) -> u32 {
        self.get_block_size().unwrap_or(Self::DEFAULT_BLOCK_SIZE)
    }
    pub fn next_inode_number(&mut self) -> Result<usize> {
        let next = self
            .last_inode_number
            .checked_add(1)
            .ok_or(Error::new(ENFILE))?;
        self.last_inode_number = next;
        Ok(next)
    }
    fn resolve_generic(&self, parts: Vec<&str>, uid: u32, gid: u32) -> Result<usize> {
        let mut current_file = self
            .files
            .get(&Self::ROOT_INODE)
            .ok_or(Error::new(ENOENT))?;
        let mut current_inode = Self::ROOT_INODE;

        for part in parts {
            let dentries = match current_file.data {
                FileData::Directory(ref dentries) => dentries,
                FileData::File(_) => return Err(Error::new(ENOENT)),
            };
            let perm = current_perm(&current_file, uid, gid);
            if perm & 0o1 == 0 {
                return Err(Error::new(EACCES));
            }

            current_inode = dentries.get(part).ok_or(Error::new(ENOENT))?.0;
            current_file = self.files.get(&current_inode).ok_or(Error::new(EIO))?;
        }
        Ok(current_inode)
    }
    pub fn resolve_except_last<'a>(
        &self,
        path_bytes: &'a str,
        uid: u32,
        gid: u32,
    ) -> Result<(usize, Option<&'a str>)> {
        let mut parts = canonical_parts(path_bytes);

        let last = if parts.len() >= 1 {
            Some(parts.pop().unwrap())
        } else {
            None
        };

        Ok((self.resolve_generic(parts, uid, gid)?, last))
    }
    pub fn resolve(&self, path: &str, uid: u32, gid: u32) -> Result<usize> {
        let parts = canonical_parts(path);

        self.resolve_generic(parts, uid, gid)
    }
}
pub fn path_components_iter(bytes: &str) -> impl Iterator<Item = &str> + '_ {
    let components_iter = bytes.split(|c| c == '/');
    components_iter.filter(|item| !item.is_empty())
}
/// `path`'s components with `.` and `..` resolved lexically BEFORE any lookup: `.` goes, `..`
/// drops the component before it and stays at the root when there is none. This is what
/// upstream's `RedoxReference::canonical` does since redox-os/base e0f80be5 ("fix ls panic").
///
/// MEASURED 2026-09-11 (E-OS guest): the lookup used to remove a `.` or `..` in place and then
/// unwrap the element at the same index, which is gone when the dot component was the last one.
/// `ls -la /scheme/logging/disk/pci` panicked ramfs (`Option::unwrap()` on a `None` value); the
/// shell never returned, ^C did not help, and `shutdown` typed into it did not power off. The
/// tests below, run against that resolver, also show it resolving `disk/../top` as `disk/top`
/// and handing `.` or `..` to `resolve_except_last`'s callers as the last component.
pub fn canonical_parts(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in path_components_iter(path) {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts
}
pub fn current_time() -> TimeSpec {
    let sys_time = time::SystemTime::now();

    let duration = match sys_time.duration_since(time::SystemTime::UNIX_EPOCH) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("The time is apparently now before the Unix epoch...");

            let negative_duration = e.duration();

            return TimeSpec {
                tv_sec: negative_duration
                    .as_secs()
                    .try_into()
                    .unwrap_or(i64::min_value()),
                tv_nsec: negative_duration
                    .subsec_nanos()
                    .try_into()
                    .unwrap_or(i32::min_value()),
            };
        }
    };

    TimeSpec {
        tv_sec: duration.as_secs().try_into().unwrap_or(i64::max_value()),
        tv_nsec: duration
            .subsec_nanos()
            .try_into()
            .unwrap_or(i32::max_value()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    const ROOT: usize = Filesystem::ROOT_INODE;

    struct Tree {
        fs: Filesystem,
        disk: usize,
        pci: usize,
        log: usize,
        disk_top: usize,
        top: usize,
        secret: usize,
        inner: usize,
        deep: usize,
    }

    fn add(filesystem: &mut Filesystem, parent: usize, name: &str, mode: u16, dir: bool) -> usize {
        let inode = filesystem.next_inode_number().unwrap();
        let now = current_time();
        let data = if dir {
            FileData::Directory(IndexMap::new())
        } else {
            FileData::File(Vec::new())
        };
        let file = File {
            mode,
            uid: 0,
            gid: 0,
            nlink: 1,
            parent: Inode(parent),
            open_handles: 0,
            atime: now,
            ctime: now,
            mtime: now,
            data,
        };
        filesystem.files.insert(inode, file);
        match filesystem.files.get_mut(&parent).unwrap().data {
            FileData::Directory(ref mut dentries) => {
                dentries.insert(name.to_string(), Inode(inode));
            }
            FileData::File(_) => panic!("{}: parent {} is a file", name, parent),
        }
        inode
    }

    /// /disk/pci/ahcid.log, /disk/top, /top, and a root-only /secret holding /secret/inner and
    /// /secret/sub/deep (sub is searchable, secret is not). Built without
    /// `Filesystem::new`, which opens `/scheme/memory` and so only works on Redox.
    fn tree() -> Tree {
        let mut filesystem = Filesystem {
            files: iter::once((ROOT, Filesystem::create_root_inode())).collect(),
            memory_file: fs::File::open("/dev/null").unwrap(),
            last_inode_number: ROOT,
        };
        let disk = add(&mut filesystem, ROOT, "disk", MODE_DIR | 0o755, true);
        let pci = add(&mut filesystem, disk, "pci", MODE_DIR | 0o755, true);
        let log = add(&mut filesystem, pci, "ahcid.log", 0o644, false);
        let disk_top = add(&mut filesystem, disk, "top", 0o644, false);
        let top = add(&mut filesystem, ROOT, "top", 0o644, false);
        let secret = add(&mut filesystem, ROOT, "secret", MODE_DIR | 0o700, true);
        let inner = add(&mut filesystem, secret, "inner", 0o644, false);
        let sub = add(&mut filesystem, secret, "sub", MODE_DIR | 0o755, true);
        let deep = add(&mut filesystem, sub, "deep", 0o644, false);
        Tree {
            fs: filesystem,
            disk,
            pci,
            log,
            disk_top,
            top,
            secret,
            inner,
            deep,
        }
    }

    /// Every case's answer, a panic included, so one run lists all the wrong answers at once.
    fn mismatches<T: PartialEq + std::fmt::Debug>(
        cases: &[(&str, std::result::Result<T, i32>)],
        answer: impl Fn(&str) -> Result<T>,
    ) -> Vec<String> {
        let mut wrong = Vec::new();
        for (path, want) in cases {
            match catch_unwind(AssertUnwindSafe(|| answer(path).map_err(|e| e.errno))) {
                Ok(ref got) if got == want => {}
                Ok(got) => wrong.push(format!("{path:?}: got {got:?}, want {want:?}")),
                Err(_) => wrong.push(format!("{path:?}: PANICKED, want {want:?}")),
            }
        }
        wrong
    }

    #[test]
    fn a_trailing_dot_or_dot_dot_resolves_instead_of_panicking() {
        let t = tree();
        // `ls -la <dir>` looks up `<dir>/.` and `<dir>/..`.
        let cases = [
            ("disk/pci/.", Ok(t.pci)),
            ("disk/pci/..", Ok(t.disk)),
            ("/disk/pci/..", Ok(t.disk)),
            ("disk/pci/../..", Ok(ROOT)),
            ("disk/.", Ok(t.disk)),
            (".", Ok(ROOT)),
            ("..", Ok(ROOT)),
            ("/..", Ok(ROOT)),
            ("", Ok(ROOT)),
            ("disk/pci/./ahcid.log", Ok(t.log)),
        ];
        let wrong = mismatches(&cases, |p| t.fs.resolve(p, 1000, 1000));
        assert!(wrong.is_empty(), "{:#?}", wrong);
    }

    #[test]
    fn dot_dot_in_the_middle_goes_up_not_sideways() {
        let t = tree();
        let cases = [
            ("disk/../top", Ok(t.top)),
            ("disk/pci/../top", Ok(t.disk_top)),
            ("disk/pci/../../top", Ok(t.top)),
            ("../../disk/pci", Ok(t.pci)),
        ];
        let wrong = mismatches(&cases, |p| t.fs.resolve(p, 1000, 1000));
        assert!(wrong.is_empty(), "{:#?}", wrong);
    }

    #[test]
    fn search_permission_is_still_checked_on_every_directory_walked() {
        let t = tree();
        let cases = [
            ("secret", Ok(t.secret)),
            ("secret/inner", Err(EACCES)),
            // `sub` is searchable and is the last directory searched; the refusal has to come
            // from `secret`, earlier on the way.
            ("secret/sub/deep", Err(EACCES)),
            ("disk/../secret/inner", Err(EACCES)),
        ];
        let wrong = mismatches(&cases, |p| t.fs.resolve(p, 1000, 1000));
        assert!(wrong.is_empty(), "{:#?}", wrong);
        let as_root = [
            ("secret/inner", Ok(t.inner)),
            ("secret/sub/deep", Ok(t.deep)),
        ];
        let wrong = mismatches(&as_root, |p| t.fs.resolve(p, 0, 0));
        assert!(wrong.is_empty(), "{:#?}", wrong);
    }

    #[test]
    fn dot_dot_is_lexical_so_the_directory_it_leaves_is_never_searched() {
        // Upstream's behaviour since e0f80be5, and a relaxation against the pinned code, which
        // searched `secret` before it looked at the `..` and so answered EACCES here.
        let t = tree();
        let cases = [("secret/../disk", Ok(t.disk))];
        let wrong = mismatches(&cases, |p| t.fs.resolve(p, 1000, 1000));
        assert!(wrong.is_empty(), "{:#?}", wrong);
    }

    #[test]
    fn the_name_to_create_or_remove_is_never_a_dot() {
        let t = tree();
        let name = |s: &str| Some(s.to_string());
        let cases = [
            ("new.log", Ok((ROOT, name("new.log")))),
            ("disk/pci/new.log", Ok((t.pci, name("new.log")))),
            ("disk/.", Ok((ROOT, name("disk")))),
            ("disk/..", Ok((ROOT, None))),
            ("disk/pci/../new.log", Ok((t.disk, name("new.log")))),
            ("", Ok((ROOT, None))),
        ];
        let wrong = mismatches(&cases, |p| {
            t.fs.resolve_except_last(p, 1000, 1000)
                .map(|(inode, last)| (inode, last.map(str::to_string)))
        });
        assert!(wrong.is_empty(), "{:#?}", wrong);
    }
}
