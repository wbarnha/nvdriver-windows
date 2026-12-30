//! Kernel `gr_golden::Io` adapter for the gated Stage E GR bring-up.
//!
//! Reads/writes go straight to the live BAR0 mapping; an access failure is
//! latched and reported to the caller, while the core sequence sees an
//! all-ones/`0xbad*` fault word and fails closed. Delays use the Windows
//! kernel stall routine at PASSIVE_LEVEL.

use crate::pci::MappedBar0;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::gr_golden::Io;
use nv_win_core::gpu::registers::RegisterIo;

pub(crate) struct GrIo<'a> {
    bar0: &'a mut MappedBar0,
    error: Option<NvStatus>,
}

impl<'a> GrIo<'a> {
    pub(crate) fn new(bar0: &'a mut MappedBar0) -> Self {
        Self { bar0, error: None }
    }

    pub(crate) fn error(&self) -> Option<NvStatus> {
        self.error
    }

    fn latch(&mut self, error: NvStatus) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }
}

impl Io for GrIo<'_> {
    fn read32(&mut self, offset: u32) -> u32 {
        match RegisterIo::read32(&mut *self.bar0, offset) {
            Ok(value) => value,
            Err(error) => {
                self.latch(error);
                u32::MAX
            }
        }
    }

    fn read32_diag(&mut self, offset: u32) -> u32 {
        RegisterIo::read32(&mut *self.bar0, offset).unwrap_or(u32::MAX)
    }

    fn write32(&mut self, offset: u32, value: u32) {
        if let Err(error) = RegisterIo::write32(&mut *self.bar0, offset, value) {
            self.latch(error);
        }
    }

    fn delay_us(&mut self, microseconds: u32) {
        if microseconds != 0 {
            unsafe { crate::nt::KeStallExecutionProcessor(microseconds) };
        }
    }
}
