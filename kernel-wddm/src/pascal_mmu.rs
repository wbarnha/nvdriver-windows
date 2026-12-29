//! Pascal GMMU v2 kernel helpers for the pre-GSP WDDM publication path:
//! PRAMIN upload of the PDE3 root shim and global TLB invalidation.
//!
//! Called only while `PreGspRuntime::published` is set by the explicit
//! `Trial\PreGspPublish` gate. Failures are reported to the caller; no helper
//! fabricates a successful hardware state.

use crate::pci::MappedBar0;
use crate::stage_f::StageFError;
use nv_win_abi::NvStatus;
use nv_win_core::fifo::pascal_channel::{self, Channel as PascalChannel};
use nv_win_core::gpu::legacy_hal::fifo;
use nv_win_core::gpu::legacy_hal::mmu_v2_pascal;
use nv_win_core::gpu::legacy_hal::MmioOp;
use nv_win_core::gpu::MmioAccess;
use nv_win_core::mmu::pascal_wddm;
use nv_win_core::mmu::pramin::{self, Window};

const SHIM_BYTES: usize = pascal_wddm::ROOT_SHIM_ENTRIES * 8;
const ZERO_CHUNK: usize = 128;
const TLB_POLL_LIMIT: u32 = 10_000;
const CCSR_ENABLED: u32 = 1;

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

/// All four 4 KiB-aligned Pascal channel pages in the driver VRAM window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChannelPages {
    pub shim_fb: u64,
    pub instance_fb: u64,
    pub gpfifo_fb: u64,
    pub userd_fb: u64,
    pub channel_id: u16,
    pub gpfifo_entries: u32,
    pub privileged: bool,
}

#[inline(never)]
fn zero_page(
    window: &mut Window,
    bus: &mut PraminBar<'_>,
    address: u64,
    bytes: u64,
) -> Result<(), StageFError> {
    let zero = [0u8; ZERO_CHUNK];
    let mut done = 0u64;
    while done < bytes {
        if window.write(bus, address + done, &zero).is_err() {
            let _ = window.recover(bus);
            return Err(StageFError::Root(4));
        }
        done += ZERO_CHUNK as u64;
    }
    Ok(())
}

fn write_pdb(
    window: &mut Window,
    bus: &mut PraminBar<'_>,
    instance_fb: u64,
    shim_fb: u64,
) -> Result<(), StageFError> {
    let pdb = pascal_wddm::channel_instance(shim_fb).map_err(|_| StageFError::Root(3))?;
    let mut words = [0u8; 16];
    words[0..4].copy_from_slice(&pdb.low.to_le_bytes());
    words[4..8].copy_from_slice(&pdb.high.to_le_bytes());
    words[8..16].copy_from_slice(&pdb.va_limit.to_le_bytes());
    if window.write(bus, instance_fb + 0x200, &words).is_err() {
        let _ = window.recover(bus);
        return Err(StageFError::Root(4));
    }
    Ok(())
}

/// Programs one Pascal channel's four VRAM pages: clears instance, GPFIFO and
/// USERD pages; writes the RAMFC words and Pascal PDB into the instance page.
#[inline(never)]
pub(crate) fn write_channel(
    bar0: &mut MappedBar0,
    pages: &ChannelPages,
) -> Result<(), StageFError> {
    if pages.shim_fb & 0xfff != 0
        || pages.instance_fb & 0xfff != 0
        || pages.gpfifo_fb & 0xfff != 0
        || pages.userd_fb & 0xfff != 0
    {
        return Err(StageFError::Root(1));
    }
    let channel = PascalChannel {
        id: pages.channel_id,
        gpfifo_base: pages.gpfifo_fb,
        gpfifo_entries: pages.gpfifo_entries,
        userd_phys: pages.userd_fb,
        privileged: pages.privileged,
    };
    let mut ramfc = [0u8; pascal_channel::RAMFC_BYTES as usize];
    pascal_channel::encode_ramfc(&mut ramfc, &channel).ok_or(StageFError::Root(3))?;
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    zero_page(
        &mut window,
        &mut bus,
        pages.instance_fb,
        pascal_wddm::INSTANCE_BYTES,
    )?;
    if window.write(&mut bus, pages.instance_fb, &ramfc).is_err() {
        let _ = window.recover(&mut bus);
        return Err(StageFError::Root(4));
    }
    write_pdb(&mut window, &mut bus, pages.instance_fb, pages.shim_fb)?;
    zero_page(
        &mut window,
        &mut bus,
        pages.gpfifo_fb,
        pascal_channel::GPFIFO_BYTES,
    )?;
    zero_page(
        &mut window,
        &mut bus,
        pages.userd_fb,
        pascal_channel::USERD_PAGE_BYTES,
    )?;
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

/// Enables a Pascal channel through CCSR (`_nv040207rm`): reads the status
/// word, writes `cur_status | ENABLE_SET`, then polls the enabled bit. An
/// unreadable status or bounded poll timeout is refused.
pub(crate) fn enable_channel(bar0: &mut impl MmioAccess, channel: u16) -> Result<(), StageFError> {
    if u32::from(channel) >= 0x1000 {
        return Err(StageFError::Root(1));
    }
    let status_reg = fifo::ccsr_status_reg(u32::from(channel));
    let status = bar0.read32(status_reg);
    if status == u32::MAX || status >> 20 == 0xbad {
        return Err(StageFError::Root(6));
    }
    if let MmioOp::Write32 { reg, val } = fifo::ccsr_enable_mmio(u32::from(channel), status) {
        bar0.write32(reg, val);
    }
    let mut polls = 0u32;
    while polls < TLB_POLL_LIMIT {
        if bar0.read32(status_reg) & CCSR_ENABLED != 0 {
            return Ok(());
        }
        polls = polls.wrapping_add(1);
        core::hint::spin_loop();
    }
    Err(StageFError::Root(6))
}

/// Disables a Pascal channel through CCSR (`_nv040204rm`) before unbinding.
pub(crate) fn disable_channel(bar0: &mut impl MmioAccess, channel: u16) -> Result<(), StageFError> {
    if u32::from(channel) >= 0x1000 {
        return Err(StageFError::Root(1));
    }
    let status = bar0.read32(fifo::ccsr_status_reg(u32::from(channel)));
    if status == u32::MAX || status >> 20 == 0xbad {
        return Err(StageFError::Root(6));
    }
    if let MmioOp::Write32 { reg, val } = fifo::ccsr_disable_mmio(u32::from(channel), status) {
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
