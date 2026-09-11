use std::fs::File;

use partitionlib::{
    get_partitions, LogicalBlockSize, Partition, PartitionTable, PartitionTableKind,
};

fn get_partitions_from_file(path: &str) -> PartitionTable {
    let mut file = File::open(path).unwrap();
    get_partitions(&mut file, LogicalBlockSize::Lb512)
        .unwrap()
        .unwrap()
}

// NOTE: The following tests rely on outside resource files being correct.
#[test]
fn gpt() {
    let table = get_partitions_from_file("./resources/disk.img");
    assert_eq!(table.kind, PartitionTableKind::Gpt);
    assert_eq!(
        &table.partitions,
        &[Partition {
            flags: Some(0),
            name: Some("bug".to_owned()),
            uuid: Some(uuid::Uuid::parse_str("b665fba9-74d5-4069-a6b9-5ba3a164fdfe").unwrap()), // Microsoft basic data
            size: 957,
            start_lba: 34,
        }]
    );
}

#[test]
fn mbr() {
    let table = get_partitions_from_file("./resources/disk_mbr.img");
    assert_eq!(table.kind, PartitionTableKind::Mbr);
    assert_eq!(
        &table.partitions,
        &[Partition {
            flags: None,
            name: None,
            uuid: None,
            size: 3,
            start_lba: 1,
        }]
    );
}

/// CRC-32/ISO-HDLC, the one GPT uses. Written out here so the test needs no new dependency: it
/// patches the entry array and must repair both CRCs, or `get_partitions` would reject the table
/// and fall back to MBR -- which publishes nothing for a protective MBR and would read as a pass.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `resources/disk.img` with `patch` applied to its GPT entry array and both CRCs repaired, so the
/// result is a table that passes every integrity check the parser makes. 512-byte sectors, primary
/// header at 512, 128 entries of 128 bytes at 1024.
fn patched_gpt_image(patch: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let mut img = std::fs::read("./resources/disk.img").unwrap();

    let (hdr, entries) = (512usize, 1024usize);
    let entries_len = 128 * 128;
    patch(&mut img[entries..entries + entries_len]);

    let parts_crc = crc32(&img[entries..entries + entries_len]);
    img[hdr + 88..hdr + 92].copy_from_slice(&parts_crc.to_le_bytes());

    // The header CRC is taken over the header with its own CRC field zeroed.
    img[hdr + 16..hdr + 20].copy_from_slice(&[0; 4]);
    let header_crc = crc32(&img[hdr..hdr + 92]);
    img[hdr + 16..hdr + 20].copy_from_slice(&header_crc.to_le_bytes());

    img
}

fn partitions_of(img: Vec<u8>) -> PartitionTable {
    get_partitions(&mut std::io::Cursor::new(img), LogicalBlockSize::Lb512)
        .unwrap()
        .unwrap()
}

/// The repair procedure itself must not change what is published -- otherwise a "no partitions"
/// result below would prove nothing but a broken CRC.
#[test]
fn patching_nothing_still_yields_the_partition() {
    let table = partitions_of(patched_gpt_image(|_| {}));
    assert_eq!(
        table.kind,
        PartitionTableKind::Gpt,
        "fell back to MBR: the CRC repair is wrong"
    );
    assert_eq!(table.partitions.len(), 1);
}

/// UEFI 2.10 §5.3.3: an entry whose PartitionTypeGUID is all zeroes is unused. Zero exactly those
/// 16 bytes of the one used entry -- every other field stays valid -- and it must not be published.
#[test]
fn gpt_entry_with_zero_type_guid_is_not_published() {
    let table = partitions_of(patched_gpt_image(|entries| {
        entries[0..16].copy_from_slice(&[0; 16]);
    }));
    assert_eq!(
        table.kind,
        PartitionTableKind::Gpt,
        "fell back to MBR: the CRC repair is wrong"
    );
    assert!(
        table.partitions.is_empty(),
        "an entry marked unused was published as {:?}",
        table.partitions
    );
}

/// Control: zeroing the whole entry has always been skipped. It differs from the test above only in
/// bytes the spec says are irrelevant once the type GUID is zero.
#[test]
fn gpt_wholly_zeroed_entry_is_not_published() {
    let table = partitions_of(patched_gpt_image(|entries| {
        entries[0..128].copy_from_slice(&[0; 128]);
    }));
    assert_eq!(
        table.kind,
        PartitionTableKind::Gpt,
        "fell back to MBR: the CRC repair is wrong"
    );
    assert!(table.partitions.is_empty());
}

/// The MBR-only reader answers the same table `get_partitions` does for an MBR disk, without a
/// block size.
#[test]
fn mbr_only_reader_matches_get_partitions() {
    let mut file = File::open("./resources/disk_mbr.img").unwrap();
    let table = partitionlib::get_mbr_partition_table(&mut file)
        .unwrap()
        .unwrap();
    assert_eq!(table, get_partitions_from_file("./resources/disk_mbr.img"));
}

/// ECMA-119: type byte 1 and `CD001` at byte 32768 mark a primary volume descriptor. A medium
/// without it, one shorter than 32 KiB, and one carrying it all answer correctly.
#[test]
fn iso9660_descriptor_is_recognised() {
    use partitionlib::has_iso9660_descriptor;
    let mut plain = std::io::Cursor::new(vec![0u8; 65536]);
    assert_eq!(has_iso9660_descriptor(&mut plain).unwrap(), false);
    let mut short = std::io::Cursor::new(vec![0u8; 4096]);
    assert_eq!(has_iso9660_descriptor(&mut short).unwrap(), false);
    let mut iso = vec![0u8; 65536];
    iso[32768] = 1;
    iso[32769..32774].copy_from_slice(b"CD001");
    assert_eq!(
        has_iso9660_descriptor(&mut std::io::Cursor::new(iso.clone())).unwrap(),
        true
    );
    // Any descriptor type at sector 16 counts (a boot record, type 0, may lead the set).
    iso[32768] = 0;
    assert_eq!(
        has_iso9660_descriptor(&mut std::io::Cursor::new(iso.clone())).unwrap(),
        true
    );
    // The identifier alone is not enough: a type byte outside the standard's set is not one.
    iso[32768] = 9;
    assert_eq!(
        has_iso9660_descriptor(&mut std::io::Cursor::new(iso)).unwrap(),
        false
    );
}
