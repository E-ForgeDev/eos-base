use std::convert::{TryFrom, TryInto};
use std::os::unix::io::AsRawFd;
use std::{mem, str};

use scheme_utils::{FpathWriter, HandleMap};
use syscall::dirent::{DirEntry, DirentBuf, DirentKind};
use syscall::error::{
    EACCES, EBADF, EBADFD, EEXIST, EINVAL, EIO, EISDIR, ENOMEM, ENOSYS, ENOTDIR, ENOTEMPTY,
    EOPNOTSUPP, EOVERFLOW, EPERM, ERANGE,
};
use syscall::flag::{
    StdFsCallKind, O_ACCMODE, O_CREAT, O_DIRECTORY, O_EXCL, O_RDONLY, O_RDWR, O_STAT, O_TRUNC,
    O_WRONLY,
};
use syscall::schemev2::NewFdFlags;
use syscall::{Error, EventFlags, Result, Stat, StatVfs, StdFsCallMeta, TimeSpec, ENOENT};
use syscall::{MODE_DIR, MODE_FILE, MODE_PERM, MODE_TYPE};

use indexmap::IndexMap;

use redox_scheme::scheme::SchemeSync;
use redox_scheme::{CallerCtx, OpenResult};

use crate::filesystem::{self, File, FileData, Filesystem, Inode};

enum Handle {
    Inode(usize),
}

impl Handle {
    fn as_inode(&self) -> Result<usize> {
        match self {
            &Self::Inode(inode) => Ok(inode),
        }
    }
}

pub struct Scheme {
    scheme_name: String,
    filesystem: Filesystem,
    handles: HandleMap<Handle>,
    proc_creds_capability: libredox::Fd,
}
impl Scheme {
    /// Create the scheme, with the name being used for `fpath`.
    pub fn new(scheme_name: String) -> Result<Self> {
        Ok(Self {
            scheme_name,
            filesystem: Filesystem::new()?,
            handles: HandleMap::new(),
            proc_creds_capability: {
                libredox::Fd::open(
                    "/scheme/proc/proc-creds-capability",
                    libredox::flag::O_RDONLY,
                    0,
                )?
            },
        })
    }
    /// Remove a directory entry, where the entry can be both a file or a directory. Used by `unlinkat`.
    pub fn remove_dentry(&mut self, path: &str, uid: u32, gid: u32, directory: bool) -> Result<()> {
        let removed_inode = {
            let (parent_dir_inode, name_to_delete) =
                self.filesystem.resolve_except_last(path, uid, gid)?;
            let name_to_delete = name_to_delete.ok_or(Error::new(EINVAL))?; // can't remove root
            let parent = self
                .filesystem
                .files
                .get_mut(&parent_dir_inode)
                .ok_or(Error::new(EIO))?;

            let mode = current_perm(parent, uid, gid);
            if mode & 0o2 == 0 {
                return Err(Error::new(EACCES));
            }

            let FileData::Directory(ref mut dentries) = parent.data else {
                return Err(Error::new(ENOTDIR));
            };

            let Inode(entry_inode) = dentries
                .shift_remove(name_to_delete)
                .ok_or(Error::new(ENOENT))?;

            if let Some(File {
                data: FileData::Directory(ref data),
                ..
            }) = self.filesystem.files.get(&entry_inode)
            {
                if !directory {
                    return Err(Error::new(EISDIR));
                } else if !data.is_empty() {
                    return Err(Error::new(ENOTEMPTY));
                }
                let parent = self
                    .filesystem
                    .files
                    .get_mut(&parent_dir_inode)
                    .ok_or(Error::new(EIO))?;
                parent.nlink -= 1; // '..' of subdirectory
            }

            entry_inode
        };

        let removed_inode_info = self
            .filesystem
            .files
            .get_mut(&removed_inode)
            .ok_or(Error::new(EIO))?;

        if let FileData::File(_) = removed_inode_info.data {
            if directory {
                return Err(Error::new(EISDIR));
            }
            removed_inode_info.nlink -= 1; // only the parent entry
        } else {
            if !directory {
                return Err(Error::new(ENOTDIR));
            }
            removed_inode_info.nlink -= 2; // both the parent entry and '.'
        }

        if removed_inode_info.nlink == 0 && removed_inode_info.open_handles == 0 {
            self.filesystem.files.remove(&removed_inode);
        }

        Ok(())
    }
}

fn open_existing(
    filesystem: &mut Filesystem,
    path: &str,
    flags: usize,
    uid: u32,
    gid: u32,
) -> Result<Inode> {
    let inode = filesystem.resolve(path, uid, gid)?;
    let file = filesystem.files.get_mut(&inode).ok_or(Error::new(EIO))?;

    if flags & O_STAT == 0 && flags & O_DIRECTORY != 0 && file.mode & MODE_TYPE != MODE_DIR {
        return Err(Error::new(ENOTDIR));
    }

    // Unlike on Linux, which allows directories to be opened without O_DIRECTORY, Redox has no
    // getdents(2) syscall, and thus it adds the additional restriction that directories have
    // to be opened with O_DIRECTORY, if they aren't opened with O_STAT to check whether it's a
    // directory.
    if flags & O_STAT == 0 && flags & O_DIRECTORY == 0 && file.mode & MODE_TYPE == MODE_DIR {
        return Err(Error::new(EISDIR));
    }

    let current_perm = current_perm(file, uid, gid);
    check_permissions(flags, current_perm)?;

    let opened_as_write = flags & O_ACCMODE == O_WRONLY || flags & O_ACCMODE == O_RDWR;

    if flags & O_TRUNC == O_TRUNC && opened_as_write {
        match file.data {
            // file.data and file.mode should match
            FileData::Directory(_) => return Err(Error::new(EBADFD)),

            // If we opened an existing file with O_CREAT and O_TRUNC
            FileData::File(ref mut data) => data.clear(),
        }
    }

    file.open_handles += 1;

    Ok(Inode(inode))
}

/// Everything `openat` does below its dirfd check, with the caller's uid and gid passed in. It
/// takes the filesystem alone so its permission decisions can be tested on a host: a `CallerCtx`
/// cannot be built outside redox-scheme (its `Id` has a private field), and a `Scheme` holds a
/// `libredox::Fd`, whose drop links only on Redox.
fn open_path(
    filesystem: &mut Filesystem,
    path: &str,
    flags: usize,
    fcntl_flags: u32,
    uid: u32,
    gid: u32,
) -> Result<usize> {
    // Existence is decided with the caller's credentials. Resolving as uid 0 answered EEXIST to
    // O_CREAT|O_EXCL for a name inside a directory the caller cannot search, and EACCES
    // otherwise -- a way to learn which names exist there.
    let exists = filesystem.resolve(path, uid, gid).is_ok();
    if flags & O_CREAT != 0 && flags & O_EXCL != 0 && exists {
        return Err(Error::new(EEXIST));
    }

    let inode = if flags & O_CREAT != 0 && exists {
        open_existing(filesystem, path, flags, uid, gid)?.0
    } else if flags & O_CREAT != 0 {
        if flags & O_STAT != 0 {
            return Err(Error::new(EINVAL));
        }

        let (parent_dir_inode, new_name) = filesystem.resolve_except_last(path, uid, gid)?;
        let new_name = new_name.ok_or(Error::new(EINVAL))?; // cannot mkdir /

        // Creating a name needs write and search permission on the directory it goes into, as on
        // POSIX; upstream's cf43be43 ("ramfs: Check dir permission on file creation") checks write
        // only. MEASURED 2026-09-11 (E-OS guest, eos-base 6ffd7f0a): without any check, uid 1000 in
        // a shell root started with `su user` created /scheme/logging/disk/pci/uid1000-created.log
        // inside that root-owned 0755 directory.
        {
            let parent_file = filesystem
                .files
                .get(&parent_dir_inode)
                .ok_or(Error::new(EIO))?;
            if current_perm(parent_file, uid, gid) & 0o3 != 0o3 {
                return Err(Error::new(EACCES));
            }
        }

        let current_time = filesystem::current_time();

        let new_inode_number = filesystem.next_inode_number()?;

        let mut mode = (flags & 0xFFFF) as u16;

        let new_inode = if flags & O_DIRECTORY != 0 {
            if mode & MODE_TYPE == 0 {
                mode |= MODE_DIR
            }
            if mode & MODE_TYPE != MODE_DIR {
                return Err(Error::new(EINVAL));
            }

            File {
                atime: current_time,
                ctime: current_time,
                mtime: current_time,
                gid: gid,
                uid: uid,
                mode,
                nlink: 2, // parent entry, "."
                data: FileData::Directory(IndexMap::new()),
                open_handles: 1,
                parent: Inode(parent_dir_inode),
            }
        } else {
            if mode & MODE_TYPE == 0 {
                mode |= MODE_FILE
            }
            if mode & MODE_TYPE == MODE_DIR {
                return Err(Error::new(EINVAL));
            }

            File {
                atime: current_time,
                ctime: current_time,
                mtime: current_time,
                gid: gid,
                uid: uid,
                mode,
                nlink: 1,
                data: FileData::File(Vec::new()),
                open_handles: 1,
                parent: Inode(parent_dir_inode),
            }
        };
        let current_perm = current_perm(&new_inode, uid, gid);
        check_permissions(flags, current_perm)?;

        filesystem.files.insert(new_inode_number, new_inode);

        let parent_file = filesystem
            .files
            .get_mut(&parent_dir_inode)
            .ok_or(Error::new(EIO))?;
        match parent_file.data {
            FileData::File(_) => return Err(Error::new(EIO)),
            FileData::Directory(ref mut entries) => {
                entries.insert(new_name.to_owned(), Inode(new_inode_number));
            }
        }

        new_inode_number
    } else {
        open_existing(filesystem, path, flags | fcntl_flags as usize, uid, gid)?.0
    };
    Ok(inode)
}

/// chmod on an inode. Only root or the file's owner may change its mode, as on POSIX. MEASURED
/// 2026-09-11 (E-OS guest, eos-base 6ffd7f0a, which had neither this check nor the parent check):
/// uid 1000 in a `su user` shell ran `chmod 777 /scheme/logging/disk/pci` on that root-owned 0755
/// directory, got 0, and the directory became drwxrwxrwx. The parent check in `open_path` passes
/// for such a directory, so it cannot keep a user out alone. Only the permission, setuid, setgid
/// and sticky bits are taken from `mode`; the file type stays.
fn chmod_inode(filesystem: &mut Filesystem, inode: usize, mode: u16, uid: u32) -> Result<()> {
    let file = filesystem.files.get_mut(&inode).ok_or(Error::new(EBADFD))?;
    if uid != 0 && uid != file.uid {
        return Err(Error::new(EPERM));
    }
    let cur_type = file.mode & MODE_TYPE;
    file.mode = (mode & 0o7777) | cur_type;
    Ok(())
}

/// chown on an inode. Root may give a file to anyone. Anyone else may only set a file they already
/// own to their own uid and gid. The kernel's `UserScheme::fchown` refuses other ids on the fchown
/// syscall path, but a StdFsCall of kind Fchown reaches `std_fs_call` without that check, and the
/// kernel cannot know who owns the file, so both rules are enforced here. `u32::MAX` means "leave
/// this id as it is", as in chown(2), and is resolved before the check.
fn chown_inode(
    filesystem: &mut Filesystem,
    inode: usize,
    new_uid: u32,
    new_gid: u32,
    uid: u32,
    gid: u32,
) -> Result<()> {
    let file = filesystem.files.get_mut(&inode).ok_or(Error::new(EBADFD))?;
    let new_uid = if new_uid == u32::MAX {
        file.uid
    } else {
        new_uid
    };
    let new_gid = if new_gid == u32::MAX {
        file.gid
    } else {
        new_gid
    };
    if uid != 0 && (file.uid != uid || new_uid != uid || new_gid != gid) {
        return Err(Error::new(EPERM));
    }
    file.uid = new_uid;
    file.gid = new_gid;
    Ok(())
}

impl SchemeSync for Scheme {
    fn scheme_root(&mut self) -> Result<usize> {
        Ok(self.handles.insert(Handle::Inode(Filesystem::ROOT_INODE)))
    }
    fn openat(
        &mut self,
        dirfd: usize,
        path: &str,
        flags: usize,
        fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        if self.handles.get(dirfd)?.as_inode()? != Filesystem::ROOT_INODE {
            return Err(Error::new(EACCES));
        }

        let inode = open_path(
            &mut self.filesystem,
            path,
            flags,
            fcntl_flags,
            ctx.uid,
            ctx.gid,
        )?;
        let new_id = self.handles.insert(Handle::Inode(inode));
        Ok(OpenResult::ThisScheme {
            number: new_id,
            flags: NewFdFlags::POSITIONED,
        })
    }
    fn unlinkat(&mut self, dirfd: usize, path: &str, flags: usize, ctx: &CallerCtx) -> Result<()> {
        {
            if !self.handles.get(dirfd)?.as_inode()? != Filesystem::ROOT_INODE {
                return Err(Error::new(EACCES));
            }
        }
        self.remove_dentry(
            path,
            ctx.uid,
            ctx.gid,
            flags & syscall::AT_REMOVEDIR == syscall::AT_REMOVEDIR,
        )
    }
    fn read(
        &mut self,
        fd: usize,
        buf: &mut [u8],
        offset: u64,
        fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let Ok(offset) = usize::try_from(offset) else {
            return Ok(0);
        };
        let inode = self.handles.get(fd)?.as_inode()?;
        let file = self
            .filesystem
            .files
            .get_mut(&inode)
            .ok_or(Error::new(EBADFD))?;

        if !matches!((fcntl_flags as usize) & O_ACCMODE, O_RDONLY | O_RDWR) {
            return Err(Error::new(EBADF));
        }

        match file.data {
            FileData::File(ref bytes) => {
                if file.mode & MODE_TYPE == MODE_DIR {
                    return Err(Error::new(EBADFD));
                }
                let src_bytes = bytes.get(offset..).unwrap_or(&[]);
                let bytes_to_read = src_bytes.len().min(buf.len());
                buf[..bytes_to_read].copy_from_slice(&src_bytes[..bytes_to_read]);
                Ok(bytes_to_read)
            }
            FileData::Directory(_) => return Err(Error::new(EISDIR)),
        }
    }
    fn getdents<'buf>(
        &mut self,
        fd: usize,
        mut buf: DirentBuf<&'buf mut [u8]>,
        opaque_offset: u64,
    ) -> Result<DirentBuf<&'buf mut [u8]>> {
        let Ok(offset) = usize::try_from(opaque_offset) else {
            return Ok(buf);
        };
        let inode = self.handles.get(fd)?.as_inode()?;
        let file = self
            .filesystem
            .files
            .get_mut(&inode)
            .ok_or(Error::new(EBADFD))?;

        let FileData::Directory(ref dir) = file.data else {
            return Err(Error::new(ENOTDIR));
        };

        for (i, (dent_name, Inode(dent_inode))) in dir.iter().enumerate().skip(offset) {
            buf.entry(DirEntry {
                inode: *dent_inode as u64,
                name: dent_name,
                kind: DirentKind::Unspecified,
                next_opaque_id: i as u64 + 1,
            })?;
        }
        Ok(buf)
    }
    fn write(
        &mut self,
        fd: usize,
        buf: &[u8],
        offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let Ok(offset) = usize::try_from(offset) else {
            return Ok(0);
        };
        let inode = self.handles.get(fd)?.as_inode()?;
        let file = self
            .filesystem
            .files
            .get_mut(&inode)
            .ok_or(Error::new(EBADFD))?;

        if let &mut FileData::File(ref mut bytes) = &mut file.data {
            if file.mode & MODE_TYPE == MODE_DIR {
                return Err(Error::new(EBADFD));
            }

            // if there's a seek hole, fill it with 0 and continue writing.
            let end_off = offset.checked_add(buf.len()).ok_or(Error::new(EOVERFLOW))?;
            if end_off > bytes.len() {
                let additional = end_off - bytes.len();
                bytes.try_reserve(additional).or(Err(Error::new(ENOMEM)))?;
                bytes.resize(end_off, 0u8);
            }
            bytes[offset..][..buf.len()].copy_from_slice(buf);

            Ok(buf.len())
        } else {
            Err(Error::new(EISDIR))
        }
    }
    fn fchmod(&mut self, fd: usize, mode: u16, ctx: &CallerCtx) -> Result<()> {
        let inode = self.handles.get(fd)?.as_inode()?;
        // chmod arrives as a StdFsCall, and the kernel's kstdfscall puts the call's metadata where
        // CallerCtx's uid and gid are read from: they are the call's arg2, which the caller chooses
        // (relibc sends 0), so they say nothing about who is calling. The caller's ids come from
        // its pid.
        let (_pid, uid, _gid) = get_uid_gid_from_pid(&self.proc_creds_capability, ctx.pid)?;
        chmod_inode(&mut self.filesystem, inode, mode, uid)
    }
    fn fchown(&mut self, fd: usize, uid: u32, gid: u32, ctx: &CallerCtx) -> Result<()> {
        // `fd` is a handle id, as in every other call. It was used as an inode number, so a chown
        // changed the owner of whichever inode had the handle's number.
        let inode = self.handles.get(fd)?.as_inode()?;
        let (_pid, caller_uid, caller_gid) =
            get_uid_gid_from_pid(&self.proc_creds_capability, ctx.pid)?;
        chown_inode(
            &mut self.filesystem,
            inode,
            uid,
            gid,
            caller_uid,
            caller_gid,
        )
    }
    fn fcntl(
        &mut self,
        _inode: usize,
        _cmd: usize,
        _arg: usize,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        Ok(0)
    }
    fn fevent(
        &mut self,
        _inode: usize,
        _flags: EventFlags,
        _ctx: &CallerCtx,
    ) -> Result<EventFlags> {
        // TODO?
        Err(Error::new(ENOSYS))
    }
    fn mmap_prep(
        &mut self,
        _inode: usize,
        _offset: u64,
        _size: usize,
        _flags: syscall::MapFlags,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        // TODO
        Err(Error::new(ENOSYS))
    }
    fn fpath(&mut self, fd: usize, buf: &mut [u8], _ctx: &CallerCtx) -> Result<usize> {
        FpathWriter::with(buf, &self.scheme_name, |w| {
            let mut current_inode = self.handles.get(fd)?.as_inode()?;
            let mut chain = Vec::new();

            let mut current_info = self
                .filesystem
                .files
                .get(&current_inode)
                .ok_or(Error::new(EBADFD))?;

            while current_inode != Filesystem::ROOT_INODE {
                let parent_info = self
                    .filesystem
                    .files
                    .get(&current_info.parent.0)
                    .ok_or(Error::new(EBADFD))?;

                let FileData::Directory(ref dir) = parent_info.data else {
                    return Err(Error::new(EBADFD));
                };
                // TODO: error handling?
                let (name, _) = dir
                    .iter()
                    .find(|(_name, inode)| inode.0 == current_inode)
                    .ok_or(Error::new(ENOENT))?;
                chain.push(&**name);

                current_inode = current_info.parent.0;
                current_info = parent_info;
            }

            for (i, component) in chain.iter().copied().rev().enumerate() {
                if i != 0 {
                    w.push_str("/");
                }
                w.push_str(component);
            }
            Ok(())
        })
    }
    fn frename(&mut self, _inode: usize, _path: &str, _ctx: &CallerCtx) -> Result<usize> {
        // TODO
        Err(Error::new(ENOSYS))
    }
    fn fstat(&mut self, fd: usize, stat: &mut Stat, _ctx: &CallerCtx) -> Result<()> {
        let inode = self.handles.get(fd)?.as_inode()?;

        let block_size = self.filesystem.block_size();
        let file = self
            .filesystem
            .files
            .get_mut(&inode)
            .ok_or(Error::new(EBADFD))?;

        let size = file.data.size().try_into().or(Err(Error::new(EOVERFLOW)))?;

        *stat = Stat {
            st_mode: file.mode,
            st_uid: file.uid,
            st_gid: file.gid,
            st_ino: inode.try_into().map_err(|_| Error::new(EOVERFLOW))?,
            st_nlink: file.nlink.try_into().or(Err(Error::new(EOVERFLOW)))?,
            st_dev: 0,

            st_size: size,
            st_blksize: block_size,
            st_blocks: size.next_multiple_of(u64::from(block_size)),

            st_atime: file
                .atime
                .tv_sec
                .try_into()
                .or(Err(Error::new(EOVERFLOW)))?,
            st_atime_nsec: file
                .atime
                .tv_nsec
                .try_into()
                .or(Err(Error::new(EOVERFLOW)))?,

            st_ctime: file
                .ctime
                .tv_sec
                .try_into()
                .or(Err(Error::new(EOVERFLOW)))?,
            st_ctime_nsec: file
                .ctime
                .tv_nsec
                .try_into()
                .or(Err(Error::new(EOVERFLOW)))?,

            st_mtime: file
                .mtime
                .tv_sec
                .try_into()
                .or(Err(Error::new(EOVERFLOW)))?,
            st_mtime_nsec: file
                .mtime
                .tv_nsec
                .try_into()
                .or(Err(Error::new(EOVERFLOW)))?,
        };

        Ok(())
    }
    fn fstatvfs(&mut self, _inode: usize, stat: &mut StatVfs, _ctx: &CallerCtx) -> Result<()> {
        let abi_stat = libredox::call::fstatvfs(self.filesystem.memory_file.as_raw_fd() as usize)?;
        // TODO: From impl
        *stat = StatVfs {
            f_bavail: abi_stat.f_bavail as u64,
            f_bfree: abi_stat.f_bfree as u64,
            f_blocks: abi_stat.f_blocks as u64,
            f_bsize: abi_stat.f_bsize as u32,
        };

        Ok(())
    }
    fn fsync(&mut self, _inode: usize, _ctx: &CallerCtx) -> Result<()> {
        Ok(())
    }
    fn ftruncate(&mut self, fd: usize, size: u64, _ctx: &CallerCtx) -> Result<()> {
        let inode = self.handles.get(fd)?.as_inode()?;
        let file = self
            .filesystem
            .files
            .get_mut(&inode)
            .ok_or(Error::new(EBADFD))?;

        if file.mode & MODE_TYPE == MODE_DIR {
            return Err(Error::new(EISDIR));
        }
        let size = usize::try_from(size).map_err(|_| Error::new(EOVERFLOW))?;
        match &mut file.data {
            &mut FileData::File(ref mut bytes) => {
                if size > bytes.len() {
                    let additional = size - bytes.len();
                    bytes.try_reserve(additional).or(Err(Error::new(ENOMEM)))?;
                    bytes.resize(size, 0u8)
                } else {
                    bytes.resize(size, 0u8)
                }
            }
            &mut FileData::Directory(_) => return Err(Error::new(EBADFD)),
        }
        Ok(())
    }
    fn futimens(&mut self, fd: usize, times: &[TimeSpec], _ctx: &CallerCtx) -> Result<()> {
        let inode = self.handles.get(fd)?.as_inode()?;
        let file = self
            .filesystem
            .files
            .get_mut(&inode)
            .ok_or(Error::new(EBADFD))?;

        let new_atime = *times.get(0).ok_or(Error::new(EINVAL))?;
        let new_mtime = *times.get(1).ok_or(Error::new(EINVAL))?;

        file.atime = new_atime;
        file.mtime = new_mtime;

        Ok(())
    }

    fn relpathat(
        &mut self,
        dir_id: usize,
        id: usize,
        path: &mut [u8],
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let (&Handle::Inode(dir_inode), &Handle::Inode(mut current_inode)) =
            (self.handles.get(dir_id)?, self.handles.get(id)?)
        else {
            return Err(Error::new(EBADF));
        };

        let mut chain = Vec::new();

        let mut current_info = self
            .filesystem
            .files
            .get(&current_inode)
            .ok_or(Error::new(EBADFD))?;

        while current_inode != dir_inode && current_inode != Filesystem::ROOT_INODE {
            let parent_info = self
                .filesystem
                .files
                .get(&current_info.parent.0)
                .ok_or(Error::new(EBADFD))?;

            let FileData::Directory(ref dir) = parent_info.data else {
                return Err(Error::new(EBADFD));
            };

            let (name, _) = dir
                .iter()
                .find(|(_name, inode)| inode.0 == current_inode)
                .ok_or(Error::new(ENOENT))?;

            chain.push(name);

            current_inode = current_info.parent.0;
            current_info = parent_info;
        }

        let mut offset = 0;
        for (i, component) in chain.iter().rev().enumerate() {
            if i != 0 {
                if offset >= path.len() {
                    return Err(Error::new(ERANGE));
                }
                path[offset] = b'/';
                offset += 1;
            }

            let bytes: &[u8] = component.as_ref();
            if offset + bytes.len() > path.len() {
                return Err(Error::new(ERANGE));
            }

            path[offset..offset + bytes.len()].copy_from_slice(bytes);
            offset += bytes.len();
        }

        Ok(offset)
    }

    fn std_fs_call(
        &mut self,
        id: usize,
        kind: StdFsCallKind,
        payload: &mut [u8],
        metadata: StdFsCallMeta,
        ctx: &CallerCtx,
    ) -> Result<usize> {
        match kind {
            StdFsCallKind::Fchown => {
                let (new_uid, new_gid) = (metadata.arg1 as u32, metadata.arg1 >> 32 as u32);
                let (_pid, uid, gid) = get_uid_gid_from_pid(&self.proc_creds_capability, ctx.pid)?;
                if uid != 0 && (uid != ctx.uid || gid != ctx.gid) {
                    return Err(Error::new(EPERM));
                }
                self.fchown(id, new_uid, new_gid as u32, ctx).map(|_| 0)
            }
            /* TODO: Support Unlinkat using std_fs_call
            Unlinkat => {
                let path = unsafe { str::from_utf8_unchecked(payload) };
                let flags = metadata.arg1;                {
                    if !matches!(
                        self.handles.get(&id).ok_or(Error::new(EBADF))?,
                        Handle::SchemeRoot
                    ) {
                        return Err(Error::new(EACCES));
                    }
                }
                let (_pid, uid, gid) = get_uid_gid_from_pid(&self.proc_creds_capability, ctx.pid)?;
                self.remove_dentry(
                    path,
                    uid,
                    gid,
                    *flags as usize & syscall::AT_REMOVEDIR == syscall::AT_REMOVEDIR,
                )
                .map(|_| 0)
            }
            */
            _ => Err(Error::new(EOPNOTSUPP)),
        }
    }

    fn on_close(&mut self, fd: usize) {
        let Some(Handle::Inode(inode)) = self.handles.remove(fd) else {
            return;
        };
        let Some(inode_info) = self.filesystem.files.get_mut(&inode) else {
            return;
        };

        inode_info.open_handles -= 1;

        if inode_info.nlink == 0 && inode_info.open_handles == 0 {
            self.filesystem.files.remove(&inode);
        }
    }
}
pub fn current_perm(file: &crate::filesystem::File, uid: u32, gid: u32) -> u8 {
    let perm = file.mode & MODE_PERM;

    if uid == 0 {
        // root doesn't have to be checked
        0o7
    } else if uid == file.uid {
        ((perm & 0o700) >> 6) as u8
    } else if gid == file.gid {
        ((perm & 0o70) >> 3) as u8
    } else {
        (perm & 0o7) as u8
    }
}
fn check_permissions(flags: usize, single_mode: u8) -> Result<()> {
    if flags & O_ACCMODE == O_RDONLY && single_mode & 0o4 == 0 {
        return Err(Error::new(EACCES));
    } else if flags & O_ACCMODE == O_WRONLY && single_mode & 0o2 == 0 {
        return Err(Error::new(EACCES));
    } else if flags & O_ACCMODE == O_RDWR && single_mode & 0o6 != 0o6 {
        return Err(Error::new(EACCES));
    }
    Ok(())
}

fn get_uid_gid_from_pid(cap_fd: &libredox::Fd, target_pid: usize) -> Result<(u32, u32, u32)> {
    let mut buffer = [0u8; mem::size_of::<libredox::protocol::ProcMeta>()];
    let _ = libredox::call::get_proc_credentials(cap_fd.raw(), target_pid, &mut buffer).map_err(
        |e| {
            eprintln!(
                "Failed to get process credentials for pid {}: {:?}",
                target_pid, e
            );
            Error::new(EINVAL)
        },
    )?;
    ids_from_proc_meta(&buffer)
}

/// pid, effective uid and effective gid from a `ProcMeta`. Effective ids, because those are what the
/// kernel puts in `CallerCtx` for openat (`Context::caller_ctx`), so a caller is the same user to
/// chmod and chown as it is to open. Offsets 12 and 24, read before, are the real uid and gid.
fn ids_from_proc_meta(buffer: &[u8]) -> Result<(u32, u32, u32)> {
    use libredox::protocol::ProcMeta;
    let pid = read_u32(buffer, mem::offset_of!(ProcMeta, pid))?;
    let uid = read_u32(buffer, mem::offset_of!(ProcMeta, euid))?;
    let gid = read_u32(buffer, mem::offset_of!(ProcMeta, egid))?;
    Ok((pid, uid, gid))
}

fn read_u32(buffer: &[u8], offset: usize) -> Result<u32> {
    let bytes = buffer
        .get(offset..offset + 4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| Error::new(EINVAL))?;

    Ok(u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: usize = Filesystem::ROOT_INODE;
    const USER: u32 = 1000;
    const CREATE: usize = O_CREAT | O_WRONLY | 0o644;

    fn add(
        fs: &mut Filesystem,
        parent: usize,
        name: &str,
        mode: u16,
        uid: u32,
        dir: bool,
    ) -> usize {
        let inode = fs.next_inode_number().unwrap();
        let now = filesystem::current_time();
        let data = if dir {
            FileData::Directory(IndexMap::new())
        } else {
            FileData::File(Vec::new())
        };
        let file = File {
            mode,
            uid,
            gid: uid,
            nlink: if dir { 2 } else { 1 },
            parent: Inode(parent),
            open_handles: 0,
            atime: now,
            ctime: now,
            mtime: now,
            data,
        };
        fs.files.insert(inode, file);
        match fs.files.get_mut(&parent).unwrap().data {
            FileData::Directory(ref mut dentries) => {
                dentries.insert(name.to_string(), Inode(inode));
            }
            FileData::File(_) => panic!("{}: parent {} is a file", name, parent),
        }
        inode
    }

    /// /disk/pci/ahcid.log (root, 0755 directories), /secret/inner (root, 0700), /home (uid 1000,
    /// 0700), /rwonly (uid 1000, 0600: read and write, no search), /wxonly (uid 1000, 0300: write
    /// and search, no read), and /shared (0777) and /grp.log (0666), both owned by root with group
    /// 1000, so uid 1000 can write to them without owning them. Built directly: `Filesystem::new`
    /// opens /scheme/memory, which exists only on Redox.
    fn filesystem() -> Filesystem {
        let now = filesystem::current_time();
        let root = File {
            mode: MODE_DIR | 0o755,
            uid: 0,
            gid: 0,
            nlink: 1,
            parent: Inode(ROOT),
            open_handles: 0,
            atime: now,
            ctime: now,
            mtime: now,
            data: FileData::Directory(IndexMap::new()),
        };
        let mut fs = Filesystem {
            files: std::iter::once((ROOT, root)).collect(),
            memory_file: std::fs::File::open("/dev/null").unwrap(),
            last_inode_number: ROOT,
        };
        let disk = add(&mut fs, ROOT, "disk", MODE_DIR | 0o755, 0, true);
        let pci = add(&mut fs, disk, "pci", MODE_DIR | 0o755, 0, true);
        add(&mut fs, pci, "ahcid.log", MODE_FILE | 0o644, 0, false);
        let secret = add(&mut fs, ROOT, "secret", MODE_DIR | 0o700, 0, true);
        add(&mut fs, secret, "inner", MODE_FILE | 0o644, 0, false);
        add(&mut fs, ROOT, "home", MODE_DIR | 0o700, USER, true);
        add(&mut fs, ROOT, "rwonly", MODE_DIR | 0o600, USER, true);
        add(&mut fs, ROOT, "wxonly", MODE_DIR | 0o300, USER, true);
        let shared = add(&mut fs, ROOT, "shared", MODE_DIR | 0o777, 0, true);
        fs.files.get_mut(&shared).unwrap().gid = USER;
        let grp = add(&mut fs, ROOT, "grp.log", MODE_FILE | 0o666, 0, false);
        fs.files.get_mut(&grp).unwrap().gid = USER;
        fs
    }

    fn errno<T>(r: Result<T>) -> std::result::Result<T, i32> {
        r.map_err(|e| e.errno)
    }

    #[test]
    fn root_still_creates_anywhere() {
        let mut fs = filesystem();
        let a = errno(open_path(&mut fs, "disk/pci/new.log", CREATE, 0, 0, 0));
        let b = errno(open_path(&mut fs, "secret/new.log", CREATE, 0, 0, 0));
        assert!(a.is_ok() && b.is_ok(), "{:?} {:?}", a, b);
    }

    #[test]
    fn without_write_permission_on_the_parent_nothing_is_created() {
        let mut fs = filesystem();
        let file = errno(open_path(
            &mut fs,
            "disk/pci/uid1000-created.log",
            CREATE,
            0,
            USER,
            USER,
        ));
        let dir_flags = O_CREAT | O_DIRECTORY | O_RDONLY | 0o755;
        let dir = errno(open_path(
            &mut fs,
            "disk/pci/newdir",
            dir_flags,
            0,
            USER,
            USER,
        ));
        let file_exists = fs.resolve("disk/pci/uid1000-created.log", 0, 0).is_ok();
        let dir_exists = fs.resolve("disk/pci/newdir", 0, 0).is_ok();
        assert_eq!(
            (file.err(), dir.err(), file_exists, dir_exists),
            (Some(EACCES), Some(EACCES), false, false),
            "file {:?}, dir {:?}",
            file,
            dir
        );
    }

    #[test]
    fn write_permission_without_search_permission_is_not_enough() {
        let mut fs = filesystem();
        let r = errno(open_path(&mut fs, "rwonly/new.log", CREATE, 0, USER, USER));
        assert_eq!(r.err(), Some(EACCES), "{:?}", r);
    }

    #[test]
    fn write_and_search_permission_without_read_is_enough() {
        let mut fs = filesystem();
        let r = errno(open_path(&mut fs, "wxonly/new.log", CREATE, 0, USER, USER));
        assert!(r.is_ok(), "{:?}", r);
    }

    #[test]
    fn the_owner_of_a_writable_searchable_directory_still_creates() {
        let mut fs = filesystem();
        let r = errno(open_path(&mut fs, "home/new.log", CREATE, 0, USER, USER));
        assert!(r.is_ok(), "{:?}", r);
        assert!(fs.resolve("home/new.log", USER, USER).is_ok());
    }

    #[test]
    fn o_excl_does_not_reveal_names_in_a_directory_the_caller_cannot_search() {
        let mut fs = filesystem();
        let existing = errno(open_path(
            &mut fs,
            "secret/inner",
            CREATE | O_EXCL,
            0,
            USER,
            USER,
        ));
        let missing = errno(open_path(
            &mut fs,
            "secret/missing",
            CREATE | O_EXCL,
            0,
            USER,
            USER,
        ));
        assert_eq!(
            (existing.err(), missing.err()),
            (Some(EACCES), Some(EACCES)),
            "existing {:?}, missing {:?}",
            existing,
            missing
        );
    }

    #[test]
    fn o_excl_still_answers_eexist_where_the_caller_can_search() {
        let mut fs = filesystem();
        let r = errno(open_path(
            &mut fs,
            "disk/pci/ahcid.log",
            CREATE | O_EXCL,
            0,
            USER,
            USER,
        ));
        assert_eq!(r.err(), Some(EEXIST), "{:?}", r);
    }

    #[test]
    fn o_creat_on_an_existing_readable_file_still_opens_it() {
        let mut fs = filesystem();
        let r = errno(open_path(
            &mut fs,
            "disk/pci/ahcid.log",
            O_CREAT | O_RDONLY,
            0,
            USER,
            USER,
        ));
        assert!(r.is_ok(), "{:?}", r);
    }

    #[test]
    fn only_root_or_the_owner_changes_a_mode() {
        let mut fs = filesystem();
        let pci = fs.resolve("disk/pci", 0, 0).unwrap();
        let home = fs.resolve("home", 0, 0).unwrap();
        let by_user = errno(chmod_inode(&mut fs, pci, 0o777, USER));
        let pci_mode = fs.files[&pci].mode;
        let created = errno(open_path(
            &mut fs,
            "disk/pci/after-chmod.log",
            CREATE,
            0,
            USER,
            USER,
        ));
        assert_eq!(
            (by_user, pci_mode, created.err()),
            (Err(EPERM), MODE_DIR | 0o755, Some(EACCES)),
            "created {:?}",
            created
        );
        let by_owner = errno(chmod_inode(&mut fs, home, 0o750, USER));
        let by_root = errno(chmod_inode(&mut fs, pci, 0o700, 0));
        assert_eq!(
            (by_owner, fs.files[&home].mode, by_root, fs.files[&pci].mode),
            (Ok(()), MODE_DIR | 0o750, Ok(()), MODE_DIR | 0o700)
        );
    }

    #[test]
    fn chmod_keeps_the_file_type() {
        let mut fs = filesystem();
        let log = fs.resolve("disk/pci/ahcid.log", 0, 0).unwrap();
        let r = errno(chmod_inode(&mut fs, log, MODE_DIR | 0o4755, 0));
        assert_eq!((r, fs.files[&log].mode), (Ok(()), MODE_FILE | 0o4755));
    }

    #[test]
    fn a_user_cannot_take_a_root_owned_directory() {
        let mut fs = filesystem();
        let pci = fs.resolve("disk/pci", 0, 0).unwrap();
        let taken = errno(chown_inode(&mut fs, pci, USER, USER, USER, USER));
        let owner = (fs.files[&pci].uid, fs.files[&pci].gid);
        let chmod = errno(chmod_inode(&mut fs, pci, 0o777, USER));
        assert_eq!((taken, owner, chmod), (Err(EPERM), (0, 0), Err(EPERM)));
    }

    #[test]
    fn a_user_cannot_give_a_file_away_or_move_it_to_another_group() {
        let mut fs = filesystem();
        let home = fs.resolve("home", 0, 0).unwrap();
        let to_root = errno(chown_inode(&mut fs, home, 0, USER, USER, USER));
        let to_group = errno(chown_inode(&mut fs, home, USER, 0, USER, USER));
        let owner = (fs.files[&home].uid, fs.files[&home].gid);
        assert_eq!(
            (to_root, to_group, owner),
            (Err(EPERM), Err(EPERM), (USER, USER))
        );
    }

    #[test]
    fn the_owner_may_keep_their_own_ids_and_root_may_give_a_file_to_anyone() {
        let mut fs = filesystem();
        let home = fs.resolve("home", 0, 0).unwrap();
        let pci = fs.resolve("disk/pci", 0, 0).unwrap();
        let own = errno(chown_inode(&mut fs, home, USER, USER, USER, USER));
        let by_root = errno(chown_inode(&mut fs, pci, USER, 7, 0, 0));
        let owner = (fs.files[&pci].uid, fs.files[&pci].gid);
        assert_eq!((own, by_root, owner), (Ok(()), Ok(()), (USER, 7)));
    }

    #[test]
    fn proc_meta_parsing_reads_the_effective_ids() {
        let meta = libredox::protocol::ProcMeta {
            pid: 52,
            pgid: 5,
            ppid: 6,
            ruid: 0,
            euid: USER,
            suid: 7,
            rgid: 0,
            egid: 1001,
            sgid: 8,
            ens: 9,
            rns: 10,
        };
        // SAFETY: ProcMeta is repr(C) and holds only u32 fields, so it has no padding.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &meta as *const libredox::protocol::ProcMeta as *const u8,
                mem::size_of_val(&meta),
            )
        };
        assert_eq!(errno(ids_from_proc_meta(bytes)), Ok((52, USER, 1001)));
    }

    #[test]
    fn neither_the_group_nor_write_permission_lets_a_user_chmod_or_chown() {
        let mut fs = filesystem();
        let shared = fs.resolve("shared", 0, 0).unwrap();
        let grp = fs.resolve("grp.log", 0, 0).unwrap();
        let chmod = errno(chmod_inode(&mut fs, shared, 0o700, USER));
        let chown = errno(chown_inode(&mut fs, grp, USER, USER, USER, USER));
        let after = (
            fs.files[&shared].mode,
            fs.files[&grp].uid,
            fs.files[&grp].gid,
        );
        assert_eq!(
            (chmod, chown, after),
            (Err(EPERM), Err(EPERM), (MODE_DIR | 0o777, 0, USER))
        );
    }

    #[test]
    fn chown_to_minus_one_leaves_that_id_as_it_is() {
        let mut fs = filesystem();
        let log = fs.resolve("disk/pci/ahcid.log", 0, 0).unwrap();
        let home = fs.resolve("home", 0, 0).unwrap();
        let by_root = errno(chown_inode(&mut fs, log, u32::MAX, 7, 0, 0));
        let by_owner = errno(chown_inode(&mut fs, home, u32::MAX, u32::MAX, USER, USER));
        let log_ids = (fs.files[&log].uid, fs.files[&log].gid);
        let home_ids = (fs.files[&home].uid, fs.files[&home].gid);
        assert_eq!(
            (by_root, log_ids, by_owner, home_ids),
            (Ok(()), (0, 7), Ok(()), (USER, USER))
        );
    }

    #[test]
    fn an_owner_whose_group_is_not_their_uid_may_keep_their_ids() {
        let mut fs = filesystem();
        let home = fs.resolve("home", 0, 0).unwrap();
        let r = errno(chown_inode(&mut fs, home, USER, 1001, USER, 1001));
        let ids = (fs.files[&home].uid, fs.files[&home].gid);
        assert_eq!((r, ids), (Ok(()), (USER, 1001)));
    }
}
