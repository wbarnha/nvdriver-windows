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
fn middle_large_entries_encode_pascal_2m_ptes_in_the_low_half() {
    const LARGE_LOCAL: u64 = 0x401 | (2 << 5);
    let placement = Some(Placement::default());
    // Missing placement rejects before either bank is written.
    let mut table = Mock::new(vec![pte(LARGE_LOCAL, 0x400)], vec![pte(LOCAL, 0x300)], 2);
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
    assert!(table.tracked.is_empty());

    // Primary (4 KiB bank) 2 MiB entry: low half is the 2 MiB PTE, high half 0.
    let mut table = Mock::new(vec![pte(LARGE_LOCAL, 0x400)], Vec::new(), 2);
    write(
        update(Level::Middle, 0, 1),
        &mut table,
        512,
        Policy::default(),
        placement,
    )
    .unwrap();
    assert_eq!(table.words, [0x40081, 0]);
    assert!(table.tracked.is_empty());

    // Secondary (64 KiB bank) 2 MiB entry produces the same dual entry.
    let mut secondary = Mock::new(Vec::new(), vec![pte(LARGE_LOCAL, 0x400)], 2);
    write(
        update(Level::Middle, 0, 1),
        &mut secondary,
        512,
        Policy::default(),
        placement,
    )
    .unwrap();
    assert_eq!(secondary.words, [0x40081, 0]);

    // Read-only sets PTE bit 6 (0x40) on top of valid/atomic-disable.
    let mut read_only = Mock::new(vec![pte(LARGE_LOCAL | READ_ONLY, 0x400)], Vec::new(), 2);
    write(
        update(Level::Middle, 0, 1),
        &mut read_only,
        512,
        Policy::default(),
        placement,
    )
    .unwrap();
    assert_eq!(read_only.words, [0x400c1, 0]);

    // System-coherent 2 MiB mapping uses the PTE aperture bits (3 with the
    // default placement cache policy) rather than a directory pointer.
    let large_sys = pte(1 | (1 << 5) | 4 | 0x400, 0x400);
    let mut system = Mock::new(vec![large_sys], Vec::new(), 2);
    write(
        update(Level::Middle, 0, 1),
        &mut system,
        512,
        Policy::default(),
        placement,
    )
    .unwrap();
    assert_eq!(system.words, [0x4008f, 0]);

    // Misaligned/out-of-range physical addresses fail closed before writing.
    let mut misaligned = Mock::new(vec![pte(LARGE_LOCAL, 0x401)], Vec::new(), 2);
    assert_eq!(
        write(
            update(Level::Middle, 0, 1),
            &mut misaligned,
            512,
            Policy::default(),
            placement
        ),
        Err(Error::Bounds)
    );
    assert_eq!(misaligned.words, [0x55, 0x55]);
    let mut out_of_range = Mock::new(vec![pte(LARGE_LOCAL, 1 << 25)], Vec::new(), 2);
    assert_eq!(
        write(
            update(Level::Middle, 0, 1),
            &mut out_of_range,
            512,
            Policy::default(),
            placement
        ),
        Err(Error::Bounds)
    );
    assert_eq!(out_of_range.words, [0x55, 0x55]);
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
    assert_eq!(CAPS_FLAGS, 0xdd);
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

#[test]
fn channel_va_window_stays_below_the_40_bit_gpfifo_segment() {
    assert_eq!(CHANNEL_VA_BASE, 0x0000_00ff_e000_0000);
    assert_eq!(CHANNEL_PD2_INDEX, 3);
    assert_eq!(CHANNEL_PDE1_INDEX, 511);
    assert_eq!(CHANNEL_PDE0_INDEX, 0);
    assert_eq!(channel_gpfifo_va(0), Some(0x0000_00ff_e000_0000));
    assert_eq!(channel_userd_va(0), Some(0x0000_00ff_e000_1000));
    assert_eq!(channel_gpfifo_va(1), Some(0x0000_00ff_e000_2000));
    assert_eq!(channel_userd_va(1), Some(0x0000_00ff_e000_3000));
    assert_eq!(channel_gpfifo_va(7), Some(0x0000_00ff_e000_e000));
    assert_eq!(channel_userd_va(7), Some(0x0000_00ff_e000_f000));
    assert!(channel_gpfifo_va(7).unwrap() < 1u64 << 40);
    assert!(channel_gpfifo_va(8).is_none() && channel_userd_va(8).is_none());
    assert_eq!(channel_pte_offset(0), Some(0));
    assert_eq!(channel_pte_offset(7), Some(112));
    assert!(channel_pte_offset(8).is_none());
    assert_eq!(channel_completion_va(0), Some(0x0000_00ff_e001_0000));
    assert_eq!(channel_completion_va(7), Some(0x0000_00ff_e001_7000));
    assert!(channel_completion_va(8).is_none());
    assert_eq!(channel_completion_pte_offset(0), Some(128));
    assert_eq!(channel_completion_pte_offset(7), Some(184));
    assert!(channel_completion_pte_offset(8).is_none());
    // Every slot resolves through PDE2 index 3, PDE1 index 511, PDE0 index 0.
    for channel in 0..8u16 {
        let va = channel_gpfifo_va(channel).unwrap();
        assert_eq!((va >> 47) & 3, 0);
        assert_eq!((va >> 38) & 0x1ff, CHANNEL_PD2_INDEX as u64);
        assert_eq!((va >> 29) & 0x1ff, CHANNEL_PDE1_INDEX as u64);
        assert_eq!((va >> 21) & 0xff, CHANNEL_PDE0_INDEX as u64);
        assert_eq!((va >> 12) & 0x1ff, u64::from(channel) * 2);
        assert_eq!(
            (channel_userd_va(channel).unwrap() >> 12) & 0x1ff,
            u64::from(channel) * 2 + 1
        );
    }
}

#[test]
fn channel_root_tables_and_slot_ptes_use_pascal_v2_encodings() {
    // WDDM root / PDE2 entry points to the PDE1 table in VRAM.
    assert_eq!(channel_root_entry(0xE000_5000), Ok(0x0e00_0502));
    assert_eq!(channel_root_entry(0), Err(Error::Bounds));
    assert_eq!(channel_root_entry(0xE000_5001), Err(Error::Bounds));

    let words = channel_root_tables(0xE000_5000).unwrap();
    // PDE1[511] -> PDE0 page 0xE000_6000 (video single PDE).
    assert_eq!(words.pde1_entry, 0x0e00_0602);
    // PDE0[0].word1 (small table) -> PTE page 0xE000_7000.
    assert_eq!(words.pde0_small, 0x0e00_0702);
    assert_eq!(CHANNEL_PDE1_ENTRY_OFFSET, 0xff8);
    assert_eq!(CHANNEL_PDE0_SMALL_ENTRY_OFFSET, 0x1008);
    assert_eq!(CHANNEL_TABLE_BYTES, 0x3000);
    assert_eq!(channel_root_tables(0xE000_5001), Err(Error::Bounds));
    assert_eq!(
        channel_root_tables((1u64 << 37) - 0x1000),
        Err(Error::Bounds)
    );

    let ptes = channel_slot_ptes(0xE000_5000, 1, 0xE000_8000, 0xE000_9000, 0xE000_A000).unwrap();
    // PTE page at 0xE000_7000, slot 1 at entries 2/3: 0xE000_7010/0xE000_7018.
    assert_eq!(ptes.gpfifo_address, 0xE000_7010);
    assert_eq!(ptes.userd_address, 0xE000_7018);
    // Local video RW cached PTE: valid | atomic-disable | (page >> 12) << 8.
    assert_eq!(ptes.gpfifo_word, 0x0e00_0881);
    assert_eq!(ptes.userd_word, 0x0e00_0981);
    // Completion page at entry 16 + 1, with VOL set (bit 3): uncached.
    assert_eq!(ptes.completion_address, 0xE000_7088);
    assert_eq!(ptes.completion_word, 0x0e00_0a89);
    assert_eq!(
        channel_slot_ptes(0xE000_5000, 8, 0xE000_8000, 0xE000_9000, 0xE000_A000),
        Err(Error::Bounds)
    );
    for pages in [
        [0xE000_8001, 0xE000_9000, 0xE000_A000],
        [1u64 << 37, 0xE000_9000, 0xE000_A000],
        [0xE000_8000, 0xE000_9000, 0xE000_A001],
    ] {
        assert_eq!(
            channel_slot_ptes(0xE000_5000, 0, pages[0], pages[1], pages[2]),
            Err(Error::Bounds)
        );
    }
}

#[test]
fn bar1_host_aperture_and_plan_cover_host_range_and_userd_slot() {
    assert_eq!(BAR1_HOST_PAGE_BYTES, 0x1_0000);
    assert_eq!(BAR1_USERD_PAGE_BYTES, 0x1000);
    let host = bar1_host_aperture(0x5000_0000, 256 << 20).unwrap();
    assert_eq!(
        host,
        HostAperture {
            physical: 0x5000_0000,
            pages: 0xE00,
        }
    );
    assert_eq!(bar1_host_aperture(0, 256 << 20), None);
    for size in [0, 16 << 20, 32 << 20] {
        assert_eq!(bar1_host_aperture(0x5000_0000, size), None, "size {size}");
    }

    let plan = bar1_plan(256 << 20, Some(host)).unwrap();
    assert_eq!(plan.span, 256 << 20);
    assert_eq!(plan.aperture_bytes, 224 << 20);
    assert_eq!(plan.userd_va, 224 << 20);
    assert_eq!(plan.chunks, 1);
    assert_eq!(plan.table_bytes, 0x20000);
    assert_eq!(plan.small_table_offset(), 0x20000);
    assert_eq!(plan.instance_offset(), 0x21000);
    assert_eq!(plan.allocation_bytes(), 0x22000);
    assert_eq!(plan.userd_pde0_chunk(), 0);
    assert_eq!(plan.userd_pde0_index(), 112);
    assert_eq!(plan.userd_pte_index(), 0);
    assert!(!plan.is_empty());
    assert_eq!(Bar1Plan::EMPTY, Bar1Plan::default());
    assert!(Bar1Plan::EMPTY.is_empty());

    // Without a host aperture the USERD page falls back to 2 MiB.
    let fallback = bar1_plan(16 << 20, None).unwrap();
    assert_eq!(fallback.aperture_bytes, 0);
    assert_eq!(fallback.userd_va, BAR1_USERD_FALLBACK_VA);
    assert_eq!(fallback.userd_pde0_index(), 1);
    assert_eq!(fallback.chunks, 1);

    // 16 GiB BAR1 spans 32 512 MiB chunks.
    let big_host = bar1_host_aperture(0x1000_0000, 16 << 30).unwrap();
    assert_eq!(
        u64::from(big_host.pages),
        ((16u64 << 30) - (32 << 20)) >> 16
    );
    let big = bar1_plan(16 << 30, Some(big_host)).unwrap();
    assert_eq!(big.chunks, 32);
    assert_eq!(big.table_bytes, 0x23_0000);
    // The host aperture stays below the span and the USERD slot starts at it.
    assert_eq!(big.aperture_bytes, (16u64 << 30) - (32 << 20));
    assert_eq!(big.userd_va, big.aperture_bytes);

    // Rejections: unaligned host aperture, host beyond span, zero physical.
    assert_eq!(
        bar1_plan(
            256 << 20,
            Some(HostAperture {
                physical: 0x5000_0000,
                pages: 0x201,
            })
        ),
        None
    );
    assert_eq!(
        bar1_plan(
            256 << 20,
            Some(HostAperture {
                physical: 0x5000_0000,
                pages: 0x1000,
            })
        ),
        None
    );
    assert_eq!(
        bar1_plan(
            256 << 20,
            Some(HostAperture {
                physical: 0,
                pages: 0x200,
            })
        ),
        None
    );
    assert_eq!(bar1_plan(0, None), None);
    assert_eq!(bar1_plan(2 << 20, None), None);
}

#[test]
fn bar1_v2_entries_and_pte_addresses_match_the_table_layout() {
    assert_eq!(bar1_pde3_entry(0xE000_1000), Ok(0x0E00_0102));
    assert_eq!(bar1_pde2_entry(0xE000_2000), Ok(0x0E00_0202));
    assert_eq!(bar1_pde1_entry(0xE000_3000), Ok(0x0E00_0302));
    assert_eq!(bar1_pde0_big_entry(0xE001_0000), Ok(0x0E00_1002));
    assert_eq!(bar1_pde0_small_entry(0xE002_0000), Ok(0x0E00_2002));
    assert_eq!(bar1_pde0_big_entry(0), Err(Error::Bounds));
    assert_eq!(bar1_pde0_big_entry(0xE001_0001), Err(Error::Bounds));
    assert_eq!(bar1_pde0_big_entry(1u64 << 37), Err(Error::Bounds));
    assert_eq!(bar1_pde0_small_entry(0xE002_0001), Err(Error::Bounds));
    assert_eq!(bar1_pte_64k(0xE001_0000), Ok(0x0E00_1081));
    assert_eq!(bar1_pte_4k(0xE002_0000), Ok(0x0E00_2081));
    assert_eq!(bar1_pte_64k(0xE001_0001), Err(Error::Bounds));
    assert_eq!(bar1_pte_4k(0xE002_0001), Err(Error::Bounds));
    assert_eq!(bar1_pte_64k(1u64 << 37), Err(Error::Bounds));

    // 64 KiB big-table PTE address for VA 0 and 224 MiB in a 64 KiB-aligned
    // table block at 0xE000_0000 (PD3/PD2/PD1/PD0 at +0/+0x1000/+0x2000/
    // +0x3000, big table at +0x10000, small table at +0x20000, instance at
    // +0x21000).
    assert_eq!(bar1_pte64k_address(0xE000_0000, 1, 0), Some(0xE001_0000));
    assert_eq!(
        bar1_pte64k_address(0xE000_0000, 1, 224 << 20),
        Some(0xE001_7000)
    );
    assert_eq!(bar1_pte64k_address(0xE000_0000, 1, 0x1000), None);
    assert_eq!(bar1_pte64k_address(0xE000_1000, 1, 0), None);
    assert_eq!(bar1_pte64k_address(0xE000_0000, 0, 0), None);

    let plan = bar1_plan(256 << 20, None).unwrap();
    assert_eq!(plan.small_table_fb(0xE000_0000), 0xE002_0000);
    assert_eq!(plan.instance_fb(0xE000_0000), 0xE002_1000);
    // The USERD 2 MiB slot has no big half and points its small half at the
    // small table; PTE index 0 maps the 4 KiB pool page (matches Bar1VramSpan).
    assert_eq!(plan.userd_pde0_index(), 1);
    assert_eq!(plan.userd_pte_index(), 0);
    assert_eq!(bar1_pte_4k(0xE000_7000), Ok(0x0E00_0781));
}

#[test]
fn private_gr_window_maps_globals_and_eight_channel_contexts_in_pde2_3() {
    assert_eq!(GR_GLOBAL_VA_BASE, 0x0000_00ff_e020_0000);
    assert_eq!(GR_CTX_VA_BASE, 0x0000_00ff_e400_0000);
    assert_eq!(GR_CTX_STRIDE, 0x20_0000);
    assert_eq!(GR_CTX_SLOTS, 8);
    assert_eq!(GR_ROOT_TABLE_PAGES, 10);
    assert_eq!(GR_ROOT_TABLE_BYTES, 0xa000);
    for index in 0..GR_GLOBAL_PTE_PAGES {
        let slot = gr_global_pde0_slot(index).unwrap();
        let va = GR_GLOBAL_VA_BASE + index * GR_CTX_STRIDE;
        assert_eq!((va >> 47) & 3, 0);
        assert_eq!((va >> 38) & 0x1ff, CHANNEL_PD2_INDEX as u64);
        assert_eq!((va >> 29) & 0x1ff, CHANNEL_PDE1_INDEX as u64);
        assert_eq!((va >> 21) & 0xff, u64::from(slot));
    }
    assert!(gr_global_pde0_slot(GR_GLOBAL_PTE_PAGES).is_none());
    for channel in 0..GR_CTX_SLOTS {
        let va = gr_ctx_va(channel).unwrap();
        let slot = gr_context_pde0_slot(channel).unwrap();
        assert_eq!(va, GR_CTX_VA_BASE + u64::from(channel) * GR_CTX_STRIDE);
        assert_eq!((va >> 47) & 3, 0);
        assert_eq!((va >> 38) & 0x1ff, CHANNEL_PD2_INDEX as u64);
        assert_eq!((va >> 29) & 0x1ff, CHANNEL_PDE1_INDEX as u64);
        assert_eq!((va >> 21) & 0xff, u64::from(slot));
        assert_eq!((va >> 12) & 0x1ff, 0);
        assert_eq!(slot, 32 + u32::from(channel));
        assert_ne!(slot, CHANNEL_PDE0_INDEX);
    }
    assert!(gr_ctx_va(GR_CTX_SLOTS).is_none());
    assert!(gr_context_pde0_slot(GR_CTX_SLOTS).is_none());
    // The two global and eight context leaf-table pages are distinct, 4 KiB
    // pages inside the auxiliary block.
    let base = 0xE000_0000u64;
    let mut pages = Vec::new();
    for index in 0..GR_GLOBAL_PTE_PAGES {
        pages.push(gr_global_pte_page(base, index).unwrap());
    }
    for channel in 0..GR_CTX_SLOTS {
        pages.push(gr_context_pte_page(base, channel).unwrap());
    }
    assert_eq!(pages.len(), GR_ROOT_TABLE_PAGES as usize);
    for (index, &page) in pages.iter().enumerate() {
        assert_eq!(page, base + index as u64 * PAGE_BYTES);
    }
    assert!(gr_global_pte_page(base, GR_GLOBAL_PTE_PAGES).is_none());
    assert!(gr_context_pte_page(base, GR_CTX_SLOTS).is_none());
    assert!(gr_global_pte_page(0, 0).is_none());
    assert!(gr_global_pte_page(base + 1, 0).is_none());

    let pde = gr_pde0_small_entry(0xE000_3000).unwrap();
    assert_eq!(pde, 0x0e00_0302);
    assert_eq!(gr_pde0_small_entry(0xE000_3001), Err(Error::Bounds));
    assert_eq!(gr_leaf_pte(0xE000_4000), Ok(0x0e00_0481));
    assert_eq!(gr_leaf_pte(0xE000_4001), Err(Error::Bounds));
}
