//! Host-mock tests for the Pascal MMU helpers: PRAMIN root-shim/table/channel
//! upload, BAR1 USERD binding, GPFIFO entry writes, CCSR channel state and
//! global TLB invalidation register sequences.
use super::*;
use nv_win_abi::wddm::PciResourceBar;
use nv_win_core::mmu::pascal_wddm;

fn test_bar() -> PciResourceBar {
    PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0100_0000,
    }
}

fn pramin(address: u64) -> u32 {
    0x0070_0000 + (address & 0xffff) as u32
}

fn read_u64(mapped: &MappedBar0, address: u64) -> u64 {
    u64::from(MmioAccess::read32(mapped, pramin(address)))
        | (u64::from(MmioAccess::read32(mapped, pramin(address) + 4)) << 32)
}

#[test]
fn flush_all_writes_both_pdb_registers_triggers_and_polls_empty() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0020_8001);
    assert_eq!(crate::pascal_mmu::flush_all(&mut mapped), Ok(()));
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
        0
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB),
        0
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x8000_0003
    );

    // No PRI FIFO space: fail closed before any invalidate register write.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0000_8001);
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE, 0x55);
    assert_eq!(
        crate::pascal_mmu::flush_all(&mut mapped),
        Err(NvStatus(0x40))
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x55
    );

    // Space exists but the FIFO never reports empty: bounded poll times out.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0001_0000);
    assert_eq!(
        crate::pascal_mmu::flush_all(&mut mapped),
        Err(NvStatus::TIMEOUT)
    );
    assert!(crate::pascal_mmu::flush_posted_writes(&mut mapped));
    let mut unmapped = MappedBar0::unmapped();
    assert!(!crate::pascal_mmu::flush_posted_writes(&mut unmapped));
    unsafe { mapped.unmap() };
}

#[test]
fn channel_pdb_invalidation_targets_one_shim_without_all_pdb() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const SHIM: u64 = 0xE000_5000;
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0020_8001);
    assert_eq!(
        crate::pascal_mmu::invalidate_channel_pdb(&mut mapped, SHIM),
        Ok(())
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
        ((SHIM >> 12) as u32) << 4
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB),
        0
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x8000_00c1
    );

    // Invalid shim addresses fail closed before touching any MMIO register.
    for bad in [0, SHIM + 1, 1u64 << 37] {
        MmioAccess::write32(
            &mut mapped,
            mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB,
            0x66,
        );
        MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE, 0x55);
        assert_eq!(
            crate::pascal_mmu::invalidate_channel_pdb(&mut mapped, bad),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
            0x66
        );
        assert_eq!(
            MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
            0x55
        );
    }

    // No PRI FIFO space: fail before writing the PDB or trigger.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0000_8001);
    MmioAccess::write32(
        &mut mapped,
        mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB,
        0x66,
    );
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE, 0x55);
    assert_eq!(
        crate::pascal_mmu::invalidate_channel_pdb(&mut mapped, SHIM),
        Err(NvStatus(0x40))
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
        0x66
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x55
    );

    // Space present but FIFO never reports empty: bounded poll times out.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0001_0000);
    assert_eq!(
        crate::pascal_mmu::invalidate_channel_pdb(&mut mapped, SHIM),
        Err(NvStatus::TIMEOUT)
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x8000_00c1
    );

    // Unmapped BAR0 reads all-ones: space check fails closed.
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::invalidate_channel_pdb(&mut unmapped, SHIM),
        Err(NvStatus(0x40))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn channel_range_invalidation_falls_back_to_per_pdb_all_va() {
    assert!(!mmu_v2_pascal::supports_va_range_invalidate());
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const SHIM: u64 = 0xE000_5000;
    for (start, end) in [
        (0x10000u64, 0x1ffffu64),
        (0, 0),
        (0x1_0000_0000, 0x1_00ff_ffff),
    ] {
        MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0020_8001);
        MmioAccess::write32(
            &mut mapped,
            mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB,
            0x66,
        );
        MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE, 0x55);
        assert_eq!(
            crate::pascal_mmu::invalidate_channel_range(&mut mapped, SHIM, start, end),
            Ok(())
        );
        assert_eq!(
            MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
            ((SHIM >> 12) as u32) << 4
        );
        assert_eq!(
            MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB),
            0
        );
        assert_eq!(
            MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
            0x8000_00c1
        );
    }
    // Invalid shim addresses still fail before touching any MMIO register.
    MmioAccess::write32(
        &mut mapped,
        mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB,
        0x66,
    );
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE, 0x55);
    assert_eq!(
        crate::pascal_mmu::invalidate_channel_range(&mut mapped, SHIM + 1, 0x10000, 0x1ffff),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
        0x66
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x55
    );
    unsafe { mapped.unmap() };
}

#[test]
fn write_root_shim_writes_pascal_pde3_entry_zero_through_pramin() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    crate::pascal_mmu::write_root_shim(&mut mapped, 0xF000_0000, 0x1234_5000).unwrap();
    // PRAMIN window begins at 0x700000; shim page offset is zero.
    assert_eq!(MmioAccess::read32(&mapped, 0x0070_0000), 0x0123_4504);
    assert_eq!(MmioAccess::read32(&mapped, 0x0070_0004), 0);
    for offset in (0x0070_0008..0x0070_0020).step_by(4) {
        assert_eq!(MmioAccess::read32(&mapped, offset), 0);
    }
    // The original window selector was restored.
    assert_eq!(MmioAccess::read32(&mapped, 0x0000_1700), 0);

    assert_eq!(
        crate::pascal_mmu::write_root_shim(&mut mapped, 0xF000_0001, 0x1234_5000),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_root_shim(&mut mapped, 0xF000_0000, 0x1234_5001),
        Err(StageFError::Root(1))
    );
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::write_root_shim(&mut unmapped, 0xF000_0000, 0x1234_5000),
        Err(StageFError::Root(4))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn write_root_tables_and_channel_program_ramfc_ptes_gpfifo_and_userd_slot() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const SHIM: u64 = 0xE000_1000;
    const INSTANCE: u64 = 0xE000_2000;
    const GPFIFO: u64 = 0xE000_3000;
    const USERD: u64 = 0xE000_4200; // channel 1 slot in the 0xE000_4000 pool page
    const TABLES: u64 = 0xE000_5000;
    const COMPLETION: u64 = 0xE000_A000;

    // Sentinel words inside GPFIFO/USERD slot and in the next USERD slot.
    MmioAccess::write32(&mut mapped, pramin(COMPLETION + 0xc00), 0x5a5a_5a5a);
    MmioAccess::write32(&mut mapped, pramin(GPFIFO), 0xdead_beef);
    MmioAccess::write32(&mut mapped, pramin(GPFIFO) + 0x1fc, 0xdead_beef);
    MmioAccess::write32(&mut mapped, pramin(USERD), 0xfeed_face);
    MmioAccess::write32(&mut mapped, pramin(USERD) + 0x1fc, 0xfeed_face);
    MmioAccess::write32(&mut mapped, pramin(USERD + 0x200), 0x1234_5678);
    MmioAccess::write32(&mut mapped, pramin(TABLES + 0x2000), 0xaaaa_5555);

    crate::pascal_mmu::write_root_tables(&mut mapped, TABLES).unwrap();
    assert_eq!(read_u64(&mapped, TABLES + 0xff8), 0x0e00_0602);
    assert_eq!(read_u64(&mapped, TABLES + 0x1008), 0x0e00_0702);
    assert_eq!(read_u64(&mapped, TABLES), 0);
    assert_eq!(read_u64(&mapped, TABLES + 0x1000), 0);
    assert_eq!(read_u64(&mapped, TABLES + 0x1010), 0);
    assert_eq!(read_u64(&mapped, TABLES + 0x2000), 0);

    let pages = crate::pascal_mmu::ChannelPages {
        shim_fb: SHIM,
        instance_fb: INSTANCE,
        gpfifo_fb: GPFIFO,
        userd_fb: USERD,
        completion_fb: COMPLETION,
        tables_fb: TABLES,
        channel_id: 1,
        gpfifo_entries: 512,
        privileged: false,
    };
    crate::pascal_mmu::write_channel(&mut mapped, &pages).unwrap();
    let at = |offset: u32| MmioAccess::read32(&mapped, pramin(INSTANCE) + offset);
    assert_eq!(at(0x08), USERD as u32);
    assert_eq!(at(0x0c), 0);
    assert_eq!(at(0x10), 0xface);
    assert_eq!(at(0x30), 0x7fff_f902);
    assert_eq!(at(0x48), pascal_wddm::channel_gpfifo_va(1).unwrap() as u32);
    assert_eq!(at(0x4c), 0x0009_00ff);
    assert_eq!(at(0x84), 0x2040_0000);
    assert_eq!(at(0x94), 0x3000_0001);
    assert_eq!(at(0xe4), 0);
    assert_eq!(at(0xe8), 1);
    assert_eq!(at(0xf8), 0x1000_3080);
    assert_eq!(at(0xfc), 0x1000_0010);
    assert_eq!(at(0x200), (SHIM as u32 & 0xffff_f000) | 0xC30);
    assert_eq!(at(0x204), 0);
    assert_eq!(at(0x208), 0xffff_ffff);
    assert_eq!(at(0x20c), 0x7fff);

    // GPFIFO page and the channel's 512-byte USERD slot are cleared; the
    // neighbouring USERD slot in the shared pool page is untouched.
    assert_eq!(MmioAccess::read32(&mapped, pramin(GPFIFO)), 0);
    assert_eq!(MmioAccess::read32(&mapped, pramin(GPFIFO) + 0x1fc), 0);
    assert_eq!(MmioAccess::read32(&mapped, pramin(USERD)), 0);
    assert_eq!(MmioAccess::read32(&mapped, pramin(USERD) + 0x1fc), 0);
    assert_eq!(
        MmioAccess::read32(&mapped, pramin(USERD + 0x200)),
        0x1234_5678
    );
    // The completion semaphore starts at 0.
    assert_eq!(MmioAccess::read32(&mapped, pramin(COMPLETION + 0xc00)), 0);
    // Channel 1 PTEs live at PTE-page offset 16 (GPFIFO), 24 (USERD page) and
    // 136 (the uncached completion page).
    assert_eq!(read_u64(&mapped, TABLES + 0x2010), 0x0e00_0381);
    assert_eq!(read_u64(&mapped, TABLES + 0x2018), 0x0e00_0481);
    assert_eq!(read_u64(&mapped, TABLES + 0x2088), 0x0e00_0a89);
    assert_eq!(MmioAccess::read32(&mapped, 0x0000_1700), 0);

    let privileged = crate::pascal_mmu::ChannelPages {
        privileged: true,
        ..pages
    };
    crate::pascal_mmu::write_channel(&mut mapped, &privileged).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, pramin(INSTANCE) + 0xe4), 0x20);
    assert_eq!(
        crate::pascal_mmu::write_channel(
            &mut mapped,
            &crate::pascal_mmu::ChannelPages {
                userd_fb: USERD + 4,
                ..pages
            }
        ),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_channel(
            &mut mapped,
            &crate::pascal_mmu::ChannelPages {
                tables_fb: TABLES + 1,
                ..pages
            }
        ),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_channel(
            &mut mapped,
            &crate::pascal_mmu::ChannelPages {
                channel_id: 8,
                ..pages
            }
        ),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_channel(
            &mut mapped,
            &crate::pascal_mmu::ChannelPages {
                completion_fb: COMPLETION + 0x200,
                ..pages
            }
        ),
        Err(StageFError::Root(1))
    );
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::write_channel(&mut unmapped, &pages),
        Err(StageFError::Root(4))
    );

    // Clearing one slot's mappings leaves the next slot's PTEs alone.
    MmioAccess::write32(&mut mapped, pramin(TABLES + 0x2020), 0xaaaa_5555);
    crate::pascal_mmu::clear_slot_mappings(&mut mapped, TABLES, 1).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, pramin(TABLES + 0x2010)), 0);
    assert_eq!(MmioAccess::read32(&mapped, pramin(TABLES + 0x2014)), 0);
    assert_eq!(MmioAccess::read32(&mapped, pramin(TABLES + 0x2018)), 0);
    assert_eq!(MmioAccess::read32(&mapped, pramin(TABLES + 0x201c)), 0);
    assert_eq!(
        MmioAccess::read32(&mapped, pramin(TABLES + 0x2020)),
        0xaaaa_5555
    );
    assert_eq!(read_u64(&mapped, TABLES + 0x2088), 0);
    assert_eq!(
        crate::pascal_mmu::clear_slot_mappings(&mut mapped, TABLES, 8),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_root_tables(&mut mapped, TABLES + 1),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_root_tables(&mut mapped, 0),
        Err(StageFError::Root(1))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn submit_runlist_writes_entries_and_polls_pending_clear() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const RUNLIST: u64 = 0xE000_8000;
    let words = [
        0x0600_e001u32,
        0,
        1,
        0x000e_0002,
        0x0600_e002,
        0,
        2,
        0x000e_0042,
    ];
    crate::pascal_mmu::submit_runlist(&mut mapped, RUNLIST, &words).unwrap();
    for (index, &word) in words.iter().enumerate() {
        assert_eq!(
            MmioAccess::read32(&mapped, pramin(RUNLIST) + 4 * index as u32),
            word
        );
    }
    assert_eq!(
        MmioAccess::read32(&mapped, fifo::NV_PFIFO_RUNLIST_BASE),
        ((RUNLIST >> 12) as u32) & 0x0fff_ffff
    );
    // Eight dwords are four 8-byte runlist entries.
    assert_eq!(MmioAccess::read32(&mapped, fifo::NV_PFIFO_RUNLIST), 4);
    // An empty list clears the runlist (zero entries).
    crate::pascal_mmu::submit_runlist(&mut mapped, RUNLIST, &[]).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, fifo::NV_PFIFO_RUNLIST), 0);
    // Pending never clears: bounded poll times out.
    MmioAccess::write32(
        &mut mapped,
        fifo::NV_PFIFO_ENG_RUNLIST_STATUS_BASE,
        fifo::NV_PFIFO_ENG_RUNLIST_PENDING_BIT,
    );
    assert_eq!(
        crate::pascal_mmu::submit_runlist(&mut mapped, RUNLIST, &words),
        Err(StageFError::Runlist(3))
    );
    assert_eq!(
        crate::pascal_mmu::submit_runlist(&mut mapped, RUNLIST + 1, &words),
        Err(StageFError::Runlist(1))
    );
    assert_eq!(
        crate::pascal_mmu::submit_runlist(&mut mapped, RUNLIST, &words[..3]),
        Err(StageFError::Runlist(1))
    );
    assert_eq!(
        crate::pascal_mmu::submit_runlist(&mut mapped, RUNLIST, &[0u32; 1028]),
        Err(StageFError::Runlist(1))
    );
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::submit_runlist(&mut unmapped, RUNLIST, &words),
        Err(StageFError::Runlist(2))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn install_and_clear_channel_root_validate_the_wddm_root_address() {
    assert_eq!(
        crate::pascal_mmu::install_channel_root(0x1234_5000, 0xE000_5000),
        Ok(())
    );
    assert_eq!(
        crate::pascal_mmu::install_channel_root(0, 0xE000_5000),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::install_channel_root(0x1234_5001, 0xE000_5000),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::install_channel_root(0x1234_5000, 0xE000_5001),
        Err(StageFError::Root(3))
    );
    assert_eq!(
        crate::pascal_mmu::clear_channel_root(0x1234_5001),
        Err(StageFError::Root(1))
    );
    assert_eq!(crate::pascal_mmu::clear_channel_root(0x1234_5000), Ok(()));
}

#[test]
fn write_gpfifo_entry_programs_the_ring_word_and_rejects_bad_offsets() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const GPFIFO: u64 = 0xE000_3000;
    crate::pascal_mmu::write_gpfifo_entry(&mut mapped, GPFIFO, 16, [0x1122_3344, 0x5566_7788])
        .unwrap();
    assert_eq!(
        MmioAccess::read32(&mapped, pramin(GPFIFO) + 16),
        0x1122_3344
    );
    assert_eq!(
        MmioAccess::read32(&mapped, pramin(GPFIFO) + 20),
        0x5566_7788
    );
    assert_eq!(
        crate::pascal_mmu::write_gpfifo_entry(&mut mapped, GPFIFO, 4, [0, 0]),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_gpfifo_entry(&mut mapped, GPFIFO, 4096, [0, 0]),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::write_gpfifo_entry(&mut mapped, GPFIFO + 1, 0, [0, 0]),
        Err(StageFError::Root(1))
    );
    unsafe { mapped.unmap() };
}

/// Full-address PRAMIN mock for table layout verification (the shared BAR0
/// fixture aliases PRAMIN accesses by low 16 bits, which cannot represent the
/// 128 KiB+ BAR1 big-page table block). Models the 0x1700 window selector and
/// the 1 MiB PRAMIN payload window.
struct RecordingPramin {
    window: u32,
    words: std::collections::BTreeMap<u64, u32>,
}

impl RecordingPramin {
    fn new() -> Self {
        Self {
            window: 0,
            words: std::collections::BTreeMap::new(),
        }
    }
    fn address(&self, offset: u32) -> Option<u64> {
        (offset >= 0x0070_0000).then(|| {
            let base = u64::from(self.window & 0x00ff_ffff) << 16;
            base + u64::from(offset - 0x0070_0000)
        })
    }
    fn word(&self, address: u64) -> u32 {
        *self.words.get(&(address & !3)).unwrap_or(&0)
    }
    fn qword(&self, address: u64) -> u64 {
        u64::from(self.word(address)) | (u64::from(self.word(address + 4)) << 32)
    }
}

impl nv_win_core::mmu::pramin::Registers for RecordingPramin {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset == nv_win_core::mmu::pramin::WINDOW {
            return Ok(self.window);
        }
        Ok(self.address(offset).map_or(0, |a| self.word(a)))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if offset == nv_win_core::mmu::pramin::WINDOW {
            self.window = value;
        } else if let Some(address) = self.address(offset) {
            self.words.insert(address & !3, value);
        }
        Ok(())
    }
}

fn bar1_host_plan() -> nv_win_core::mmu::pascal_wddm::Bar1Plan {
    use nv_win_core::mmu::pascal_wddm;
    use nv_win_core::segments::HostAperture;
    let host = HostAperture {
        physical: 0x5000_0000,
        pages: 0xE00,
    };
    pascal_wddm::bar1_plan(256 << 20, Some(host)).expect("256 MiB BAR1 host plan")
}

#[test]
fn fill_bar1_tables_builds_host_aperture_userd_and_instance() {
    use nv_win_core::mmu::pascal_wddm;
    use nv_win_core::mmu::pramin::Window;
    const TABLES: u64 = 0xE000_0000;
    const POOL: u64 = 0xE010_0000;
    let plan = bar1_host_plan();
    let mut io = RecordingPramin::new();
    let mut window = Window::new();
    crate::pascal_mmu::fill_bar1_tables(&mut window, &mut io, &plan, TABLES, POOL, 4096).unwrap();

    // Directories: PD3[0] -> PD2, PD2[0] -> PD1, PD1[0] -> PD0 page 0.
    assert_eq!(
        io.qword(TABLES),
        pascal_wddm::bar1_pde3_entry(TABLES + 0x1000).unwrap()
    );
    assert_eq!(
        io.qword(TABLES + 0x1000),
        pascal_wddm::bar1_pde2_entry(TABLES + 0x2000).unwrap()
    );
    assert_eq!(
        io.qword(TABLES + 0x2000),
        pascal_wddm::bar1_pde1_entry(TABLES + 0x3000).unwrap()
    );
    // PD0[0]: big half -> first 64 KiB big-table slice, small half invalid.
    assert_eq!(
        io.qword(TABLES + 0x3000),
        pascal_wddm::bar1_pde0_big_entry(TABLES + 0x10000).unwrap()
    );
    assert_eq!(io.qword(TABLES + 0x3008), 0);
    // PD0[1] (2 MiB): big half -> second 32-entry big-table slice, small
    // half invalid.
    assert_eq!(
        io.qword(TABLES + 0x3010),
        pascal_wddm::bar1_pde0_big_entry(TABLES + 0x10000 + 256).unwrap()
    );
    assert_eq!(io.qword(TABLES + 0x3018), 0);
    let small = pascal_wddm::bar1_pde0_small_entry(TABLES + 0x20000).unwrap();
    // PD0[112] (USERD at 224 MiB): big half invalid, small half -> small table.
    let userd_slot = TABLES + 0x3000 + 112 * 16;
    assert_eq!(plan.userd_pde0_index(), 112);
    assert_eq!(io.qword(userd_slot), 0);
    assert_eq!(io.qword(userd_slot + 8), small);
    // The remaining PD0 entries point at their 32-entry big-table slices.
    for index in [2usize, 111, 113, 255] {
        assert_eq!(
            io.qword(TABLES + 0x3000 + (index as u64) * 16),
            pascal_wddm::bar1_pde0_big_entry(TABLES + 0x10000 + (index as u64) * 256).unwrap(),
            "PD0 slot {index}"
        );
        assert_eq!(io.qword(TABLES + 0x3000 + (index as u64) * 16 + 8), 0);
    }
    // Small table PTE[0] maps the 4 KiB pool through the video aperture.
    assert_eq!(
        io.qword(TABLES + 0x20000),
        pascal_wddm::bar1_pte_4k(POOL).unwrap()
    );
    assert_eq!(io.qword(TABLES + 0x20008), 0);
    // Instance block at +0x21000: PDB words (video, VER2 + 64K bits) and a
    // whole-span VA limit.
    let instance = TABLES + plan.instance_offset();
    assert_eq!(plan.instance_offset(), 0x21000);
    let pdb = nv_win_core::mmu::ramin::encode_pdb(
        Some(nv_win_core::mmu::ramin::RootDescriptor {
            dma_address: TABLES,
            aperture: nv_win_core::mmu::ramin::Aperture::Video,
            volatile: false,
        }),
        nv_win_core::mmu::ramin::Target::Base,
        false,
        nv_win_core::mmu::ramin::BaseFeatures {
            version2: true,
            big_page_64k: true,
        },
    )
    .unwrap();
    assert_eq!(io.word(instance + 0x200), pdb.low.value);
    assert_eq!(io.word(instance + 0x204), pdb.high.value);
    assert_eq!(io.word(instance + 0x200), 0xE000_0C00);
    assert_eq!(io.qword(instance + 0x208), (256u64 << 20) - 1);
    assert_eq!(io.window, 0, "PRAMIN selector must be restored");

    // Invalid geometry is refused before touching the PRAMIN window.
    let mut untouched = RecordingPramin::new();
    assert_eq!(
        crate::pascal_mmu::fill_bar1_tables(
            &mut window,
            &mut untouched,
            &plan,
            TABLES + 0x1000,
            POOL,
            4096
        ),
        Err(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::fill_bar1_tables(
            &mut window,
            &mut untouched,
            &plan,
            TABLES,
            POOL,
            4096 + 1
        ),
        Err(StageFError::Bar1(2))
    );
    assert!(untouched.words.is_empty());
}

#[test]
fn write_bar1_tables_checks_geometry_before_zeroing() {
    use nv_win_core::mmu::pascal_wddm;
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const TABLES: u64 = 0xE000_0000;
    const POOL: u64 = 0xE010_0000;
    let plan = bar1_host_plan();
    assert_eq!(
        crate::pascal_mmu::write_bar1_tables(&mut mapped, &plan, TABLES, POOL, 4096),
        Ok(())
    );
    assert_eq!(MmioAccess::read32(&mapped, 0x0000_1700), 0);
    for (table, pool, bytes, detail) in [
        (TABLES + 0x1000, POOL, 4096, 2),
        (TABLES, TABLES, 4096, 2),
        (TABLES, POOL, 4096 + 1, 2),
        (TABLES, POOL + 1, 4096, 2),
        (TABLES, POOL, 0, 2),
        (0, POOL, 4096, 2),
        (TABLES, 0, 4096, 2),
    ] {
        assert_eq!(
            crate::pascal_mmu::write_bar1_tables(&mut mapped, &plan, table, pool, bytes),
            Err(StageFError::Bar1(detail)),
            "table {table:#x} pool {pool:#x} bytes {bytes}"
        );
    }
    let empty = pascal_wddm::Bar1Plan::EMPTY;
    assert_eq!(
        crate::pascal_mmu::write_bar1_tables(&mut mapped, &empty, TABLES, POOL, 4096),
        Err(StageFError::Bar1(2))
    );
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::write_bar1_tables(&mut unmapped, &plan, TABLES, POOL, 4096),
        Err(StageFError::Bar1(3))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn write_bar1_ptes64k_maps_and_clears_big_pages_through_pramin() {
    use nv_win_core::mmu::pascal_wddm;
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const TABLES: u64 = 0xE000_0000;
    let plan = bar1_host_plan();
    let pte = |va: u64| pascal_wddm::bar1_pte64k_address(TABLES, plan.chunks, va).unwrap();

    let va = 2u64 << 16;
    crate::pascal_mmu::write_bar1_ptes64k(&mut mapped, &plan, TABLES, va, 2, Some(10 << 16))
        .unwrap();
    assert_eq!(read_u64(&mapped, pte(va)), 0xA081);
    assert_eq!(read_u64(&mapped, pte(va + 0x1_0000)), 0xB081);

    // Invalid update leaves the earlier PTEs untouched (validated up front).
    assert_eq!(
        crate::pascal_mmu::write_bar1_ptes64k(&mut mapped, &plan, TABLES, va, 2, Some(1 << 12)),
        Err(StageFError::Bar1(2))
    );
    assert_eq!(read_u64(&mapped, pte(va)), 0xA081);

    // Clearing writes invalid (zero) PTEs.
    crate::pascal_mmu::write_bar1_ptes64k(&mut mapped, &plan, TABLES, va, 2, None).unwrap();
    assert_eq!(read_u64(&mapped, pte(va)), 0);
    assert_eq!(read_u64(&mapped, pte(va + 0x1_0000)), 0);

    // Range, alignment and table validation.
    for (tables, va, pages, fb) in [
        (TABLES, 0x1000, 1, Some(0)),
        (TABLES, 0, 0, Some(0)),
        (TABLES, plan.span, 1, Some(0)),
        (TABLES, plan.span - 0x1_0000, 2, Some(0)),
        (TABLES, 0, 1, Some(0x1000)),
        (TABLES, 0, 1, Some(1u64 << 37)),
        (TABLES + 0x1000, 0, 1, Some(0)),
        (0, 0, 1, Some(0)),
    ] {
        assert_eq!(
            crate::pascal_mmu::write_bar1_ptes64k(&mut mapped, &plan, tables, va, pages, fb),
            Err(StageFError::Bar1(2)),
            "tables {tables:#x} va {va:#x} pages {pages} fb {fb:?}"
        );
    }
    let empty = pascal_wddm::Bar1Plan::EMPTY;
    assert_eq!(
        crate::pascal_mmu::write_bar1_ptes64k(&mut mapped, &empty, TABLES, 0, 1, Some(0)),
        Err(StageFError::Bar1(2))
    );
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::write_bar1_ptes64k(&mut unmapped, &plan, TABLES, 0, 1, Some(0)),
        Err(StageFError::Bar1(3))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn bind_bar1_programs_tables_instance_invalidate_and_restores() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0020_8001);
    const TABLES: u64 = 0xE000_0000;
    const POOL: u64 = 0xE010_0000;
    let plan = bar1_host_plan();
    let instance = plan.instance_fb(TABLES);
    let (binding, mut window) = crate::pascal_mmu::bind_bar1(
        &mut mapped,
        0x5000_0000,
        256 << 20,
        &plan,
        TABLES,
        POOL,
        4096,
    )
    .expect("BAR1 binds");
    assert_eq!(binding.previous_block, 0);
    assert_eq!(binding.previous_userd, 0);
    assert_eq!(
        binding.binding,
        (1 << 31) | (((instance >> 12) as u32) & 0x0fff_ffff)
    );
    assert_eq!(binding.userd, (1 << 28) | 0xE000);
    assert_eq!(MmioAccess::read32(&mapped, BAR1_BLOCK), binding.binding);
    assert_eq!(
        MmioAccess::read32(&mapped, nv_win_core::fifo::load::BAR1_USERD_BASE),
        binding.userd
    );
    // PDB invalidation: all-VA, sys_membar, ack=1, HUB_ONLY | TRIGGER.
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
        ((TABLES >> 12) as u32) << 4
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB),
        0
    );
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE),
        0x8000_00c5
    );

    // The returned BAR1 window is one 4 KiB page; channel 3's doorbell is at
    // slot offset 3 * 512 + 0x8c.
    assert!(window.is_mapped());
    let doorbell = nv_win_core::fifo::pascal_channel::userd_put_offset(3).unwrap();
    assert_eq!(doorbell, 3 * 512 + 0x8c);
    assert!(window.write32(doorbell, 7));
    assert_eq!(window.read32(doorbell), Some(7));
    assert!(!window.write32(4096, 1));
    assert_eq!(window.read32(4096), None);
    unsafe { window.unmap() };
    assert!(!window.is_mapped());

    crate::pascal_mmu::restore_userd_bar1(&mut mapped, 0, 0).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, BAR1_BLOCK), 0);
    assert_eq!(
        MmioAccess::read32(&mapped, nv_win_core::fifo::load::BAR1_USERD_BASE),
        0
    );
    // Standalone BAR1 PDB invalidation validates its root.
    assert_eq!(
        crate::pascal_mmu::invalidate_bar1_pdb(&mut mapped, 0),
        Err(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::invalidate_bar1_pdb(&mut mapped, TABLES),
        Ok(())
    );
    unsafe { mapped.unmap() };
}

#[test]
fn bind_bar1_refuses_bad_state_and_rolls_back() {
    use nv_win_core::mmu::pascal_wddm;
    let bar1_pa = 0x5000_0000;
    let bar1_size = 256 << 20;
    const TABLES: u64 = 0x2000_0000;
    const POOL: u64 = 0x2010_0000;
    let plan = bar1_host_plan();

    // Already enabled BAR1 block or USERD base is refused before writes.
    for (block, userd) in [(0x8000_0000u32, 0u32), (0, 0x1000_0000u32)] {
        let mut mapped =
            unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
        MmioAccess::write32(&mut mapped, BAR1_BLOCK, block);
        MmioAccess::write32(&mut mapped, nv_win_core::fifo::load::BAR1_USERD_BASE, userd);
        assert_eq!(
            crate::pascal_mmu::bind_bar1(
                &mut mapped,
                bar1_pa,
                bar1_size,
                &plan,
                TABLES,
                POOL,
                4096,
            )
            .err(),
            Some(StageFError::Bar1(1))
        );
        assert_eq!(MmioAccess::read32(&mapped, BAR1_BLOCK), block);
        assert_eq!(
            MmioAccess::read32(&mapped, nv_win_core::fifo::load::BAR1_USERD_BASE),
            userd
        );
        unsafe { mapped.unmap() };
    }

    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    // Geometry/address validation.
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, 0, bar1_size, &plan, TABLES, POOL, 4096).err(),
        Some(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, 16 << 20, &plan, TABLES, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::bind_bar1(
            &mut mapped,
            bar1_pa,
            bar1_size,
            &plan,
            TABLES + 0x1000,
            POOL,
            4096
        )
        .err(),
        Some(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, bar1_size, &plan, TABLES, TABLES, 4096)
            .err(),
        Some(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, bar1_size, &plan, TABLES, POOL, 4095)
            .err(),
        Some(StageFError::Bar1(2))
    );
    let empty = pascal_wddm::Bar1Plan::EMPTY;
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, bar1_size, &empty, TABLES, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(2))
    );
    // Busy BAR1 bind is refused before writes.
    MmioAccess::write32(&mut mapped, BIND_STATUS, 3);
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, bar1_size, &plan, TABLES, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(1))
    );
    MmioAccess::write32(&mut mapped, BIND_STATUS, 0);
    // No PRI FIFO space: invalidation fails and the BAR1 block rolls back.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0);
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, bar1_size, &plan, TABLES, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(5))
    );
    assert_eq!(MmioAccess::read32(&mapped, BAR1_BLOCK), 0);
    assert_eq!(
        MmioAccess::read32(&mapped, nv_win_core::fifo::load::BAR1_USERD_BASE),
        0
    );
    // Unreadable BAR1 block is refused.
    MmioAccess::write32(&mut mapped, BAR1_BLOCK, u32::MAX);
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut mapped, bar1_pa, bar1_size, &plan, TABLES, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(1))
    );
    unsafe { mapped.unmap() };
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::bind_bar1(&mut unmapped, bar1_pa, bar1_size, &plan, TABLES, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(1))
    );
}

#[test]
fn enable_and_disable_channel_use_pascal_ccsr_status_sequence() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    let status_reg = 0x0080_0004 + 2 * 8;
    MmioAccess::write32(&mut mapped, status_reg, 0x0000_0001);
    crate::pascal_mmu::enable_channel(&mut mapped, 2).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, status_reg), 0x0000_0401);
    crate::pascal_mmu::disable_channel(&mut mapped, 2).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, status_reg), 0x0000_0c01);
    // A busy or engine-loaded channel is not accepted as stopped: the
    // bounded disable poll fails closed with Root(6).
    let busy_reg = 0x0080_0004 + 5 * 8;
    MmioAccess::write32(&mut mapped, busy_reg, 0x1700_0001);
    assert_eq!(
        crate::pascal_mmu::disable_channel(&mut mapped, 5),
        Err(StageFError::Root(6))
    );

    // Status never reports enabled: bounded poll fails closed.
    let timeout_reg = 0x0080_0004 + 3 * 8;
    MmioAccess::write32(&mut mapped, timeout_reg, 0x1100_0000);
    assert_eq!(
        crate::pascal_mmu::enable_channel(&mut mapped, 3),
        Err(StageFError::Root(6))
    );
    // Unreadable status word (all ones) is refused before any write.
    let bad_reg = 0x0080_0004 + 4 * 8;
    MmioAccess::write32(&mut mapped, bad_reg, 0xffff_ffff);
    assert_eq!(
        crate::pascal_mmu::enable_channel(&mut mapped, 4),
        Err(StageFError::Root(6))
    );
    assert_eq!(
        crate::pascal_mmu::disable_channel(&mut mapped, 4),
        Err(StageFError::Root(6))
    );
    assert_eq!(
        crate::pascal_mmu::enable_channel(&mut mapped, 0x1000),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::disable_channel(&mut mapped, 0x1000),
        Err(StageFError::Root(1))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn bind_and_unbind_channel_write_and_clear_pascal_ccsr_instance() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    crate::pascal_mmu::bind_channel(&mut mapped, 3, 0xE000_2000).unwrap();
    // 0x800000 + 3 * 8 = 0x800018; (0xE0002000 >> 12) | BIT31 = 0x800E0002.
    assert_eq!(MmioAccess::read32(&mapped, 0x0080_0018), 0x800E_0002);
    crate::pascal_mmu::unbind_channel(&mut mapped, 3).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, 0x0080_0018), 0);
    assert_eq!(
        crate::pascal_mmu::bind_channel(&mut mapped, 0x1000, 0xE000_2000),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::bind_channel(&mut mapped, 0, 0xE000_2001),
        Err(StageFError::Root(1))
    );
    assert_eq!(
        crate::pascal_mmu::unbind_channel(&mut mapped, 0x1000),
        Err(StageFError::Root(1))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn gr_root_tables_map_globals_and_per_channel_contexts_through_pramin() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const TABLES: u64 = 0xE000_5000;
    const GR_TABLES: u64 = 0xE010_8000;
    const STAGING: u64 = 0xE020_0000;
    const STAGING_BYTES: u64 = 0x26c000;
    const CTX: u64 = 0xE030_0000;
    const CTX_BYTES: u64 = 0x3000;

    crate::pascal_mmu::write_root_tables(&mut mapped, TABLES).unwrap();
    crate::pascal_mmu::write_gr_root_tables(&mut mapped, TABLES, GR_TABLES, STAGING, STAGING_BYTES)
        .unwrap();
    // Global PDE0 slots are 1 and 2, each with only the small-table half.
    for index in 0..pascal_wddm::GR_GLOBAL_PTE_PAGES {
        let slot = pascal_wddm::gr_global_pde0_slot(index).unwrap();
        let pte_page = pascal_wddm::gr_global_pte_page(GR_TABLES, index).unwrap();
        let small = pascal_wddm::gr_pde0_small_entry(pte_page).unwrap();
        let entry = TABLES + pascal_wddm::CHANNEL_PDE0_PAGE_OFFSET + u64::from(slot) * 16;
        assert_eq!(read_u64(&mapped, entry), 0);
        assert_eq!(read_u64(&mapped, entry + 8), small);
    }
    let global0 = pascal_wddm::gr_global_pte_page(GR_TABLES, 0).unwrap();
    let global1 = pascal_wddm::gr_global_pte_page(GR_TABLES, 1).unwrap();
    assert_eq!(
        read_u64(&mapped, global0),
        pascal_wddm::gr_leaf_pte(STAGING).unwrap()
    );
    assert_eq!(
        read_u64(&mapped, global0 + 511 * 8),
        pascal_wddm::gr_leaf_pte(STAGING + 511 * 0x1000).unwrap()
    );
    assert_eq!(
        read_u64(&mapped, global1),
        pascal_wddm::gr_leaf_pte(STAGING + 512 * 0x1000).unwrap()
    );
    let last_global_page = STAGING_BYTES / 0x1000 - 1;
    assert_eq!(
        read_u64(&mapped, global1 + (last_global_page - 512) * 8),
        pascal_wddm::gr_leaf_pte(STAGING + last_global_page * 0x1000).unwrap()
    );
    assert_eq!(
        read_u64(&mapped, global1 + (last_global_page - 512 + 1) * 8),
        0
    );

    // Channel 2 context maps at PDE0 index 34 via its own leaf table.
    crate::pascal_mmu::map_gr_context(&mut mapped, TABLES, GR_TABLES, 2, CTX, CTX_BYTES).unwrap();
    let slot = pascal_wddm::gr_context_pde0_slot(2).unwrap();
    let pte_page = pascal_wddm::gr_context_pte_page(GR_TABLES, 2).unwrap();
    assert_eq!(slot, 34);
    let entry = TABLES + pascal_wddm::CHANNEL_PDE0_PAGE_OFFSET + u64::from(slot) * 16;
    assert_eq!(read_u64(&mapped, entry), 0);
    assert_eq!(
        read_u64(&mapped, entry + 8),
        pascal_wddm::gr_pde0_small_entry(pte_page).unwrap()
    );
    for page in 0..(CTX_BYTES / 0x1000) {
        assert_eq!(
            read_u64(&mapped, pte_page + page * 8),
            pascal_wddm::gr_leaf_pte(CTX + page * 0x1000).unwrap()
        );
    }
    assert_eq!(read_u64(&mapped, pte_page + 3 * 8), 0);

    // Invalid channel/context geometry fails closed before writing.
    assert_eq!(
        crate::pascal_mmu::map_gr_context(&mut mapped, TABLES, GR_TABLES, 8, CTX, CTX_BYTES),
        Err(StageFError::Root(7))
    );
    assert_eq!(
        crate::pascal_mmu::map_gr_context(
            &mut mapped,
            TABLES,
            GR_TABLES,
            2,
            CTX,
            pascal_wddm::GR_CTX_STRIDE + 0x1000
        ),
        Err(StageFError::Root(7))
    );
    assert_eq!(
        crate::pascal_mmu::write_gr_root_tables(
            &mut mapped,
            TABLES,
            GR_TABLES,
            STAGING,
            pascal_wddm::GR_GLOBAL_BYTES + 0x1000
        ),
        Err(StageFError::Root(7))
    );

    crate::pascal_mmu::clear_gr_context(&mut mapped, TABLES, GR_TABLES, 2).unwrap();
    assert_eq!(read_u64(&mapped, entry), 0);
    assert_eq!(read_u64(&mapped, entry + 8), 0);
    assert_eq!(read_u64(&mapped, pte_page), 0);
    assert_eq!(read_u64(&mapped, pte_page + 2 * 8), 0);
    // The global mappings in the same block are untouched by clearing a context.
    assert_eq!(
        read_u64(&mapped, global0),
        pascal_wddm::gr_leaf_pte(STAGING).unwrap()
    );
    assert_eq!(
        crate::pascal_mmu::clear_gr_context(&mut mapped, TABLES, GR_TABLES, 8),
        Err(StageFError::Root(7))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn gr_context_clone_header_copy_and_channel_binding_use_pramin() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    const SRC: u64 = 0xE000_1000;
    const DST: u64 = 0xE000_2000;
    const CTX: u64 = 0xE000_3000;
    const INSTANCE: u64 = 0xE000_4000;
    // Distinct low-16 mock windows for copy source/destination.
    for word in 0..0x40u32 {
        MmioAccess::write32(
            &mut mapped,
            pramin(SRC + u64::from(word) * 4),
            0x1000_0000 | word,
        );
    }
    crate::pascal_mmu::copy_fb_bytes(&mut mapped, DST, SRC, 0x100).unwrap();
    for word in 0..0x40u32 {
        assert_eq!(
            MmioAccess::read32(&mapped, pramin(DST + u64::from(word) * 4)),
            0x1000_0000 | word
        );
    }
    assert_eq!(MmioAccess::read32(&mapped, pramin(DST + 0x100)), 0);
    assert_eq!(
        crate::pascal_mmu::copy_fb_bytes(&mut mapped, DST, SRC, 0),
        Err(StageFError::Root(7))
    );
    assert_eq!(
        crate::pascal_mmu::copy_fb_bytes(&mut mapped, DST + 1, SRC, 4),
        Err(StageFError::Root(7))
    );

    crate::pascal_mmu::write_gr_context_header(&mut mapped, CTX).unwrap();
    for &(offset, value) in &gr_ctx::CLONED_HEADER_WORDS {
        assert_eq!(
            MmioAccess::read32(&mapped, pramin(CTX + u64::from(offset))),
            value,
            "offset {offset:#x}"
        );
    }
    assert_eq!(
        crate::pascal_mmu::write_gr_context_header(&mut mapped, CTX + 2),
        Err(StageFError::Root(7))
    );

    let va = pascal_wddm::gr_ctx_va(2).unwrap();
    let (lo, hi) = gr_ctx::wfi_ptr(va).unwrap();
    // RAMFC + 0xac is OR-ed with the GR valid bit, preserving other targets.
    MmioAccess::write32(&mut mapped, pramin(INSTANCE + 0xac), 0x0002_0000);
    crate::pascal_mmu::write_gr_channel_binding(&mut mapped, INSTANCE, va).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, pramin(INSTANCE + 0x210)), lo);
    assert_eq!(MmioAccess::read32(&mapped, pramin(INSTANCE + 0x214)), hi);
    assert_eq!(
        MmioAccess::read32(&mapped, pramin(INSTANCE + 0xac)),
        0x0003_0000
    );
    assert_eq!(
        crate::pascal_mmu::write_gr_channel_binding(&mut mapped, INSTANCE, 0x1001),
        Err(StageFError::Root(7))
    );
    assert_eq!(
        crate::pascal_mmu::write_gr_channel_binding(&mut mapped, INSTANCE + 1, va),
        Err(StageFError::Root(7))
    );
    unsafe { mapped.unmap() };
}
