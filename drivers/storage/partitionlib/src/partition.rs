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

/// Whether the medium carries an ISO 9660 primary volume descriptor -- type byte 1 and the
/// string `CD001` at byte 32768 (ECMA-119 6.2.1, 8.4).
///
/// A hybrid optical image has one, and its MBR entries are authored in 512-byte units so that the
/// same bytes boot from a USB stick; a native disk has none, and its MBR entries are in the
/// device's own blocks. That is the only observable that separates the two on a 2048-byte medium.
pub fn has_iso9660_descriptor<D: Read + Seek>(device: &mut D) -> io::Result<bool> {
    device.seek(io::SeekFrom::Start(32768))?;
    let mut head = [0u8; 6];
    match device.read_exact(&mut head) {
        Ok(()) => Ok(head[0] == 1 && &head[1..6] == b"CD001"),
        // A medium shorter than 32 KiB has no room for a descriptor; that is "no", not an error.
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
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
