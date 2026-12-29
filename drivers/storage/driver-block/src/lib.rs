use std::cmp;
use std::future::{Future, IntoFuture};
use std::io::{self, Read, Seek, SeekFrom};

use std::collections::BTreeMap;
use std::convert::TryFrom;
use std::fmt::Write;
use std::str;
use std::task::Poll;

use executor::LocalExecutor;
use libredox::Fd;
use partitionlib::{LogicalBlockSize, PartitionTable};
use redox_scheme::scheme::{register_scheme_inner, SchemeAsync, SchemeState};
use redox_scheme::{CallerCtx, OpenResult, RequestKind, Response, SignalBehavior, Socket};
use scheme_utils::{FpathWriter, HandleMap};
use syscall::dirent::DirentBuf;
use syscall::schemev2::NewFdFlags;
use syscall::{
    Error, Result, Stat, EACCES, EAGAIN, EBADF, EINTR, EINVAL, EISDIR, ENOENT, ENOLCK, EOPNOTSUPP,
    EOVERFLOW, EWOULDBLOCK, MODE_DIR, MODE_FILE, O_DIRECTORY, O_STAT,
};

/// Split the read operation into a series of block reads.
/// `read_fn` will be called with a block number to be read, and a buffer to be filled.
/// `read_fn` must return a full block of data.
/// Result will be the number of bytes read.
fn block_read(
    offset: u64,
    blksize: u32,
    buf: &mut [u8],
    mut read_fn: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<usize> {
    // TODO: Yield sometimes, perhaps after a few blocks or something.

    if buf.len() == 0 {
        return Ok(0);
    }
    let to_copy = usize::try_from(
        offset.saturating_add(u64::try_from(buf.len()).expect("buf.len() larger than u64"))
            - offset,
    )
    .expect("bytes to copy larger than usize");
    let mut curr_buf = &mut buf[..to_copy];
    let mut curr_offset = offset;
    let blk_size = usize::try_from(blksize).expect("blksize larger than usize");
    let mut total_read = 0;

    let mut block_bytes = [0u8; 4096];
    let block_bytes = &mut block_bytes[..blk_size];

    while curr_buf.len() > 0 {
        // TODO: Async/await? I mean, shouldn't AHCI be async?

        let blk_offset =
            usize::try_from(curr_offset % u64::from(blksize)).expect("usize smaller than blksize");
        let to_copy = cmp::min(curr_buf.len(), blk_size - blk_offset);
        assert!(blk_offset + to_copy <= blk_size);

        read_fn(curr_offset / u64::from(blksize), block_bytes)?;

        let src_buf = &block_bytes[blk_offset..];

        curr_buf[..to_copy].copy_from_slice(&src_buf[..to_copy]);
        curr_buf = &mut curr_buf[to_copy..];
        curr_offset += u64::try_from(to_copy).expect("bytes to copy larger than u64");
        total_read += to_copy;
    }
    Ok(total_read)
}

pub trait Disk {
    fn block_size(&self) -> u32;
    fn size(&self) -> u64;

    // These operate on a whole multiple of the block size
    // FIXME maybe only operate on a single block worth of data?
    async fn read(&mut self, block: u64, buffer: &mut [u8]) -> syscall::Result<usize>;
    async fn write(&mut self, block: u64, buffer: &[u8]) -> syscall::Result<usize>;

    /// Make every write that has already completed durable, so that it survives a power cut.
    ///
    /// A drive acknowledges a write once it is in its volatile cache and may commit cached blocks
    /// in any order. This is the only thing a filesystem can use to order its writes, so an error
    /// must be reported. There is no default on purpose: a driver that cannot flush has to say so.
    async fn flush(&mut self) -> syscall::Result<()>;
}

impl<T: Disk + ?Sized> Disk for Box<T> {
    fn block_size(&self) -> u32 {
        (**self).block_size()
    }

    fn size(&self) -> u64 {
        (**self).size()
    }

    async fn read(&mut self, block: u64, buffer: &mut [u8]) -> syscall::Result<usize> {
        (**self).read(block, buffer).await
    }

    async fn write(&mut self, block: u64, buffer: &[u8]) -> syscall::Result<usize> {
        (**self).write(block, buffer).await
    }

    async fn flush(&mut self) -> syscall::Result<()> {
        (**self).flush().await
    }
}

pub struct DiskWrapper<T> {
    pub disk: T,
    pub pt: Option<PartitionTable>,
}

impl<T: Disk> DiskWrapper<T> {
    pub fn pt(disk: &mut T, executor: &impl ExecutorTrait) -> Option<PartitionTable> {
        // R-F53. Only 512 and 4096 have a `LogicalBlockSize`, so only they can be searched for a
        // GPT header. Every other size took a bare `_ => return None`, which the consumers of `pt`
        // read as "this medium has no partition table" -- indistinguishable from an unpartitioned
        // disk, and silent about why. The sizes in between now get their MBR read and published,
        // in units decided by what the medium is (see `mbr_on_unusual_block_size`); the sizes
        // outside 512..=4096 are refused and say why.
        let disk_bytes = disk.size();
        let block_size = disk.block_size();
        let bs = match block_size {
            512 => Some(LogicalBlockSize::Lb512),
            4096 => Some(LogicalBlockSize::Lb4096),
            // Below, `Device::read` divides the disk size by the block size, and `block_read`
            // slices a fixed [u8; 4096] to it: zero and anything above 4096 cannot be read here,
            // and reaching either would panic before the first byte. 1..=511 CAN be read that way
            // (the withdrawn eos-base!18 did, and published a table at block size 1), but no block
            // device reports such a size; a value like that is a lie or a bug and is refused as
            // one, rather than treated as a medium that merely lacks a reader.
            other @ (0..=511 | 4097..=u32::MAX) => {
                log::error!(
                    "block size {other} is not one a block device reports (512..=4096); \
                     no partition table is read from this disk"
                );
                return None;
            }
            _ => None,
        };
        struct Device<'a, D: Disk, E: ExecutorTrait> {
            disk: &'a mut D,
            executor: &'a E,
            offset: u64,
        }

        impl<'a, D: Disk, E: ExecutorTrait> Seek for Device<'a, D, E> {
            fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
                let size = i64::try_from(self.disk.size()).or(Err(io::Error::new(
                    io::ErrorKind::Other,
                    "Disk larger than 2^63 - 1 bytes",
                )))?;

                self.offset = match from {
                    SeekFrom::Start(new_pos) => cmp::min(self.disk.size(), new_pos),
                    SeekFrom::Current(new_pos) => {
                        cmp::max(0, cmp::min(size, self.offset as i64 + new_pos)) as u64
                    }
                    SeekFrom::End(new_pos) => cmp::max(0, cmp::min(size + new_pos, size)) as u64,
                };

                Ok(self.offset)
            }
        }
        // TODO: Perhaps this impl should be used in the rest of the scheme.
        impl<'a, D: Disk, E: ExecutorTrait> Read for Device<'a, D, E> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let blksize = self.disk.block_size();
                let size_in_blocks = self.disk.size() / u64::from(blksize);

                let disk = &mut self.disk;

                let read_block = |block: u64, block_bytes: &mut [u8]| {
                    if block >= size_in_blocks {
                        return Err(io::Error::from_raw_os_error(syscall::EOVERFLOW));
                    }

                    let bytes = self.executor.block_on(disk.read(block, block_bytes))?;
                    // A short block read used to be an assert -- one that aborts the daemon
                    // inside `DiskScheme::new`, before `daemon.ready()`. It was unreachable only
                    // while the sizes reaching here were 512 and 4096; `usbscsid` reports
                    // `transfer_len - residue`, so a USB optical drive with a nonzero CSW residue
                    // would have hit it once 2048-byte media were parsed. It is an I/O error now,
                    // and `pt` answers `None`.
                    if bytes != block_bytes.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("block {block}: read {bytes} of {} bytes", block_bytes.len()),
                        ));
                    }
                    Ok(())
                };
                let bytes_read = block_read(self.offset, blksize, buf, read_block)?;

                self.offset += bytes_read as u64;
                Ok(bytes_read)
            }
        }

        let mut device = Device {
            disk,
            offset: 0,
            executor,
        };
        match bs {
            // An error here -- a failed or short block read while looking for the table -- used
            // to be swallowed into `None`, indistinguishable from "no table". It is named now.
            Some(bs) => partitionlib::get_partitions(&mut device, bs)
                .map_err(|e| {
                    log::warn!("block size {block_size} the partition table could not be read ({e}); none published")
                })
                .ok()
                .flatten(),
            None => Self::mbr_on_unusual_block_size(&mut device, disk_bytes, block_size),
        }
    }

    /// The MBR of a medium whose block size is neither 512 nor 4096, published in the units the
    /// medium was authored in and bounded by the medium (E-OS R-F53, second half).
    ///
    /// An MBR needs no block size to READ but one to INTERPRET. On the one common 2048-byte
    /// medium -- a hybrid optical image -- the entries are in 512-byte units, so that the same
    /// bytes boot from a USB stick; on a native disk they are in the device's own blocks. The
    /// hybrid case is recognised by its ISO 9660 descriptor. Either way an entry is published
    /// only if it starts and ends on a block boundary and lies inside the medium; anything else is
    /// dropped and named in the log, never served four times off the mark with full-length
    /// successes (which is what publishing the raw numbers in device blocks would do).
    fn mbr_on_unusual_block_size<D: Read + Seek>(
        device: &mut D,
        disk_bytes: u64,
        block_size: u32,
    ) -> Option<PartitionTable> {
        let bs = u64::from(block_size);
        let table = match partitionlib::get_mbr_partition_table(device) {
            Ok(Some(table)) => table,
            Ok(None) => {
                log::info!("block size {block_size} has no GPT reader and the medium has no MBR signature; no partition table");
                return None;
            }
            Err(e) => {
                log::warn!("block size {block_size} has no GPT reader and the MBR could not be read ({e}); no partition table");
                return None;
            }
        };
        // The descriptor decides the units. A read error here is NOT "no descriptor": guessing
        // device blocks for a hybrid image whose block 16 failed would publish its 512-byte-unit
        // entries four times off the mark -- the exact outcome this path exists to prevent. A
        // reviewer showed it with a disk that fails only that block.
        let hybrid = match partitionlib::has_iso9660_descriptor(device) {
            Ok(hybrid) => hybrid,
            Err(e) => {
                log::warn!("block size {block_size} has no GPT reader and the ISO 9660 descriptor could not be read ({e}); the MBR's units are unknown, no partition table");
                return None;
            }
        };
        let unit = if hybrid { 512 } else { bs };
        log::info!(
            "block size {block_size} has no GPT reader; MBR entries taken in {unit}-byte units ({})",
            if hybrid {
                "ISO 9660 descriptor at byte 32768: a hybrid image authored for 512-byte access"
            } else {
                "no ISO 9660 descriptor: a native disk, entries in its own blocks"
            }
        );
        let mut partitions = Vec::with_capacity(table.partitions.len());
        for (i, p) in table.partitions.iter().enumerate() {
            let fits = p
                .start_lba
                .checked_mul(unit)
                .zip(p.size.checked_mul(unit))
                .filter(|(start, len)| start % bs == 0 && len % bs == 0)
                .filter(|(start, len)| {
                    start.checked_add(*len).is_some_and(|end| end <= disk_bytes)
                });
            match fits {
                Some((start, len)) => partitions.push(partitionlib::Partition {
                    start_lba: start / bs,
                    size: len / bs,
                    ..p.clone()
                }),
                // `i` counts the entries that survived `mbr.rs`'s validity filter, in table
                // order -- not the MBR slot, which the table does not carry.
                None => log::warn!(
                    "block size {block_size} MBR entry {i} of the valid ones (start {} len {} in {unit}-byte units) is not on a block boundary or reaches past the {disk_bytes}-byte medium; not published",
                    p.start_lba, p.size
                ),
            }
        }
        Some(PartitionTable {
            partitions,
            kind: table.kind,
        })
    }

    pub fn new(mut disk: T, executor: &impl ExecutorTrait) -> Self {
        Self {
            pt: Self::pt(&mut disk, executor),
            disk,
        }
    }

    pub fn disk(&self) -> &T {
        &self.disk
    }

    pub fn disk_mut(&mut self) -> &mut T {
        &mut self.disk
    }

    pub fn block_size(&self) -> u32 {
        self.disk.block_size()
    }

    pub fn size(&self) -> u64 {
        self.disk.size()
    }

    /// The block size as a divisor, refused when the device reports 0.
    ///
    /// A zero arrives unvalidated from the media this daemon serves -- `ahcid` reads the ATAPI
    /// READ CAPACITY field straight out of a zeroed DMA buffer, `usbscsid` passes the mode-sense
    /// block length through from a field initialised to 0 -- and every whole-disk path below
    /// divides or takes a remainder by it. Each would panic the daemon, and every disk it serves
    /// with it, on the first access to `disk:N`. `pt` already refuses to parse such a disk; this
    /// refuses to serve it, with EINVAL, wherever `DiskWrapper` or `fstat` makes the divisor --
    /// `blocks_available`'s whole-disk arm, `read`, `write` and `st_blocks`. The free function
    /// `offset_to_block` keeps making its own divisor and carries the same guard.
    fn block_size_nonzero(&self) -> syscall::Result<u64> {
        match self.disk.block_size() {
            0 => Err(syscall::Error::new(EINVAL)),
            n => Ok(u64::from(n)),
        }
    }

    /// Blocks left from `block` to the end of the device, or of the partition when one is
    /// addressed. `Disk::size()` is in BYTES, `Partition::size` in blocks.
    fn blocks_available(&self, part_num: Option<usize>, block: u64) -> syscall::Result<u64> {
        match part_num {
            Some(part_num) => {
                let part = self
                    .pt
                    .as_ref()
                    .ok_or(syscall::Error::new(EBADF))?
                    .partitions
                    .get(part_num)
                    .ok_or(syscall::Error::new(EBADF))?;

                if block >= part.size {
                    return Err(syscall::Error::new(EOVERFLOW));
                }
                Ok(part.size - block)
            }
            None => {
                let blocks = self.disk.size() / self.block_size_nonzero()?;
                Ok(blocks.saturating_sub(block))
            }
        }
    }

    fn abs_block(&self, part_num: Option<usize>, block: u64) -> syscall::Result<u64> {
        match part_num {
            Some(part_num) => {
                let part = self
                    .pt
                    .as_ref()
                    .ok_or(syscall::Error::new(EBADF))?
                    .partitions
                    .get(part_num)
                    .ok_or(syscall::Error::new(EBADF))?;
                Ok(part.start_lba + block)
            }
            None => Ok(block),
        }
    }

    pub async fn read(
        &mut self,
        part_num: Option<usize>,
        block: u64,
        buf: &mut [u8],
    ) -> syscall::Result<usize> {
        let block_size = self.block_size_nonzero()?;
        if buf.len() as u64 % block_size != 0 {
            return Err(Error::new(EINVAL));
        }

        // MEASURED (E-OS `R-F32` and a partition-boundary leak found with it, 2026-09-05):
        // a request that starts inside the device (or partition) but reaches past its end used
        // to be forwarded to the driver unchanged. Two consequences, both reproduced on a
        // file-backed disk: the medium's last blocks were unreadable by ordinary tools, because
        // the driver answered the over-long request with an I/O error instead of a short read
        // (`ahcid` on an ATAPI disc: sense key 5, ILLEGAL REQUEST); and a read that crossed a
        // partition's end silently returned the NEIGHBOURING partition's blocks -- an ESP read
        // could hand out filesystem bytes. Clamp to what is actually addressable and return a
        // short count, which is what every caller of a block device expects at the end.
        let available = self.blocks_available(part_num, block)?;
        if available == 0 {
            return Ok(0);
        }
        // `available * block_size` is a BYTE count and both factors are u64, so casting it to
        // `usize` truncates on a 32-bit target (the tree still builds i586): a 4 GiB medium
        // would give `max_len == 0` and this clamp would hand the driver an empty buffer --
        // a false EOF for a reader. Compare in u64 and only narrow when the request really is
        // longer than what is left.
        let max_len = available * block_size;
        let buf = if buf.len() as u64 > max_len {
            let max_len = usize::try_from(max_len).map_err(|_| Error::new(EINVAL))?;
            &mut buf[..max_len]
        } else {
            buf
        };

        let abs_block = self.abs_block(part_num, block)?;
        self.disk.read(abs_block, buf).await
    }

    pub async fn write(
        &mut self,
        part_num: Option<usize>,
        block: u64,
        buf: &[u8],
    ) -> syscall::Result<usize> {
        let block_size = self.block_size_nonzero()?;
        if buf.len() as u64 % block_size != 0 {
            return Err(Error::new(EINVAL));
        }

        // The same clamp as `read`, and here it is not merely a wrong answer that it prevents:
        // an unclamped write crossing a partition's end would land in the NEXT partition.
        //
        // A write that STARTS at or past the end must not answer `Ok(0)` the way a read does.
        // `Ok(0)` is end-of-file for a reader, but for a writer it is a silent zero-byte
        // success: a caller looping `while written < len` would spin forever. The partition
        // arm of `blocks_available` already returns EOVERFLOW there; give the whole-device arm
        // the same answer instead of a zero.
        let available = self.blocks_available(part_num, block)?;
        if available == 0 {
            return Err(syscall::Error::new(EOVERFLOW));
        }
        // Same u64 comparison as `read`: an `as usize` here would truncate on a 32-bit build.
        let max_len = available * block_size;
        let buf = if buf.len() as u64 > max_len {
            let max_len = usize::try_from(max_len).map_err(|_| Error::new(EINVAL))?;
            &buf[..max_len]
        } else {
            buf
        };

        let abs_block = self.abs_block(part_num, block)?;
        self.disk.write(abs_block, buf).await
    }

    /// Flush the whole device; the cache is not divided by partition.
    pub async fn flush(&mut self) -> syscall::Result<()> {
        self.disk.flush().await
    }
}

/// Turn a byte offset into a block number, refusing one that is not on a block boundary.
///
/// MEASURED (E-OS, 2026-09-05): `offset / block_size` silently dropped the remainder, so a read
/// at, say, byte 6660 of a partition answered with the block that starts at 6656 -- **different
/// data, no error**. It is how a `fatfs` probe came to print a FAT root directory as sixteen
/// identical entries (each 32-byte entry read landed on the same block start) and how E-OS
/// `R-F31` was first mis-filed as "the driver returns a wrong sector". The buffer length is
/// already required to be a whole number of blocks a few lines down in `DiskWrapper`; an offset
/// that is not on a boundary now gets the same answer instead of quietly wrong bytes.
fn offset_to_block(offset: u64, block_size: u32) -> Result<u64> {
    // A zero block size is refused before the remainder is taken (see `block_size_nonzero`).
    if block_size == 0 {
        return Err(Error::new(EINVAL));
    }
    let block_size = u64::from(block_size);
    if offset % block_size != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(offset / block_size)
}

pub struct DiskScheme<T> {
    inner: DiskSchemeInner<T>,
    state: SchemeState,
}

impl<T: Disk> DiskScheme<T> {
    pub fn new(
        daemon: Option<daemon::Daemon>,
        scheme_name: String,
        disks: BTreeMap<u32, T>,
        executor: &impl ExecutorTrait,
    ) -> Self {
        assert!(scheme_name.starts_with("disk"));
        let socket = Socket::nonblock().expect("failed to create disk scheme");

        let mut inner = DiskSchemeInner {
            scheme_name: scheme_name,
            socket,
            disks: disks
                .into_iter()
                .map(|(k, disk)| (k, DiskWrapper::new(disk, executor)))
                .collect(),
            handles: HandleMap::new(),
        };

        let cap_id = inner.scheme_root().expect("failed to get this scheme root");
        register_scheme_inner(&inner.socket, &inner.scheme_name, cap_id)
            .expect("failed to register disk scheme root");

        if let Some(daemon) = daemon {
            daemon.ready();
        }

        Self {
            inner,
            state: SchemeState::new(),
        }
    }

    pub fn event_handle(&self) -> &Fd {
        self.inner.socket.inner()
    }

    /// Process pending and new requests.
    ///
    /// This needs to be called each time there is a new event on the scheme.
    pub async fn tick(&mut self) -> io::Result<()> {
        // Handle new scheme requests
        loop {
            let request = match self.inner.socket.next_request(SignalBehavior::Interrupt) {
                Ok(Some(request)) => request,
                Ok(None) => {
                    // Scheme likely got unmounted
                    // TODO: return this to caller instead
                    std::process::exit(0);
                }
                Err(error) if error.errno == EWOULDBLOCK || error.errno == EAGAIN => break,
                Err(err) if err.errno == EINTR => continue,
                Err(err) => return Err(err.into()),
            };

            let response = match request.kind() {
                RequestKind::Call(call_request) => {
                    // TODO: Spawn a separate task for each scheme call. This would however require the
                    // use of a smarter buffer pool (or direct IO, or a buffer per fd) in order to do
                    // parallel IO. It might also require async-aware locks so that a close() is
                    // correctly ordered wrt IO on the same fd.
                    call_request
                        .handle_async(&mut self.inner, &mut self.state)
                        .await
                }
                RequestKind::SendFd(request) => Response::err(EOPNOTSUPP, request),
                RequestKind::RecvFd(request) => Response::err(EOPNOTSUPP, request),
                RequestKind::Cancellation(_cancellation_request) => {
                    // FIXME implement cancellation
                    continue;
                }
                RequestKind::MsyncMsg | RequestKind::MunmapMsg | RequestKind::MmapMsg => {
                    unreachable!()
                }
                RequestKind::OnClose { id } => {
                    self.inner.on_close(id);
                    continue;
                }
                RequestKind::OnDetach { .. } => continue,
            };
            self.inner
                .socket
                .write_response(response, SignalBehavior::Restart)?;
        }

        Ok(())
    }
}

enum Handle {
    List(Vec<u8>),       // entries
    Disk(u32),           // disk num
    Partition(u32, u32), // disk num, part num
    SchemeRoot,
}

struct DiskSchemeInner<T> {
    scheme_name: String,
    socket: Socket,
    disks: BTreeMap<u32, DiskWrapper<T>>,
    handles: HandleMap<Handle>,
}

pub trait ExecutorTrait {
    fn block_on<'a, O: 'a>(&self, fut: impl IntoFuture<Output = O> + 'a) -> O;
}
impl<Hw: executor::Hardware> ExecutorTrait for LocalExecutor<Hw> {
    fn block_on<'a, O: 'a>(&self, fut: impl IntoFuture<Output = O> + 'a) -> O {
        LocalExecutor::block_on(self, fut)
    }
}
#[deprecated = "use custom executor"]
pub struct FuturesExecutor;

#[allow(deprecated)]
impl ExecutorTrait for FuturesExecutor {
    fn block_on<'a, O: 'a>(&self, fut: impl IntoFuture<Output = O> + 'a) -> O {
        futures::executor::block_on(fut.into_future())
    }
}
pub struct TrivialExecutor;
impl ExecutorTrait for TrivialExecutor {
    fn block_on<'a, O: 'a>(&self, fut: impl IntoFuture<Output = O> + 'a) -> O {
        let mut fut = std::pin::pin!(fut.into_future());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => {
                    log::warn!("TrivialExecutor: future wasn't trivial");
                    continue;
                }
            }
        }
    }
}

impl<T: Disk> DiskSchemeInner<T> {
    // Checks if any conflicting handles already exist
    fn check_locks(&self, disk_i: u32, part_i_opt: Option<u32>) -> Result<()> {
        for (_, handle) in self.handles.iter() {
            match handle {
                Handle::Disk(i) => {
                    if disk_i == *i {
                        return Err(Error::new(ENOLCK));
                    }
                }
                Handle::Partition(i, p) => {
                    if disk_i == *i {
                        match part_i_opt {
                            Some(part_i) => {
                                if part_i == *p {
                                    return Err(Error::new(ENOLCK));
                                }
                            }
                            None => {
                                return Err(Error::new(ENOLCK));
                            }
                        }
                    }
                }
                _ => (),
            }
        }
        Ok(())
    }
}

impl<T: Disk> SchemeAsync for DiskSchemeInner<T> {
    fn scheme_root(&mut self) -> Result<usize> {
        Ok(self.handles.insert(Handle::SchemeRoot))
    }
    async fn openat(
        &mut self,
        dirfd: usize,
        path_str: &str,
        flags: usize,
        _fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> Result<OpenResult> {
        if !matches!(self.handles.get(dirfd)?, Handle::SchemeRoot) {
            return Err(Error::new(EACCES));
        }

        if ctx.uid != 0 {
            return Err(Error::new(EACCES));
        }
        let path_str = path_str.trim_matches('/');

        let handle = if path_str.is_empty() {
            if flags & O_DIRECTORY == O_DIRECTORY || flags & O_STAT == O_STAT {
                let mut list = String::new();

                for (nsid, disk) in self.disks.iter() {
                    write!(list, "{}\n", nsid).unwrap();

                    if disk.pt.is_none() {
                        continue;
                    }
                    for part_num in 0..disk.pt.as_ref().unwrap().partitions.len() {
                        write!(list, "{}p{}\n", nsid, part_num).unwrap();
                    }
                }

                Handle::List(list.into_bytes())
            } else {
                return Err(Error::new(EISDIR));
            }
        } else if let Some(p_pos) = path_str.chars().position(|c| c == 'p') {
            let nsid_str = &path_str[..p_pos];

            if p_pos + 1 >= path_str.len() {
                return Err(Error::new(ENOENT));
            }
            let part_num_str = &path_str[p_pos + 1..];

            let nsid = nsid_str.parse::<u32>().or(Err(Error::new(ENOENT)))?;
            let part_num = part_num_str.parse::<u32>().or(Err(Error::new(ENOENT)))?;

            if let Some(disk) = self.disks.get(&nsid) {
                if disk
                    .pt
                    .as_ref()
                    .ok_or(Error::new(ENOENT))?
                    .partitions
                    .get(part_num as usize)
                    .is_some()
                {
                    self.check_locks(nsid, Some(part_num))?;

                    Handle::Partition(nsid, part_num)
                } else {
                    return Err(Error::new(ENOENT));
                }
            } else {
                return Err(Error::new(ENOENT));
            }
        } else {
            let nsid = path_str.parse::<u32>().or(Err(Error::new(ENOENT)))?;

            if self.disks.contains_key(&nsid) {
                self.check_locks(nsid, None)?;
                Handle::Disk(nsid)
            } else {
                return Err(Error::new(ENOENT));
            }
        };
        let id = self.handles.insert(handle);
        Ok(OpenResult::ThisScheme {
            number: id,
            flags: NewFdFlags::POSITIONED,
        })
    }
    async fn getdents<'buf>(
        &mut self,
        _id: usize,
        _buf: DirentBuf<&'buf mut [u8]>,
        _opaque_offset: u64,
    ) -> Result<DirentBuf<&'buf mut [u8]>> {
        // TODO
        Err(Error::new(EOPNOTSUPP))
    }

    async fn fstat(&mut self, id: usize, stat: &mut Stat, _ctx: &CallerCtx) -> Result<()> {
        match *self.handles.get(id)? {
            Handle::List(ref data) => {
                stat.st_mode = MODE_DIR;
                stat.st_size = data.len() as u64;
                Ok(())
            }
            Handle::Disk(number) => {
                let disk = self.disks.get_mut(&number).ok_or(Error::new(EBADF))?;
                stat.st_mode = MODE_FILE;
                stat.st_blocks = disk.disk().size() / disk.block_size_nonzero()?;
                stat.st_blksize = disk.block_size();
                stat.st_size = disk.size();
                Ok(())
            }
            Handle::Partition(disk_num, part_num) => {
                let disk = self.disks.get_mut(&disk_num).ok_or(Error::new(EBADF))?;
                let part = disk
                    .pt
                    .as_ref()
                    .ok_or(Error::new(EBADF))?
                    .partitions
                    .get(part_num as usize)
                    .ok_or(Error::new(EBADF))?;
                stat.st_mode = MODE_FILE;
                stat.st_size = part.size * u64::from(disk.block_size());
                stat.st_blocks = part.size;
                stat.st_blksize = disk.block_size();
                Ok(())
            }
            Handle::SchemeRoot => Err(Error::new(EBADF)),
        }
    }

    async fn fpath(&mut self, id: usize, buf: &mut [u8], _ctx: &CallerCtx) -> Result<usize> {
        FpathWriter::with_legacy(buf, &self.scheme_name, |w| {
            match *self.handles.get(id)? {
                Handle::List(_) => (),
                Handle::Disk(number) => {
                    write!(w, "{number}").unwrap();
                }
                Handle::Partition(disk_num, part_num) => {
                    write!(w, "{disk_num}p{part_num}").unwrap();
                }
                Handle::SchemeRoot => return Err(Error::new(EBADF)),
            }
            Ok(())
        })
    }

    async fn read(
        &mut self,
        id: usize,
        buf: &mut [u8],
        offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        match *self.handles.get_mut(id)? {
            Handle::List(ref handle) => {
                let src = usize::try_from(offset)
                    .ok()
                    .and_then(|o| handle.get(o..))
                    .unwrap_or(&[]);
                let count = core::cmp::min(src.len(), buf.len());
                buf[..count].copy_from_slice(&src[..count]);
                Ok(count)
            }
            Handle::Disk(number) => {
                let disk = self.disks.get_mut(&number).ok_or(Error::new(EBADF))?;
                let block = offset_to_block(offset, disk.block_size())?;
                disk.read(None, block, buf).await
            }
            Handle::Partition(disk_num, part_num) => {
                let disk = self.disks.get_mut(&disk_num).ok_or(Error::new(EBADF))?;
                let block = offset_to_block(offset, disk.block_size())?;
                disk.read(Some(part_num as usize), block, buf).await
            }
            Handle::SchemeRoot => Err(Error::new(EBADF)),
        }
    }

    async fn write(
        &mut self,
        id: usize,
        buf: &[u8],
        offset: u64,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        match *self.handles.get_mut(id)? {
            Handle::List(_) => Err(Error::new(EBADF)),
            Handle::Disk(number) => {
                let disk = self.disks.get_mut(&number).ok_or(Error::new(EBADF))?;
                let block = offset_to_block(offset, disk.block_size())?;
                disk.write(None, block, buf).await
            }
            Handle::Partition(disk_num, part_num) => {
                let disk = self.disks.get_mut(&disk_num).ok_or(Error::new(EBADF))?;
                let block = offset_to_block(offset, disk.block_size())?;
                disk.write(Some(part_num as usize), block, buf).await
            }
            Handle::SchemeRoot => Err(Error::new(EBADF)),
        }
    }

    // Without this the scheme default answers Ok(()) and nothing reaches the drive.
    async fn fsync(&mut self, id: usize, _ctx: &CallerCtx) -> Result<()> {
        match *self.handles.get(id)? {
            Handle::List(_) => Ok(()),
            Handle::Disk(number) | Handle::Partition(number, _) => {
                let disk = self.disks.get_mut(&number).ok_or(Error::new(EBADF))?;
                disk.flush().await
            }
            Handle::SchemeRoot => Err(Error::new(EBADF)),
        }
    }

    async fn fsize(&mut self, id: usize, _ctx: &CallerCtx) -> Result<u64> {
        Ok(match *self.handles.get_mut(id)? {
            Handle::List(ref handle) => handle.len() as u64,
            Handle::Disk(number) => {
                let disk = self.disks.get_mut(&number).ok_or(Error::new(EBADF))?;
                disk.size()
            }
            Handle::Partition(disk_num, part_num) => {
                let disk = self.disks.get_mut(&disk_num).ok_or(Error::new(EBADF))?;
                let part = disk
                    .pt
                    .as_ref()
                    .ok_or(Error::new(EBADF))?
                    .partitions
                    .get(part_num as usize)
                    .ok_or(Error::new(EBADF))?;

                part.size * u64::from(disk.block_size())
            }
            Handle::SchemeRoot => return Err(Error::new(EBADF)),
        })
    }
}

impl<D: Disk> DiskSchemeInner<D> {
    pub fn on_close(&mut self, id: usize) {
        let _ = self.handles.remove(id);
    }
}

#[cfg(test)]
mod block_size_tests {
    use super::{Disk, DiskWrapper, ExecutorTrait, TrivialExecutor};
    use std::sync::{Mutex, Once};

    /// A disk of `size` bytes with a given block size, holding one ordinary MBR: a single bootable
    /// 0x83 entry at LBA 512, 512 blocks long. No GPT is ever written, so at 512 and 4096 the GPT
    /// reader fails on the signature and the MBR fallback is what publishes -- the suite does not
    /// exercise GPT parsing at all.
    struct MemDisk {
        bytes: Vec<u8>,
        block_size: u32,
        /// A block whose read answers EIO -- a failed sector on the medium.
        fail_block: Option<u64>,
        /// A block whose read returns one byte short -- `usbscsid`'s residue shape.
        short_block: Option<u64>,
    }

    impl MemDisk {
        fn with_mbr(size: usize, block_size: u32) -> Self {
            Self::with_entries(size, block_size, &[(0x83, 512, 512)], false)
        }

        /// `entries` are (type, rel_sector, len) in whatever unit the test means; `iso` stamps an
        /// ISO 9660 primary volume descriptor at byte 32768, which marks a hybrid image.
        fn with_entries(
            size: usize,
            block_size: u32,
            entries: &[(u8, u32, u32)],
            iso: bool,
        ) -> Self {
            let mut bytes = vec![0u8; size];
            for (i, (ty, rel, len)) in entries.iter().enumerate() {
                let e = 446 + 16 * i;
                bytes[e] = 0x80; // bootable
                bytes[e + 4] = *ty;
                bytes[e + 8..e + 12].copy_from_slice(&rel.to_le_bytes());
                bytes[e + 12..e + 16].copy_from_slice(&len.to_le_bytes());
            }
            bytes[510] = 0x55;
            bytes[511] = 0xAA;
            if iso {
                bytes[32768] = 1;
                bytes[32769..32774].copy_from_slice(b"CD001");
            }
            Self {
                bytes,
                block_size,
                fail_block: None,
                short_block: None,
            }
        }
    }

    impl Disk for MemDisk {
        fn block_size(&self) -> u32 {
            self.block_size
        }
        fn size(&self) -> u64 {
            self.bytes.len() as u64
        }
        async fn read(&mut self, block: u64, buffer: &mut [u8]) -> syscall::Result<usize> {
            if self.fail_block == Some(block) {
                return Err(syscall::Error::new(syscall::EIO));
            }
            let at = block as usize * self.block_size as usize;
            buffer.copy_from_slice(&self.bytes[at..at + buffer.len()]);
            if self.short_block == Some(block) {
                return Ok(buffer.len() - 1);
            }
            Ok(buffer.len())
        }
        async fn write(&mut self, block: u64, buffer: &[u8]) -> syscall::Result<usize> {
            let at = block as usize * self.block_size as usize;
            self.bytes[at..at + buffer.len()].copy_from_slice(buffer);
            Ok(buffer.len())
        }
        async fn flush(&mut self) -> syscall::Result<()> {
            Ok(())
        }
    }

    /// The whole point of the change is the log line, and this crate installs no logger -- so the
    /// tests install one. `log::set_logger` is process-global and tests share the process, so it is
    /// installed once and every record is kept, tagged with the thread that logged it; assertions
    /// pick out their own thread's records for the block size in question. libtest runs every
    /// test on a thread of its own, with `--test-threads=1` too, so the tag is the whole fix:
    /// without it two tests log for block size 0, and the second record landed in the first
    /// test's assertion on every serial run and about half the parallel ones. (A "clear this
    /// thread's records before each probe" step that was here briefly did nothing for that and
    /// made `mbr_at_512_and_4096_is_published_silently` vacuous -- the 4096 probe wiped the 512
    /// record before it was asserted empty. A reviewer's mutation showed it.)
    struct Capture;
    static RECORDS: Mutex<Vec<(std::thread::ThreadId, log::Level, String)>> =
        Mutex::new(Vec::new());
    static INSTALL: Once = Once::new();

    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            RECORDS.lock().unwrap().push((
                std::thread::current().id(),
                record.level(),
                record.args().to_string(),
            ));
        }
        fn flush(&self) {}
    }

    fn logged_for(block_size: u32) -> Vec<log::Level> {
        let needle = format!("block size {block_size} ");
        let me = std::thread::current().id();
        RECORDS
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, m)| *t == me && m.contains(&needle))
            .map(|(_, l, _)| *l)
            .collect()
    }

    fn published(block_size: u32) -> Option<Vec<(u64, u64)>> {
        published_on(MemDisk::with_mbr(4 * 1024 * 1024, block_size))
    }

    fn published_on(mut disk: MemDisk) -> Option<Vec<(u64, u64)>> {
        INSTALL.call_once(|| {
            log::set_logger(&Capture).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
        });
        DiskWrapper::pt(&mut disk, &TrivialExecutor).map(|pt| {
            pt.partitions
                .iter()
                .map(|p| (p.start_lba, p.size))
                .collect()
        })
    }

    /// The two sizes that always worked still work, unchanged, and say nothing.
    #[test]
    fn mbr_at_512_and_4096_is_published_silently() {
        assert_eq!(published(512), Some(vec![(512, 512)]));
        assert_eq!(published(4096), Some(vec![(512, 512)]));
        assert!(logged_for(512).is_empty());
        assert!(logged_for(4096).is_empty());
    }

    /// A zero block size must be refused before anything divides by it -- the case the withdrawn
    /// MBR-only path got wrong, where it reached `Device::read` and panicked -- and refused through
    /// the constructor the daemons actually call, not only through `pt`.
    #[test]
    fn zero_block_size_is_refused_not_divided_by() {
        assert_eq!(published(0), None);
        assert_eq!(logged_for(0), vec![log::Level::Error]);
        let wrapper = DiskWrapper::new(MemDisk::with_mbr(4 * 1024 * 1024, 0), &TrivialExecutor);
        assert!(wrapper.pt.is_none());
    }

    /// Sizes no device reports, and sizes above the scratch buffer, are refused as errors.
    #[test]
    fn impossible_block_sizes_are_refused_as_errors() {
        for bs in [1, 511, 4097, 8192, u32::MAX] {
            assert_eq!(published(bs), None, "block size {bs}");
            assert_eq!(logged_for(bs), vec![log::Level::Error], "block size {bs}");
        }
    }

    /// Sizes a medium can report but that have no GPT reader now publish the MBR, in the device's
    /// own blocks when there is no ISO 9660 descriptor, and say so at Info -- not Warn, not Error.
    #[test]
    fn unusual_block_sizes_publish_the_mbr_in_device_units() {
        for bs in [513, 1024, 2048, 4095] {
            assert_eq!(published(bs), Some(vec![(512, 512)]), "block size {bs}");
            assert_eq!(logged_for(bs), vec![log::Level::Info], "block size {bs}");
        }
    }

    /// A hybrid image (ISO 9660 descriptor present) has its MBR in 512-byte units: on a 2048-byte
    /// medium every start and length is divided by four. An entry that is not a whole number of
    /// blocks in those units is dropped, not rounded.
    #[test]
    fn hybrid_iso_at_2048_is_rescaled_from_512_byte_units() {
        let disk = MemDisk::with_entries(
            4 * 1024 * 1024,
            2048,
            &[(0xEF, 2048, 4096), (0x83, 3, 8)],
            true,
        );
        assert_eq!(published_on(disk), Some(vec![(512, 1024)]));
        let levels = logged_for(2048);
        assert!(
            levels.contains(&log::Level::Warn),
            "the unaligned entry must be named: {levels:?}"
        );
    }

    /// The same numbers without the descriptor are a native disk's own blocks: no rescaling, and
    /// the entry that then reaches past the 4 MiB medium (2048 blocks of 2048) is dropped while
    /// its neighbour stays.
    #[test]
    fn native_2048_entry_past_the_medium_is_dropped() {
        let disk = MemDisk::with_entries(
            4 * 1024 * 1024,
            2048,
            &[(0x83, 1024, 2048), (0x83, 16, 16)],
            false,
        );
        assert_eq!(published_on(disk), Some(vec![(16, 16)]));
    }

    /// A 2048-byte medium with no MBR signature publishes nothing and says why at Info.
    #[test]
    fn unusual_block_size_without_an_mbr_publishes_nothing() {
        let mut disk = MemDisk::with_entries(4 * 1024 * 1024, 2048, &[], false);
        disk.bytes[510] = 0;
        disk.bytes[511] = 0;
        assert_eq!(published_on(disk), None);
        assert_eq!(logged_for(2048), vec![log::Level::Info]);
    }

    /// A hybrid image whose MBR reads but whose descriptor block (16) answers EIO must publish
    /// NOTHING, at Warn -- not guess "native" and publish the 512-byte-unit entries in device
    /// blocks, four times off the mark. A reviewer's probe found the guess; this pins the refusal.
    #[test]
    fn descriptor_read_error_publishes_nothing_at_warn() {
        let mut disk = MemDisk::with_entries(16 * 1024 * 1024, 2048, &[(0xEF, 2048, 4096)], true);
        disk.fail_block = Some(16);
        assert_eq!(published_on(disk), None);
        assert_eq!(logged_for(2048), vec![log::Level::Warn]);
    }

    /// A short block read -- `usbscsid` hands back `transfer_len - residue` -- used to trip an
    /// assert inside `Device::read` and abort the daemon during `DiskScheme::new`. Now `pt`
    /// answers `None`, at Warn, on every size; the daemon keeps running.
    #[test]
    fn short_block_read_is_none_not_a_panic() {
        for bs in [512, 2048, 4096] {
            let mut disk = MemDisk::with_entries(16 * 1024 * 1024, bs, &[(0x83, 16, 16)], false);
            disk.short_block = Some(0);
            assert_eq!(published_on(disk), None, "block size {bs}");
            assert_eq!(logged_for(bs), vec![log::Level::Warn], "block size {bs}");
        }
    }

    /// A medium shorter than the descriptor's end is decided from its size, through the daemon's
    /// own reader (which answers EOVERFLOW past the end): native units, entry published.
    #[test]
    fn medium_shorter_than_the_descriptor_is_native() {
        let disk = MemDisk::with_entries(16 * 1024, 2048, &[(0x83, 1, 4)], false);
        assert_eq!(published_on(disk), Some(vec![(1, 4)]));
        assert_eq!(logged_for(2048), vec![log::Level::Info]);
    }

    /// The refusal in `pt` covered only the partition probe: a device reporting block size 0
    /// still listed as `disk:N`, and the first read, write or fstat of it divided by zero and
    /// took the daemon down. Now every whole-disk path answers EINVAL through the constructor
    /// the daemons call.
    #[test]
    fn zero_block_size_is_einval_on_every_whole_disk_path() {
        let ex = TrivialExecutor;
        let mut w = DiskWrapper::new(MemDisk::with_mbr(4 * 1024 * 1024, 0), &ex);
        let mut buf = [0u8; 512];
        assert_eq!(
            ex.block_on(w.read(None, 0, &mut buf)),
            Err(syscall::Error::new(super::EINVAL))
        );
        assert_eq!(
            ex.block_on(w.write(None, 0, &buf)),
            Err(syscall::Error::new(super::EINVAL))
        );
        assert_eq!(
            super::offset_to_block(0, 0),
            Err(syscall::Error::new(super::EINVAL))
        );
        assert_eq!(
            w.block_size_nonzero(),
            Err(syscall::Error::new(super::EINVAL))
        );
    }

    /// Control: a real block size is untouched by the guard.
    #[test]
    fn nonzero_block_size_still_reads() {
        let ex = TrivialExecutor;
        let mut w = DiskWrapper::new(MemDisk::with_mbr(4 * 1024 * 1024, 512), &ex);
        let mut buf = [0u8; 512];
        assert_eq!(ex.block_on(w.read(None, 0, &mut buf)), Ok(512));
        assert_eq!(&buf[510..], &[0x55, 0xAA]);
        assert_eq!(ex.block_on(w.write(None, 1, &buf)), Ok(512));
        assert_eq!(super::offset_to_block(1024, 512), Ok(2));
    }
}
