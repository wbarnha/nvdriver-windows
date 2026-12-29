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

    // Sentinel words inside GPFIFO/USERD slot and in the next USERD slot.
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
    // Channel 1 PTEs live at PTE-page offset 16 (GPFIFO) and 24 (USERD page).
    assert_eq!(read_u64(&mapped, TABLES + 0x2010), 0x0e00_0381);
    assert_eq!(read_u64(&mapped, TABLES + 0x2018), 0x0e00_0481);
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

#[test]
fn bind_userd_bar1_programs_tables_instance_invalidate_and_restores() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0020_8001);
    const REGION: u64 = 0xE000_1000;
    const POOL: u64 = 0xE000_7000;
    const INSTANCE: u64 = REGION + Bar1VramSpan::TABLE_BYTES;
    let (binding, mut window) = crate::pascal_mmu::bind_userd_bar1(
        &mut mapped,
        0x3000_0000,
        0x0100_0000,
        REGION,
        POOL,
        4096,
    )
    .expect("BAR1 USERD binds");
    assert_eq!(binding.previous_block, 0);
    assert_eq!(binding.previous_userd, 0);
    assert_eq!(binding.binding, (1 << 31) | ((INSTANCE >> 12) as u32));
    assert_eq!(binding.userd, (1 << 28) | 0x200);
    assert_eq!(MmioAccess::read32(&mapped, BAR1_BLOCK), binding.binding);
    assert_eq!(
        MmioAccess::read32(&mapped, nv_win_core::fifo::load::BAR1_USERD_BASE),
        binding.userd
    );

    // BAR1 page tables: root PDE3[0] -> PDE2[0] -> PDE1[0] -> PDE0[1].small -> PTE.
    assert_eq!(read_u64(&mapped, REGION), 0x0e00_0202);
    assert_eq!(read_u64(&mapped, REGION + 0x1000), 0x0e00_0302);
    assert_eq!(read_u64(&mapped, REGION + 0x2000), 0x0e00_0402);
    assert_eq!(read_u64(&mapped, REGION + 0x3018), 0x0e00_0502);
    assert_eq!(read_u64(&mapped, REGION + 0x4000), 0x0e00_0781);
    // Instance block: PDB at 0x200/0x204 (video, VER2, 64K) and 2 MiB VA limit.
    let at = |offset: u32| MmioAccess::read32(&mapped, pramin(INSTANCE) + offset);
    assert_eq!(at(0x200), (REGION as u32 & 0xffff_f000) | 0xc00);
    assert_eq!(at(0x204), 0);
    assert_eq!(at(0x208), 0x0020_0fff);
    assert_eq!(at(0x20c), 0);
    // BAR1 PDB invalidation: all-VA, sys_membar, ack=1, HUB_ONLY | TRIGGER.
    assert_eq!(
        MmioAccess::read32(&mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB),
        ((REGION >> 12) as u32) << 4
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
    unsafe { mapped.unmap() };
}

#[test]
fn bind_userd_bar1_refuses_bad_state_and_rolls_back() {
    let bar1_pa = 0x3000_0000;
    let bar1_size = 0x0100_0000;
    const REGION: u64 = 0xE000_1000;
    const POOL: u64 = 0xE000_7000;

    // Already enabled BAR1 block or USERD base is refused before writes.
    for (block, userd) in [(0x8000_0000u32, 0u32), (0, 0x1000_0000u32)] {
        let mut mapped =
            unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
        MmioAccess::write32(&mut mapped, BAR1_BLOCK, block);
        MmioAccess::write32(&mut mapped, nv_win_core::fifo::load::BAR1_USERD_BASE, userd);
        assert_eq!(
            crate::pascal_mmu::bind_userd_bar1(
                &mut mapped,
                bar1_pa,
                bar1_size,
                REGION,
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
        crate::pascal_mmu::bind_userd_bar1(&mut mapped, 0, bar1_size, REGION, POOL, 4096).err(),
        Some(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::bind_userd_bar1(
            &mut mapped,
            bar1_pa,
            Bar1VramSpan::VA + 4095,
            REGION,
            POOL,
            4096
        )
        .err(),
        Some(StageFError::Bar1(2))
    );
    assert_eq!(
        crate::pascal_mmu::bind_userd_bar1(&mut mapped, bar1_pa, bar1_size, REGION, REGION, 4096)
            .err(),
        Some(StageFError::Bar1(2))
    );
    // Busy BAR1 bind is refused before writes.
    MmioAccess::write32(&mut mapped, BIND_STATUS, 3);
    assert_eq!(
        crate::pascal_mmu::bind_userd_bar1(&mut mapped, bar1_pa, bar1_size, REGION, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(1))
    );
    MmioAccess::write32(&mut mapped, BIND_STATUS, 0);
    // No PRI FIFO space: invalidation fails and the BAR1 block rolls back.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0);
    assert_eq!(
        crate::pascal_mmu::bind_userd_bar1(&mut mapped, bar1_pa, bar1_size, REGION, POOL, 4096)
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
        crate::pascal_mmu::bind_userd_bar1(&mut mapped, bar1_pa, bar1_size, REGION, POOL, 4096)
            .err(),
        Some(StageFError::Bar1(1))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn enable_and_disable_channel_use_pascal_ccsr_status_sequence() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    let status_reg = 0x0080_0004 + 2 * 8;
    MmioAccess::write32(&mut mapped, status_reg, 0x1100_0001);
    crate::pascal_mmu::enable_channel(&mut mapped, 2).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, status_reg), 0x1100_0401);
    crate::pascal_mmu::disable_channel(&mut mapped, 2).unwrap();
    assert_eq!(MmioAccess::read32(&mapped, status_reg), 0x1100_0c01);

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
