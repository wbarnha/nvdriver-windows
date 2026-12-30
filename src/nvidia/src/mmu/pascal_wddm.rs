//! Pascal GMMU v2 backing for the pre-GSP WDDM CPU page-table update path.
//!
//! The WDDM contract keeps the 47-bit four-level CPU-virtual layout used by
//! the existing miniport (`leaf`, dual `PD0`, `PD1`, root `PD2`). Pascal
//! hardware walks a `PDE3` root first, so a 4 KiB root shim page points entry
//! zero at the WDDM root table (`PDE2`) and every lower table uses the Pascal
//! v2 encoding from `legacy_hal::mmu_v2_pascal`. No hardware is touched here.

#![forbid(unsafe_code)]

use super::update::{Entry, Level, Placement, Policy, Segment, Tables, Update, Written};
use crate::gpu::legacy_hal::mmu_v2_pascal::{
    self, Aperture as PdeAperture, PdeMultiParams, PdeSingleParams, PteAperture, PteParams,
};
use crate::mmu::bar1::{
    self as bar1_fmt, Tables as Bar1Tables, BIG_PAGE as BAR1_BIG_PAGE,
    CHUNK_BYTES as BAR1_CHUNK_BYTES, MAX_BYTES as BAR1_MAX_BYTES,
};
use crate::mmu::host_aperture;
use crate::segments::HostAperture;

/// `DXGK_GPUMMUCAPS` flags for the pre-GSP Pascal CPU path: read-only, zero
/// PTE, explicit invalidation, cache-coherent, 64 KiB dual PTE, and 2 MiB
/// large pages (`LargePageSupported`).
pub const CAPS_FLAGS: u32 = 0xdd;
/// Pascal v2 64 KiB leaf tables hold 32 PTEs (5 index bits): 256 bytes.
pub const LEAF_PAGE_TABLE_SIZE_64K: u32 = 0x100;
/// 47-bit VA uses only PDE3 indices 0 (`bits 47:48` are zero).
pub const ROOT_SHIM_ENTRIES: usize = 4;
/// One 4 KiB page holds the PDE3 root shim table.
pub const ROOT_SHIM_BYTES: u64 = 4096;
/// The pre-GSP Pascal instance block page written for a WDDM channel.
pub const INSTANCE_BYTES: u64 = 4096;
/// Highest WDDM virtual address in the 47-bit four-level layout.
pub const WDDM_VA_LIMIT: u64 = (1u64 << 47) - 1;
/// Private KMD channel GPU VA window inside the 40-bit GPFIFO segment:
/// `0x0000_00ff_e000_0000..0x0000_0100_0000_0000` (PDE2 index 3, PDE1 index
/// 511, PDE0 index 0, PTE indices `2 * slot` and `2 * slot + 1` for the
/// GPFIFO and USERD pages, `16 + slot` for the completion page). The Pascal
/// RAMFC/GP-entry address fields are 40 bits wide, so the channel GPFIFO and
/// USERD mapping must stay below 1 TiB; WDDM's PDE2 entry 3 is the driver's
/// private subtree (same window as the existing KMD private mapping).
pub const CHANNEL_VA_BASE: u64 = 0x0000_00ff_e000_0000;
/// PDE2 entry inside the WDDM root page that points at the driver's PDE1 page.
pub const CHANNEL_PD2_INDEX: u32 = 3;
/// PDE1 entry inside the driver PDE1 page that points at the PDE0 page.
pub const CHANNEL_PDE1_INDEX: u32 = 511;
/// PDE0 entry inside the driver PDE0 page (dual PDE, small 4 KiB table half).
pub const CHANNEL_PDE0_INDEX: u32 = 0;
/// Byte stride between channel slots in the private channel VA window.
pub const CHANNEL_SLOT_STRIDE: u64 = 0x2000;
/// Offset of a channel's USERD mapping inside its VA slot.
pub const CHANNEL_USERD_OFFSET: u64 = 0x1000;
/// PTE index of channel 0's completion page, after the eight channel slots.
pub const CHANNEL_COMPLETION_PTE_INDEX: u64 = 16;
/// GPU VA of channel 0's completion page; channel `n` follows `n` pages later.
pub const CHANNEL_COMPLETION_VA_BASE: u64 =
    CHANNEL_VA_BASE + CHANNEL_COMPLETION_PTE_INDEX * PAGE_BYTES;
/// Per-root driver table pages: PDE1, PDE0, 4 KiB PTE.
pub const CHANNEL_TABLE_PAGES: u64 = 3;
pub const CHANNEL_TABLE_BYTES: u64 = CHANNEL_TABLE_PAGES * PAGE_BYTES;
pub const CHANNEL_PDE1_PAGE_OFFSET: u64 = 0;
pub const CHANNEL_PDE0_PAGE_OFFSET: u64 = PAGE_BYTES;
pub const CHANNEL_PTE_PAGE_OFFSET: u64 = 2 * PAGE_BYTES;
/// Byte offsets of the fixed PDE words written once per root table set.
pub const CHANNEL_PDE1_ENTRY_OFFSET: u64 =
    CHANNEL_PDE1_PAGE_OFFSET + (CHANNEL_PDE1_INDEX as u64) * 8;
pub const CHANNEL_PDE0_SMALL_ENTRY_OFFSET: u64 =
    CHANNEL_PDE0_PAGE_OFFSET + (CHANNEL_PDE0_INDEX as u64) * 16 + 8;
/// Private GR global-context VA window inside the same PDE2[3] -> PDE1[511]
/// subtree as the channel slots: `CHANNEL_VA_BASE + 0x20_0000` (PDE0 index 1),
/// two 2 MiB leaf pages for the 0x26c000 staging range. Keeping the saved
/// golden image's global-buffer VAs in this driver-owned subtree lets every
/// live channel map them at the identical VAs.
pub const GR_GLOBAL_VA_BASE: u64 = CHANNEL_VA_BASE + 0x20_0000;
/// Small 4 KiB leaf pages covering `GR_GLOBAL_VA_BASE` (PDE0 indices 1 and 2).
pub const GR_GLOBAL_PTE_PAGES: u64 = 2;
/// Maximum mapped global-context range (4 MiB, covering the `0x26c000` plan).
pub const GR_GLOBAL_BYTES: u64 = GR_GLOBAL_PTE_PAGES * 0x20_0000;
/// Per-channel GR MAIN context VA base (PDE0 index 32) inside the same
/// driver-owned subtree; each channel gets one 2 MiB leaf table.
pub const GR_CTX_VA_BASE: u64 = CHANNEL_VA_BASE + 0x0400_0000;
/// One 2 MiB PDE0 slot per channel context.
pub const GR_CTX_STRIDE: u64 = 0x20_0000;
/// Per-channel GR context slots (equal to the eight CCSR channel slots).
pub const GR_CTX_SLOTS: u16 = crate::fifo::pascal_channel::USERD_SLOTS as u16;
/// Auxiliary per-root GR table block: two global leaf tables plus one leaf
/// table per channel slot. All live in the same persistent VRAM owner as the
/// root's base 12 KiB channel table set.
pub const GR_ROOT_TABLE_PAGES: u64 = GR_GLOBAL_PTE_PAGES + GR_CTX_SLOTS as u64;
pub const GR_ROOT_TABLE_BYTES: u64 = GR_ROOT_TABLE_PAGES * PAGE_BYTES;
const PAGE_BYTES: u64 = 4096;
const SPARSE_PTE: u64 = 8;
const _: () = {
    assert!(CHANNEL_VA_BASE >> 47 == 0);
    assert!((CHANNEL_VA_BASE >> 38) & 0x1ff == CHANNEL_PD2_INDEX as u64);
    assert!((CHANNEL_VA_BASE >> 29) & 0x1ff == CHANNEL_PDE1_INDEX as u64);
    assert!((CHANNEL_VA_BASE >> 21) & 0xff == CHANNEL_PDE0_INDEX as u64);
    assert!((CHANNEL_VA_BASE >> 12) & 0x1ff == 0);
    assert!(GR_CTX_SLOTS == 8);
    assert!((GR_GLOBAL_VA_BASE >> 47) & 3 == 0);
    assert!((GR_GLOBAL_VA_BASE >> 38) & 0x1ff == CHANNEL_PD2_INDEX as u64);
    assert!((GR_GLOBAL_VA_BASE >> 29) & 0x1ff == CHANNEL_PDE1_INDEX as u64);
    assert!((GR_GLOBAL_VA_BASE >> 21) & 0xff == 1);
    assert!((GR_CTX_VA_BASE >> 47) & 3 == 0);
    assert!((GR_CTX_VA_BASE >> 38) & 0x1ff == CHANNEL_PD2_INDEX as u64);
    assert!((GR_CTX_VA_BASE >> 29) & 0x1ff == CHANNEL_PDE1_INDEX as u64);
    assert!((GR_CTX_VA_BASE >> 21) & 0xff == 32);
    assert!(GR_GLOBAL_VA_BASE + GR_GLOBAL_BYTES <= GR_CTX_VA_BASE);
    assert!(GR_CTX_VA_BASE + GR_CTX_SLOTS as u64 * GR_CTX_STRIDE <= 1u64 << 40);
    assert!(GR_ROOT_TABLE_PAGES == 10);
    let channels = crate::fifo::pascal_channel::USERD_SLOTS as u64;
    assert!(channels * CHANNEL_SLOT_STRIDE <= CHANNEL_COMPLETION_PTE_INDEX * PAGE_BYTES);
    assert!(CHANNEL_COMPLETION_PTE_INDEX + channels <= 512);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Capacity, alignment or physical-address range is invalid.
    Bounds,
    /// A large-page update needs a placement, as on the v3 writer.
    MissingAllocation,
    /// Encoding not derived for the pre-GSP Pascal path (expanded dual-PDE
    /// banks).
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeafAperture {
    Video,
    SystemCoherent,
    SystemNonCoherent,
}

fn pde_aperture(local: bool) -> PdeAperture {
    if local {
        PdeAperture::VideoMemory
    } else {
        PdeAperture::SysMemCoh
    }
}

fn address_limit(aperture: PdeAperture) -> Option<u8> {
    match aperture {
        PdeAperture::VideoMemory => Some(37),
        PdeAperture::SysMemCoh | PdeAperture::SysMemNcoh => Some(58),
        PdeAperture::Invalid => None,
    }
}

fn validate_pde_address(addr: u64, aperture: PdeAperture, alignment: u64) -> Result<(), Error> {
    let bits = address_limit(aperture).ok_or(Error::Bounds)?;
    if addr == 0 || addr & (alignment - 1) != 0 || bits < 64 && addr >> bits != 0 {
        return Err(Error::Bounds);
    }
    Ok(())
}

fn encode_single(child_pa: u64, aperture: PdeAperture) -> Result<u64, Error> {
    validate_pde_address(child_pa, aperture, PAGE_BYTES)?;
    Ok(mmu_v2_pascal::encode_pde_single(PdeSingleParams {
        aperture,
        volatile: false,
        addr: child_pa,
    }))
}

fn encode_dual(
    big: Option<(u64, PdeAperture)>,
    small: Option<(u64, PdeAperture)>,
) -> Result<(u64, u64), Error> {
    if let Some((addr, aperture)) = big {
        // The 64 KiB leaf table pointer is 256-byte aligned in Pascal v2.
        validate_pde_address(addr, aperture, 0x100)?;
    }
    if let Some((addr, aperture)) = small {
        validate_pde_address(addr, aperture, PAGE_BYTES)?;
    }
    let params = PdeMultiParams {
        aperture_big: big.map_or(PdeAperture::Invalid, |(_, a)| a),
        vol_big: false,
        addr_big: big.map_or(0, |(addr, _)| addr),
        aperture_small: small.map_or(PdeAperture::Invalid, |(_, a)| a),
        vol_small: false,
        addr_small: small.map_or(0, |(addr, _)| addr),
    };
    let [word0, word1] = mmu_v2_pascal::encode_pde_multi(params);
    Ok((word0, word1))
}

fn validate_leaf_address(phys: u64, page_size: u64, aperture: LeafAperture) -> Result<(), Error> {
    let bits = match aperture {
        LeafAperture::Video => 37u8,
        LeafAperture::SystemCoherent | LeafAperture::SystemNonCoherent => 58u8,
    };
    if phys & (page_size - 1) != 0 || phys >> bits != 0 {
        return Err(Error::Bounds);
    }
    Ok(())
}

fn encode_leaf(
    phys: u64,
    page_size: u64,
    aperture: LeafAperture,
    read_only: bool,
    cached: bool,
) -> Result<u64, Error> {
    validate_leaf_address(phys, page_size, aperture)?;
    let aperture = match aperture {
        LeafAperture::Video => PteAperture::VideoMemory,
        LeafAperture::SystemCoherent => PteAperture::SysMemCoh,
        LeafAperture::SystemNonCoherent => PteAperture::SysMemNcoh,
    };
    Ok(mmu_v2_pascal::encode_pte(PteParams {
        valid: true,
        aperture,
        volatile: !cached,
        encrypted: false,
        privilege: false,
        read_only,
        atomic_disable: true,
        phys_addr: phys,
        peer_id: 0,
        comptagline: 0,
        kind: 0,
    }))
}

fn frame_address(frame: u64) -> Result<u64, Error> {
    frame.checked_shl(12).ok_or(Error::Bounds)
}

fn source_index(update: Update, i: u32) -> u32 {
    if update.flags & 1 != 0 {
        0
    } else {
        i
    }
}

/// Builds the Pascal PDE3 root shim for a 47-bit WDDM root table. Only entry
/// zero is valid; `root_pa` is the physical address of the WDDM root (`PDE2`).
pub fn root_shim(root_pa: u64, root_local: bool) -> Result<[u64; ROOT_SHIM_ENTRIES], Error> {
    let entry = encode_single(root_pa, pde_aperture(root_local))?;
    Ok([entry, 0, 0, 0])
}

/// Pascal v2 RAMFC/instance-block PDB words (offsets `0x200`, `0x204`,
/// `0x208`) pointing a channel at its VRAM PDE3 root shim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstancePdb {
    pub low: u32,
    pub high: u32,
    pub va_limit: u64,
}

/// Builds the Pascal instance-block PDB/VA-limit words for a channel whose
/// root shim is in the VRAM driver window. `big_page_64k` matches the
/// dual-PTE capability advertised by [`CAPS_FLAGS`].
pub fn channel_instance(shim_fb: u64) -> Result<InstancePdb, Error> {
    if shim_fb == 0 || shim_fb & 0xfff != 0 || shim_fb >> 37 != 0 {
        return Err(Error::Bounds);
    }
    let pdb = mmu_v2_pascal::encode_inst_pdb(
        shim_fb,
        PdeAperture::VideoMemory,
        false,
        true,
        0,
        WDDM_VA_LIMIT,
    );
    Ok(InstancePdb {
        low: pdb.word_200,
        high: pdb.word_204,
        va_limit: pdb.va_limit_208,
    })
}

/// GPU virtual address of channel `channel`'s GPFIFO ring inside the private
/// 40-bit KMD VA window, or `None` past the eight CCSR channel slots.
pub const fn channel_gpfifo_va(channel: u16) -> Option<u64> {
    if channel as u32 >= crate::fifo::pascal_channel::USERD_SLOTS {
        None
    } else {
        Some(CHANNEL_VA_BASE + channel as u64 * CHANNEL_SLOT_STRIDE)
    }
}

/// GPU virtual address of channel `channel`'s USERD mapping (one 4 KiB page
/// following the GPFIFO ring page in the channel's private VA slot).
pub const fn channel_userd_va(channel: u16) -> Option<u64> {
    match channel_gpfifo_va(channel) {
        Some(va) => Some(va + CHANNEL_USERD_OFFSET),
        None => None,
    }
}

/// Byte offset inside the per-root PTE page of channel `channel`'s two PTEs:
/// `channel * 16` is the GPFIFO page and `+8` the USERD page.
pub const fn channel_pte_offset(channel: u16) -> Option<u64> {
    if channel as u32 >= crate::fifo::pascal_channel::USERD_SLOTS {
        None
    } else {
        Some(channel as u64 * 16)
    }
}

/// GPU virtual address of channel `channel`'s completion page, or `None` past
/// the eight CCSR channel slots.
pub const fn channel_completion_va(channel: u16) -> Option<u64> {
    if channel as u32 >= crate::fifo::pascal_channel::USERD_SLOTS {
        None
    } else {
        Some(CHANNEL_COMPLETION_VA_BASE + channel as u64 * PAGE_BYTES)
    }
}

/// Byte offset inside the per-root PTE page of channel `channel`'s completion
/// page PTE.
pub const fn channel_completion_pte_offset(channel: u16) -> Option<u64> {
    if channel as u32 >= crate::fifo::pascal_channel::USERD_SLOTS {
        None
    } else {
        Some((CHANNEL_COMPLETION_PTE_INDEX + channel as u64) * 8)
    }
}

/// Single Pascal PDE2 entry installed in the WDDM root at [`CHANNEL_PD2_INDEX`]
/// pointing at the driver's PDE1 page in the VRAM aperture.
pub fn channel_root_entry(tables_fb: u64) -> Result<u64, Error> {
    encode_single(tables_fb, PdeAperture::VideoMemory)
}

/// Fixed Pascal v2 PDE words of one channel root-table set (PDE1 page and the
/// small-table half of PDE0 entry 0). The PTE page itself is filled per slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootTableWords {
    pub pde1_entry: u64,
    pub pde0_small: u64,
}

/// Encodes the fixed PDE words for a 12 KiB table set at `tables_fb` (PDE1 at
/// +0, PDE0 at +4096, PTE page at +12288) in the VRAM aperture.
pub fn channel_root_tables(tables_fb: u64) -> Result<RootTableWords, Error> {
    if tables_fb == 0 || tables_fb & (PAGE_BYTES - 1) != 0 {
        return Err(Error::Bounds);
    }
    let end = tables_fb
        .checked_add(CHANNEL_TABLE_BYTES)
        .ok_or(Error::Bounds)?;
    if end > 1u64 << 37 {
        return Err(Error::Bounds);
    }
    let pde0 = tables_fb + CHANNEL_PDE0_PAGE_OFFSET;
    let pte = tables_fb + CHANNEL_PTE_PAGE_OFFSET;
    let pde1_entry = encode_single(pde0, PdeAperture::VideoMemory)?;
    let (_, pde0_small) = encode_dual(None, Some((pte, PdeAperture::VideoMemory)))?;
    Ok(RootTableWords {
        pde1_entry,
        pde0_small,
    })
}

/// The three 4 KiB leaf PTEs of one channel slot inside a root-table set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotPtes {
    /// Absolute VRAM byte address of the GPFIFO PTE word.
    pub gpfifo_address: u64,
    pub gpfifo_word: u64,
    /// Absolute VRAM byte address of the USERD PTE word.
    pub userd_address: u64,
    pub userd_word: u64,
    /// Absolute VRAM byte address of the completion page PTE word.
    pub completion_address: u64,
    pub completion_word: u64,
}

/// Encodes the Pascal v2 4 KiB PTEs of channel `channel` in `tables_fb`'s PTE
/// page: `gpfifo_page` and `userd_page` at its slot (`2 * channel` and
/// `2 * channel + 1`), `completion_page` at `16 + channel`. All physical pages
/// are in the VRAM aperture. The completion page is uncached: the CPU reads its
/// semaphore through PRAMIN.
pub fn channel_slot_ptes(
    tables_fb: u64,
    channel: u16,
    gpfifo_page: u64,
    userd_page: u64,
    completion_page: u64,
) -> Result<SlotPtes, Error> {
    let offset = channel_pte_offset(channel).ok_or(Error::Bounds)?;
    let pte_page = tables_fb
        .checked_add(CHANNEL_PTE_PAGE_OFFSET)
        .ok_or(Error::Bounds)?;
    if tables_fb == 0
        || tables_fb & (PAGE_BYTES - 1) != 0
        || pte_page
            .checked_add(PAGE_BYTES)
            .is_none_or(|end| end > 1u64 << 37)
    {
        return Err(Error::Bounds);
    }
    let gpfifo_word = encode_leaf(gpfifo_page, PAGE_BYTES, LeafAperture::Video, false, true)?;
    let userd_word = encode_leaf(userd_page, PAGE_BYTES, LeafAperture::Video, false, true)?;
    let completion_word = encode_leaf(
        completion_page,
        PAGE_BYTES,
        LeafAperture::Video,
        false,
        false,
    )?;
    let completion_offset = channel_completion_pte_offset(channel).ok_or(Error::Bounds)?;
    Ok(SlotPtes {
        gpfifo_address: pte_page + offset,
        gpfifo_word,
        userd_address: pte_page + offset + 8,
        userd_word,
        completion_address: pte_page + completion_offset,
        completion_word,
    })
}

/// GPU virtual address of channel `channel`'s private GR MAIN context slot
/// (`GR_CTX_VA_BASE + channel * 2 MiB`), or `None` past the eight slots.
pub const fn gr_ctx_va(channel: u16) -> Option<u64> {
    if channel >= GR_CTX_SLOTS {
        None
    } else {
        Some(GR_CTX_VA_BASE + channel as u64 * GR_CTX_STRIDE)
    }
}

/// PDE0 slot inside the private PDE1[511] window for the `index`-th 2 MiB GR
/// global-context leaf table (`GR_GLOBAL_VA_BASE` starts at PDE0 index 1).
pub const fn gr_global_pde0_slot(index: u64) -> Option<u32> {
    if index >= GR_GLOBAL_PTE_PAGES {
        None
    } else {
        Some(1 + index as u32)
    }
}

/// PDE0 slot inside the private PDE1[511] window for channel `channel`'s GR
/// MAIN context leaf table (`GR_CTX_VA_BASE` starts at PDE0 index 32).
pub const fn gr_context_pde0_slot(channel: u16) -> Option<u32> {
    if channel >= GR_CTX_SLOTS {
        None
    } else {
        Some(32 + channel as u32)
    }
}

/// Absolute VRAM address of global-context leaf table `index` inside the
/// auxiliary per-root GR table block at `gr_tables_fb`.
pub const fn gr_global_pte_page(gr_tables_fb: u64, index: u64) -> Option<u64> {
    if gr_tables_fb == 0 || gr_tables_fb & (PAGE_BYTES - 1) != 0 || index >= GR_GLOBAL_PTE_PAGES {
        None
    } else {
        Some(gr_tables_fb + index * PAGE_BYTES)
    }
}

/// Absolute VRAM address of channel `channel`'s context leaf table inside the
/// auxiliary per-root GR table block at `gr_tables_fb`.
pub const fn gr_context_pte_page(gr_tables_fb: u64, channel: u16) -> Option<u64> {
    if gr_tables_fb == 0 || gr_tables_fb & (PAGE_BYTES - 1) != 0 || channel >= GR_CTX_SLOTS {
        None
    } else {
        Some(gr_tables_fb + (GR_GLOBAL_PTE_PAGES + channel as u64) * PAGE_BYTES)
    }
}

/// Pascal v2 PDE0 small-table word pointing at `pte_page` (4 KiB aligned) in
/// video memory. Writes into the high 8 bytes of the dual PDE0 entry.
pub fn gr_pde0_small_entry(pte_page: u64) -> Result<u64, Error> {
    let (_, small) = encode_dual(None, Some((pte_page, PdeAperture::VideoMemory)))?;
    Ok(small)
}

/// Pascal v2 4 KiB video-memory leaf PTE (`READ_WRITE_ATOMIC`, cached) used for
/// the per-root GR global and per-channel MAIN context mappings.
pub fn gr_leaf_pte(phys: u64) -> Result<u64, Error> {
    encode_leaf(phys, PAGE_BYTES, LeafAperture::Video, false, true)
}

/// Pascal BAR1 64 KiB big-page size and the 4 KiB page used by the driver's
/// USERD pool window at the start of the private part of BAR1.
pub const BAR1_HOST_PAGE_BYTES: u64 = 0x1_0000;
pub const BAR1_USERD_PAGE_BYTES: u64 = PAGE_BYTES;
/// Per-chunk 64 KiB big-page table area (256 PDE0 slots x 32 entries x 8 B)
/// and the small 4 KiB table page that holds the driver USERD mapping.
pub const BAR1_SMALL_TABLE_BYTES: u64 = PAGE_BYTES;
/// Pascal BAR1 instance block page (PDB words at `+0x200`, VA limit `+0x208`).
pub const BAR1_INSTANCE_BYTES: u64 = PAGE_BYTES;
/// Host aperture and USERD boundaries are 2 MiB aligned so the 2 MiB dual PDE0
/// slot containing the USERD small table never overlaps the big-page host
/// aperture range.
pub const BAR1_SLOT_ALIGN: u64 = 0x20_0000;
/// BAR1 virtual address of the USERD pool when no CPU host aperture is
/// published (matches the earlier minimal USERD binding).
pub const BAR1_USERD_FALLBACK_VA: u64 = 0x20_0000;

/// Host aperture computed for a Pascal BAR1 resource: the top 32 MiB of the
/// (up to 32 GiB) BAR1 span stays private to the driver, the rest is the
/// WDDM local-segment CPU host aperture (`[0, aperture)` in 64 KiB pages).
pub fn bar1_host_aperture(bar1_pa: u64, bar1_size: u64) -> Option<HostAperture> {
    if bar1_pa == 0 {
        return None;
    }
    let span = bar1_size.min(BAR1_MAX_BYTES) & !(BAR1_SLOT_ALIGN - 1);
    if span == 0 {
        return None;
    }
    let aperture = host_aperture::aperture_bytes(span, false, false)? & !(BAR1_HOST_PAGE_BYTES - 1);
    let pages = u32::try_from(aperture >> 16).ok()?;
    Some(HostAperture {
        physical: bar1_pa,
        pages,
    })
}

/// Geometry of the Pascal BAR1 address space: host aperture range, driver
/// USERD window and the `mmu::bar1::Tables` page-table block (PD3/PD2/PD1/PD0
/// pages plus one 64 KiB big-table block per 512 MiB chunk, Pascal v2 encoded
/// by the caller). The 4 KiB USERD small-page table and the instance block
/// follow the table block at `table_bytes` and `table_bytes + 4 KiB`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bar1Plan {
    pub span: u64,
    pub aperture_bytes: u64,
    pub userd_va: u64,
    pub chunks: usize,
    pub table_bytes: u64,
}

impl Bar1Plan {
    pub const EMPTY: Self = Self {
        span: 0,
        aperture_bytes: 0,
        userd_va: 0,
        chunks: 0,
        table_bytes: 0,
    };

    pub const fn is_empty(&self) -> bool {
        self.span == 0
    }

    /// Offset of the 4 KiB small-page table (USERD mapping) from the table base.
    pub const fn small_table_offset(&self) -> u64 {
        self.table_bytes
    }

    /// Offset of the 4 KiB BAR1 instance block from the table base.
    pub const fn instance_offset(&self) -> u64 {
        self.table_bytes + BAR1_SMALL_TABLE_BYTES
    }

    /// Total VRAM bytes the BAR1 table block, small table and instance occupy.
    pub const fn allocation_bytes(&self) -> u64 {
        self.table_bytes + BAR1_SMALL_TABLE_BYTES + BAR1_INSTANCE_BYTES
    }

    pub const fn small_table_fb(&self, tables_fb: u64) -> u64 {
        tables_fb + self.small_table_offset()
    }

    pub const fn instance_fb(&self, tables_fb: u64) -> u64 {
        tables_fb + self.instance_offset()
    }

    /// PD1 index (chunk) containing the USERD window.
    pub const fn userd_pde0_chunk(&self) -> usize {
        (self.userd_va >> 29) as usize
    }

    /// PDE0 index within that chunk's PD0 page containing the USERD window.
    pub const fn userd_pde0_index(&self) -> usize {
        ((self.userd_va >> 21) & 0xff) as usize
    }

    /// First 4 KiB PTE index in the small-page table mapping the USERD pool.
    pub const fn userd_pte_index(&self) -> usize {
        ((self.userd_va >> 12) & 0x1ff) as usize
    }
}

/// Builds the Pascal BAR1 plan for a BAR1 of `bar1_bytes` and an optional
/// published host aperture. With a host aperture the driver USERD 4 KiB page
/// sits at `aperture_bytes` inside the private reserve; without one it sits at
/// [`BAR1_USERD_FALLBACK_VA`]. `None` when BAR1 cannot hold the USERD page,
/// the host aperture is not 2 MiB aligned, or the span is invalid.
pub fn bar1_plan(bar1_bytes: u64, host: Option<HostAperture>) -> Option<Bar1Plan> {
    let span = bar1_bytes.min(BAR1_MAX_BYTES) & !(BAR1_SLOT_ALIGN - 1);
    if span == 0 {
        return None;
    }
    let (aperture_bytes, userd_va) = match host {
        Some(host) => {
            if host.physical == 0 || host.pages == 0 {
                return None;
            }
            let aperture = u64::from(host.pages) << 16;
            if aperture < BAR1_USERD_FALLBACK_VA || aperture % BAR1_SLOT_ALIGN != 0 {
                return None;
            }
            (aperture, aperture)
        }
        None => (0, BAR1_USERD_FALLBACK_VA),
    };
    if userd_va % BAR1_SLOT_ALIGN != 0 {
        return None;
    }
    let end = userd_va.checked_add(BAR1_USERD_PAGE_BYTES)?;
    if end > span {
        return None;
    }
    let chunks = usize::try_from(span.div_ceil(BAR1_CHUNK_BYTES)).ok()?;
    if chunks == 0 || chunks > (BAR1_MAX_BYTES / BAR1_CHUNK_BYTES) as usize {
        return None;
    }
    let layout = Bar1Tables::new(BAR1_BIG_PAGE, chunks)?;
    let table_bytes = layout.bytes();
    // The allocation must also leave room for the small table and instance page.
    let _ = table_bytes
        .checked_add(BAR1_SMALL_TABLE_BYTES)?
        .checked_add(BAR1_INSTANCE_BYTES)?;
    Some(Bar1Plan {
        span,
        aperture_bytes,
        userd_va,
        chunks,
        table_bytes,
    })
}

/// VRAM address of the 64 KiB big-page PTE for `va` in a BAR1 table block at
/// `tables_fb`. `None` when the table block geometry or `va` is invalid.
pub fn bar1_pte64k_address(tables_fb: u64, chunks: usize, va: u64) -> Option<u64> {
    let tables = Bar1Tables::new(tables_fb, chunks)?;
    let slot = bar1_fmt::slot(va)?;
    tables.entry(slot)
}

/// Pascal PDE3 entry 0 pointing at the PD2 page in the VRAM aperture.
pub fn bar1_pde3_entry(pd2_fb: u64) -> Result<u64, Error> {
    encode_single(pd2_fb, PdeAperture::VideoMemory)
}

/// Pascal PDE2 entry 0 pointing at the PD1 page in the VRAM aperture.
pub fn bar1_pde2_entry(pd1_fb: u64) -> Result<u64, Error> {
    encode_single(pd1_fb, PdeAperture::VideoMemory)
}

/// Pascal PDE1 entry pointing at one chunk's PD0 page in the VRAM aperture.
pub fn bar1_pde1_entry(pd0_fb: u64) -> Result<u64, Error> {
    encode_single(pd0_fb, PdeAperture::VideoMemory)
}

/// Pascal dual PDE0 big-page half word pointing at a 256-byte aligned 32-entry
/// 64 KiB PTE table in the VRAM aperture (the small-page half stays 0).
pub fn bar1_pde0_big_entry(big_table_fb: u64) -> Result<u64, Error> {
    if big_table_fb == 0
        || big_table_fb & 0xff != 0
        || big_table_fb
            .checked_add(32 * 8)
            .is_none_or(|end| end > 1u64 << 37)
    {
        return Err(Error::Bounds);
    }
    let (word0, _) = encode_dual(Some((big_table_fb, PdeAperture::VideoMemory)), None)?;
    Ok(word0)
}

/// Pascal dual PDE0 small-page half word pointing at a 4 KiB aligned 512-entry
/// 4 KiB PTE table in the VRAM aperture (the big-page half stays 0).
pub fn bar1_pde0_small_entry(small_table_fb: u64) -> Result<u64, Error> {
    encode_dual(None, Some((small_table_fb, PdeAperture::VideoMemory))).map(|pair| pair.1)
}

/// Pascal v2 PTE for one 64 KiB big page of video memory at `phys_fb`.
pub fn bar1_pte_64k(phys_fb: u64) -> Result<u64, Error> {
    encode_leaf(
        phys_fb,
        BAR1_HOST_PAGE_BYTES,
        LeafAperture::Video,
        false,
        true,
    )
}

/// Pascal v2 PTE for one 4 KiB small page of video memory at `phys_fb`.
pub fn bar1_pte_4k(phys_fb: u64) -> Result<u64, Error> {
    encode_leaf(
        phys_fb,
        BAR1_USERD_PAGE_BYTES,
        LeafAperture::Video,
        false,
        true,
    )
}

/// Checks every local-segment address of a CPU page-table update, leaf pages
/// and child tables alike, with `admits(address, bytes)`. Nothing is written.
pub fn check_local(
    update: Update,
    io: &impl Tables,
    admits: impl Fn(u64, u64) -> bool,
) -> Result<(), Error> {
    const LARGE_BYTES: u64 = 0x20_0000;
    let check = |segment: Segment, local: bool, entry: Entry, bytes: u64| {
        if local && !admits(frame_address(segment.frame(entry))?, bytes) {
            return Err(Error::Bounds);
        }
        Ok(())
    };
    if update.progress >= update.count {
        return Ok(());
    }
    // `leaves` applies the first entry's validity and segment to the range.
    let first = io.source(false, source_index(update, update.progress));
    if update.level == Level::Leaf && (!first.valid() || first.zero()) {
        return Ok(());
    }
    for i in update.progress..update.count {
        let index = source_index(update, i);
        let entry = io.source(false, index);
        if update.level == Level::Leaf {
            let segment = io.segment(first.segment());
            let bytes = if update.flags & 8 != 0 {
                0x1_0000
            } else {
                PAGE_BYTES
            };
            check(segment, segment.leaf_local, entry, bytes)?;
            continue;
        }
        let secondary = (update.level == Level::Middle).then(|| io.source(true, index));
        for (entry, table_bytes) in [
            (Some(entry), PAGE_BYTES),
            (secondary, u64::from(LEAF_PAGE_TABLE_SIZE_64K)),
        ] {
            let Some(entry) = entry.filter(|entry| entry.valid() && !entry.zero()) else {
                continue;
            };
            let segment = io.segment(entry.segment());
            if update.level == Level::Middle && entry.large() {
                check(segment, segment.leaf_local, entry, LARGE_BYTES)?;
            } else {
                check(segment, segment.directory_local, entry, table_bytes)?;
            }
        }
    }
    Ok(())
}

/// Writes one Pascal v2 CPU page-table update for a 47-bit four-level WDDM
/// tree. Every entry is validated before the first store.
pub fn write(
    update: Update,
    tables: &mut impl Tables,
    capacity: usize,
    policy: Policy,
    allocation: Option<Placement>,
) -> Result<Written, Error> {
    if policy.expanded {
        return Err(Error::Unsupported);
    }
    let mut result = Written {
        progress: update.progress,
        association: None,
    };
    if update.progress >= update.count {
        return Ok(result);
    }
    let end = update
        .start
        .checked_add(update.count)
        .ok_or(Error::Bounds)?;
    let stride = if update.level == Level::Middle { 2 } else { 1 };
    if end as usize > capacity / stride {
        return Err(Error::Bounds);
    }
    match update.level {
        Level::Leaf => leaves(update, tables, policy, allocation)?,
        Level::Middle => middle(update, tables, policy, allocation)?,
        Level::Upper => upper(update, tables, policy)?,
    }
    result.progress = update.count;
    Ok(result)
}

/// Encodes one WDDM 2 MiB large-page entry as a Pascal v2 PTE in the low half
/// of a dual PDE0 slot (`_nv040766rm` PTE format: valid bit 0, aperture bits
/// 2:1, address in frame<<8, read-only bit 6). The high half is cleared by
/// the middle-level writer. A placement is required for every large mapping.
fn large_pte(
    entry: Entry,
    io: &impl Tables,
    policy: Policy,
    allocation: Placement,
) -> Result<u64, Error> {
    let segment = io.segment(entry.segment());
    let frame = segment.frame(entry).wrapping_add(policy.large_bias);
    let phys = frame_address(frame)?;
    let mut aperture = if segment.leaf_local {
        LeafAperture::Video
    } else if entry.flags & 4 != 0 {
        LeafAperture::SystemCoherent
    } else {
        LeafAperture::SystemNonCoherent
    };
    let mut cache = segment.leaf_local;
    if !segment.leaf_local {
        cache = !policy.system && allocation.cache & 12 == 4;
        if matches!(aperture, LeafAperture::SystemCoherent)
            && !policy.system
            && allocation.masks & 0x40 == 0
            && allocation.flags2 & (1 << 36) == 0
        {
            aperture = LeafAperture::SystemNonCoherent;
        }
    }
    let read_only = entry.read_only() && (!policy.relax_read_only || !allocation.has_records);
    encode_leaf(phys, 0x20_0000, aperture, read_only, cache)
}

fn leaves(
    update: Update,
    io: &mut impl Tables,
    policy: Policy,
    allocation: Option<Placement>,
) -> Result<(), Error> {
    let first = io.source(false, source_index(update, update.progress));
    if !first.valid() || first.zero() {
        let value = if first.valid() { SPARSE_PTE } else { 0 };
        for i in update.progress..update.count {
            io.store((update.start + i) as usize, value);
        }
        return Ok(());
    }
    let page_size = if update.flags & 8 != 0 {
        0x10000
    } else {
        PAGE_BYTES
    };
    let segment = io.segment(first.segment());
    let local = segment.leaf_local;
    let mut aperture = if local {
        LeafAperture::Video
    } else if first.flags & 4 != 0 {
        LeafAperture::SystemCoherent
    } else {
        LeafAperture::SystemNonCoherent
    };
    let mut cache = local;
    let mut ro = first.read_only();
    if let Some(a) = allocation {
        if !local {
            cache = !policy.system && a.cache & 12 == 4;
            if matches!(aperture, LeafAperture::SystemCoherent)
                && !policy.system
                && a.masks & 0x40 == 0
                && a.flags2 & (1 << 36) == 0
            {
                aperture = LeafAperture::SystemNonCoherent;
            }
        }
        ro &= !policy.relax_read_only || !a.has_records;
    }
    let bias = if local {
        segment
            .frame(Entry::default())
            .wrapping_add(policy.leaf_bias)
    } else {
        0
    };
    // Validate every destination before writing any PTE.
    for i in update.progress..update.count {
        let entry = io.source(false, source_index(update, i));
        let frame = entry.page_address.wrapping_add(bias);
        validate_leaf_address(frame_address(frame)?, page_size, aperture)?;
    }
    let bulk = local && allocation.is_some_and(|a| a.track_run);
    if bulk {
        let n = if update.flags & 1 != 0 {
            1
        } else {
            update.count - update.progress
        };
        io.track(
            first.page_address.wrapping_add(bias) << 12,
            u64::from(n) * page_size,
        );
    }
    for i in update.progress..update.count {
        let entry = io.source(false, source_index(update, i));
        let frame = entry.page_address.wrapping_add(bias);
        let phys = frame_address(frame)?;
        let pte = encode_leaf(phys, page_size, aperture, ro, cache)?;
        io.store((update.start + i) as usize, pte);
        if local && !bulk {
            io.track(phys, page_size);
        }
    }
    Ok(())
}

fn middle(
    update: Update,
    io: &mut impl Tables,
    policy: Policy,
    allocation: Option<Placement>,
) -> Result<(), Error> {
    // Reject invalid large entries (missing placement or bad geometry) and
    // invalid child addresses before touching memory.
    for i in update.progress..update.count {
        let index = source_index(update, i);
        for secondary in [true, false] {
            let entry = io.source(secondary, index);
            if !entry.valid() || entry.zero() {
                continue;
            }
            if entry.large() {
                let placement = allocation.ok_or(Error::MissingAllocation)?;
                large_pte(entry, io, policy, placement)?;
                continue;
            }
            let segment = io.segment(entry.segment());
            let frame = segment.frame(entry).wrapping_add(policy.directory_bias);
            let aperture = pde_aperture(segment.directory_local);
            let alignment = if secondary { 0x100 } else { PAGE_BYTES };
            validate_pde_address(frame_address(frame)?, aperture, alignment)?;
        }
        if update.flags & 1 != 0 {
            break;
        }
    }
    let mut tracked = [false; 2];
    let n = u64::from(update.count - update.progress);
    for i in update.progress..update.count {
        let base = (update.start + i) as usize * 2;
        for (bank, seen) in tracked.iter_mut().enumerate() {
            let secondary = bank == 0;
            let entry = io.source(secondary, source_index(update, i));
            if !entry.valid() {
                io.store(base + bank, 0);
                continue;
            }
            if entry.zero() {
                if secondary {
                    io.store(base, SPARSE_PTE);
                } else {
                    io.store(base, SPARSE_PTE);
                    io.store(base + 1, 0);
                }
                continue;
            }
            if entry.large() {
                let placement = allocation.ok_or(Error::MissingAllocation)?;
                let pte = large_pte(entry, io, policy, placement)?;
                io.store(base, pte);
                if !secondary {
                    io.store(base + 1, 0);
                }
                continue;
            }
            let segment = io.segment(entry.segment());
            let frame = segment.frame(entry).wrapping_add(policy.directory_bias);
            let addr = frame_address(frame)?;
            let aperture = pde_aperture(segment.directory_local);
            if !*seen {
                io.track(addr, n * if secondary { 256 } else { 4096 });
                *seen = true;
            }
            let word = if secondary {
                encode_dual(Some((addr, aperture)), None)?.0
            } else {
                encode_dual(None, Some((addr, aperture)))?.1
            };
            io.store(base + bank, word);
        }
    }
    Ok(())
}

fn upper(update: Update, io: &mut impl Tables, policy: Policy) -> Result<(), Error> {
    for i in update.progress..update.count {
        let entry = io.source(false, source_index(update, i));
        if !entry.valid() || entry.zero() {
            continue;
        }
        let segment = io.segment(entry.segment());
        let frame = segment.frame(entry).wrapping_add(policy.directory_bias);
        validate_pde_address(
            frame_address(frame)?,
            pde_aperture(segment.directory_local),
            PAGE_BYTES,
        )?;
    }
    let mut tracked = false;
    for i in update.progress..update.count {
        let entry = io.source(false, source_index(update, i));
        let word = if !entry.valid() {
            0
        } else if entry.zero() {
            SPARSE_PTE
        } else {
            let segment = io.segment(entry.segment());
            let frame = segment.frame(entry).wrapping_add(policy.directory_bias);
            let addr = frame_address(frame)?;
            if !tracked {
                io.track(addr, u64::from(update.count - update.progress) << 12);
                tracked = true;
            }
            encode_single(addr, pde_aperture(segment.directory_local))?
        };
        io.store((update.start + i) as usize, word);
    }
    Ok(())
}

#[cfg(test)]
#[path = "pascal_wddm_tests.rs"]
mod tests;
