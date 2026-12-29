//! Pascal GMMU v2 kernel helpers for the pre-GSP WDDM publication path:
//! PRAMIN upload of the PDE3 root shim and global TLB invalidation.
//!
//! Called only while `PreGspRuntime::published` is set by the explicit
//! `Trial\PreGspPublish` gate. Failures are reported to the caller; no helper
//! fabricates a successful hardware state.

use crate::pci::MappedBar0;
use crate::stage_f::StageFError;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::legacy_hal::fifo;
use nv_win_core::gpu::legacy_hal::mmu_v2_pascal;
use nv_win_core::gpu::legacy_hal::MmioOp;
use nv_win_core::gpu::MmioAccess;
use nv_win_core::mmu::pascal_wddm;
use nv_win_core::mmu::pramin::{self, Window};

const SHIM_BYTES: usize = pascal_wddm::ROOT_SHIM_ENTRIES * 8;
const INSTANCE_ZERO_CHUNK: usize = 128;
const TLB_POLL_LIMIT: u32 = 10_000;

struct PraminBar<'a>(&'a mut MappedBar0);

impl pramin::Registers for PraminBar<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        nv_win_core::gpu::registers::RegisterIo::read32(self.0, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        nv_win_core::gpu::registers::RegisterIo::write32(self.0, offset, value)
    }
}

/// Writes the 4-entry Pascal PDE3 root shim for a 4 KiB-aligned WDDM root
/// table into a 4 KiB-aligned VRAM page through the PRAMIN window. The WDDM
/// root is in implicit system memory (coherent aperture).
#[inline(never)]
pub(crate) fn write_root_shim(
    bar0: &mut MappedBar0,
    shim_fb: u64,
    root_pa: u64,
) -> Result<(), StageFError> {
    if shim_fb & 0xfff != 0 || root_pa & 0xfff != 0 {
        return Err(StageFError::Root(1));
    }
    let words = pascal_wddm::root_shim(root_pa, false).map_err(|_| StageFError::Root(3))?;
    let mut bytes = [0u8; SHIM_BYTES];
    for (index, word) in words.iter().enumerate() {
        let offset = index * 8;
        bytes[offset..offset + 8].copy_from_slice(&word.to_le_bytes());
    }
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    if window.write(&mut bus, shim_fb, &bytes).is_err() {
        let _ = window.recover(&mut bus);
        return Err(StageFError::Root(4));
    }
    Ok(())
}

/// Zeroes a 4 KiB Pascal channel instance block through PRAMIN and writes the
/// RAMFC/instance PDB words at `0x200`/`0x204` and the 47-bit VA limit at
/// `0x208`. The PDB points at `shim_fb` in the VRAM aperture.
#[inline(never)]
pub(crate) fn write_instance_block(
    bar0: &mut MappedBar0,
    instance_fb: u64,
    shim_fb: u64,
) -> Result<(), StageFError> {
    if instance_fb & 0xfff != 0 || shim_fb & 0xfff != 0 {
        return Err(StageFError::Root(1));
    }
    let pdb = pascal_wddm::channel_instance(shim_fb).map_err(|_| StageFError::Root(3))?;
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let zero = [0u8; INSTANCE_ZERO_CHUNK];
    let mut done = 0u64;
    while done < pascal_wddm::INSTANCE_BYTES {
        if window.write(&mut bus, instance_fb + done, &zero).is_err() {
            let _ = window.recover(&mut bus);
            return Err(StageFError::Root(4));
        }
        done += INSTANCE_ZERO_CHUNK as u64;
    }
    let mut words = [0u8; 16];
    words[0..4].copy_from_slice(&pdb.low.to_le_bytes());
    words[4..8].copy_from_slice(&pdb.high.to_le_bytes());
    words[8..16].copy_from_slice(&pdb.va_limit.to_le_bytes());
    if window.write(&mut bus, instance_fb + 0x200, &words).is_err() {
        let _ = window.recover(&mut bus);
        return Err(StageFError::Root(4));
    }
    Ok(())
}

/// Binds a Pascal channel's instance block in CCSR (`_nv027684rm`,
/// `0x800000 + chid * 8`). The CCID/channel slot is the caller's Pascal root
/// slot index.
pub(crate) fn bind_channel(
    bar0: &mut impl MmioAccess,
    channel: u16,
    instance_fb: u64,
) -> Result<(), StageFError> {
    if u32::from(channel) >= 0x1000 || instance_fb & 0xfff != 0 {
        return Err(StageFError::Root(1));
    }
    if let MmioOp::Write32 { reg, val } = fifo::ccsr_bind_mmio(u32::from(channel), instance_fb, 0) {
        bar0.write32(reg, val);
    }
    Ok(())
}

/// Unbinds a Pascal channel in CCSR (`_nv027719rm`) before its instance/root
/// pages are returned to the persistent VRAM owner.
pub(crate) fn unbind_channel(bar0: &mut impl MmioAccess, channel: u16) -> Result<(), StageFError> {
    if u32::from(channel) >= 0x1000 {
        return Err(StageFError::Root(1));
    }
    if let MmioOp::Write32 { reg, val } = fifo::ccsr_unbind_mmio(u32::from(channel)) {
        bar0.write32(reg, val);
    }
    Ok(())
}

/// Global Pascal MMU TLB invalidation (`_nv040941rm` / `_nv040663rm`) for the
/// pre-GSP publication path: waits for PRI FIFO space, writes both PDB
/// registers, triggers all-PDB/all-VA invalidation, and polls FIFO empty.
/// Returns `NvStatus(0x40)` when the FIFO has no space and `TIMEOUT` when the
/// invalidate does not drain within the bounded poll.
#[inline(never)]
pub(crate) fn flush_all(bar0: &mut impl MmioAccess) -> Result<(), NvStatus> {
    let ctrl = bar0.read32(mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL);
    if !mmu_v2_pascal::invalidate_space(ctrl) {
        return Err(NvStatus(0x40));
    }
    let ops = mmu_v2_pascal::encode_tlb_invalidate_mmio(mmu_v2_pascal::TlbInvalidateParams {
        pdb_phys: 0,
        pdb_is_sysmem: false,
        all_va: true,
        all_pdb: true,
        replay_mode: 0,
        sys_membar: false,
        ack_type: 0,
        cache_level: 0,
    });
    for op in ops {
        match op {
            MmioOp::Write32 { reg, val } => bar0.write32(reg, val),
            MmioOp::Read32 { reg } => {
                let _ = bar0.read32(reg);
            }
            MmioOp::Poll32 { reg, mask, expect } => {
                let mut done = false;
                let mut polls = 0u32;
                while polls < TLB_POLL_LIMIT {
                    if bar0.read32(reg) & mask == expect {
                        done = true;
                        break;
                    }
                    polls = polls.wrapping_add(1);
                    core::hint::spin_loop();
                }
                if !done {
                    return Err(NvStatus::TIMEOUT);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/miniport/pascal_mmu.rs"]
mod tests;
