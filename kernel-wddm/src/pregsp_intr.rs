//! Pre-GSP Pascal hardware interrupt state, gated by `Trial\PreGspIntr`.
//!
//! The interrupt routine and `DxgkCbSynchronizeExecution` share one DIRQL
//! lock owned by Dxgkrnl. Every hardware enable/disable/re-arm runs in the
//! synchronous callback so it can never interleave with the top half. The
//! completion thread waits on this adapter's wake event (signaled from the
//! DPC) instead of fixed polling delays, while a small timeout remains as a
//! lost-edge fallback.

use crate::nt::{KEvent, KeInitializeEvent, KeSetEvent};
use core::cell::UnsafeCell;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use nv_win_core::gpu::gp102_nonstall::{IrqResult, Routing};
use nv_win_core::gpu::pre_gsp::intr_plan::{self, Bar0, Rearm, Table, Top};
use nv_win_core::gpu::MmioAccess;

pub(crate) const LOG_BUDGET: u32 = 64;

pub(crate) const C_IRQ: usize = 0;
pub(crate) const C_WAKE: usize = 1;
pub(crate) const C_HANDLED: usize = 2;
pub(crate) const C_SPURIOUS: usize = 3;
pub(crate) const C_BAD_MSG: usize = 4;
pub(crate) const C_SLOTS: usize = 5;
pub(crate) const C_PGRAPH: usize = 6;
pub(crate) const C_FECS: usize = 7;
pub(crate) const C_PMU: usize = 8;
pub(crate) const C_STUCK: usize = 9;
pub(crate) const C_FOREIGN: usize = 10;
pub(crate) const C_PARKED: usize = 11;
pub(crate) const C_FAILED: usize = 12;
pub(crate) const C_ENABLED: usize = 13;
pub(crate) const C_DISABLED: usize = 14;
pub(crate) const C_DEFERRED: usize = 15;
pub(crate) const COUNTERS: usize = 16;

/// `DxgkDdiInterruptRoutine`'s BAR0 view. A missing mapping or PRI/bus-fault
/// word latches `failed()` so the top half skips MSI re-arm and does not
/// mistake a bad read for a status register value.
pub(crate) struct RawBar0Io {
    bar: crate::pci::RawBar0,
    failed: bool,
}

impl RawBar0Io {
    pub(crate) fn new(bar: crate::pci::RawBar0) -> Self {
        Self { bar, failed: false }
    }
}

impl Bar0 for RawBar0Io {
    fn rd(&mut self, offset: u32) -> u32 {
        if !self.bar.contains32(offset) {
            self.failed = true;
            return u32::MAX;
        }
        let value = self.bar.read32(offset);
        if nv_win_core::gpu::bar0_poll::is_pri_fault_word(value) {
            self.failed = true;
        }
        value
    }

    fn wr(&mut self, offset: u32, value: u32) {
        if !self.bar.contains32(offset) {
            self.failed = true;
            return;
        }
        self.bar.write32(offset, value);
    }

    fn failed(&self) -> bool {
        self.failed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntrMode {
    None,
    Msi,
    Msix,
}

/// Decodes the PCI capability chain for MSI (`0x05`) and MSI-X (`0x11`).
/// Windows selects MSI-X when both are present, and the INF limits the
/// allocation to one message (vector 0). Only single-MSI needs the pre-Hopper
/// XVE re-arm write (`0x88704 = 0`).
pub(crate) fn pci_interrupt_mode(config: &[u8; 256]) -> IntrMode {
    let status = u16::from_le_bytes([config[6], config[7]]);
    if status & 0x0010 == 0 {
        return IntrMode::None;
    }
    let mut cap = usize::from(config[0x34] & !3);
    let mut msi = false;
    let mut msix = false;
    for _ in 0..48 {
        if cap < 0x40 || cap + 8 > 256 || cap & 3 != 0 {
            break;
        }
        match config[cap] {
            0x05 => msi = true,
            0x11 => msix = true,
            _ => {}
        }
        let next = usize::from(config[cap + 1] & !3);
        if next == 0 || next == cap {
            break;
        }
        cap = next;
    }
    if msix {
        IntrMode::Msix
    } else if msi {
        IntrMode::Msi
    } else {
        IntrMode::None
    }
}

pub(crate) fn rearm_for(config: &[u8; 256]) -> Rearm {
    match pci_interrupt_mode(config) {
        IntrMode::Msi => Rearm::Msi,
        _ => Rearm::None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogSnapshot {
    pub(crate) flags: u32,
    pub(crate) slots: u32,
    pub(crate) stuck: u32,
    pub(crate) foreign: u32,
    pub(crate) parked: u32,
    pub(crate) pgraph: u32,
    pub(crate) pgraph_after: u32,
    pub(crate) fecs_host: u32,
    pub(crate) fecs_falcon: u32,
    pub(crate) gpccs_falcon: u32,
    pub(crate) pmu_status: u32,
    pub(crate) pmu_pending: u32,
}

/// One adapter's pre-GSP interrupt state. Zero-valid in the cleared adapter
/// allocation; `open` initializes the event once per adapter.
pub(crate) struct State {
    live: AtomicBool,
    closed: AtomicBool,
    armed: AtomicBool,
    configured: AtomicBool,
    fired: AtomicU32,
    parked: AtomicU32,
    wake: UnsafeCell<KEvent>,
    wake_ready: AtomicBool,
    table: UnsafeCell<Table>,
    rearm: AtomicU32,
    enable_error: AtomicU32,
    counters: [AtomicU32; COUNTERS],
    log_flags: AtomicU32,
    log_budget: AtomicU32,
    log_slots: AtomicU32,
    log_stuck: AtomicU32,
    log_foreign: AtomicU32,
    log_parked: AtomicU32,
    log_pgraph: AtomicU32,
    log_pgraph_after: AtomicU32,
    log_fecs_host: AtomicU32,
    log_fecs_falcon: AtomicU32,
    log_gpccs_falcon: AtomicU32,
    log_pmu_status: AtomicU32,
    log_pmu_pending: AtomicU32,
}

// SAFETY: atomics, plus one dispatcher event and a table only mutated by
// `configure` before `live`, both serialized by the adapter lifecycle.
unsafe impl Sync for State {}

impl State {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn new() -> Self {
        Self {
            live: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            configured: AtomicBool::new(false),
            fired: AtomicU32::new(0),
            parked: AtomicU32::new(0),
            wake: UnsafeCell::new(KEvent::zeroed()),
            wake_ready: AtomicBool::new(false),
            table: UnsafeCell::new(Table::EMPTY),
            rearm: AtomicU32::new(0),
            enable_error: AtomicU32::new(0),
            counters: [const { AtomicU32::new(0) }; COUNTERS],
            log_flags: AtomicU32::new(0),
            log_budget: AtomicU32::new(LOG_BUDGET),
            log_slots: AtomicU32::new(0),
            log_stuck: AtomicU32::new(0),
            log_foreign: AtomicU32::new(0),
            log_parked: AtomicU32::new(0),
            log_pgraph: AtomicU32::new(0),
            log_pgraph_after: AtomicU32::new(0),
            log_fecs_host: AtomicU32::new(0),
            log_fecs_falcon: AtomicU32::new(0),
            log_gpccs_falcon: AtomicU32::new(0),
            log_pmu_status: AtomicU32::new(0),
            log_pmu_pending: AtomicU32::new(0),
        }
    }

    /// Device start, before the completion thread exists.
    ///
    /// # Safety
    /// PASSIVE_LEVEL; `self` stays in place until the adapter is freed.
    pub(crate) unsafe fn open(&self) {
        if !self.wake_ready.load(Ordering::Acquire) {
            // SynchronizationEvent, not signaled (same contract as GSP intr).
            unsafe { KeInitializeEvent(self.wake.get(), 1, 0) };
            self.wake_ready.store(true, Ordering::Release);
        }
        self.live.store(false, Ordering::Release);
        self.closed.store(false, Ordering::SeqCst);
        self.armed.store(false, Ordering::SeqCst);
        self.configured.store(false, Ordering::Release);
        self.fired.store(0, Ordering::Release);
        self.parked.store(0, Ordering::Release);
        self.rearm.store(0, Ordering::Release);
        self.enable_error.store(0, Ordering::Release);
        self.log_flags.store(0, Ordering::Release);
        self.log_budget.store(LOG_BUDGET, Ordering::Release);
        for counter in &self.counters {
            counter.store(0, Ordering::Relaxed);
        }
    }

    /// Builds and stores the routing table before publication starts the
    /// completion thread.
    pub(crate) fn configure(&self, routing: Routing, rearm: Rearm) -> Result<(), u32> {
        if self.configured.load(Ordering::Acquire) || self.live.load(Ordering::Acquire) {
            return Err(0x20);
        }
        let table = unsafe { &mut *self.table.get() };
        table.fill(routing).map_err(|error| error.detail())?;
        self.rearm.store(rearm.code(), Ordering::Release);
        self.configured.store(true, Ordering::Release);
        Ok(())
    }

    /// Device stop/remove: withdraw everything and refuse a late enable.
    pub(crate) fn reset(&self) {
        self.live.store(false, Ordering::Release);
        self.configured.store(false, Ordering::Release);
        self.closed.store(true, Ordering::SeqCst);
        self.armed.store(false, Ordering::SeqCst);
        self.fired.store(0, Ordering::Release);
        self.parked.store(0, Ordering::Release);
    }

    pub(crate) fn ready(&self) -> bool {
        self.configured.load(Ordering::Acquire)
    }

    pub(crate) fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }

    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Device stop: no enable from here on. Returns whether a tree may have
    /// been enabled and must be masked under the interrupt lock.
    pub(crate) fn close(&self) -> bool {
        self.closed.store(true, Ordering::SeqCst);
        self.armed.load(Ordering::SeqCst)
    }

    pub(crate) fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }

    pub(crate) fn parked(&self) -> u32 {
        self.parked.load(Ordering::Acquire)
    }

    pub(crate) fn enable_error(&self) -> u32 {
        self.enable_error.load(Ordering::Relaxed)
    }

    pub(crate) fn rearm_mode(&self) -> Rearm {
        if self.rearm.load(Ordering::Relaxed) == 1 {
            Rearm::Msi
        } else {
            Rearm::None
        }
    }

    pub(crate) fn wake_event(&self) -> *mut KEvent {
        if self.wake_ready.load(Ordering::Acquire) {
            self.wake.get()
        } else {
            null_mut()
        }
    }

    fn table(&self) -> &Table {
        unsafe { &*self.table.get() }
    }

    pub(crate) fn nonstall_mask(&self) -> u32 {
        self.table().nonstall_mask()
    }

    pub(crate) fn stall_mask(&self) -> u32 {
        self.table().stall_mask()
    }

    pub(crate) fn ce_mask(&self) -> u32 {
        self.table().ce_mask()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn gr_bit(&self) -> u32 {
        self.table().routing().gr_bit
    }

    pub(crate) fn vector_mask(&self) -> u32 {
        self.table().vector_mask()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn counter(&self, index: usize) -> u32 {
        self.counters[index].load(Ordering::Relaxed)
    }

    /// DIRQL, under the interrupt lock. Writes the source/PMC enables and
    /// marks the state live only on success.
    pub(crate) fn enable_hw(&self, io: &mut impl Bar0) -> bool {
        if self.closed.load(Ordering::SeqCst) || !self.configured.load(Ordering::Acquire) {
            self.enable_error.store(0x10, Ordering::Relaxed);
            return false;
        }
        // Inside the synchronized callback no interrupt routine can run, so
        // publishing live before the writes lets a pending edge be serviced
        // as soon as the lock is released; a failed enable rolls it back.
        self.live.store(true, Ordering::Release);
        match intr_plan::enable(io, self.table(), self.rearm_mode()) {
            Ok(()) => {
                self.enable_error.store(0, Ordering::Relaxed);
                self.counters[C_ENABLED].fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(error) => {
                self.live.store(false, Ordering::Release);
                self.enable_error.store(error.detail(), Ordering::Relaxed);
                false
            }
        }
    }

    /// DIRQL, under the interrupt lock. Masks PMC/source enables and clears
    /// the owned pending source bits.
    pub(crate) fn mask_hw(&self, io: &mut impl Bar0) {
        if self.live.swap(false, Ordering::AcqRel) {
            intr_plan::disable(io, self.table());
            self.counters[C_DISABLED].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// DIRQL, under the interrupt lock. Retries parked stall bits.
    pub(crate) fn rearm_hw(&self, io: &mut impl Bar0) -> u32 {
        if !self.live.load(Ordering::Acquire) || self.closed.load(Ordering::SeqCst) {
            return self.parked.load(Ordering::Acquire);
        }
        let parked = self.parked.load(Ordering::Acquire);
        if parked == 0 {
            return 0;
        }
        let (_, remaining) = intr_plan::rearm_parked(io, self.table(), parked);
        self.parked.store(remaining, Ordering::Release);
        remaining
    }

    fn note_log(&self, top: &Top) {
        self.log_slots.store(top.slots, Ordering::Relaxed);
        self.log_stuck
            .store(top.stuck | top.stuck_stall, Ordering::Relaxed);
        self.log_foreign.store(top.foreign, Ordering::Relaxed);
        self.log_parked.store(top.parked, Ordering::Relaxed);
        self.log_pgraph.store(top.pgraph, Ordering::Relaxed);
        self.log_pgraph_after
            .store(top.pgraph_after, Ordering::Relaxed);
        self.log_fecs_host.store(top.fecs_host, Ordering::Relaxed);
        self.log_fecs_falcon
            .store(top.fecs_falcon, Ordering::Relaxed);
        self.log_gpccs_falcon
            .store(top.gpccs_falcon, Ordering::Relaxed);
        self.log_pmu_status.store(top.pmu_status, Ordering::Relaxed);
        self.log_pmu_pending
            .store(top.pmu_pending, Ordering::Relaxed);
        self.log_flags.fetch_or(top.events(), Ordering::Release);
    }

    /// DIRQL. Services one message number; returns the decoded action.
    pub(crate) fn service(&self, io: &mut impl Bar0, message_number: u32) -> IrqResult {
        if !self.live.load(Ordering::Acquire) {
            return IrqResult::None;
        }
        self.counters[C_IRQ].fetch_add(1, Ordering::Relaxed);
        let table = self.table();
        let accepted = table.accepts(message_number);
        let (top, action) =
            intr_plan::service_top(io, table, message_number, true, self.rearm_mode());
        match (accepted, action) {
            (false, _) => {
                self.counters[C_BAD_MSG].fetch_add(1, Ordering::Relaxed);
            }
            (true, IrqResult::None) => {
                self.counters[C_SPURIOUS].fetch_add(1, Ordering::Relaxed);
            }
            (true, IrqResult::Handled) => {
                self.counters[C_HANDLED].fetch_add(1, Ordering::Relaxed);
            }
            (true, IrqResult::WakeThread) => {
                self.counters[C_WAKE].fetch_add(1, Ordering::Relaxed);
            }
        }
        if top.slots != 0 {
            self.counters[C_SLOTS].fetch_add(1, Ordering::Relaxed);
        }
        if top.gr_stall || top.pgraph != 0 {
            self.counters[C_PGRAPH].fetch_add(1, Ordering::Relaxed);
        }
        if top.fecs_host != 0 || top.fecs_falcon != 0 || top.gpccs_falcon != 0 {
            self.counters[C_FECS].fetch_add(1, Ordering::Relaxed);
        }
        if top.pmu_pending != 0 || top.pmu_stall {
            self.counters[C_PMU].fetch_add(1, Ordering::Relaxed);
        }
        if top.stuck != 0 || top.stuck_stall != 0 {
            self.counters[C_STUCK].fetch_add(1, Ordering::Relaxed);
        }
        if top.foreign != 0 {
            self.counters[C_FOREIGN].fetch_add(1, Ordering::Relaxed);
        }
        if top.parked != 0 {
            self.counters[C_PARKED].fetch_add(1, Ordering::Relaxed);
            self.parked.fetch_or(top.parked, Ordering::AcqRel);
        }
        if top.bar0_failed {
            self.counters[C_FAILED].fetch_add(1, Ordering::Relaxed);
        }
        if action != IrqResult::None {
            self.note_log(&top);
            self.fired.store(1, Ordering::Release);
        }
        action
    }

    /// DISPATCH_LEVEL, from `DxgkDdiDpcRoutine`: wakes the completion thread
    /// when the interrupt routine recorded work.
    pub(crate) fn deferred(&self) {
        if self.fired.swap(0, Ordering::AcqRel) != 0 {
            self.counters[C_DEFERRED].fetch_add(1, Ordering::Relaxed);
            if self.wake_ready.load(Ordering::Acquire) {
                // SAFETY: initialized, resident in the adapter context.
                unsafe { KeSetEvent(self.wake.get(), 0, 0) };
            }
        }
    }

    /// PASSIVE_LEVEL, completion thread: takes the latest top-half snapshot
    /// for klog reporting, capped per start so a storm cannot flood the log.
    pub(crate) fn take_log(&self) -> Option<LogSnapshot> {
        let flags = self.log_flags.swap(0, Ordering::AcqRel);
        if flags == 0 {
            return None;
        }
        let budget = self.log_budget.load(Ordering::Relaxed);
        if budget == 0 {
            return None;
        }
        self.log_budget.store(budget - 1, Ordering::Relaxed);
        Some(LogSnapshot {
            flags,
            slots: self.log_slots.load(Ordering::Relaxed),
            stuck: self.log_stuck.load(Ordering::Relaxed),
            foreign: self.log_foreign.load(Ordering::Relaxed),
            parked: self.log_parked.load(Ordering::Relaxed),
            pgraph: self.log_pgraph.load(Ordering::Relaxed),
            pgraph_after: self.log_pgraph_after.load(Ordering::Relaxed),
            fecs_host: self.log_fecs_host.load(Ordering::Relaxed),
            fecs_falcon: self.log_fecs_falcon.load(Ordering::Relaxed),
            gpccs_falcon: self.log_gpccs_falcon.load(Ordering::Relaxed),
            pmu_status: self.log_pmu_status.load(Ordering::Relaxed),
            pmu_pending: self.log_pmu_pending.load(Ordering::Relaxed),
        })
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/pregsp_intr.rs"]
mod tests;
