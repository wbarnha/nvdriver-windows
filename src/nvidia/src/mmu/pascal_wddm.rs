//! Pascal GMMU v2 backing for the pre-GSP WDDM CPU page-table update path.
//!
//! The WDDM contract keeps the 47-bit four-level CPU-virtual layout used by
//! the existing miniport (`leaf`, dual `PD0`, `PD1`, root `PD2`). Pascal
//! hardware walks a `PDE3` root first, so a 4 KiB root shim page points entry
//! zero at the WDDM root table (`PDE2`) and every lower table uses the Pascal
//! v2 encoding from `legacy_hal::mmu_v2_pascal`. No hardware is touched here.

#![forbid(unsafe_code)]

use super::update::{Entry, Level, Placement, Policy, Tables, Update, Written};
use crate::gpu::legacy_hal::mmu_v2_pascal::{
    self, Aperture as PdeAperture, PdeMultiParams, PdeSingleParams, PteAperture, PteParams,
};

/// `DXGK_GPUMMUCAPS` flags for the pre-GSP Pascal CPU path: read-only, zero
/// PTE, explicit invalidation, cache-coherent, 64 KiB dual PTE. Large (2 MiB)
/// pages stay disabled until the Pascal big-page encoding is derived.
pub const CAPS_FLAGS: u32 = 0x9d;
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
const PAGE_BYTES: u64 = 4096;
const SPARSE_PTE: u64 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Capacity, alignment or physical-address range is invalid.
    Bounds,
    /// A large-page update needs a placement, as on the v3 writer.
    MissingAllocation,
    /// Encoding not derived for the pre-GSP Pascal path (2 MiB pages or
    /// expanded dual-PDE banks).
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
    // Reject large entries and invalid child addresses before touching memory.
    for i in update.progress..update.count {
        let index = source_index(update, i);
        for secondary in [true, false] {
            let entry = io.source(secondary, index);
            if !entry.valid() || entry.zero() {
                continue;
            }
            if entry.large() {
                return Err(if allocation.is_none() {
                    Error::MissingAllocation
                } else {
                    Error::Unsupported
                });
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
