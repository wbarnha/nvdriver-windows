//! Kernel PMU transport I/O adapter (Stage D).
//!
//! Implements `pmu_ls_start::Io` and `pmu_fbq::Io` over a `RegisterIo` BAR0
//! backend and the shared PRAMIN window, following the Linux GP107 reference
//! `PmuIo`: instance/surface transfers go through the PRAMIN window, surface
//! address publication flushes the instance page and invalidates the GP100 PDB,
//! timeouts come from the performance counter with a 2 s deadline, and the
//! PMU gating feature words follow the GP107 reference (always re-applied).
//! For host tests the backend is a simulated PRAMIN register bus; the real
//! backend is `MappedBar0`. No caller may start the transport until the
//! previous Stage C receipts prove the ACR/SEC2 path owns the Falcon.

use crate::nt;
use core::sync::atomic::{fence, Ordering};
use nv_win_abi::NvStatus;
use nv_win_core::gpu::gp104_pmu_init;
use nv_win_core::gpu::gr_level::FuseDiagnostics;
use nv_win_core::gpu::pmu_events;
use nv_win_core::gpu::pmu_fbq;
use nv_win_core::gpu::pmu_irq_service as irq;
use nv_win_core::gpu::pmu_level;
use nv_win_core::gpu::pmu_ls_start;
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::mmu::pramin;

const IO_ERROR: NvStatus = NvStatus(0xffff);
const DEADLINE_NS: u64 = 2_000_000_000;
const BUS_FLUSH: u32 = 0x0007_0000;
const BUS_FLUSH_MASK: u32 = 3;
const INVALIDATE_STATUS: u32 = 0x0010_0c80;
const INVALIDATE_ADDR_LO: u32 = 0x0010_0cb8;
const INVALIDATE_ADDR_HI: u32 = 0x0010_0cec;
const INVALIDATE_TRIGGER: u32 = 0x0010_0cbc;
const INVALIDATE_READY_MASK: u32 = 0x00ff_0000;
const INVALIDATE_DONE: u32 = 0x0000_8000;
const INVALIDATE_TRIGGER_VALUE: u32 = 0x8000_0001;

struct Bus<'a, R>(&'a mut R);

impl<R: RegisterIo> pramin::Registers for Bus<'_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}

/// PMU I/O bound to one framebuffer placement and its seven-page instance
/// image. The caller owns the PRAMIN window serialization and the framebuffer
/// range; a failed PRAMIN transfer leaves the window pending recovery.
pub(crate) struct PmuIo<'a, 't, R: RegisterIo> {
    io: &'a mut R,
    window: pramin::Window,
    instance: u64,
    surface: u64,
    tables: &'t [u8],
}

impl<'a, 't, R: RegisterIo> PmuIo<'a, 't, R> {
    pub(crate) fn new(
        io: &'a mut R,
        framebuffer: &gp104_pmu_init::Framebuffer,
        tables: &'t [u8],
    ) -> Result<Self, NvStatus> {
        if tables.len() != gp104_pmu_init::INSTANCE_BYTES as usize
            || framebuffer
                .instance
                .checked_add(gp104_pmu_init::INSTANCE_BYTES)
                != Some(framebuffer.surface)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(Self {
            io,
            window: pramin::Window::new(),
            instance: framebuffer.instance,
            surface: framebuffer.surface,
            tables,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn surface_address(&self) -> u64 {
        self.surface
    }

    /// Restores the shared PRAMIN window after a failed transfer.
    #[allow(dead_code)]
    pub(crate) fn recover(&mut self) -> Result<(), NvStatus> {
        let mut bus = Bus(&mut *self.io);
        self.window.recover(&mut bus).map_err(|_| IO_ERROR)
    }

    fn reg_read(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.io.read32(offset).map_err(|_| IO_ERROR)
    }

    fn reg_write(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.io.write32(offset, value).map_err(|_| IO_ERROR)
    }

    fn fb_read(&mut self, address: u64, out: &mut [u8]) -> Result<(), NvStatus> {
        let mut bus = Bus(&mut *self.io);
        self.window
            .read(&mut bus, address, out)
            .map_err(|_| IO_ERROR)
    }

    fn fb_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), NvStatus> {
        let mut bus = Bus(&mut *self.io);
        self.window
            .write(&mut bus, address, bytes)
            .map_err(|_| IO_ERROR)
    }

    /// Writes instance image pages `start_page..end_page` to the framebuffer
    /// at `instance + start_page * 4 KiB`.
    fn write_table_pages(&mut self, start_page: usize, end_page: usize) -> Result<(), NvStatus> {
        if start_page >= end_page {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let offset = start_page
            .checked_mul(0x1000)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let end = end_page
            .checked_mul(0x1000)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let bytes = self
            .tables
            .get(offset..end)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let address = self
            .instance
            .checked_add(offset as u64)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        self.fb_write(address, bytes)
    }

    fn table_pages(&self) -> usize {
        self.tables.len() / 0x1000
    }

    fn wait_bits(&mut self, register: u32, mask: u32, set: bool) -> Result<(), NvStatus> {
        let mut timeout = pmu_ls_start::Io::timeout_start(self)?;
        loop {
            let value = self.reg_read(register)?;
            if (value & mask != 0) == set {
                return Ok(());
            }
            let status = pmu_ls_start::Io::timeout_check(self, &mut timeout, 0)?;
            if status != NvStatus::OK {
                return Err(status);
            }
            core::hint::spin_loop();
        }
    }

    /// Drains CPU writes through PRAMIN and waits for the GPU bus flush.
    fn flush_instance(&mut self) -> Result<(), NvStatus> {
        fence(Ordering::SeqCst);
        let mut word = [0u8; 4];
        self.fb_read(self.instance + 0x200, &mut word)?;
        self.reg_write(BUS_FLUSH, 1)?;
        self.wait_bits(BUS_FLUSH, BUS_FLUSH_MASK, false)
    }

    /// Invalidates the GP100 PDB after the root/directories are installed.
    fn invalidate_context_table(&mut self, root: u64) -> Result<(), NvStatus> {
        self.wait_bits(INVALIDATE_STATUS, INVALIDATE_READY_MASK, true)?;
        let pdb = root >> 8;
        self.reg_write(INVALIDATE_ADDR_LO, pdb as u32)?;
        self.reg_write(INVALIDATE_ADDR_HI, (pdb >> 32) as u32)?;
        self.reg_write(INVALIDATE_TRIGGER, INVALIDATE_TRIGGER_VALUE)?;
        self.wait_bits(INVALIDATE_STATUS, INVALIDATE_DONE, true)
    }
}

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

impl<R: RegisterIo> RegisterIo for PmuIo<'_, '_, R> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
}

impl<R: RegisterIo> FuseDiagnostics for PmuIo<'_, '_, R> {
    fn jtag_asserted(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl<R: RegisterIo> pmu_ls_start::Io for PmuIo<'_, '_, R> {
    type Timeout = u64;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        Ok(qpc_ns())
    }
    fn timeout_check(
        &mut self,
        started: &mut Self::Timeout,
        _line: u32,
    ) -> Result<NvStatus, NvStatus> {
        Ok(if deadline_expired(*started) {
            pmu_ls_start::TIMEOUT
        } else {
            NvStatus::OK
        })
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn feature_state(&mut self, feature: u32, engine: u32) -> Result<u32, NvStatus> {
        if engine == pmu_ls_start::PMU_ENGINE
            && matches!(
                feature,
                pmu_ls_start::FEATURE_FIRST | pmu_ls_start::FEATURE_SECOND
            )
        {
            Ok(0)
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }
    fn record_feature(&mut self, feature: u32, engine: u32, enabled: bool) -> Result<(), NvStatus> {
        if enabled
            && engine == pmu_ls_start::PMU_ENGINE
            && matches!(
                feature,
                pmu_ls_start::FEATURE_FIRST | pmu_ls_start::FEATURE_SECOND
            )
        {
            Ok(())
        } else {
            Err(NvStatus::NOT_SUPPORTED)
        }
    }
    fn vbios_slot_238(&mut self, _argument: u32) -> Result<u32, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn page_size(&mut self, memory: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        Ok(if memory == pmu_ls_start::Memory::Surface {
            NvStatus::OK
        } else {
            NvStatus::NOT_SUPPORTED
        })
    }
    fn address_space_map(
        &mut self,
        memory: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        if memory != pmu_ls_start::Memory::Surface {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        self.write_table_pages(1, 2)?;
        Ok(Ok(gp104_pmu_init::SURFACE_VA))
    }
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        self.write_table_pages(0, 1)?;
        Ok(NvStatus::OK)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.flush_instance()
    }
    fn surface_store_address(&mut self, address: u64) -> Result<bool, NvStatus> {
        if address != self.surface {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let pages = self.table_pages();
        self.write_table_pages(2, pages)?;
        self.flush_instance()?;
        let root = self
            .instance
            .checked_add(0x1000)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        self.invalidate_context_table(root)?;
        self.fb_write(
            self.surface + pmu_ls_start::SURFACE_ADDRESS_OFFSET,
            &address.to_le_bytes(),
        )?;
        self.flush_instance()?;
        Ok(true)
    }
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        pmu_level::clock_domain_13_khz(self, false, false)
    }
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        pmu_level::fuse_slot_150(self, false, false, true)
    }
    fn state_dump(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
}

impl<R: RegisterIo> pmu_fbq::Io for PmuIo<'_, '_, R> {
    type Timeout = u64;

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.reg_read(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.reg_write(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        if offset % 4 != 0
            || out.len() % 4 != 0
            || u64::from(offset) + out.len() as u64 > u64::from(gp104_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.fb_read(self.surface + u64::from(offset), out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        if offset % 4 != 0
            || bytes.len() % 4 != 0
            || u64::from(offset) + bytes.len() as u64 > u64::from(gp104_pmu_init::SURFACE_BYTES)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        self.fb_write(self.surface + u64::from(offset), bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.flush_instance()
    }
    fn timeout_start(&mut self) -> Result<Self::Timeout, NvStatus> {
        Ok(qpc_ns())
    }
    fn timeout_check(
        &mut self,
        started: &mut Self::Timeout,
        _line: u32,
    ) -> Result<NvStatus, NvStatus> {
        Ok(if deadline_expired(*started) {
            pmu_ls_start::TIMEOUT
        } else {
            NvStatus::OK
        })
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Ok(self.reg_read(irq::IRQSTAT)?
            & (irq::BIT_MESSAGE | irq::BIT_HALT | irq::BIT_EXTERNAL_ERROR)
            != 0)
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _begin: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn falcon_lookup(&mut self, _falcon: u32) -> Result<Option<bool>, NvStatus> {
        Err(NvStatus::NOT_SUPPORTED)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(qpc_ns() as u32)
    }
    fn event(
        &mut self,
        _handler: Option<&'static pmu_events::Handler>,
        _message: &[u8; pmu_fbq::MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn state_dump(&mut self, _kind: u32) -> Result<(), NvStatus> {
        Err(IO_ERROR)
    }
    fn halted(&mut self) -> Result<(), NvStatus> {
        Err(irq::INVALID_STATE)
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/pmu.rs"]
mod tests;
