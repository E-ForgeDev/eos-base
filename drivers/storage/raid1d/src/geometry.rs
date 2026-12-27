//! Array geometry: how big the mirror is, and when that answer may be written to disk.
//!
//! Everything here is arithmetic over `u64`s with no Redox dependencies, deliberately: this is
//! the part of `raid1d` that decides how many bytes of each member a filesystem may address, and
//! it needs a test that can be run without booting. `libredox` does not build for the build host
//! (measured 2026-09-06 on darwin: `cargo test -p raid1d` fails inside `libredox` long before it
//! reaches this crate), so the module is written to compile on its own:
//!
//!     rustc --edition 2021 --test drivers/storage/raid1d/src/geometry.rs \
//!         -o /tmp/geometry && /tmp/geometry
//!
//! `--edition 2021` is not optional: rustc defaults to 2015, where `[a, b].into_iter()` autorefs
//! to a slice iterator and yields `&u64`, and the file does not compile.
//!
//! That command compiles the same file the daemon compiles, so the tests below are about the
//! shipped code and not about a copy of it. Each of the decisions `assemble` makes about geometry
//! is a function here rather than an expression inline, so that a test can put the pre-fix
//! behaviour back and watch the test fail — a gate nobody has seen fail proves nothing.

/// Size of the RAID superblock region: the member's last 4 KiB-aligned block.
pub const SB_SIZE: u64 = 4096;

/// Superblock location: the last 4 KiB-aligned block of the device.
///
/// Callers must have checked `dev_size >= 2 * SB_SIZE` (`read_superblock` does); below that this
/// would underflow.
pub fn sb_offset(dev_size: u64) -> u64 {
    (dev_size / SB_SIZE) * SB_SIZE - SB_SIZE
}

/// The largest array these device sizes can hold.
///
/// Every member must have room for the array's bytes *and* for its own superblock, which sits at
/// `sb_offset(dev_size)`, so the bound is the smallest `sb_offset` in the set.
pub fn smallest_capacity(dev_sizes: impl Iterator<Item = u64>) -> u64 {
    dev_sizes.map(sb_offset).min().unwrap_or(0)
}

/// The largest array the members that are *in* the array can hold — `(dev_size, active)` per
/// discovered member.
///
/// E-OS `R-F54(b)`: the size the daemon publishes has to be bounded by the disks the array is
/// actually made of. Measuring it over every member that was merely *discovered* let a disk that
/// failed its rebuild — and is therefore excluded, with the array running degraded without it —
/// bound the array anyway. Measured 2026-09-06: a healthy 16 MiB member whose stale 12 MiB peer
/// failed to rebuild published 12 578 816 bytes and left 4 MiB of the surviving member
/// unreachable.
///
/// An empty active set holds nothing; in `assemble` the set always contains the authoritative
/// source, which is never a rebuild target and so is never excluded, making the zero unreachable
/// there.
pub fn capacity_of_active(members: impl Iterator<Item = (u64, bool)>) -> u64 {
    smallest_capacity(members.filter(|&(_, active)| active).map(|(size, _)| size))
}

/// The size to publish: the superblock's claim, never more than the members hold, rounded down to
/// a whole block so the offset arithmetic downstream keeps its invariant.
///
/// `claimed` is untrusted — it is a number read off a disk (E-OS `R-F54`). `capacity` is measured
/// from the members. This is the same expression `cmd_create` uses to write `usable_bytes` in the
/// first place, so an array `cmd_create` made comes back unchanged.
pub fn clamp_usable(claimed: u64, capacity: u64, block_size: u32) -> u64 {
    let bs = u64::from(block_size);
    claimed.min(capacity / bs * bs)
}

/// Whether the clamped size may be written back into the members' superblocks.
///
/// Publishing a clamped size protects the running array; *writing it down* changes the array
/// forever, because `usable_bytes` is bounded by a `min` and so can only ever ratchet down. The
/// two questions are therefore separate, and this one is answered conservatively. All three must
/// hold:
///
/// * `complete` — every member of the array is present and active, so the capacity was measured
///   over the whole array and not over the survivors of one bad boot;
/// * `usable < claimed` — there is something to repair. This also makes the repair idempotent:
///   the boot after one finds `usable == claimed` and writes nothing;
/// * every active member reports the same capacity — the shortfall is then a property of the
///   superblock, which is what `R-F54` found, rather than of one outlier disk. A member that
///   reports less than its peers — a driver mis-reporting its size, or a disk physically replaced
///   by a smaller one — fails this test: the array is still clamped for the boot and the mismatch
///   is still logged, but nothing is written down. Shrinking an array permanently on one disk's
///   word is the failure this guards against, and that case wants a human.
pub fn may_repair(
    complete: bool,
    claimed: u64,
    usable: u64,
    capacity: u64,
    members: impl Iterator<Item = (u64, bool)>,
) -> bool {
    complete
        && usable < claimed
        && members
            .filter(|&(_, active)| active)
            .all(|(size, _)| sb_offset(size) == capacity)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    /// `sb_offset(16 MiB)` — what two 16 MiB members really hold, and the value `cmd_create`
    /// would have written for them.
    const HELD_16: u64 = 16_773_120;
    /// What the `R-F54` fixture's superblocks claim instead: the whole file.
    const CLAIMED_16: u64 = 16_777_216;
    /// `sb_offset(12 MiB)` — the smaller member of the `R-F54(b)` fixtures.
    const HELD_12: u64 = 12_578_816;

    /// Every legal `block_size`: `from_bytes` accepts 512..=65536, powers of two only.
    fn block_sizes() -> Vec<u32> {
        (9..=16).map(|s| 1u32 << s).collect()
    }

    /// Device sizes worth trying: 4 KiB multiples and deliberately ragged ones, from the smallest
    /// a member may be (`read_superblock` rejects anything under `2 * SB_SIZE`) upwards.
    fn dev_sizes() -> Vec<u64> {
        let mut v = Vec::new();
        for mib in 1..=128u64 {
            for delta in [0i64, -4096, -512, -1, 1, 512, 4095] {
                let s = (mib * MIB) as i64 + delta;
                if s >= 2 * SB_SIZE as i64 {
                    v.push(s as u64);
                }
            }
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    #[test]
    fn sb_offset_leaves_room_for_the_superblock() {
        for &s in &dev_sizes() {
            let off = sb_offset(s);
            assert!(
                off + SB_SIZE <= s,
                "superblock past the end of a {} byte member",
                s
            );
            assert_eq!(
                off % SB_SIZE,
                0,
                "superblock unaligned on a {} byte member",
                s
            );
        }
    }

    /// `R-F54`, the property the original fix was checked against and which must stay true: an
    /// array `cmd_create` made is never shrunk, and — new with the write-back — never rewritten.
    /// `cmd_create` writes `usable = min(sb_offset(a), sb_offset(b))` (main.rs:295) and the clamp
    /// recomputes the same expression, so every honest pair must come back untouched.
    #[test]
    fn a_healthy_array_never_shrinks_and_is_never_rewritten() {
        let sizes = dev_sizes();
        let mut pairs = 0u64;
        let mut superblocks = 0u64;
        for &a in &sizes {
            for &b in &sizes {
                let honest = smallest_capacity([a, b].into_iter());
                pairs += 1;
                for &bs in &block_sizes() {
                    // `from_bytes` rejects a `usable_bytes` that is not a block multiple, so those
                    // superblocks cannot reach `assemble` at all.
                    if honest == 0 || honest % u64::from(bs) != 0 {
                        continue;
                    }
                    superblocks += 1;
                    let members = [(a, true), (b, true)];
                    let capacity = capacity_of_active(members.into_iter());
                    let usable = clamp_usable(honest, capacity, bs);
                    assert_eq!(
                        usable, honest,
                        "healthy pair ({}, {}) at block_size {} shrank {} -> {}",
                        a, b, bs, honest, usable
                    );
                    assert!(
                        !may_repair(true, honest, usable, capacity, members.into_iter()),
                        "healthy pair ({}, {}) at block_size {} would rewrite its superblock",
                        a,
                        b,
                        bs
                    );
                }
            }
        }
        println!(
            "brute force: {} healthy member pairs, {} honest superblocks across block_size 512..=65536",
            pairs, superblocks
        );
        assert!(pairs >= 600_045, "only {} pairs covered", pairs);
        assert!(
            superblocks >= 160_297,
            "only {} superblocks covered",
            superblocks
        );
    }

    /// The `R-F54` defect itself: a superblock claiming more than the members hold is clamped.
    #[test]
    fn an_overstating_superblock_is_clamped() {
        let capacity = capacity_of_active([(16 * MIB, true), (16 * MIB, true)].into_iter());
        assert_eq!(capacity, HELD_16);
        assert_eq!(clamp_usable(CLAIMED_16, capacity, 512), HELD_16);
    }

    /// `R-F54(a)`. The measured fixture: two 16 MiB members, both claiming 16 777 216, array
    /// complete. The shortfall is the superblock's — both disks agree on what they hold — so it
    /// may be written back, and the boot after that has nothing left to do.
    #[test]
    fn the_lying_superblock_of_a_complete_array_is_repaired_once() {
        let members = [(16 * MIB, true), (16 * MIB, true)];
        let capacity = capacity_of_active(members.into_iter());
        let usable = clamp_usable(CLAIMED_16, capacity, 512);
        assert_eq!(usable, HELD_16);
        assert!(
            may_repair(true, CLAIMED_16, usable, capacity, members.into_iter()),
            "the array that R-F54 measured must be repaired, not re-diagnosed forever"
        );
        let again = clamp_usable(usable, capacity, 512);
        assert!(
            !may_repair(true, usable, again, capacity, members.into_iter()),
            "the repair must be idempotent"
        );
    }

    /// `R-F54(b)`, first half. The measured case: a 16 MiB member survives, its stale 12 MiB peer
    /// fails to rebuild and is excluded. The array is the surviving member, and its size is too.
    #[test]
    fn an_excluded_member_does_not_bound_the_array() {
        let members = [(16 * MIB, true), (12 * MIB, false)];
        let capacity = capacity_of_active(members.into_iter());
        assert_eq!(
            capacity, HELD_16,
            "an excluded member bounded the array: {} instead of {}",
            capacity, HELD_16
        );
        assert_eq!(clamp_usable(HELD_16, capacity, 512), HELD_16);
        // and for contrast, what the pre-fix expression computed over every discovered member:
        assert_eq!(smallest_capacity([16 * MIB, 12 * MIB].into_iter()), HELD_12);
    }

    /// `R-F54(b)`, second half. The measured case: a full-size member rebuilt from a smaller peer.
    /// The boot is still clamped — that is the safe answer for this boot — but a `min` cannot be
    /// undone, so nothing is written down while the members disagree about what they hold.
    #[test]
    fn a_disagreeing_member_is_never_written_down() {
        let members = [(16 * MIB, true), (12 * MIB, true)];
        let capacity = capacity_of_active(members.into_iter());
        let usable = clamp_usable(HELD_16, capacity, 512);
        assert_eq!(
            usable, HELD_12,
            "the running array must still be clamped, for safety"
        );
        assert!(
            !may_repair(true, HELD_16, usable, capacity, members.into_iter()),
            "a clamp driven by one disagreeing member must never reach a disk"
        );
    }

    /// A degraded array measured its capacity over fewer disks than the array has, so whatever it
    /// came up with stays in memory.
    #[test]
    fn a_degraded_array_is_never_written_down() {
        let members = [(16 * MIB, true), (12 * MIB, false)];
        let capacity = capacity_of_active(members.into_iter());
        let usable = clamp_usable(CLAIMED_16, capacity, 512);
        assert!(
            !may_repair(false, CLAIMED_16, usable, capacity, members.into_iter()),
            "a degraded array must not rewrite the geometry of the array it is only part of"
        );
    }

    /// The clamp rounds down to a whole block; the rest of the daemon's offset arithmetic assumes
    /// a block multiple.
    #[test]
    fn the_clamp_returns_a_whole_number_of_blocks() {
        for &s in &dev_sizes() {
            for &bs in &block_sizes() {
                let capacity = capacity_of_active([(s, true)].into_iter());
                let usable = clamp_usable(u64::MAX / 2, capacity, bs);
                assert_eq!(
                    usable % u64::from(bs),
                    0,
                    "member {} at block_size {} clamped to {}, not a block multiple",
                    s,
                    bs,
                    usable
                );
                assert!(usable <= capacity);
            }
        }
    }
}
