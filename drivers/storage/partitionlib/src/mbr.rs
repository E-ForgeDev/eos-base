use scroll::{Pread, Pwrite};
use std::io::{self, Read, Seek};

#[derive(Clone, Copy, Debug, Pread, Pwrite)]
pub(crate) struct Entry {
    pub(crate) drive_attrs: u8,
    pub(crate) start_head: u8,
    pub(crate) start_cs: u16,
    pub(crate) sys_id: u8,
    pub(crate) end_head: u8,
    pub(crate) end_cs: u16,
    pub(crate) rel_sector: u32,
    pub(crate) len: u32,
}

#[derive(Pread, Pwrite)]
pub(crate) struct Header {
    pub(crate) bootstrap: [u8; 446],
    pub(crate) first_entry: Entry,
    pub(crate) second_entry: Entry,
    pub(crate) third_entry: Entry,
    pub(crate) fourth_entry: Entry,
    pub(crate) last_signature: u16, // 0xAA55
}

pub(crate) fn read_header<D: Read + Seek>(device: &mut D) -> io::Result<Option<Header>> {
    device.seek(io::SeekFrom::Start(0))?;

    let mut bytes = [0u8; 512];
    device.read_exact(&mut bytes)?;

    let header: Header = bytes.pread_with(0, scroll::LE).unwrap();

    if header.last_signature != 0xAA55 {
        return Ok(None);
    }

    Ok(Some(header))
}

impl Header {
    pub(crate) fn partitions(&self) -> impl Iterator<Item = Entry> {
        [
            self.first_entry,
            self.second_entry,
            self.third_entry,
            self.fourth_entry,
        ]
        .into_iter()
        .filter(Entry::is_valid)
    }
}
impl Entry {
    /// An unused slot. A table entry with no type is not a partition, whatever `len` says.
    const TYPE_EMPTY: u8 = 0x00;
    /// The single entry of a PROTECTIVE MBR. It exists only so that a tool which does not
    /// understand GPT refuses to touch the disk, and it deliberately spans the whole medium
    /// minus its first block. It is never a filesystem. Publishing it as a partition is how a
    /// disk whose GPT failed to parse -- a flipped byte is enough to fail the header CRC, and
    /// `get_partitions` falls back to MBR on any error -- comes back as one plausible
    /// whole-disk volume, with the real partitions gone and nothing reporting a problem.
    const TYPE_GPT_PROTECTIVE: u8 = 0xEE;

    fn is_valid(&self) -> bool {
        (self.drive_attrs == 0 || self.drive_attrs == 0x80)
            && self.len != 0
            && self.sys_id != Self::TYPE_EMPTY
            && self.sys_id != Self::TYPE_GPT_PROTECTIVE
    }
}

#[cfg(test)]
mod tests {
    use super::Entry;
    use scroll::{Pread, Pwrite};

    fn entry(sys_id: u8, len: u32) -> Entry {
        Entry {
            drive_attrs: 0,
            start_head: 0,
            start_cs: 0,
            sys_id,
            end_head: 0xFF,
            end_cs: 0xFFFF,
            rel_sector: 1,
            len,
        }
    }

    fn partitions_of(entries: [Entry; 4]) -> Vec<Entry> {
        let mut bytes = [0u8; 512];
        for (i, e) in entries.iter().enumerate() {
            bytes.pwrite_with(*e, 446 + i * 16, scroll::LE).unwrap();
        }
        bytes.pwrite_with(0xAA55u16, 510, scroll::LE).unwrap();
        let header: super::Header = bytes.pread_with(0, scroll::LE).unwrap();
        header.partitions().collect()
    }

    /// A protective MBR must publish nothing: it is the fallback a damaged GPT lands on.
    #[test]
    fn protective_entry_is_not_a_partition() {
        let empty = entry(0x00, 0);
        let published = partitions_of([entry(0xEE, 2047), empty, empty, empty]);
        assert!(
            published.is_empty(),
            "the protective MBR entry was published as {} partition(s)",
            published.len()
        );
    }

    /// A real MBR disk must still work, ESP included.
    #[test]
    fn ordinary_entries_are_still_published() {
        let empty = entry(0x00, 0);
        let published = partitions_of([entry(0x83, 100), entry(0xEF, 200), empty, empty]);
        assert_eq!(published.len(), 2, "an ordinary MBR table lost an entry");
        assert_eq!(published[0].len, 100);
        assert_eq!(published[1].len, 200);
    }

    /// A slot with no type but a non-zero length is malformed, not a partition.
    #[test]
    fn typeless_entry_is_not_a_partition() {
        let empty = entry(0x00, 0);
        let published = partitions_of([entry(0x00, 4096), empty, empty, empty]);
        assert!(published.is_empty(), "a type-0 entry was published");
    }
}
