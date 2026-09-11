pub use gpt::disk::LogicalBlockSize;
use std::io::{self, Read, Seek};
use uuid::Uuid;

/// A union of the MBR and GPT partition entry
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Partition {
    /// The starting logical block number
    pub start_lba: u64,
    /// The size of the partition in sectors
    pub size: u64,
    pub flags: Option<u64>,
    pub name: Option<String>,
    pub uuid: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionTableKind {
    Mbr,
    Gpt,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartitionTable {
    pub partitions: Vec<Partition>,
    pub kind: PartitionTableKind,
}

fn get_gpt_partitions<D: Read + Seek>(
    device: &mut D,
    sector_size: LogicalBlockSize,
) -> io::Result<PartitionTable> {
    let header = gpt::header::read_header_from_arbitrary_device(device, sector_size)?;
    Ok(PartitionTable {
        partitions: gpt::partition::file_read_partitions(device, &header, sector_size).map(
            |btree| {
                btree
                    .into_iter()
                    // UEFI 2.10 s5.3.3: an entry whose PartitionTypeGUID is zero is unused, and
                    // `is_used` is exactly that test. The `gpt` crate only skips entries that are
                    // zero from end to end, so an entry a tool marked unused the way the spec
                    // prescribes -- by clearing its type GUID alone -- arrives here intact and,
                    // without this filter, is published as a partition over blocks its owner
                    // has released.
                    .filter(|(_, part)| part.is_used())
                    .map(|(_, part)| Partition {
                        flags: Some(part.flags),
                        size: part.last_lba - part.first_lba + 1,
                        name: Some(part.name.clone()),
                        uuid: Some(part.part_guid),
                        start_lba: part.first_lba,
                    })
                    .collect()
            },
        )?,
        kind: PartitionTableKind::Gpt,
    })
}
fn get_mbr_partitions<D: Read + Seek>(device: &mut D) -> io::Result<Option<PartitionTable>> {
    let Some(header) = crate::mbr::read_header(device)? else {
        return Ok(None);
    };
    Ok(Some(PartitionTable {
        kind: PartitionTableKind::Mbr,
        partitions: header
            .partitions()
            .map(|partition: crate::mbr::Entry| Partition {
                name: None,
                uuid: None,  // TODO: Some kind of one-way conversion should be possible
                flags: None, // TODO
                size: partition.len.into(),
                start_lba: partition.rel_sector.into(),
            })
            .collect(),
    }))
}
/// The MBR alone, for a device whose block size `LogicalBlockSize` cannot express.
///
/// `get_partitions` needs a `LogicalBlockSize` to find the GPT header, and that enum offers 512
/// and 4096 and nothing else. The MBR sits in the first 512 bytes of LBA 0 and can be read without
/// a block size at all. Its entries, though, are numbers in SOME unit -- the caller has to decide
/// which (see `has_iso9660_descriptor`) and must bound them by the device; this function does
/// neither, it only reads.
pub fn get_mbr_partition_table<D: Read + Seek>(
    device: &mut D,
) -> io::Result<Option<PartitionTable>> {
    get_mbr_partitions(device)
}

/// Whether the medium carries an ISO 9660 volume descriptor set: the set begins at logical
/// sector 16 of 2048 bytes, i.e. byte 32768 (ECMA-119 6.1.2, 6.3); every descriptor opens with a
/// one-byte type from the standard's set -- 0 boot record, 1 primary, 2 supplementary, 3
/// partition, 255 terminator (8.1.1) -- followed by the identifier `CD001` (8.1.2). Any of those
/// types is accepted, because the standard fixes where the set starts, not which descriptor
/// comes first (in practice the primary one does); a type outside the set is not a descriptor.
///
/// A hybrid optical image has one, and its MBR entries are authored in 512-byte units so that the
/// same bytes boot from a USB stick; a native disk has none, and its MBR entries are in the
/// device's own blocks. This is the observable `driver-block` uses to tell the two apart on a
/// 2048-byte medium. It is not the only one: a GPT hybrid also carries `EFI PART` at byte 512,
/// which no 2048-byte-unit layout can produce -- but the GPT reader has no 2048-byte
/// `LogicalBlockSize`, so that signal is not acted on here. Its known blind spot: a native disk
/// whose own blocks hold an ISO 9660 filesystem from byte 0 would be taken for a hybrid; no
/// producer of such a medium is known (every isohybrid tool writes 512-byte units, and an ISO
/// filesystem inside a partition puts its descriptors elsewhere).
///
/// A medium shorter than the descriptor's end is "no", decided from its byte size, so that a
/// reader which answers EOVERFLOW for a block past the end (the daemon's) and one which answers
/// a short read (`Cursor`) agree -- for a medium of whole blocks, which is what every driver
/// reports (size = block count x block size). A size that is not a whole number of blocks and
/// falls between 32774 and the end of block 16 is refused by the daemon's reader as an error;
/// that is on the safe side. Any other read error is an error: the caller must not guess units.
pub fn has_iso9660_descriptor<D: Read + Seek>(device: &mut D) -> io::Result<bool> {
    let len = device.seek(io::SeekFrom::End(0))?;
    if len < 32768 + 6 {
        return Ok(false);
    }
    device.seek(io::SeekFrom::Start(32768))?;
    let mut head = [0u8; 6];
    device.read_exact(&mut head)?;
    Ok(&head[1..6] == b"CD001" && (head[0] <= 3 || head[0] == 255))
}

pub fn get_partitions<D: Read + Seek>(
    device: &mut D,
    sector_size: LogicalBlockSize,
) -> io::Result<Option<PartitionTable>> {
    get_gpt_partitions(device, sector_size)
        .map(Some)
        .or_else(|_| get_mbr_partitions(device))
}

impl Partition {
    pub fn to_offset(&self, sector_size: LogicalBlockSize) -> u64 {
        let blksize: u64 = sector_size.into();
        self.start_lba * blksize
    }
}
