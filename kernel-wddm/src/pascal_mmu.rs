//! Pascal GMMU v2 kernel helpers for the pre-GSP WDDM publication path:
//! PRAMIN upload of the PDE3 root shim, per-root channel page tables, channel
//! instance/RAMFC/GPFIFO/USERD images, the BAR1 host-aperture/USERD table
//! owner, CCSR channel enable/disable and global TLB invalidation.
//!
//! Called only while `PreGspRuntime::published` is set by the explicit
//! `Trial\PreGspPublish` gate. Failures are reported to the caller; no helper
//! fabricates a successful hardware state.

use crate::pci::MappedBar0;
use crate::stage_f::StageFError;
use crate::sync::SpinLock;
use core::sync::atomic::{fence, Ordering};
use nv_win_abi::NvStatus;
use nv_win_core::fifo::load::BAR1_USERD_BASE;
use nv_win_core::fifo::pascal_channel::{self, Channel as PascalChannel};
use nv_win_core::gpu::legacy_hal::fifo;
use nv_win_core::gpu::legacy_hal::mmu_v2_pascal;
use nv_win_core::gpu::legacy_hal::MmioOp;
use nv_win_core::gpu::pre_gsp::gr_ctx;
use nv_win_core::gpu::MmioAccess;
use nv_win_core::mmu::bar1::{
    self as bar1_fmt, slot as bar1_slot, Tables as Bar1Tables, BIG_PAGE as BAR1_BIG_PAGE,
};
use nv_win_core::mmu::bar1_setup::{BAR1_BLOCK, BAR1_BLOCK_ENABLE, BIND_STATUS};
use nv_win_core::mmu::pascal_wddm::{self, Bar1Plan};
use nv_win_core::mmu::pramin::{self, Window};
use nv_win_core::mmu::ramin::{self, BaseFeatures, RootDescriptor, Target};

const SHIM_BYTES: usize = pascal_wddm::ROOT_SHIM_ENTRIES * 8;
const ZERO_CHUNK: usize = 128;
const TLB_POLL_LIMIT: u32 = 10_000;
const BIND_POLL_LIMIT: u32 = 1000;
const CCSR_ENABLED: u32 = 1;
const BUS_FLUSH: u32 = 0x0007_0000;
const BAR1_USERD_ENABLE: u32 = 1 << 28;
/// One contiguous 4 KiB USERD pool page (eight 512-byte channel slots).
pub(crate) const USERD_POOL_BYTES: u64 = pascal_channel::USERD_PAGE_BYTES;

/// Serializes the shared BAR0 PRAMIN window between PASSIVE-level channel
/// setup and DISPATCH-level submissions/completion polling.
static PRAMIN_LOCK: SpinLock = SpinLock::uninit();

/// Initializes the PRAMIN serialization lock once at driver load.
#[allow(dead_code)]
pub(crate) fn init_pramin_lock() {
    unsafe { PRAMIN_LOCK.init() };
}

struct PraminBar<'a>(&'a mut MappedBar0);

impl pramin::Registers for PraminBar<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        nv_win_core::gpu::registers::RegisterIo::read32(self.0, offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        nv_win_core::gpu::registers::RegisterIo::write32(self.0, offset, value)
    }
}

fn readable(word: u32) -> bool {
    word != u32::MAX && word >> 20 != 0xbad
}

#[inline(never)]
fn zero_page(bar0: &mut MappedBar0, address: u64, bytes: u64) -> Result<(), ()> {
    if bytes == 0 || bytes & 3 != 0 {
        return Err(());
    }
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let zero = [0u8; ZERO_CHUNK];
    let mut done = 0u64;
    while done < bytes {
        let count = core::cmp::min(ZERO_CHUNK as u64, bytes - done) as usize;
        if window
            .write(&mut bus, address + done, &zero[..count])
            .is_err()
        {
            let _ = window.recover(&mut bus);
            return Err(());
        }
        done += count as u64;
    }
    Ok(())
}

#[inline(never)]
fn write_bytes(bar0: &mut MappedBar0, address: u64, bytes: &[u8]) -> Result<(), ()> {
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    if window.write(&mut bus, address, bytes).is_err() {
        let _ = window.recover(&mut bus);
        return Err(());
    }
    Ok(())
}

pub(crate) fn write_u32(bar0: &mut MappedBar0, address: u64, value: u32) -> Result<(), ()> {
    write_bytes(bar0, address, &value.to_le_bytes())
}

fn write_u64(bar0: &mut MappedBar0, address: u64, value: u64) -> Result<(), ()> {
    write_bytes(bar0, address, &value.to_le_bytes())
}

/// Reads one aligned VRAM word through PRAMIN.
pub(crate) fn read_u32(bar0: &mut MappedBar0, address: u64) -> Result<u32, StageFError> {
    if address & 3 != 0 {
        return Err(StageFError::Root(1));
    }
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let mut bytes = [0u8; 4];
    if window.read(&mut bus, address, &mut bytes).is_err() {
        let _ = window.recover(&mut bus);
        return Err(StageFError::Root(4));
    }
    Ok(u32::from_le_bytes(bytes))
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
    write_bytes(bar0, shim_fb, &bytes).map_err(|_| StageFError::Root(4))
}

/// Temporary CPU mapping of one WDDM root page table page (`0x1000` bytes).
/// Mapping and unmapping happen at PASSIVE_LEVEL; only the volatile entry
/// write/readback runs while the pre-GSP spinlock is held.
pub(crate) struct RootPage {
    ptr: *mut u64,
}

impl RootPage {
    /// # Safety
    /// `root_pa` must be the physical address of a live 4 KiB WDDM root page
    /// that stays resident until [`Self::unmap`].
    pub(crate) unsafe fn map(root_pa: u64) -> Result<Self, StageFError> {
        if root_pa == 0 || root_pa & 0xfff != 0 {
            return Err(StageFError::Root(1));
        }
        if crate::stage_f::injected_failure(crate::stage_f::ROOT_FAIL_ROOT_MAP) {
            return Err(StageFError::Root(5));
        }
        let ptr = unsafe { crate::nt::MmMapIoSpaceEx(root_pa, 0x1000, crate::nt::PAGE_READWRITE) };
        if ptr.is_null() {
            return Err(StageFError::Root(5));
        }
        Ok(Self { ptr: ptr.cast() })
    }

    /// Writes the private Pascal PDE2 entry at
    /// [`pascal_wddm::CHANNEL_PD2_INDEX`] and reads it back (`pde == 0`
    /// clears the entry).
    pub(crate) fn write_channel_entry(&mut self, pde: u64) -> Result<(), StageFError> {
        if self.ptr.is_null() {
            return Err(StageFError::Root(5));
        }
        if crate::stage_f::injected_failure(crate::stage_f::ROOT_FAIL_PDE_WRITE) {
            return Err(StageFError::Root(5));
        }
        let index = pascal_wddm::CHANNEL_PD2_INDEX as usize;
        unsafe { core::ptr::write_volatile(self.ptr.add(index), pde) };
        fence(Ordering::SeqCst);
        let observed = unsafe { core::ptr::read_volatile(self.ptr.add(index)) };
        if observed != pde {
            return Err(StageFError::Root(5));
        }
        Ok(())
    }

    /// # Safety
    /// The mapping must come from [`Self::map`] and not be used afterwards.
    pub(crate) unsafe fn unmap(self) {
        if !self.ptr.is_null() {
            unsafe { crate::nt::MmUnmapIoSpace(self.ptr.cast(), 0x1000) };
        }
    }
}

/// Installs the driver PDE1 page `tables_fb` into the WDDM root `root_pa` at
/// [`pascal_wddm::CHANNEL_PD2_INDEX`].
#[allow(dead_code)]
pub(crate) fn install_channel_root(root_pa: u64, tables_fb: u64) -> Result<(), StageFError> {
    let pde = pascal_wddm::channel_root_entry(tables_fb).map_err(|_| StageFError::Root(3))?;
    let mut page = unsafe { RootPage::map(root_pa)? };
    let result = page.write_channel_entry(pde);
    unsafe { page.unmap() };
    result
}

/// Clears the private channel PDE2 entry from the WDDM root `root_pa`.
#[allow(dead_code)]
pub(crate) fn clear_channel_root(root_pa: u64) -> Result<(), StageFError> {
    let mut page = unsafe { RootPage::map(root_pa)? };
    let result = page.write_channel_entry(0);
    unsafe { page.unmap() };
    result
}

/// Zeroes one 12 KiB per-root channel table set and writes its fixed PDE words
/// (PDE1 index 511 -> PDE0 page, PDE0 index 0 small half -> PTE page).
#[inline(never)]
pub(crate) fn write_root_tables(bar0: &mut MappedBar0, tables_fb: u64) -> Result<(), StageFError> {
    if tables_fb == 0 || tables_fb & 0xfff != 0 {
        return Err(StageFError::Root(1));
    }
    let words = pascal_wddm::channel_root_tables(tables_fb).map_err(|_| StageFError::Root(3))?;
    zero_page(bar0, tables_fb, pascal_wddm::CHANNEL_TABLE_BYTES)
        .map_err(|_| StageFError::Root(4))?;
    write_u64(
        bar0,
        tables_fb + pascal_wddm::CHANNEL_PDE1_ENTRY_OFFSET,
        words.pde1_entry,
    )
    .map_err(|_| StageFError::Root(4))?;
    write_u64(
        bar0,
        tables_fb + pascal_wddm::CHANNEL_PDE0_SMALL_ENTRY_OFFSET,
        words.pde0_small,
    )
    .map_err(|_| StageFError::Root(4))
}

/// Writes one 8-byte Pascal GPFIFO entry at `gpfifo_fb + offset` through
/// PRAMIN. The caller flushes posted writes (`flush_posted_writes`) before
/// ringing the channel doorbell.
pub(crate) fn write_gpfifo_entry(
    bar0: &mut MappedBar0,
    gpfifo_fb: u64,
    offset: u32,
    entry: [u32; 2],
) -> Result<(), StageFError> {
    if gpfifo_fb & 0xfff != 0
        || offset & 7 != 0
        || u64::from(offset) + 8 > pascal_channel::GPFIFO_BYTES
    {
        return Err(StageFError::Root(1));
    }
    let address = gpfifo_fb
        .checked_add(u64::from(offset))
        .ok_or(StageFError::Root(1))?;
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&entry[0].to_le_bytes());
    bytes[4..].copy_from_slice(&entry[1].to_le_bytes());
    write_bytes(bar0, address, &bytes).map_err(|_| StageFError::Root(4))
}

/// Pascal runlist that pre-GSP WDDM channels join until engine discovery maps
/// nodes to runlists.
pub(crate) const RUNLIST_ID: u32 = 0;
const RUNLIST_POLL_LIMIT: u32 = 10_000;

/// Writes `words` (Pascal 8-byte runlist entries, two dwords per entry) into
/// the 4 KiB VRAM runlist page `runlist_fb` through PRAMIN, flushes posted
/// writes, publishes the buffer through `NV_PFIFO_RUNLIST_BASE` (`0x2270`) and
/// `NV_PFIFO_RUNLIST` (`0x2274` = runlist id and entry count), and polls the
/// engine runlist pending bit clear with a bounded loop.
#[inline(never)]
pub(crate) fn submit_runlist(
    bar0: &mut MappedBar0,
    runlist_fb: u64,
    words: &[u32],
) -> Result<(), StageFError> {
    if runlist_fb & 0xfff != 0
        || words.len() & 3 != 0
        || words.len() > 1024
        || runlist_fb >> 37 != 0
    {
        return Err(StageFError::Runlist(1));
    }
    if !words.is_empty() {
        for (index, &word) in words.iter().enumerate() {
            write_u32(bar0, runlist_fb + (index as u64) * 4, word)
                .map_err(|_| StageFError::Runlist(2))?;
        }
        if !flush_posted_writes(bar0) {
            return Err(StageFError::Runlist(2));
        }
    }
    let entries = (words.len() / 2) as u32;
    bar0.write32(
        fifo::NV_PFIFO_RUNLIST_BASE,
        ((runlist_fb >> 12) as u32) & 0x0fff_ffff,
    );
    bar0.write32(
        fifo::NV_PFIFO_RUNLIST,
        (RUNLIST_ID << 20) | (entries & 0xfffff),
    );
    let pending_reg = fifo::NV_PFIFO_ENG_RUNLIST_STATUS_BASE + RUNLIST_ID * 8;
    for _ in 0..RUNLIST_POLL_LIMIT {
        let status = bar0.read32(pending_reg);
        if !readable(status) {
            return Err(StageFError::Runlist(3));
        }
        if status & fifo::NV_PFIFO_ENG_RUNLIST_PENDING_BIT == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(StageFError::Runlist(3))
}

/// Zeroes channel `channel`'s three PTEs in the per-root PTE page before the
/// slot is detached from a shared root.
pub(crate) fn clear_slot_mappings(
    bar0: &mut MappedBar0,
    tables_fb: u64,
    channel: u16,
) -> Result<(), StageFError> {
    let offset = pascal_wddm::channel_pte_offset(channel).ok_or(StageFError::Root(1))?;
    if tables_fb & 0xfff != 0 {
        return Err(StageFError::Root(1));
    }
    let completion =
        pascal_wddm::channel_completion_pte_offset(channel).ok_or(StageFError::Root(1))?;
    let pte_page = tables_fb + pascal_wddm::CHANNEL_PTE_PAGE_OFFSET;
    zero_page(bar0, pte_page + offset, 16).map_err(|_| StageFError::Root(4))?;
    zero_page(bar0, pte_page + completion, 8).map_err(|_| StageFError::Root(4))
}

/// Writes the release segment of `payload` into its slot of the completion
/// page at `completion_fb` and returns the segment's GPU VA for channel
/// `channel`. The caller has checked that the slot is free.
pub(crate) fn write_release_segment(
    bar0: &mut MappedBar0,
    completion_fb: u64,
    channel: u16,
    payload: u32,
) -> Result<u64, StageFError> {
    let va = pascal_wddm::channel_completion_va(channel).ok_or(StageFError::Submit(1))?;
    let offset = u64::from(payload % pascal_channel::RELEASE_SLOTS)
        * u64::from(pascal_channel::RELEASE_BYTES);
    let words =
        pascal_channel::release_segment(va + pascal_channel::COMPLETION_SEMAPHORE_OFFSET, payload)
            .ok_or(StageFError::Submit(3))?;
    let mut bytes = [0u8; pascal_channel::RELEASE_BYTES as usize];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
    write_bytes(bar0, completion_fb + offset, &bytes).map_err(|_| StageFError::Submit(4))?;
    Ok(va + offset)
}

fn valid_fb_span(address: u64, bytes: u64) -> bool {
    address != 0
        && address & 0xfff == 0
        && bytes != 0
        && address
            .checked_add(bytes)
            .is_some_and(|end| end <= 1u64 << 37)
}

fn valid_gr_root(tables_fb: u64, gr_tables_fb: u64) -> bool {
    valid_fb_span(tables_fb, pascal_wddm::CHANNEL_TABLE_BYTES)
        && valid_fb_span(gr_tables_fb, pascal_wddm::GR_ROOT_TABLE_BYTES)
}

/// Zeroes `bytes` through an already-selected PRAMIN window. `address` and
/// `bytes` must be 4-byte aligned.
fn zero_locked<R: pramin::Registers>(
    window: &mut Window,
    bus: &mut R,
    address: u64,
    bytes: u64,
) -> Result<(), ()> {
    let zero = [0u8; ZERO_CHUNK];
    let mut done = 0u64;
    while done < bytes {
        let count = core::cmp::min(ZERO_CHUNK as u64, bytes - done) as usize;
        window
            .write(bus, address + done, &zero[..count])
            .map_err(|_| ())?;
        done += count as u64;
    }
    Ok(())
}

/// Initializes a per-root auxiliary GR table block at `gr_tables_fb`: zeroes
/// all `GR_ROOT_TABLE_PAGES` leaf pages, maps the shared global staging range
/// at `GR_GLOBAL_VA_BASE` from `staging_fb`, and installs the global PDE0
/// small-table entries in the root's PDE0 page at `tables_fb + 0x1000`.
/// Per-channel context entries are installed later by [`map_gr_context`].
#[inline(never)]
pub(crate) fn write_gr_root_tables(
    bar0: &mut MappedBar0,
    tables_fb: u64,
    gr_tables_fb: u64,
    staging_fb: u64,
    staging_bytes: u64,
) -> Result<(), StageFError> {
    if !valid_gr_root(tables_fb, gr_tables_fb)
        || staging_fb == 0
        || staging_fb & 0xfff != 0
        || staging_bytes == 0
        || staging_bytes & 0xfff != 0
        || staging_bytes > pascal_wddm::GR_GLOBAL_BYTES
        || !valid_fb_span(staging_fb, staging_bytes)
    {
        return Err(StageFError::Root(7));
    }
    let pd0_page = tables_fb + pascal_wddm::CHANNEL_PDE0_PAGE_OFFSET;
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = (|| -> Result<(), StageFError> {
        zero_locked(
            &mut window,
            &mut bus,
            gr_tables_fb,
            pascal_wddm::GR_ROOT_TABLE_BYTES,
        )
        .map_err(|_| StageFError::Root(8))?;
        let pages = staging_bytes.div_ceil(0x1000);
        for index in 0..pascal_wddm::GR_GLOBAL_PTE_PAGES {
            let base_page = index * 512;
            if base_page >= pages {
                break;
            }
            let pte_page =
                pascal_wddm::gr_global_pte_page(gr_tables_fb, index).ok_or(StageFError::Root(7))?;
            let slot = pascal_wddm::gr_global_pde0_slot(index).ok_or(StageFError::Root(7))?;
            let small =
                pascal_wddm::gr_pde0_small_entry(pte_page).map_err(|_| StageFError::Root(7))?;
            let entry = pd0_page + u64::from(slot) * 16;
            write_u64_locked(&mut window, &mut bus, entry, 0).map_err(|_| StageFError::Root(8))?;
            write_u64_locked(&mut window, &mut bus, entry + 8, small)
                .map_err(|_| StageFError::Root(8))?;
            let count = (pages - base_page).min(512);
            for page in 0..count {
                let phys = staging_fb
                    .checked_add((base_page + page) * 0x1000)
                    .ok_or(StageFError::Root(7))?;
                let pte = pascal_wddm::gr_leaf_pte(phys).map_err(|_| StageFError::Root(7))?;
                write_u64_locked(&mut window, &mut bus, pte_page + page * 8, pte)
                    .map_err(|_| StageFError::Root(8))?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Maps channel `channel`'s MAIN context buffer `ctx_fb..ctx_fb+ctx_bytes` at
/// `GR_CTX_VA_BASE + channel * GR_CTX_STRIDE` by filling its leaf table in the
/// root's auxiliary GR block and installing the PDE0 small-table entry in the
/// root's PDE0 page. All bounds are checked before the first write.
#[inline(never)]
pub(crate) fn map_gr_context(
    bar0: &mut MappedBar0,
    tables_fb: u64,
    gr_tables_fb: u64,
    channel: u16,
    ctx_fb: u64,
    ctx_bytes: u64,
) -> Result<(), StageFError> {
    if !valid_gr_root(tables_fb, gr_tables_fb)
        || ctx_bytes == 0
        || ctx_bytes & 0xfff != 0
        || ctx_bytes > pascal_wddm::GR_CTX_STRIDE
        || !valid_fb_span(ctx_fb, ctx_bytes)
    {
        return Err(StageFError::Root(7));
    }
    let pte_page =
        pascal_wddm::gr_context_pte_page(gr_tables_fb, channel).ok_or(StageFError::Root(7))?;
    let slot = pascal_wddm::gr_context_pde0_slot(channel).ok_or(StageFError::Root(7))?;
    let small = pascal_wddm::gr_pde0_small_entry(pte_page).map_err(|_| StageFError::Root(7))?;
    let pd0_page = tables_fb + pascal_wddm::CHANNEL_PDE0_PAGE_OFFSET;
    let entry = pd0_page + u64::from(slot) * 16;
    let pages = ctx_bytes.div_ceil(0x1000);
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = (|| -> Result<(), StageFError> {
        zero_locked(&mut window, &mut bus, pte_page, 0x1000).map_err(|_| StageFError::Root(8))?;
        for page in 0..pages {
            let phys = ctx_fb
                .checked_add(page * 0x1000)
                .ok_or(StageFError::Root(7))?;
            let pte = pascal_wddm::gr_leaf_pte(phys).map_err(|_| StageFError::Root(7))?;
            write_u64_locked(&mut window, &mut bus, pte_page + page * 8, pte)
                .map_err(|_| StageFError::Root(8))?;
        }
        write_u64_locked(&mut window, &mut bus, entry, 0).map_err(|_| StageFError::Root(8))?;
        write_u64_locked(&mut window, &mut bus, entry + 8, small)
            .map_err(|_| StageFError::Root(8))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Removes channel `channel`'s GR MAIN context mapping: zeroes its leaf table
/// and its PDE0 dual entry in the root's auxiliary GR block.
#[inline(never)]
pub(crate) fn clear_gr_context(
    bar0: &mut MappedBar0,
    tables_fb: u64,
    gr_tables_fb: u64,
    channel: u16,
) -> Result<(), StageFError> {
    if !valid_gr_root(tables_fb, gr_tables_fb) {
        return Err(StageFError::Root(7));
    }
    let pte_page =
        pascal_wddm::gr_context_pte_page(gr_tables_fb, channel).ok_or(StageFError::Root(7))?;
    let slot = pascal_wddm::gr_context_pde0_slot(channel).ok_or(StageFError::Root(7))?;
    let pd0_page = tables_fb + pascal_wddm::CHANNEL_PDE0_PAGE_OFFSET;
    let entry = pd0_page + u64::from(slot) * 16;
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = (|| -> Result<(), StageFError> {
        zero_locked(&mut window, &mut bus, pte_page, 0x1000).map_err(|_| StageFError::Root(8))?;
        write_u64_locked(&mut window, &mut bus, entry, 0).map_err(|_| StageFError::Root(8))?;
        write_u64_locked(&mut window, &mut bus, entry + 8, 0).map_err(|_| StageFError::Root(8))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Copies `bytes` (a 4-byte multiple) from VRAM `src` to `dst` through the
/// PRAMIN window without touching the kernel stack beyond one small chunk.
/// Used to clone the FECS-saved golden MAIN image into a per-channel context.
#[inline(never)]
pub(crate) fn copy_fb_bytes(
    bar0: &mut MappedBar0,
    dst: u64,
    src: u64,
    bytes: u64,
) -> Result<(), StageFError> {
    if bytes == 0
        || bytes & 3 != 0
        || dst & 3 != 0
        || src & 3 != 0
        || dst.checked_add(bytes).is_none_or(|end| end > 1u64 << 40)
        || src.checked_add(bytes).is_none_or(|end| end > 1u64 << 40)
    {
        return Err(StageFError::Root(7));
    }
    const CHUNK: usize = 256;
    let mut buffer = [0u8; CHUNK];
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = (|| -> Result<(), StageFError> {
        let mut done = 0u64;
        while done < bytes {
            let count = core::cmp::min(CHUNK as u64, bytes - done) as usize;
            window
                .read(&mut bus, src + done, &mut buffer[..count])
                .map_err(|_| StageFError::Root(8))?;
            window
                .write(&mut bus, dst + done, &buffer[..count])
                .map_err(|_| StageFError::Root(8))?;
            done += count as u64;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Writes the cloned per-channel GP107 MAIN context header words from
/// [`gr_ctx::CLONED_HEADER_WORDS`] at `ctx_fb`.
#[inline(never)]
pub(crate) fn write_gr_context_header(
    bar0: &mut MappedBar0,
    ctx_fb: u64,
) -> Result<(), StageFError> {
    if ctx_fb == 0 || ctx_fb & 3 != 0 || ctx_fb.checked_add(0x1000).is_none() {
        return Err(StageFError::Root(7));
    }
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = (|| -> Result<(), StageFError> {
        for &(offset, value) in &gr_ctx::CLONED_HEADER_WORDS {
            write_u32_locked(&mut window, &mut bus, ctx_fb + u64::from(offset), value)
                .map_err(|_| StageFError::Root(8))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Commits the GR engine-context binding words into a channel instance page:
/// `NV_RAMIN_ENGINE_WFI_PTR_LO/HI` (`0x210`/`0x214`) to
/// `(va & !0xfff) | MODE_VIRTUAL`, and `RAMFC + 0xac |= 0x1_0000`.
#[inline(never)]
pub(crate) fn write_gr_channel_binding(
    bar0: &mut MappedBar0,
    instance_fb: u64,
    ctx_va: u64,
) -> Result<(), StageFError> {
    let (lo, hi) = gr_ctx::wfi_ptr(ctx_va).ok_or(StageFError::Root(7))?;
    if instance_fb & 0xfff != 0 || instance_fb >> 37 != 0 {
        return Err(StageFError::Root(7));
    }
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = (|| -> Result<(), StageFError> {
        write_u32_locked(
            &mut window,
            &mut bus,
            instance_fb + u64::from(gr_ctx::WFI_PTR_LO),
            lo,
        )
        .map_err(|_| StageFError::Root(8))?;
        write_u32_locked(
            &mut window,
            &mut bus,
            instance_fb + u64::from(gr_ctx::WFI_PTR_HI),
            hi,
        )
        .map_err(|_| StageFError::Root(8))?;
        let target = instance_fb + u64::from(gr_ctx::RAMFC_TARGET);
        let current =
            read_u32_locked(&mut window, &mut bus, target).map_err(|_| StageFError::Root(8))?;
        write_u32_locked(
            &mut window,
            &mut bus,
            target,
            current | gr_ctx::RAMFC_GR_VALID,
        )
        .map_err(|_| StageFError::Root(8))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// All 4 KiB-aligned Pascal channel pages in the driver VRAM window. The USERD
/// slot is a 512-byte slice of the shared 4 KiB BAR1 USERD pool page; the
/// `tables_fb` pages are the shared per-root PDE1/PDE0/PTE set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChannelPages {
    pub shim_fb: u64,
    pub instance_fb: u64,
    pub gpfifo_fb: u64,
    pub userd_fb: u64,
    /// The channel's release segments and completion semaphore.
    pub completion_fb: u64,
    pub tables_fb: u64,
    pub channel_id: u16,
    pub gpfifo_entries: u32,
    pub privileged: bool,
}

fn write_pdb(bar0: &mut MappedBar0, instance_fb: u64, shim_fb: u64) -> Result<(), StageFError> {
    let pdb = pascal_wddm::channel_instance(shim_fb).map_err(|_| StageFError::Root(3))?;
    let mut words = [0u8; 16];
    words[0..4].copy_from_slice(&pdb.low.to_le_bytes());
    words[4..8].copy_from_slice(&pdb.high.to_le_bytes());
    words[8..16].copy_from_slice(&pdb.va_limit.to_le_bytes());
    write_bytes(bar0, instance_fb + 0x200, &words).map_err(|_| StageFError::Root(4))
}

/// Programs one Pascal channel's VRAM state: clears the instance, GPFIFO and
/// USERD slot pages and the completion semaphore; writes the RAMFC words and
/// Pascal PDB into the instance page; writes the channel's three PTEs (GPFIFO,
/// USERD and completion pages) into the per-root PTE page. The RAMFC GPFIFO
/// base is the channel's 40-bit GPU VA in the private KMD window, and the
/// USERD pointer is the VRAM slot address.
#[inline(never)]
pub(crate) fn write_channel(
    bar0: &mut MappedBar0,
    pages: &ChannelPages,
) -> Result<(), StageFError> {
    if pages.shim_fb & 0xfff != 0
        || pages.instance_fb & 0xfff != 0
        || pages.gpfifo_fb & 0xfff != 0
        || pages.userd_fb & (pascal_channel::USERD_BYTES - 1) != 0
        || pages.completion_fb & 0xfff != 0
        || pages.tables_fb & 0xfff != 0
    {
        return Err(StageFError::Root(1));
    }
    let gpfifo_va = pascal_wddm::channel_gpfifo_va(pages.channel_id).ok_or(StageFError::Root(1))?;
    let channel = PascalChannel {
        id: pages.channel_id,
        gpfifo_base: gpfifo_va,
        gpfifo_entries: pages.gpfifo_entries,
        userd_phys: pages.userd_fb,
        privileged: pages.privileged,
    };
    let mut ramfc = [0u8; pascal_channel::RAMFC_BYTES as usize];
    pascal_channel::encode_ramfc(&mut ramfc, &channel).ok_or(StageFError::Root(3))?;
    zero_page(bar0, pages.instance_fb, pascal_wddm::INSTANCE_BYTES)
        .map_err(|_| StageFError::Root(4))?;
    write_bytes(bar0, pages.instance_fb, &ramfc).map_err(|_| StageFError::Root(4))?;
    write_pdb(bar0, pages.instance_fb, pages.shim_fb)?;
    zero_page(bar0, pages.gpfifo_fb, pascal_channel::GPFIFO_BYTES)
        .map_err(|_| StageFError::Root(4))?;
    zero_page(bar0, pages.userd_fb, pascal_channel::USERD_BYTES)
        .map_err(|_| StageFError::Root(4))?;
    // A release segment is written before the GP entry that points at it, so
    // only the semaphore needs a starting value.
    write_u32(
        bar0,
        pages.completion_fb + pascal_channel::COMPLETION_SEMAPHORE_OFFSET,
        0,
    )
    .map_err(|_| StageFError::Root(4))?;
    write_slot_mappings(bar0, pages)
}

/// Writes the channel's three PTEs (GPFIFO, USERD and completion pages) into
/// the per-root PTE page. The ring, USERD, completion and RAMFC contents are
/// not touched, so a channel that moves to another root keeps its
/// GP_GET/GP_PUT position and its release sequence.
pub(crate) fn write_slot_mappings(
    bar0: &mut MappedBar0,
    pages: &ChannelPages,
) -> Result<(), StageFError> {
    let ptes = pascal_wddm::channel_slot_ptes(
        pages.tables_fb,
        pages.channel_id,
        pages.gpfifo_fb,
        pages.userd_fb & !0xfff,
        pages.completion_fb,
    )
    .map_err(|_| StageFError::Root(3))?;
    write_u64(bar0, ptes.gpfifo_address, ptes.gpfifo_word).map_err(|_| StageFError::Root(4))?;
    write_u64(bar0, ptes.userd_address, ptes.userd_word).map_err(|_| StageFError::Root(4))?;
    write_u64(bar0, ptes.completion_address, ptes.completion_word).map_err(|_| StageFError::Root(4))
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
/// pages are returned to the persistent VRAM owner. The unbind is read back:
/// a write that did not clear the instance pointer leaves the channel bound
/// to memory the caller must retain.
pub(crate) fn unbind_channel(bar0: &mut impl MmioAccess, channel: u16) -> Result<(), StageFError> {
    if u32::from(channel) >= 0x1000 {
        return Err(StageFError::Root(1));
    }
    if let MmioOp::Write32 { reg, val } = fifo::ccsr_unbind_mmio(u32::from(channel)) {
        bar0.write32(reg, val);
        let readback = bar0.read32(reg);
        if readback != 0 {
            return Err(StageFError::Root(6));
        }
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
    if !readable(status) {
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

/// True when a Pascal CCSR channel status word proves the channel is neither
/// loaded on a PBDMA nor running on an engine. The busy bit is raw bit 28
/// (`NV_PCCSR_CHANNEL_BUSY` on GP10x); state 0 is idle, states 5..=7 name a
/// channel on the PBDMA and/or an engine. The enable bit is deliberately not
/// part of this predicate: the clear request is asynchronous and the state
/// word is the hardware's evidence that the channel actually stopped.
pub(crate) fn channel_status_idle(status: u32) -> bool {
    if !readable(status) {
        return false;
    }
    let state = (status >> 24) & 0xf;
    ((status >> 28) & 1) == 0 && state == 0
}

/// Reads a Pascal channel's CCSR status word.
pub(crate) fn read_channel_status(
    bar0: &mut impl MmioAccess,
    channel: u16,
) -> Result<u32, StageFError> {
    if u32::from(channel) >= 0x1000 {
        return Err(StageFError::Root(1));
    }
    let status = bar0.read32(fifo::ccsr_status_reg(u32::from(channel)));
    if !readable(status) {
        return Err(StageFError::Root(6));
    }
    Ok(status)
}

/// Disables a Pascal channel through CCSR (`_nv040204rm`) before unbinding and
/// verifies with a bounded poll that the channel has actually left the PBDMA
/// and every engine. A successful runlist update alone does not prove that an
/// executing channel stopped, so a busy or unreadable status is refused and
/// the caller keeps the channel memory.
pub(crate) fn disable_channel(bar0: &mut impl MmioAccess, channel: u16) -> Result<(), StageFError> {
    if u32::from(channel) >= 0x1000 {
        return Err(StageFError::Root(1));
    }
    let status = read_channel_status(bar0, channel)?;
    if let MmioOp::Write32 { reg, val } = fifo::ccsr_disable_mmio(u32::from(channel), status) {
        bar0.write32(reg, val);
    }
    let mut polls = 0u32;
    while polls < TLB_POLL_LIMIT {
        let observed = read_channel_status(bar0, channel)?;
        if channel_status_idle(observed) {
            return Ok(());
        }
        polls = polls.wrapping_add(1);
        core::hint::spin_loop();
    }
    Err(StageFError::Root(6))
}

fn valid_vram_pdb(address: u64) -> bool {
    address != 0 && address & 0xfff == 0 && address >> 37 == 0
}

/// Waits for PRI FIFO space, programs one VRAM PDB, triggers an all-VA
/// per-PDB invalidate (`SYS_MEMBAR`, `ACK_GLOBALLY`, `ALL_PDB` clear), and
/// polls the FIFO empty bit. `hub_only` sets the HUB_ONLY trigger bit used by
/// the BAR1 address space; WDDM channel invalidates leave it clear.
fn invalidate_pdb_registers(
    bar0: &mut impl MmioAccess,
    pdb_phys: u64,
    hub_only: bool,
) -> Result<(), NvStatus> {
    let mut space = false;
    for _ in 0..TLB_POLL_LIMIT {
        let ctrl = bar0.read32(mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL);
        if mmu_v2_pascal::invalidate_space(ctrl) {
            space = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !space {
        return Err(NvStatus(0x40));
    }
    let ops = mmu_v2_pascal::encode_tlb_invalidate_mmio(mmu_v2_pascal::TlbInvalidateParams {
        pdb_phys,
        pdb_is_sysmem: false,
        all_va: true,
        all_pdb: false,
        replay_mode: 0,
        sys_membar: true,
        ack_type: 1,
        cache_level: 0,
    });
    for op in &ops[..3] {
        let MmioOp::Write32 { reg, mut val } = *op else {
            return Err(NvStatus::INVALID_ARGUMENT);
        };
        if hub_only && reg == mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE {
            val |= 1 << 2;
        }
        bar0.write32(reg, val);
    }
    let mut empty = false;
    for _ in 0..TLB_POLL_LIMIT {
        let ctrl = bar0.read32(mmu_v2_pascal::NV_PFB_PRI_MMU_CTRL);
        if mmu_v2_pascal::invalidate_done(ctrl) {
            empty = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !empty {
        return Err(NvStatus::TIMEOUT);
    }
    Ok(())
}

/// Per-PDB all-VA Pascal TLB invalidate for one WDDM channel's VRAM root shim
/// (`_nv040941rm` / `_nv040663rm`): programs `0x100cb8`/`0x100cec` with the
/// shim physical address, triggers `0x8000_00c1` (TRIGGER | ALL_VA |
/// SYS_MEMBAR | ACK_GLOBALLY, ALL_PDB clear, no HUB_ONLY), polls FIFO empty,
/// and drains posted writes. Invalid addresses fail before any register write.
#[inline(never)]
pub(crate) fn invalidate_channel_pdb(
    bar0: &mut impl MmioAccess,
    shim_fb: u64,
) -> Result<(), NvStatus> {
    if !valid_vram_pdb(shim_fb) {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    invalidate_pdb_registers(bar0, shim_fb, false)?;
    if !flush_posted_writes(bar0) {
        return Err(NvStatus::TIMEOUT);
    }
    Ok(())
}

/// Per-PDB Pascal TLB invalidate serving a WDDM `FlushTlb` VA range.
/// Pascal GMMU v2 has no per-VA range trigger (`mmu_v2_pascal::
/// supports_va_range_invalidate()` is false: `0x100cbc` has no VA base/size
/// field and only the `0x100cb8`/`0x100cec` PDB registers exist), so the
/// requested `[start_va, end_va]` range is deliberately served by the per-PDB
/// all-VA invalidate, a safe superset of the requested range.
#[inline(never)]
pub(crate) fn invalidate_channel_range(
    bar0: &mut impl MmioAccess,
    shim_fb: u64,
    _start_va: u64,
    _end_va: u64,
) -> Result<(), NvStatus> {
    invalidate_channel_pdb(bar0, shim_fb)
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

/// Host-CPU mapping of the BAR1 USERD window (`[plan.userd_va, +pool_bytes)`).
/// The WDDM `MmMapIoSpace` mapping is owned by `PreGspRuntime` and released on
/// unpublish.
pub(crate) struct Bar1Window {
    base: *mut u8,
    size: usize,
    presence: crate::pci::Presence,
}

impl Bar1Window {
    pub(crate) const EMPTY: Self = Self {
        base: core::ptr::null_mut(),
        size: 0,
        presence: crate::pci::Presence::UNBOUND,
    };

    /// Maps the BAR1 physical window `bar1_pa + offset` for `bytes` bytes.
    ///
    /// # Safety
    /// The caller owns the PCI BAR1 resource range and unmaps the returned
    /// window before the device resources are released.
    pub(crate) unsafe fn map(
        bar1_pa: u64,
        offset: u64,
        bytes: u64,
        presence: crate::pci::Presence,
    ) -> Option<Self> {
        let size = usize::try_from(bytes).ok()?;
        if bar1_pa == 0 || size == 0 {
            return None;
        }
        let physical = bar1_pa.checked_add(offset)?;
        physical.checked_add(bytes)?;
        let base = unsafe { crate::nt::MmMapIoSpace(physical, size, 0) };
        if base.is_null() {
            return None;
        }
        Some(Self {
            base: base.cast(),
            size,
            presence,
        })
    }

    pub(crate) fn is_mapped(&self) -> bool {
        !self.base.is_null() && self.size != 0
    }

    /// One posted 32-bit USERD write inside the mapped window of a device
    /// that is present.
    pub(crate) fn write32(&mut self, offset: u32, value: u32) -> bool {
        let off = offset as usize;
        if self.base.is_null()
            || self.presence.gone()
            || off.checked_add(4).is_none_or(|end| end > self.size)
        {
            return false;
        }
        #[cfg(test)]
        crate::host::device_access();
        unsafe { self.base.add(off).cast::<u32>().write_volatile(value) };
        true
    }

    /// Reads back one USERD word from the mapped BAR1 window of a device that
    /// is present (diagnostics/tests).
    #[allow(dead_code)]
    pub(crate) fn read32(&self, offset: u32) -> Option<u32> {
        let off = offset as usize;
        if self.base.is_null()
            || self.presence.gone()
            || off.checked_add(4).is_none_or(|end| end > self.size)
        {
            return None;
        }
        #[cfg(test)]
        crate::host::device_access();
        Some(unsafe { self.base.add(off).cast::<u32>().read_volatile() })
    }

    /// # Safety
    /// The window must not be used after this call; it must have been mapped
    /// by [`Self::map`].
    pub(crate) unsafe fn unmap(&mut self) {
        if !self.base.is_null() && self.size != 0 {
            unsafe { crate::nt::MmUnmapIoSpace(self.base.cast(), self.size) };
            self.base = core::ptr::null_mut();
            self.size = 0;
        }
    }
}

/// Result of binding the Pascal BAR1 USERD region; the saved register values
/// restore the previous state on stop or rollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bar1UserdBinding {
    pub previous_block: u32,
    pub previous_userd: u32,
    /// Programmed `NV_PBUS_BAR1_BLOCK` (`0x1704`) value.
    pub binding: u32,
    /// Programmed `NV_PFIFO_BAR1_USERD_BASE` (`0x2254`) value.
    pub userd: u32,
}

fn wait_bar1_idle(bar0: &mut impl MmioAccess) -> bool {
    for _ in 0..BIND_POLL_LIMIT {
        let word = bar0.read32(BIND_STATUS);
        if !readable(word) {
            return false;
        }
        if word & 3 == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// Drains posted writes through the GPU bus flush register (`0x70000`): writes
/// 1 and polls bits 1:0 clear with a bounded loop. Returns `false` on an
/// unreadable register or timeout.
pub(crate) fn flush_posted_writes(bar0: &mut impl MmioAccess) -> bool {
    bar0.write32(BUS_FLUSH, 1);
    for _ in 0..TLB_POLL_LIMIT {
        let word = bar0.read32(BUS_FLUSH);
        if !readable(word) {
            return false;
        }
        if word & 3 == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn flush_bus(bar0: &mut impl MmioAccess) -> Result<(), ()> {
    if flush_posted_writes(bar0) {
        Ok(())
    } else {
        Err(())
    }
}

fn write_bar1_registers(
    bar0: &mut impl MmioAccess,
    block: u32,
    userd: u32,
) -> Result<(), StageFError> {
    bar0.write32(BAR1_USERD_BASE, userd);
    bar0.write32(BAR1_BLOCK, block);
    if !wait_bar1_idle(bar0)
        || bar0.read32(BAR1_BLOCK) != block
        || bar0.read32(BAR1_USERD_BASE) != userd
    {
        return Err(StageFError::Bar1(4));
    }
    flush_bus(bar0).map_err(|_| StageFError::Bar1(5))
}

/// Restores the BAR1 block and USERD base registers saved by [`bind_bar1`]
/// and waits for the BAR1 bind to drain.
pub(crate) fn restore_userd_bar1(
    bar0: &mut impl MmioAccess,
    previous_block: u32,
    previous_userd: u32,
) -> Result<(), StageFError> {
    if !readable(previous_block) || !readable(previous_userd) {
        return Err(StageFError::Bar1(1));
    }
    write_bar1_registers(bar0, previous_block, previous_userd)
}

/// Invalidates the Pascal BAR1 PDB rooted at `table_fb` after a table or
/// instance update: waits for PRI FIFO space, writes the PDB address and
/// trigger with HUB_ONLY, polls the FIFO empty bit, and drains posted writes.
#[inline(never)]
pub(crate) fn invalidate_bar1_pdb(bar0: &mut MappedBar0, table_fb: u64) -> Result<(), StageFError> {
    if !valid_vram_pdb(table_fb) {
        return Err(StageFError::Bar1(2));
    }
    invalidate_pdb_registers(bar0, table_fb, true).map_err(|_| StageFError::Bar1(5))?;
    flush_bus(bar0).map_err(|_| StageFError::Bar1(5))
}

fn write_u64_locked<R: pramin::Registers>(
    window: &mut Window,
    bus: &mut R,
    address: u64,
    value: u64,
) -> Result<(), ()> {
    window
        .write(bus, address, &value.to_le_bytes())
        .map_err(|_| ())
}

fn write_u32_locked<R: pramin::Registers>(
    window: &mut Window,
    bus: &mut R,
    address: u64,
    value: u32,
) -> Result<(), ()> {
    window
        .write(bus, address, &value.to_le_bytes())
        .map_err(|_| ())
}

fn read_u32_locked<R: pramin::Registers>(
    window: &mut Window,
    bus: &mut R,
    address: u64,
) -> Result<u32, ()> {
    let mut bytes = [0u8; 4];
    window.read(bus, address, &mut bytes).map_err(|_| ())?;
    Ok(u32::from_le_bytes(bytes))
}

/// Fills a zeroed Pascal BAR1 table block (PD3/PD2/PD1/PD0 pages and one
/// 64 KiB big-page table per chunk), the 4 KiB USERD small-page table and the
/// BAR1 instance block. The caller holds `PRAMIN_LOCK` and has zeroed
/// `[tables_fb, tables_fb + plan.allocation_bytes())`.
#[inline(never)]
fn fill_bar1_tables<R: pramin::Registers>(
    window: &mut Window,
    bus: &mut R,
    plan: &Bar1Plan,
    tables_fb: u64,
    pool_fb: u64,
    pool_bytes: u64,
) -> Result<(), StageFError> {
    let tables = Bar1Tables::new(tables_fb, plan.chunks).ok_or(StageFError::Bar1(2))?;
    let pages = pool_bytes / pascal_wddm::BAR1_USERD_PAGE_BYTES;
    if plan.is_empty()
        || tables.bytes() != plan.table_bytes
        || pool_bytes == 0
        || pool_bytes % pascal_wddm::BAR1_USERD_PAGE_BYTES != 0
        || plan.userd_pde0_chunk() >= plan.chunks
        || plan.userd_pte_index() as u64 + pages > 512
    {
        return Err(StageFError::Bar1(2));
    }
    let small_fb = plan.small_table_fb(tables_fb);
    let instance_fb = plan.instance_fb(tables_fb);
    let pdb = ramin::encode_pdb(
        Some(RootDescriptor {
            dma_address: tables_fb,
            aperture: ramin::Aperture::Video,
            volatile: false,
        }),
        Target::Base,
        false,
        BaseFeatures {
            version2: true,
            big_page_64k: true,
        },
    )
    .map_err(|_| StageFError::Bar1(2))?;
    let pde3 = pascal_wddm::bar1_pde3_entry(tables.pd2()).map_err(|_| StageFError::Bar1(2))?;
    let pde2 = pascal_wddm::bar1_pde2_entry(tables.pd1()).map_err(|_| StageFError::Bar1(2))?;
    let small_entry =
        pascal_wddm::bar1_pde0_small_entry(small_fb).map_err(|_| StageFError::Bar1(2))?;
    write_u64_locked(window, bus, tables.pd3(), pde3).map_err(|_| StageFError::Bar1(3))?;
    write_u64_locked(window, bus, tables.pd2(), pde2).map_err(|_| StageFError::Bar1(3))?;
    for chunk in 0..plan.chunks {
        let pde1 =
            pascal_wddm::bar1_pde1_entry(tables.pd0(chunk)).map_err(|_| StageFError::Bar1(2))?;
        let entry_address = tables.pd1() + (chunk as u64) * 8;
        write_u64_locked(window, bus, entry_address, pde1).map_err(|_| StageFError::Bar1(3))?;
        let mut group = [0u8; 128];
        let mut base_index = 0usize;
        while base_index < 256 {
            for lane in 0..8 {
                let index = base_index + lane;
                let (big, small) =
                    if chunk == plan.userd_pde0_chunk() && index == plan.userd_pde0_index() {
                        (0u64, small_entry)
                    } else {
                        let slice = tables.big(chunk) + (index as u64) * 256;
                        let big = pascal_wddm::bar1_pde0_big_entry(slice)
                            .map_err(|_| StageFError::Bar1(2))?;
                        (big, 0u64)
                    };
                group[lane * 16..lane * 16 + 8].copy_from_slice(&big.to_le_bytes());
                group[lane * 16 + 8..lane * 16 + 16].copy_from_slice(&small.to_le_bytes());
            }
            let address = tables.pd0(chunk) + (base_index as u64) * 16;
            window
                .write(bus, address, &group)
                .map_err(|_| StageFError::Bar1(3))?;
            base_index += 8;
        }
    }
    for page in 0..pages {
        let phys = pool_fb
            .checked_add(page * pascal_wddm::BAR1_USERD_PAGE_BYTES)
            .ok_or(StageFError::Bar1(2))?;
        let word = pascal_wddm::bar1_pte_4k(phys).map_err(|_| StageFError::Bar1(2))?;
        let address = small_fb + (plan.userd_pte_index() as u64 + page) * 8;
        write_u64_locked(window, bus, address, word).map_err(|_| StageFError::Bar1(3))?;
    }
    let low_address = instance_fb + u64::from(pdb.low.offset);
    let high_address = instance_fb + u64::from(pdb.high.offset);
    write_u32_locked(window, bus, low_address, pdb.low.value).map_err(|_| StageFError::Bar1(3))?;
    write_u32_locked(window, bus, high_address, pdb.high.value)
        .map_err(|_| StageFError::Bar1(3))?;
    // The BAR1 instance covers the whole span (host aperture and USERD window).
    write_u64_locked(window, bus, instance_fb + 0x208, plan.span - 1)
        .map_err(|_| StageFError::Bar1(3))?;
    Ok(())
}

/// Zeroes and fills the Pascal BAR1 address space at `tables_fb` for `plan`:
/// `[0, aperture)` is the 64 KiB big-page host aperture, the driver USERD pool
/// at `plan.userd_va` maps through the 4 KiB small table, and the instance
/// block at `plan.instance_fb(tables_fb)` names the PDE3 root `tables_fb`.
#[inline(never)]
pub(crate) fn write_bar1_tables(
    bar0: &mut MappedBar0,
    plan: &Bar1Plan,
    tables_fb: u64,
    pool_fb: u64,
    pool_bytes: u64,
) -> Result<(), StageFError> {
    let pages = pool_bytes / pascal_wddm::BAR1_USERD_PAGE_BYTES;
    if plan.is_empty()
        || tables_fb == 0
        || tables_fb & (BAR1_BIG_PAGE - 1) != 0
        || pool_fb == 0
        || pool_fb & 0xfff != 0
        || pool_bytes == 0
        || pool_bytes % pascal_wddm::BAR1_USERD_PAGE_BYTES != 0
        || pages == 0
        || plan.userd_pte_index() as u64 + pages > 512
    {
        return Err(StageFError::Bar1(2));
    }
    let Some(tables_end) = tables_fb
        .checked_add(plan.allocation_bytes())
        .filter(|&end| end <= 1u64 << 37)
    else {
        return Err(StageFError::Bar1(2));
    };
    let Some(pool_end) = pool_fb
        .checked_add(pool_bytes)
        .filter(|&end| end <= 1u64 << 37)
    else {
        return Err(StageFError::Bar1(2));
    };
    if pool_fb < tables_end && tables_fb < pool_end {
        return Err(StageFError::Bar1(2));
    }
    zero_page(bar0, tables_fb, plan.allocation_bytes()).map_err(|_| StageFError::Bar1(3))?;
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = fill_bar1_tables(&mut window, &mut bus, plan, tables_fb, pool_fb, pool_bytes);
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Writes or clears `pages` 64 KiB big-page PTEs at BAR1 VA `va` in the table
/// block at `tables_fb` through PRAMIN. `fb` maps each page to contiguous
/// video memory at `fb + k * 64 KiB`; `None` writes invalid entries. All
/// bounds are validated before the first PTE is written.
#[inline(never)]
fn write_bar1_ptes64k_locked<R: pramin::Registers>(
    window: &mut Window,
    bus: &mut R,
    plan: &Bar1Plan,
    tables_fb: u64,
    va: u64,
    pages: u32,
    fb: Option<u64>,
) -> Result<(), StageFError> {
    let tables = Bar1Tables::new(tables_fb, plan.chunks).ok_or(StageFError::Bar1(2))?;
    let bytes = u64::from(pages)
        .checked_mul(pascal_wddm::BAR1_HOST_PAGE_BYTES)
        .ok_or(StageFError::Bar1(2))?;
    if plan.is_empty()
        || tables.bytes() != plan.table_bytes
        || pages == 0
        || va & (pascal_wddm::BAR1_HOST_PAGE_BYTES - 1) != 0
        || va.checked_add(bytes).is_none_or(|end| end > plan.span)
    {
        return Err(StageFError::Bar1(2));
    }
    if let Some(base) = fb {
        if base & (pascal_wddm::BAR1_HOST_PAGE_BYTES - 1) != 0
            || base.checked_add(bytes).is_none_or(|end| end > 1u64 << 37)
        {
            return Err(StageFError::Bar1(2));
        }
        // Validate every encoded PTE before writing any of them.
        for page in 0..u64::from(pages) {
            pascal_wddm::bar1_pte_64k(base + page * pascal_wddm::BAR1_HOST_PAGE_BYTES)
                .map_err(|_| StageFError::Bar1(2))?;
        }
    }
    let entries_per_chunk = (bar1_fmt::BIG_TABLE_BYTES / 8) as u64;
    let total = u64::from(pages);
    let mut done = 0u64;
    let mut buffer = [0u8; 128];
    while done < total {
        let current = va + done * pascal_wddm::BAR1_HOST_PAGE_BYTES;
        let slot = bar1_slot(current).ok_or(StageFError::Bar1(2))?;
        if slot.chunk >= plan.chunks || slot.entry as u64 >= entries_per_chunk {
            return Err(StageFError::Bar1(2));
        }
        let room = entries_per_chunk - slot.entry as u64;
        let count = (total - done).min(room).min(16) as usize;
        let address = tables.entry(slot).ok_or(StageFError::Bar1(2))?;
        if let Some(base) = fb {
            for i in 0..count {
                let phys = base + (done + i as u64) * pascal_wddm::BAR1_HOST_PAGE_BYTES;
                let word = pascal_wddm::bar1_pte_64k(phys).map_err(|_| StageFError::Bar1(2))?;
                buffer[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
            }
        }
        window
            .write(bus, address, &buffer[..count * 8])
            .map_err(|_| StageFError::Bar1(3))?;
        done += count as u64;
    }
    Ok(())
}

/// Writes (`fb = Some`) or clears (`fb = None`) 64 KiB host-aperture PTEs in
/// the Pascal BAR1 table block under `PRAMIN_LOCK`.
#[inline(never)]
pub(crate) fn write_bar1_ptes64k(
    bar0: &mut MappedBar0,
    plan: &Bar1Plan,
    tables_fb: u64,
    va: u64,
    pages: u32,
    fb: Option<u64>,
) -> Result<(), StageFError> {
    if tables_fb == 0 || tables_fb & (BAR1_BIG_PAGE - 1) != 0 {
        return Err(StageFError::Bar1(2));
    }
    let _guard = unsafe { PRAMIN_LOCK.lock_raise_to_dpc() };
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    let result = write_bar1_ptes64k_locked(&mut window, &mut bus, plan, tables_fb, va, pages, fb);
    if result.is_err() {
        let _ = window.recover(&mut bus);
    }
    result
}

/// Binds the Pascal BAR1 address space described by `plan` (host aperture big
/// pages and driver USERD small page) using the table block at `tables_fb`:
/// writes the tables, publishes `0x1704`, invalidates the BAR1 PDB, maps the
/// BAR1 USERD window at `bar1_pa + plan.userd_va`, and publishes
/// `0x2254 = (1 << 28) | (plan.userd_va >> 12)`.
///
/// Refuses a missing/short BAR1, unreadable or already-enabled BAR1/USERD
/// registers, a busy bind, and rolls the registers back on any later failure.
#[inline(never)]
pub(crate) fn bind_bar1(
    bar0: &mut MappedBar0,
    bar1_pa: u64,
    bar1_size: u64,
    plan: &Bar1Plan,
    tables_fb: u64,
    pool_fb: u64,
    pool_bytes: u64,
) -> Result<(Bar1UserdBinding, Bar1Window), StageFError> {
    let userd_end = plan
        .userd_va
        .checked_add(pool_bytes)
        .ok_or(StageFError::Bar1(2))?;
    let pages = pool_bytes / pascal_wddm::BAR1_USERD_PAGE_BYTES;
    if bar1_pa == 0
        || plan.is_empty()
        || bar1_size < plan.span
        || bar1_pa.checked_add(plan.span).is_none()
        || plan.userd_va & 0xfff != 0
        || userd_end > plan.span
        || pool_bytes == 0
        || pool_bytes % pascal_wddm::BAR1_USERD_PAGE_BYTES != 0
        || plan.userd_pte_index() as u64 + pages > 512
    {
        return Err(StageFError::Bar1(2));
    }
    let previous_block = bar0.read32(BAR1_BLOCK);
    let previous_userd = bar0.read32(BAR1_USERD_BASE);
    if !readable(previous_block)
        || !readable(previous_userd)
        || previous_block & BAR1_BLOCK_ENABLE != 0
        || previous_userd & BAR1_USERD_ENABLE != 0
        || !wait_bar1_idle(bar0)
    {
        return Err(StageFError::Bar1(1));
    }
    write_bar1_tables(bar0, plan, tables_fb, pool_fb, pool_bytes)?;
    flush_bus(bar0).map_err(|_| StageFError::Bar1(3))?;
    let instance_fb = plan.instance_fb(tables_fb);
    let binding = BAR1_BLOCK_ENABLE | ((instance_fb >> 12) as u32 & 0x0fff_ffff);
    let userd_word = BAR1_USERD_ENABLE | ((plan.userd_va >> 12) as u32 & 0x0fff_ffff);
    bar0.write32(BAR1_BLOCK, binding);
    if !wait_bar1_idle(bar0) || bar0.read32(BAR1_BLOCK) != binding {
        let _ = restore_userd_bar1(bar0, previous_block, previous_userd);
        return Err(StageFError::Bar1(4));
    }
    if let Err(error) = invalidate_bar1_pdb(bar0, tables_fb) {
        let _ = restore_userd_bar1(bar0, previous_block, previous_userd);
        return Err(error);
    }
    let mut window =
        match unsafe { Bar1Window::map(bar1_pa, plan.userd_va, pool_bytes, bar0.presence()) } {
            Some(window) => window,
            None => {
                let _ = restore_userd_bar1(bar0, previous_block, previous_userd);
                return Err(StageFError::Bar1(6));
            }
        };
    bar0.write32(BAR1_USERD_BASE, userd_word);
    if bar0.read32(BAR1_USERD_BASE) != userd_word {
        unsafe { window.unmap() };
        let _ = restore_userd_bar1(bar0, previous_block, previous_userd);
        return Err(StageFError::Bar1(7));
    }
    Ok((
        Bar1UserdBinding {
            previous_block,
            previous_userd,
            binding,
            userd: userd_word,
        },
        window,
    ))
}

#[cfg(test)]
#[path = "../../tests/miniport/pascal_mmu.rs"]
mod tests;
