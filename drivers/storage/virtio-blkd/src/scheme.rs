use std::sync::Arc;

use common::dma::Dma;
use virtio_core::spec::{Buffer, ChainBuilder, DescriptorFlags};
use virtio_core::transport::Queue;

use crate::BlockDeviceConfig;
use crate::BlockRequestTy;
use crate::BlockVirtRequest;

trait BlkExtension {
    async fn read(&self, block: u64, target: &mut [u8]) -> usize;
    async fn write(&self, block: u64, target: &[u8]) -> usize;
    async fn flush(&self) -> syscall::Result<()>;
}

impl BlkExtension for Queue<'_> {
    async fn read(&self, block: u64, target: &mut [u8]) -> usize {
        let req = Dma::new(BlockVirtRequest {
            ty: BlockRequestTy::In,
            reserved: 0,
            sector: block,
        })
        .unwrap();

        let result = unsafe {
            Dma::<[u8]>::zeroed_slice(target.len())
                .unwrap()
                .assume_init()
        };
        let status = Dma::new(u8::MAX).unwrap();

        let chain = ChainBuilder::new()
            .chain(Buffer::new(&req))
            .chain(Buffer::new_unsized(&result).flags(DescriptorFlags::WRITE_ONLY))
            .chain(Buffer::new(&status).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        // XXX: Subtract 1 because the of status byte.
        let written = self.send(chain).await as usize - 1;
        assert_eq!(*status, 0);

        target[..written].copy_from_slice(&result);
        written
    }

    async fn write(&self, block: u64, target: &[u8]) -> usize {
        let req = Dma::new(BlockVirtRequest {
            ty: BlockRequestTy::Out,
            reserved: 0,
            sector: block,
        })
        .unwrap();

        let mut result = unsafe {
            Dma::<[u8]>::zeroed_slice(target.len())
                .unwrap()
                .assume_init()
        };
        result.copy_from_slice(target.as_ref());

        let status = Dma::new(u8::MAX).unwrap();

        let chain = ChainBuilder::new()
            .chain(Buffer::new(&req))
            .chain(Buffer::new_sized(&result, target.len()))
            .chain(Buffer::new(&status).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        self.send(chain).await as usize;
        assert_eq!(*status, 0);

        target.len()
    }

    async fn flush(&self) -> syscall::Result<()> {
        let req = Dma::new(BlockVirtRequest {
            ty: BlockRequestTy::Flush,
            reserved: 0,
            sector: 0,
        })
        .unwrap();
        let status = Dma::new(u8::MAX).unwrap();

        let chain = ChainBuilder::new()
            .chain(Buffer::new(&req))
            .chain(Buffer::new(&status).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        self.send(chain).await;
        match *status {
            0 => Ok(()),
            status => {
                log::error!("virtio-blk: flush failed with status {status}");
                Err(syscall::Error::new(syscall::EIO))
            }
        }
    }
}

pub(crate) struct VirtioDisk<'a> {
    queue: Arc<Queue<'a>>,
    cfg: BlockDeviceConfig,
    can_flush: bool,
}

impl<'a> VirtioDisk<'a> {
    pub(crate) fn new(queue: Arc<Queue<'a>>, cfg: BlockDeviceConfig, can_flush: bool) -> Self {
        Self {
            queue,
            cfg,
            can_flush,
        }
    }
}

/// `capacity` in the configuration space and `virtio_blk_req.sector` in every request are both
/// counted in a fixed 512 bytes (virtio 1.2, 5.2.4 and 5.2.6). `blk_size` is a separate thing:
/// the device's logical block size, which a host like QEMU ENFORCES on every request -- one
/// whose length is not a whole number of logical blocks is failed with an I/O error. So the two
/// units have to be kept apart rather than conflated: `driver_block` addresses this disk in
/// `blk_size` blocks (that keeps every request a whole, aligned logical block), the medium's
/// size comes from `capacity` in 512-byte sectors, and the block number is SCALED on its way
/// out to become a sector number.
const VIRTIO_BLK_SECTOR_SIZE: u32 = 512;

impl VirtioDisk<'_> {
    /// How many 512-byte sectors one `block_size()` block spans. At least one: a device that
    /// reports something smaller than the protocol's own sector cannot be addressed in units
    /// smaller than it.
    fn sectors_per_block(&self) -> u64 {
        u64::from(self.cfg.block_size() / VIRTIO_BLK_SECTOR_SIZE).max(1)
    }
}

impl driver_block::Disk for VirtioDisk<'_> {
    fn block_size(&self) -> u32 {
        self.cfg.block_size().max(VIRTIO_BLK_SECTOR_SIZE)
    }

    fn size(&self) -> u64 {
        self.cfg.capacity() * u64::from(VIRTIO_BLK_SECTOR_SIZE)
    }

    async fn read(&mut self, block: u64, buffer: &mut [u8]) -> syscall::Result<usize> {
        let sector = block * self.sectors_per_block();
        Ok(self.queue.read(sector, buffer).await)
    }

    async fn write(&mut self, block: u64, buffer: &[u8]) -> syscall::Result<usize> {
        let sector = block * self.sectors_per_block();
        Ok(self.queue.write(sector, buffer).await)
    }

    async fn flush(&mut self) -> syscall::Result<()> {
        // A device that does not offer VIRTIO_BLK_F_FLUSH has no volatile cache to flush.
        if self.can_flush {
            self.queue.flush().await
        } else {
            Ok(())
        }
    }
}
