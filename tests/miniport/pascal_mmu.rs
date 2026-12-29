//! Host-mock tests for the Pascal MMU helpers: PRAMIN root-shim upload and
//! global TLB invalidation register sequence.
use super::*;
use nv_win_abi::wddm::PciResourceBar;

fn test_bar() -> PciResourceBar {
    PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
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
