//! Real framebuffer/VRAM allocation owner for pre-GSP Pascal bring-up.
//!
//! `FbOwner` runs the reversible `vram::Probe::discover` selector sequence
//! (restoring the original WPR/VPR selectors) and builds the unpublished
//! `gp106_bootstrap::Heap` over usable VRAM minus the VGA and WPR protected
//! ranges. Allocations are opaque VRAM offsets/addresses (not host DMA
//! physical addresses) and must be released explicitly through the same
//! owner. The owner holds no hardware mappings; the caller drives PRAMIN for
//! CPU copies and guarantees the framebuffer is not otherwise owned.

use nv_win_abi::NvStatus;
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::mmu::gp106_bootstrap::{Allocation, Heap};
use nv_win_core::mmu::placement;
use nv_win_core::mmu::pramin;
use nv_win_core::mmu::vram;

pub(crate) const HEAP_SLOTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FbError {
    Probe(vram::Error),
    Recovery(vram::Error),
    Heap(placement::Error),
}

struct Regs<'a, R>(&'a mut R);

impl<R: RegisterIo> pramin::Registers for Regs<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}

/// Owned VRAM allocation token; dropping it does not release the range.
#[allow(dead_code)]
pub(crate) struct FbAllocation {
    inner: Option<Allocation>,
    address: u64,
    bytes: u64,
}

#[allow(dead_code)]
impl FbAllocation {
    pub(crate) const fn empty() -> Self {
        Self {
            inner: None,
            address: 0,
            bytes: 0,
        }
    }
    pub(crate) const fn address(&self) -> u64 {
        self.address
    }
    pub(crate) const fn bytes(&self) -> u64 {
        self.bytes
    }
    pub(crate) const fn is_held(&self) -> bool {
        self.inner.is_some()
    }
}

/// Unpublished VRAM heap owner built from live discovery facts.
pub(crate) struct FbOwner {
    heap: Heap<HEAP_SLOTS>,
    /// Discovered WPR/VPR protected ranges (the same ranges excluded from the
    /// heap) kept for the Stage F Windows-segment budget.
    protected: [Option<vram::Range>; 2],
}

impl FbOwner {
    /// All-zero-valid empty owner, used before Stage F publication and after
    /// teardown. It accepts no allocations.
    pub(crate) const fn empty() -> Self {
        Self {
            heap: Heap::empty(),
            protected: [None, None],
        }
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.heap.bytes() == 0
    }

    /// Reversible selector probe + heap creation. On a probe failure the
    /// original selectors are restored before returning; a failed restore is
    /// reported distinctly.
    pub(crate) fn discover<R: RegisterIo>(io: &mut R) -> Result<Self, FbError> {
        let mut regs = Regs(io);
        let mut probe = vram::Probe::new();
        let facts = match probe.discover(&mut regs) {
            Ok(facts) => facts,
            Err(error) => {
                return Err(match probe.recover(&mut regs) {
                    Ok(()) => FbError::Probe(error),
                    Err(recovery) => FbError::Recovery(recovery),
                });
            }
        };
        let protected = facts.protected();
        let heap = Heap::<HEAP_SLOTS>::new(facts).map_err(FbError::Heap)?;
        Ok(Self { heap, protected })
    }

    /// WPR/VPR protected ranges reported by the reversible selector discovery.
    /// Active VPR was already refused with `vram::Error::VprScrubRequired`, so
    /// a live owner only exposes existing WPR protected ranges here.
    pub(crate) const fn protected(&self) -> [Option<vram::Range>; 2] {
        self.protected
    }

    /// Removes an additional display/console reservation from the driver heap
    /// so later allocations cannot overlap it.
    pub(crate) fn exclude(&mut self, range: vram::Range) -> Result<(), FbError> {
        self.heap
            .exclude(range.start, range.end)
            .map_err(FbError::Heap)
    }

    pub(crate) fn allocate(&mut self, bytes: u64, alignment: u64) -> Result<FbAllocation, FbError> {
        let allocation = self
            .heap
            .allocate(bytes, alignment)
            .map_err(FbError::Heap)?;
        let address = allocation.address();
        let bytes = allocation.bytes();
        Ok(FbAllocation {
            inner: Some(allocation),
            address,
            bytes,
        })
    }

    /// Releases the lease's range back to the heap; calling it again is a
    /// no-op. A foreign/failed release leaves the lease untouched.
    pub(crate) fn release(&mut self, lease: &mut FbAllocation) -> Result<(), FbError> {
        let Some(allocation) = lease.inner.take() else {
            return Ok(());
        };
        match self.heap.release(allocation) {
            Ok(()) => Ok(()),
            Err((error, allocation)) => {
                lease.inner = Some(allocation);
                Err(FbError::Heap(error))
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn bytes(&self) -> u64 {
        self.heap.bytes()
    }

    #[allow(dead_code)]
    pub(crate) fn release_range(&mut self, address: u64, bytes: u64) -> Result<(), FbError> {
        self.heap
            .release_range(address, bytes)
            .map_err(FbError::Heap)
    }

    #[allow(dead_code)]
    pub(crate) fn free_ranges(&self) -> &[(u64, u64)] {
        self.heap.free_ranges()
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/fb.rs"]
mod tests;
