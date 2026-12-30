//! PCIe BAR0/BAR1 resource translation and volatile MMIO implementation of `nv_win_core::gpu::MmioAccess`.

pub(crate) mod bus;
pub(crate) mod resources;
use crate::nt::{MmMapIoSpace, MmUnmapIoSpace, Pvoid};
use core::sync::atomic::{AtomicBool, Ordering};
use nv_win_abi::wddm::PciResourceBar;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::gpu::MmioAccess;

/// The adapter's surprise removal flag, consulted before every access of a
/// mapping. Once it is set a read returns all ones, as from an absent PCIe
/// function, and a write is dropped, both without touching the bus. A path
/// that is already running when the device goes therefore stops at its next
/// access, at any IRQL and with no lock. The single access that has passed
/// the check at that moment is not recalled.
#[derive(Clone, Copy)]
pub(crate) struct Presence(*const AtomicBool);

impl Presence {
    /// A mapping that no adapter owns yet.
    pub(crate) const UNBOUND: Self = Self(core::ptr::null());

    /// # Safety
    /// `removed` outlives every mapping and copy that holds this value.
    pub(crate) unsafe fn of(removed: *const AtomicBool) -> Self {
        Self(removed)
    }

    pub(crate) fn gone(self) -> bool {
        // SAFETY: null, or live by the contract of `of`.
        unsafe { self.0.as_ref() }.is_some_and(|removed| removed.load(Ordering::Acquire))
    }
}

/// Uncached BAR0 MMIO mapping owned by `WddmAdapterContext`.
pub struct MappedBar0 {
    base: *mut u8,
    size: usize,
    secondary: Pvoid,
    secondary_size: usize,
    presence: Presence,
}

impl MappedBar0 {
    /// Binds the mapping to the removal flag of its adapter.
    pub(crate) fn bind_presence(&mut self, presence: Presence) {
        self.presence = presence;
    }

    pub(crate) fn presence(&self) -> Presence {
        self.presence
    }

    /// Whether the word is mapped and the device is present.
    pub(crate) fn contains32(&self, offset: u32) -> bool {
        !self.base.is_null()
            && !self.presence.gone()
            && (offset as usize)
                .checked_add(4)
                .is_some_and(|end| end <= self.size)
    }
    pub const fn unmapped() -> Self {
        Self {
            base: core::ptr::null_mut(),
            size: 0,
            secondary: core::ptr::null_mut(),
            secondary_size: 0,
            presence: Presence::UNBOUND,
        }
    }

    /// A second handle to the register mapping, for a firmware call made
    /// by a path that holds only a shared reference to the adapter. Base and
    /// length are read through a raw pointer, so no reference to the
    /// adapter's `MappedBar0` is formed, shared or exclusive. The handle
    /// does not own the mapping (it must not be unmapped) and carries no
    /// second range.
    ///
    /// # Safety
    /// `map` points to a live `MappedBar0` whose `base` and `size` are not
    /// being written: they change only in StartDevice before the adapter
    /// is published and in StopDevice after its users have drained. The
    /// handle is not used after the mapping is released.
    pub(crate) unsafe fn registers(map: *const MappedBar0) -> Self {
        unsafe {
            Self {
                base: (&raw const (*map).base).read(),
                size: (&raw const (*map).size).read(),
                presence: (&raw const (*map).presence).read(),
                ..Self::unmapped()
            }
        }
    }

    /// # Safety
    /// The caller owns this translated memory range at PASSIVE_LEVEL
    /// until unmap. 1419368B0 uses its entire length noncached.
    pub unsafe fn map(bar: PciResourceBar) -> Option<Self> {
        const NONCACHED: u32 = 0;
        let map_len = valid_length(bar.physical_address, bar.size)?;
        let va = unsafe { MmMapIoSpace(bar.physical_address, map_len, NONCACHED) };
        if va.is_null() {
            return None;
        }
        Some(Self {
            base: va.cast(),
            size: map_len,
            ..Self::unmapped()
        })
    }

    /// # Safety
    /// StartDevice owns both translated memory ranges. A failed second
    /// map leaves the first owned until common StartDevice cleanup.
    pub(crate) unsafe fn map_ranges(
        &mut self,
        first: PciResourceBar,
        second: PciResourceBar,
        limit: u64,
    ) -> bool {
        if !self.base.is_null() || !self.secondary.is_null() {
            return false;
        }
        let Some(first) = (unsafe { Self::map(first) }) else {
            return false;
        };
        *self = first;
        let length = second.size.min(limit);
        if length == 0 {
            return true;
        }
        let Some(n) = valid_length(second.physical_address, length) else {
            return false;
        };
        const WRITE_COMBINED: u32 = 2;
        let ptr = unsafe { MmMapIoSpace(second.physical_address, n, WRITE_COMBINED) };
        if ptr.is_null() {
            return false;
        }
        self.secondary = ptr;
        self.secondary_size = n;
        true
    }

    /// # Safety
    /// Exclusive owner, after quiescing all users. 141937530 releases
    /// the optional second mapping before the register mapping.
    pub unsafe fn unmap(&mut self) {
        if !self.secondary.is_null() {
            unsafe { MmUnmapIoSpace(self.secondary, self.secondary_size) };
            self.secondary = core::ptr::null_mut();
            self.secondary_size = 0;
        }
        if !self.base.is_null() && self.size != 0 {
            unsafe { MmUnmapIoSpace(self.base.cast(), self.size) };
            self.base = core::ptr::null_mut();
            self.size = 0;
        }
    }
}

fn valid_length(base: u64, len: u64) -> Option<usize> {
    base.checked_add(len.checked_sub(1)?)?;
    (base != 0 && len <= isize::MAX as u64).then_some(len as usize)
}

/// The register mapping by value: base and length read through a raw
/// pointer, so no reference to the adapter's `MappedBar0` is formed. For a
/// reader that holds none of the locks under which other paths borrow that
/// field. Valid until the mapping is released; the holder must be counted
/// by a guard that StopDevice drains first.
#[derive(Clone, Copy)]
pub(crate) struct RawBar0 {
    base: *mut u8,
    size: usize,
    presence: Presence,
}

impl RawBar0 {
    /// # Safety
    /// `map` points to a live `MappedBar0` whose `base` and `size` are not
    /// being written: they change only in StartDevice before the adapter
    /// is published and in StopDevice after its users have drained.
    pub(crate) unsafe fn of(map: *const MappedBar0) -> Self {
        unsafe {
            Self {
                base: (&raw const (*map).base).read(),
                size: (&raw const (*map).size).read(),
                presence: (&raw const (*map).presence).read(),
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        if self.base.is_null() {
            0
        } else {
            self.size
        }
    }

    pub(crate) fn contains32(&self, offset: u32) -> bool {
        self.at(offset).is_some()
    }

    fn at(&self, offset: u32) -> Option<*mut u32> {
        let off = offset as usize;
        if self.base.is_null()
            || self.presence.gone()
            || off.checked_add(4).is_none_or(|end| end > self.size)
        {
            return None;
        }
        // SAFETY: inside the mapping.
        Some(unsafe { self.base.add(off).cast::<u32>() })
    }
}

/// A mapped register word. Aligned accesses use one volatile 32-bit load/store;
/// an unaligned offset (only reachable through the generic host fixture) is
/// performed bytewise so the volatile pointer precondition is never violated.
#[inline]
fn read_word(base: *mut u8, off: usize) -> u32 {
    #[cfg(test)]
    crate::host::device_access();
    if off & 3 == 0 {
        // SAFETY: caller checked `[off, off + 4)` inside the mapping.
        unsafe { core::ptr::read_volatile(base.add(off).cast::<u32>()) }
    } else {
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            // SAFETY: caller checked the four-byte range inside the mapping.
            *byte = unsafe { core::ptr::read_volatile(base.add(off + index)) };
        }
        u32::from_le_bytes(bytes)
    }
}

#[inline]
fn write_word(base: *mut u8, off: usize, value: u32) {
    #[cfg(test)]
    crate::host::device_access();
    if off & 3 == 0 {
        // SAFETY: caller checked `[off, off + 4)` inside the mapping.
        unsafe { core::ptr::write_volatile(base.add(off).cast::<u32>(), value) }
    } else {
        for (index, byte) in value.to_le_bytes().into_iter().enumerate() {
            // SAFETY: caller checked the four-byte range inside the mapping.
            unsafe { core::ptr::write_volatile(base.add(off + index), byte) };
        }
    }
}

impl MmioAccess for RawBar0 {
    fn read32(&self, offset: u32) -> u32 {
        if self.at(offset).is_none() {
            return u32::MAX;
        }
        read_word(self.base, offset as usize)
    }

    fn write32(&mut self, offset: u32, value: u32) {
        if self.at(offset).is_some() {
            write_word(self.base, offset as usize, value);
        }
    }
}

impl MmioAccess for MappedBar0 {
    fn read32(&self, offset: u32) -> u32 {
        if !self.contains32(offset) {
            return u32::MAX;
        }
        let value = read_word(self.base, offset as usize);
        // Host mock: the GPU bus-flush register is self-clearing on hardware;
        // the read following the store completes the posted flush.
        #[cfg(test)]
        if offset == 0x0007_0000 && value == 1 {
            return 0;
        }
        value
    }

    fn write32(&mut self, offset: u32, value: u32) {
        if self.contains32(offset) {
            write_word(self.base, offset as usize, value);
        }
    }
}

/// Fallible BAR0 register access for the hardware-core state machines
/// (`acr_load`, `gp106_acr`, `wpr_blob`, `gp106_upload`, ...). Offsets outside
/// the mapped BAR0 range fail with `NV_ERR_INVALID_ARGUMENT` instead of reading
/// or writing outside the mapping; in-range values are passed through unchanged
/// (unreadable hardware words such as `0xffffffff`/`0xbadf....` are the
/// caller's to interpret).
impl RegisterIo for MappedBar0 {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if !self.contains32(offset) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(MmioAccess::read32(self, offset))
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        if !self.contains32(offset) {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        MmioAccess::write32(self, offset, value);
        Ok(())
    }
}
