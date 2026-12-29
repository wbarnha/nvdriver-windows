extern crate std;

use super::*;
use crate::mmu::update::Segment;
use std::vec;
use std::vec::Vec;

const LOCAL: u64 = 1 | (2 << 5);
const APERTURE: u64 = 1 | (1 << 5);
const COHERENT_APERTURE: u64 = 1 | (1 << 5) | 4;
const READ_ONLY: u64 = 8;

struct Mock {
    primary: Vec<Entry>,
    secondary: Vec<Entry>,
    words: Vec<u64>,
    tracked: Vec<(u64, u64)>,
}

impl Mock {
    fn new(primary: Vec<Entry>, secondary: Vec<Entry>, words: usize) -> Self {
        Self {
            primary,
            secondary,
            words: vec![0x55; words],
            tracked: Vec::new(),
        }
    }
}

impl Tables for Mock {
    fn source(&self, secondary: bool, index: u32) -> Entry {
        let entries = if secondary {
            &self.secondary
        } else {
            &self.primary
        };
        entries.get(index as usize).copied().unwrap_or_default()
    }

    fn segment(&self, id: u32) -> Segment {
        Segment::resolve(id, 2, 15, u32::from(id == 1), 0)
    }

    fn load(&self, word: usize) -> u64 {
        self.words[word]
    }

    fn store(&mut self, word: usize, value: u64) {
        self.words[word] = value;
    }

    fn track(&mut self, address: u64, bytes: u64) {
        self.tracked.push((address, bytes));
    }
}

fn update(level: Level, start: u32, count: u32) -> Update {
    Update {
        level,
        start,
        count,
        progress: 0,
        flags: 0,
        protection: 0,
        allocation_offset: 0,
        first_va: 0,
    }
}

fn pte(flags: u64, page: u64) -> Entry {
    Entry {
        flags,
        page_address: page,
    }
}

fn write_one_leaf(flags: u64, page: u64) -> (u64, Vec<(u64, u64)>) {
    let mut table = Mock::new(vec![pte(flags, page)], Vec::new(), 1);
    let result = write(
        update(Level::Leaf, 0, 1),
        &mut table,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(result.progress, 1);
    (table.words[0], table.tracked)
}

#[test]
fn leaf_entries_use_pascal_v2_ptes_for_each_aperture_and_cache_state() {
    // Local video, RW, cached: valid + atomic-disable + frame<<8.
    assert_eq!(
        write_one_leaf(LOCAL, 0x100),
        (0x10081, vec![(0x100000, 4096)])
    );
    // Local video, read-only adds bit 6.
    assert_eq!(
        write_one_leaf(LOCAL | READ_ONLY, 0x101),
        (0x101c1, vec![(0x101000, 4096)])
    );
    // Sysmem coherent aperture bits 2:1=2, volatile, atomic-disable.
    assert_eq!(
        write_one_leaf(COHERENT_APERTURE, 0x200),
        (0x2008d, Vec::new())
    );
    // Sysmem non-coherent aperture bits 2:1=3.
    assert_eq!(write_one_leaf(APERTURE, 0x300), (0x3008f, Vec::new()));
}

#[test]
fn leaf_64k_pages_require_64k_alignment_and_reject_before_writing() {
    let mut table = Mock::new(vec![pte(LOCAL, 0x10)], Vec::new(), 2);
    let mut req = update(Level::Leaf, 1, 1);
    req.flags = 8;
    write(req, &mut table, 512, Policy::default(), None).unwrap();
    assert_eq!(table.words, [0x55, 0x1081]);
    assert_eq!(table.tracked, [(0x10000, 0x10000)]);

    let mut misaligned = Mock::new(vec![pte(LOCAL, 1)], Vec::new(), 2);
    assert_eq!(
        write(req, &mut misaligned, 512, Policy::default(), None),
        Err(Error::Bounds)
    );
    assert_eq!(misaligned.words, [0x55, 0x55]);
    assert!(misaligned.tracked.is_empty());
}

#[test]
fn invalid_and_zero_leaves_write_pascal_invalid_and_sparse_entries() {
    let mut invalid = Mock::new(vec![pte(0, 0x40)], Vec::new(), 2);
    write(
        update(Level::Leaf, 0, 1),
        &mut invalid,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(invalid.words[0], 0);

    let mut zero = Mock::new(vec![pte(3, 0x40)], Vec::new(), 2);
    write(
        update(Level::Leaf, 0, 1),
        &mut zero,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(zero.words[0], SPARSE_PTE);

    let mut repeat = Mock::new(vec![pte(LOCAL, 0x20)], Vec::new(), 3);
    let mut req = update(Level::Leaf, 0, 3);
    req.flags = 1;
    write(req, &mut repeat, 512, Policy::default(), None).unwrap();
    assert_eq!(repeat.words[..3], [0x2081, 0x2081, 0x2081]);
}

#[test]
fn middle_dual_pde_writes_pascal_big_and_small_halves() {
    let mut table = Mock::new(vec![pte(LOCAL, 0x200)], vec![pte(LOCAL, 0x300)], 4);
    write(
        update(Level::Middle, 0, 1),
        &mut table,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(&table.words[..2], &[0x30002, 0x20002]);
    assert_eq!(&table.words[2..], &[0x55, 0x55]);

    // An invalid secondary half leaves the small entry valid.
    let mut mixed = Mock::new(vec![pte(APERTURE, 0x200)], vec![pte(0, 0)], 2);
    write(
        update(Level::Middle, 0, 1),
        &mut mixed,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(mixed.words[..2], [0, 0x20004]);

    // Zero primary entries overwrite both halves, as the v3 writer does.
    let mut zero = Mock::new(vec![pte(3, 0x200)], vec![pte(LOCAL, 0x300)], 2);
    write(
        update(Level::Middle, 0, 1),
        &mut zero,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(zero.words[..2], [SPARSE_PTE, 0]);
}

#[test]
fn middle_large_entries_fail_closed_before_any_write() {
    let mut table = Mock::new(
        vec![pte(0x401 | (2 << 5), 0x400)],
        vec![pte(LOCAL, 0x300)],
        2,
    );
    assert_eq!(
        write(
            update(Level::Middle, 0, 1),
            &mut table,
            512,
            Policy::default(),
            None
        ),
        Err(Error::MissingAllocation)
    );
    assert_eq!(table.words, [0x55, 0x55]);
    assert_eq!(
        write(
            update(Level::Middle, 0, 1),
            &mut table,
            512,
            Policy::default(),
            Some(Placement::default())
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(table.words, [0x55, 0x55]);
}

#[test]
fn upper_entries_use_pascal_single_pde_and_reject_bad_addresses() {
    let mut table = Mock::new(
        vec![
            pte(LOCAL, 0x820),
            pte(APERTURE, 0x821),
            pte(0, 0),
            pte(3, 0x820),
        ],
        Vec::new(),
        3,
    );
    write(
        update(Level::Upper, 0, 3),
        &mut table,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(table.words[..3], [0x82002, 0x82104, 0]);

    let mut zero = Mock::new(vec![pte(3, 0x820)], Vec::new(), 1);
    write(
        update(Level::Upper, 0, 1),
        &mut zero,
        512,
        Policy::default(),
        None,
    )
    .unwrap();
    assert_eq!(zero.words[0], SPARSE_PTE);

    // Video addresses are limited to 37 bits; nothing is written on failure.
    let mut out_of_range = Mock::new(vec![pte(LOCAL, 1 << 25)], Vec::new(), 1);
    assert_eq!(
        write(
            update(Level::Upper, 0, 1),
            &mut out_of_range,
            512,
            Policy::default(),
            None
        ),
        Err(Error::Bounds)
    );
    assert_eq!(out_of_range.words, [0x55]);
}

#[test]
fn bounds_expanded_and_overflow_fail_before_writing() {
    let mut table = Mock::new(vec![pte(LOCAL, 0x10); 2], Vec::new(), 2);
    assert_eq!(
        write(
            update(Level::Leaf, 511, 2),
            &mut table,
            512,
            Policy::default(),
            None
        ),
        Err(Error::Bounds)
    );
    let expanded = Policy {
        expanded: true,
        ..Policy::default()
    };
    assert_eq!(
        write(update(Level::Leaf, 0, 1), &mut table, 512, expanded, None),
        Err(Error::Unsupported)
    );
    let mut middle = Mock::new(vec![pte(LOCAL, 0x20)], Vec::new(), 2);
    assert_eq!(
        write(
            update(Level::Middle, 0, 1),
            &mut middle,
            1,
            Policy::default(),
            None
        ),
        Err(Error::Bounds)
    );
    assert_eq!(middle.words, [0x55, 0x55]);
    assert_eq!(table.words, [0x55, 0x55]);
}

#[test]
fn root_shim_points_entry_zero_at_the_wddm_root_and_keeps_the_rest_invalid() {
    let sys = root_shim(0x1234_5000, false).unwrap();
    assert_eq!(sys, [0x0123_4504, 0, 0, 0]);
    let local = root_shim(0x1234_5000, true).unwrap();
    assert_eq!(local, [0x0123_4502, 0, 0, 0]);
    assert_eq!(root_shim(0, false), Err(Error::Bounds));
    assert_eq!(root_shim(0x1234_5001, false), Err(Error::Bounds));
    assert_eq!(root_shim(1u64 << 58, false), Err(Error::Bounds));
    assert_eq!(CAPS_FLAGS, 0x9d);
    assert_eq!(LEAF_PAGE_TABLE_SIZE_64K, 0x100);
    assert_eq!(ROOT_SHIM_BYTES, 4096);
}

#[test]
fn channel_instance_words_point_pdb_at_the_vram_root_shim_with_47_bit_limit() {
    let pdb = channel_instance(0xE000_1000).unwrap();
    // VER2 (bit 10), ATS/priv bits 0x30, 64K big page (bit 11), Video aperture 0.
    assert_eq!(pdb.low, 0xE000_1C30);
    assert_eq!(pdb.high, 0);
    assert_eq!(pdb.va_limit, WDDM_VA_LIMIT);
    assert_eq!(pdb, channel_instance(0x0000_0000_E000_1000).unwrap());
    assert_eq!(channel_instance(0), Err(Error::Bounds));
    assert_eq!(channel_instance(0xE000_1001), Err(Error::Bounds));
    assert_eq!(channel_instance(1u64 << 37), Err(Error::Bounds));
}
