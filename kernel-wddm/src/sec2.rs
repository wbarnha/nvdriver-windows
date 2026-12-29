//! Kernel SEC2 HS-runner service adapters (Stage C live path, offline-tested).
//!
//! `KernelSec2Io` implements the runner traits over a `RegisterIo` BAR0
//! backend: the control `Io` timer/pause pair (QPC, 4 s deadline,
//! `KeStallExecutionProcessor`), the `gp106_sec2_tlb` flush/invalidate `Io`,
//! the `Retire` ownership transitions and `gp106_sec2_run::Services`. Stage C
//! has already allocated and uploaded the six-page address-space mapping and
//! HS image; `create_space` records those ownership stages and `map_image`
//! runs the PDB invalidation/flush publication chain. The real backend is
//! `MappedBar0`; host tests use a simulated register bus.

use crate::nt;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::gp106_sec2_control as control;
use nv_win_core::gpu::gp106_sec2_run::{Services, SpaceStages};
use nv_win_core::gpu::gp106_sec2_tlb;
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::mmu::gp106_sec2::Mapping;

const IO_ERROR: NvStatus = NvStatus(0xffff);
const DEADLINE_NS: u64 = 4_000_000_000;

fn qpc_ns() -> u64 {
    let mut frequency = 0i64;
    let ticks = unsafe { nt::KeQueryPerformanceCounter(&mut frequency) } as u64;
    let frequency = if frequency > 0 {
        frequency as u64
    } else {
        10_000_000
    };
    let secs = ticks / frequency;
    let rem = ticks % frequency;
    let frac = rem
        .checked_mul(1_000_000_000)
        .map_or(u64::MAX, |ns| ns / frequency);
    secs.saturating_mul(1_000_000_000).saturating_add(frac)
}

fn deadline_expired(started: u64) -> bool {
    qpc_ns().wrapping_sub(started) >= DEADLINE_NS
}

/// SEC2 runner I/O bound to one caller-owned six-page mapping.
pub(crate) struct KernelSec2Io<'a, R: RegisterIo> {
    io: &'a mut R,
    mapping: Mapping,
    uploaded: bool,
    stage_instance: bool,
    stage_space: bool,
    stage_pinned: bool,
    stage_mapped: bool,
}

impl<'a, R: RegisterIo> KernelSec2Io<'a, R> {
    /// `uploaded` must only be true after Stage C's
    /// `gp106_sec2_run::Services` image/page-table upload completed.
    pub(crate) fn new(io: &'a mut R, mapping: Mapping, uploaded: bool) -> Self {
        Self {
            io,
            mapping,
            uploaded,
            stage_instance: false,
            stage_space: false,
            stage_pinned: false,
            stage_mapped: false,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn retired(&self) -> bool {
        !self.stage_instance && !self.stage_space && !self.stage_pinned && !self.stage_mapped
    }

    fn reg_read(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.io.read32(offset).map_err(|_| IO_ERROR)
    }

    fn reg_write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.io.write32(offset, value).map_err(|_| IO_ERROR)
    }
}

impl<R: RegisterIo> RegisterIo for KernelSec2Io<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
}

impl<R: RegisterIo> control::Io for KernelSec2Io<'_, R> {
    type Timer = u64;

    fn timeout_start(&mut self) -> Result<Self::Timer, NvStatus> {
        Ok(qpc_ns())
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(if deadline_expired(*timer) {
            control::TIMEOUT
        } else {
            NvStatus::OK
        })
    }
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        if us != 0 {
            unsafe { nt::KeStallExecutionProcessor(us) };
        }
        Ok(())
    }
}

impl<R: RegisterIo> gp106_sec2_tlb::Io for KernelSec2Io<'_, R> {
    type Timer = u64;

    fn timeout_start(&mut self, _flags: u32) -> Result<Self::Timer, NvStatus> {
        Ok(qpc_ns())
    }
    fn timeout_check(&mut self, timer: &mut Self::Timer, _line: u32) -> Result<NvStatus, NvStatus> {
        Ok(if deadline_expired(*timer) {
            control::TIMEOUT
        } else {
            NvStatus::OK
        })
    }
    fn reset_thread_timeout(&mut self) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn flush_timeout_diagnostic(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl<R: RegisterIo> control::Retire for KernelSec2Io<'_, R> {
    fn unmap_image(&mut self) -> Result<(), NvStatus> {
        self.stage_mapped = false;
        Ok(())
    }
    fn unpin_space(&mut self) -> Result<(), NvStatus> {
        self.stage_pinned = false;
        Ok(())
    }
    fn destroy_space(&mut self) -> Result<(), NvStatus> {
        self.stage_space = false;
        Ok(())
    }
    fn release_instance(&mut self) -> Result<(), NvStatus> {
        self.stage_instance = false;
        Ok(())
    }
}

impl<R: RegisterIo> Services for KernelSec2Io<'_, R> {
    fn create_space(&mut self, acquired: &mut SpaceStages) -> Result<NvStatus, NvStatus> {
        // Stage C owns the instance, six page-table pages, HS image and
        // descriptor in DMA/FB storage; record the acquisition stages here so
        // the runner's State::finish retires them in reverse order.
        self.stage_instance = true;
        self.stage_space = true;
        self.stage_pinned = true;
        *acquired = SpaceStages {
            instance: true,
            space: true,
            pinned: true,
        };
        Ok(NvStatus::OK)
    }

    fn map_image(&mut self) -> Result<NvStatus, NvStatus> {
        if !self.uploaded {
            return Ok(NvStatus(0x40));
        }
        let mapping = self.mapping;
        match gp106_sec2_tlb::publish(self, &mapping) {
            Ok(_publication) => {
                // The native pre-flush timeout status does not skip
                // invalidation; publication completed, so the mapping is live.
                self.stage_mapped = true;
                Ok(NvStatus::OK)
            }
            Err(gp106_sec2_tlb::Error::Service(status)) => Err(status),
            Err(gp106_sec2_tlb::Error::Executed { status, .. }) => Ok(status),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/sec2.rs"]
mod tests;
