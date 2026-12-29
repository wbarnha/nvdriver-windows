//! Host-mock tests for the Pascal MMU helpers: PRAMIN root-shim upload and
//! global TLB invalidation register sequence.
use super::*;
use nv_win_abi::wddm::PciResourceBar;

fn test_bar() -> PciResourceBar {
    PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0100_0000,
    }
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

    // Space exists but PRI FIFO never reports empty: bounded poll times out.
    MmioAccess::write32(&mut mapped, mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL, 0x0001_0000);
    assert_eq!(
        crate::pascal_mmu::flush_all(&mut mapped),
        Err(NvStatus::TIMEOUT)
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
    // An unmapped BAR0 makes the window register read fail.
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::write_root_shim(&mut unmapped, 0xF000_0000, 0x1234_5000),
        Err(StageFError::Root(4))
    );
    unsafe { mapped.unmap() };
}

#[test]
fn write_channel_programs_ramfc_pdb_and_zeroes_gpfifo_and_userd() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    // Sentinel words in the GPFIFO and USERD pages must be cleared.
    MmioAccess::write32(&mut mapped, 0x0070_3000, 0xdead_beef);
    MmioAccess::write32(&mut mapped, 0x0070_4000, 0xfeed_face);
    let pages = crate::pascal_mmu::ChannelPages {
        shim_fb: 0xE000_1000,
        instance_fb: 0xE000_2000,
        gpfifo_fb: 0xE000_3000,
        userd_fb: 0xE000_4000,
        channel_id: 5,
        gpfifo_entries: 512,
        privileged: true,
    };
    crate::pascal_mmu::write_channel(&mut mapped, &pages).unwrap();
    let at = |offset: u32| MmioAccess::read32(&mapped, 0x0070_2000 + offset);
    assert_eq!(at(0x08), 0xE000_4000);
    assert_eq!(at(0x0c), 0);
    assert_eq!(at(0x10), 0xface);
    assert_eq!(at(0x30), 0x7fff_f902);
    assert_eq!(at(0x48), 0xE000_3000);
    assert_eq!(at(0x4c), 0x0009_0000);
    assert_eq!(at(0x84), 0x2040_0000);
    assert_eq!(at(0x94), 0x3000_0001);
    assert_eq!(at(0xe4), 0x20);
    assert_eq!(at(0xe8), 5);
    assert_eq!(at(0xf8), 0x1000_3080);
    assert_eq!(at(0x200), 0xE000_1C30);
    assert_eq!(at(0x204), 0);
    assert_eq!(at(0x208), 0xffff_ffff);
    assert_eq!(at(0x20c), 0x7fff);
    assert_eq!(MmioAccess::read32(&mapped, 0x0070_3000), 0);
    assert_eq!(MmioAccess::read32(&mapped, 0x0070_4000), 0);
    assert_eq!(MmioAccess::read32(&mapped, 0x0070_2ffc), 0);
    assert_eq!(MmioAccess::read32(&mapped, 0x0000_1700), 0);
    let bad = crate::pascal_mmu::ChannelPages {
        gpfifo_fb: 0xE000_3001,
        ..pages
    };
    assert_eq!(
        crate::pascal_mmu::write_channel(&mut mapped, &bad),
        Err(StageFError::Root(1))
    );
    let mut unmapped = MappedBar0::unmapped();
    assert_eq!(
        crate::pascal_mmu::write_channel(&mut unmapped, &pages),
        Err(StageFError::Root(4))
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
