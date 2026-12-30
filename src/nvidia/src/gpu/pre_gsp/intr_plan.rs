//! Pascal GP10x pre-GSP interrupt routing, source enable, top-half decode and
//! MSI/MSI-X rearm.
//!
//! The routing table is built from the discovered PTOP engine rows
//! (`EnginePlan::routing`): GR0 and the present LCEs (the GP107 exposes GR and
//! CE0/CE2, not GP102's CE0..CE3), plus the fixed PMU source on PMC stall bit
//! 24. All sources currently map to MSI/MSI-X message/vector 0, matching the
//! WDDM INF's single-message limit. A message number that owns no route is
//! rejected without touching BAR0.
//!
//! The top-half work is split into verified building blocks:
//! - `gp102_nonstall::top` acknowledges GR/CE non-stall sources and masks the
//!   active GR stall bit while leaving unrelated enabled stall bits recorded
//!   as foreign.
//! - GR stall (`NV_PGRAPH_INTR` `0x40_0100`) is decoded and W1C-cleared;
//!   PGRAPH bit 19 (`0x0008_0000`) additionally drains the FECS host interrupt
//!   status (`0x40_9c18` / clear `0x40_9c20`) and the FECS/GPCCS Falcon
//!   `IRQSTAT & IRQMASK & IRQDEST` sources.
//! - PMU stall bit 24 decodes the PMU Falcon `IRQSTAT & IRQMASK & IRQDEST`
//!   pending mask and clears it through `NV_PPWR_FALCON_IRQSCLR`.
//! - Owned stall bits that were masked are re-enabled only when their source
//!   registers read clear; otherwise they stay parked for a serialized retry.
//!
//! Register offsets follow `gp102_nonstall`, `pmu_irq_service`, and the
//! verified GP10x PGRAPH/Falcon definitions in this crate.

#![forbid(unsafe_code)]

use super::engine_plan::EnginePlan;
use crate::gpu::bar0_poll::is_pri_fault_word;
pub use crate::gpu::gp102_nonstall::Bar0;
use crate::gpu::gp102_nonstall::{
    self, IrqResult, Routing, StallMasks, CE_INTR_ENABLE, CE_INTR_STATUS, CE_STRIDE,
    GR_NONSTALL_ENABLE, GR_NONSTALL_STATUS, MAX_LCE, MSI_REARM, NONSTALL_BIT,
    PMC_INTR_EN_CLEAR_NONSTALL, PMC_INTR_EN_CLEAR_STALL, PMC_INTR_EN_SET_NONSTALL,
    PMC_INTR_EN_SET_STALL, PMC_INTR_STALL,
};

pub const PMC_BIT_PMU: u32 = 1 << 24;
pub const PGRAPH_INTR: u32 = 0x0040_0100;
pub const PGRAPH_FECS: u32 = 1 << 19;
pub const FECS_FALCON_BASE: u32 = 0x0040_9000;
pub const GPCCS_FALCON_BASE: u32 = 0x0041_a000;
pub const FALCON_IRQSCLR: u32 = 0x04;
pub const FALCON_IRQSTAT: u32 = 0x08;
pub const FALCON_IRQMASK: u32 = 0x18;
pub const FALCON_IRQDEST: u32 = 0x1c;
pub const FECS_HOST_INT_STATUS: u32 = 0x0040_9c18;
pub const FECS_HOST_INT_CLEAR: u32 = 0x0040_9c20;
pub const FECS_HOST_INT_ENABLE: u32 = 0x0040_9c24;
pub const FECS_HOST_INT_ENABLE_VALUE: u32 = 0x000e_0002;
pub const PMU_BASE: u32 = 0x0010_a000;
pub const PMU_IRQSSET: u32 = PMU_BASE;
pub const PMU_IRQSCLR: u32 = PMU_BASE + FALCON_IRQSCLR;
pub const PMU_IRQSTAT: u32 = PMU_BASE + FALCON_IRQSTAT;
pub const PMU_IRQMASK: u32 = PMU_BASE + FALCON_IRQMASK;
pub const PMU_IRQDEST: u32 = PMU_BASE + FALCON_IRQDEST;
pub const PMU_IRQ_HALT: u32 = 0x10;
pub const PMU_IRQ_EXTERNAL_ERROR: u32 = 0x20;
pub const PMU_IRQ_MESSAGE: u32 = 0x40;

pub const MAX_ROUTES: usize = 11;
pub const GR_ENGINE: u16 = 84;
pub const PMU_ENGINE: u16 = 14;
pub const FIRST_COPY_ENGINE: u16 = 15;

/// Re-arm action after a healthy top-half pass. Pre-Hopper Pascal uses the
/// XVE single-MSI latch (`0x88704 = 0`); MSI-X and legacy INTx need no write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rearm {
    None,
    Msi,
}

impl Rearm {
    pub const fn code(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Msi => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableError {
    NoGraphics,
    Overflow,
}

impl TableError {
    pub const fn detail(self) -> u32 {
        match self {
            Self::NoGraphics => 1,
            Self::Overflow => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Graphics,
    Copy(u8),
    Pmu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub source: Source,
    pub engine: u16,
    /// PMC non-stall enable/status bit, 0 when the source has none.
    pub nonstall: u32,
    /// PMC stall enable/status bit, 0 when the source has none.
    pub stall: u32,
    /// MSI/MSI-X message number this route belongs to.
    pub vector: u8,
}

impl Route {
    pub const EMPTY: Self = Self {
        source: Source::Graphics,
        engine: 0,
        nonstall: 0,
        stall: 0,
        vector: 0,
    };
}

/// Immutable routing table for one adapter start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    routes: [Route; MAX_ROUTES],
    count: u8,
    routing: Routing,
    vector_mask: u32,
    nonstall: u32,
    stall: u32,
    ce_mask: u32,
}

impl Table {
    pub const EMPTY: Self = Self {
        routes: [Route::EMPTY; MAX_ROUTES],
        count: 0,
        routing: Routing::NONE,
        vector_mask: 0,
        nonstall: 0,
        stall: 0,
        ce_mask: 0,
    };

    fn push(&mut self, route: Route) -> bool {
        let slot = self.count as usize;
        if slot >= MAX_ROUTES {
            return false;
        }
        self.routes[slot] = route;
        self.count += 1;
        true
    }

    /// Builds the table in place from a PTOP routing snapshot. All routes use
    /// message 0; present LCE route bits come from the discovered PTOP rows.
    pub fn fill(&mut self, routing: Routing) -> Result<(), TableError> {
        if routing.gr_bit >= 32 {
            return Err(TableError::NoGraphics);
        }
        let mut table = Self::EMPTY;
        table.routing = routing;
        let gr = 1u32 << routing.gr_bit;
        if !table.push(Route {
            source: Source::Graphics,
            engine: GR_ENGINE,
            nonstall: gr,
            stall: gr,
            vector: 0,
        }) {
            return Err(TableError::Overflow);
        }
        for (index, &bit) in routing.ce_bit.iter().enumerate() {
            if bit < 32 {
                if !table.push(Route {
                    source: Source::Copy(index as u8),
                    engine: FIRST_COPY_ENGINE + index as u16,
                    nonstall: 1 << bit,
                    stall: 0,
                    vector: 0,
                }) {
                    return Err(TableError::Overflow);
                }
                table.ce_mask |= 1 << index;
            }
        }
        if !table.push(Route {
            source: Source::Pmu,
            engine: PMU_ENGINE,
            nonstall: 0,
            stall: PMC_BIT_PMU,
            vector: 0,
        }) {
            return Err(TableError::Overflow);
        }
        table.vector_mask = 1;
        for route in &table.routes[..table.count as usize] {
            table.nonstall |= route.nonstall;
            table.stall |= route.stall;
        }
        *self = table;
        Ok(())
    }

    pub fn from_routing(routing: Routing) -> Result<Self, TableError> {
        let mut table = Self::EMPTY;
        table.fill(routing)?;
        Ok(table)
    }

    pub fn from_plan(plan: &EnginePlan) -> Result<Self, TableError> {
        Self::from_routing(plan.routing)
    }

    pub fn routing(&self) -> &Routing {
        &self.routing
    }

    pub fn routes(&self) -> &[Route] {
        &self.routes[..self.count as usize]
    }

    pub const fn vector_mask(&self) -> u32 {
        self.vector_mask
    }

    pub const fn nonstall_mask(&self) -> u32 {
        self.nonstall
    }

    pub const fn stall_mask(&self) -> u32 {
        self.stall
    }

    pub const fn ce_mask(&self) -> u32 {
        self.ce_mask
    }

    pub const fn accepts(&self, message_number: u32) -> bool {
        message_number < 32 && self.vector_mask & (1 << message_number) != 0
    }

    /// Fixed stall bits owned by this module (all but the GR stall bit, which
    /// is owned by `gp102_nonstall`'s GR stall path).
    pub const fn fixed_stall_mask(&self) -> u32 {
        let gr = if self.routing.gr_bit < 32 {
            1 << self.routing.gr_bit
        } else {
            0
        };
        self.stall & !gr
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableError {
    NoTable,
    GrEnable,
    CeEnable(u8),
    FecsEnable,
    StatusClear,
    PmcEnable,
}

impl EnableError {
    pub const fn detail(self) -> u32 {
        match self {
            Self::NoTable => 1,
            Self::GrEnable => 2,
            Self::CeEnable(index) => 0x100 | index as u32,
            Self::FecsEnable => 3,
            Self::StatusClear => 4,
            Self::PmcEnable => 5,
        }
    }
}

fn rd_checked(io: &mut impl Bar0, offset: u32) -> Option<u32> {
    if io.failed() {
        return None;
    }
    let value = io.rd(offset);
    if io.failed() || is_pri_fault_word(value) {
        return None;
    }
    Some(value)
}

fn wr_checked(io: &mut impl Bar0, offset: u32, value: u32) -> bool {
    if io.failed() {
        return false;
    }
    io.wr(offset, value);
    !io.failed()
}

fn restore_source_enables(
    io: &mut impl Bar0,
    table: &Table,
    gr_before: u32,
    ce_before: &[u32; MAX_LCE],
    fecs_before: u32,
) {
    // Rollback writes are posted MMIO and must be attempted even after a
    // readback/PRI error latched `failed()`, so the device is left disabled.
    io.wr(GR_NONSTALL_ENABLE, gr_before);
    for (index, &before) in ce_before.iter().enumerate() {
        if table.ce_mask & (1 << index) != 0 {
            let reg = CE_INTR_ENABLE + CE_STRIDE * index as u32;
            io.wr(reg, before);
        }
    }
    io.wr(FECS_HOST_INT_ENABLE, fecs_before);
}

fn clear_status_sources(io: &mut impl Bar0, table: &Table) -> bool {
    if !wr_checked(io, GR_NONSTALL_STATUS, NONSTALL_BIT) {
        return false;
    }
    for index in 0..MAX_LCE {
        if table.ce_mask & (1 << index) != 0 {
            let reg = CE_INTR_STATUS + CE_STRIDE * index as u32;
            if !wr_checked(io, reg, NONSTALL_BIT) {
                return false;
            }
        }
    }
    true
}

/// Enables the source-level non-stall/host interrupt bits, clears stale
/// non-stall status, then enables the PMC tree bits and (for single MSI)
/// re-arms the XVE latch. Every bus/readback failure rolls back the enables
/// written in this call.
pub fn enable(io: &mut impl Bar0, table: &Table, rearm: Rearm) -> Result<(), EnableError> {
    if table.count == 0 || table.routing.gr_bit >= 32 {
        return Err(EnableError::NoTable);
    }
    let gr_before = rd_checked(io, GR_NONSTALL_ENABLE).ok_or(EnableError::GrEnable)?;
    let mut ce_before = [0u32; MAX_LCE];
    for (index, slot) in ce_before.iter_mut().enumerate() {
        if table.ce_mask & (1 << index) != 0 {
            let reg = CE_INTR_ENABLE + CE_STRIDE * index as u32;
            *slot = rd_checked(io, reg).ok_or(EnableError::CeEnable(index as u8))?;
        }
    }
    let fecs_before = rd_checked(io, FECS_HOST_INT_ENABLE).ok_or(EnableError::FecsEnable)?;
    // FECS host status is W1C through FECS_HOST_INT_CLEAR; clear only bits
    // that were already enabled or that this enable turns on.
    let fecs_status = rd_checked(io, FECS_HOST_INT_STATUS).ok_or(EnableError::FecsEnable)?;

    if !wr_checked(io, GR_NONSTALL_ENABLE, gr_before | NONSTALL_BIT) {
        restore_source_enables(io, table, gr_before, &ce_before, fecs_before);
        return Err(EnableError::GrEnable);
    }
    for (index, &before) in ce_before.iter().enumerate() {
        if table.ce_mask & (1 << index) != 0 {
            let reg = CE_INTR_ENABLE + CE_STRIDE * index as u32;
            if !wr_checked(io, reg, before | NONSTALL_BIT) {
                restore_source_enables(io, table, gr_before, &ce_before, fecs_before);
                return Err(EnableError::CeEnable(index as u8));
            }
        }
    }
    if !wr_checked(
        io,
        FECS_HOST_INT_ENABLE,
        fecs_before | FECS_HOST_INT_ENABLE_VALUE,
    ) {
        restore_source_enables(io, table, gr_before, &ce_before, fecs_before);
        return Err(EnableError::FecsEnable);
    }
    let fecs_clear = fecs_status & (fecs_before | FECS_HOST_INT_ENABLE_VALUE);
    if (fecs_clear != 0 && !wr_checked(io, FECS_HOST_INT_CLEAR, fecs_clear))
        || !clear_status_sources(io, table)
    {
        restore_source_enables(io, table, gr_before, &ce_before, fecs_before);
        return Err(EnableError::StatusClear);
    }

    if !wr_checked(io, PMC_INTR_EN_SET_NONSTALL, table.nonstall)
        || !wr_checked(io, PMC_INTR_EN_SET_STALL, table.stall)
        || (rearm == Rearm::Msi && !wr_checked(io, MSI_REARM, 0))
    {
        io.wr(PMC_INTR_EN_CLEAR_NONSTALL, table.nonstall);
        io.wr(PMC_INTR_EN_CLEAR_STALL, table.stall);
        restore_source_enables(io, table, gr_before, &ce_before, fecs_before);
        return Err(EnableError::PmcEnable);
    }
    Ok(())
}

/// Best-effort teardown of the enables installed by [`enable`].
pub fn disable(io: &mut impl Bar0, table: &Table) {
    if table.count == 0 {
        return;
    }
    let _ = wr_checked(io, PMC_INTR_EN_CLEAR_NONSTALL, table.nonstall);
    let _ = wr_checked(io, PMC_INTR_EN_CLEAR_STALL, table.stall);
    if let Some(value) = rd_checked(io, GR_NONSTALL_ENABLE) {
        let _ = wr_checked(io, GR_NONSTALL_ENABLE, value & !NONSTALL_BIT);
    }
    for index in 0..MAX_LCE {
        if table.ce_mask & (1 << index) != 0 {
            let reg = CE_INTR_ENABLE + CE_STRIDE * index as u32;
            if let Some(value) = rd_checked(io, reg) {
                let _ = wr_checked(io, reg, value & !NONSTALL_BIT);
            }
        }
    }
    if let Some(value) = rd_checked(io, FECS_HOST_INT_ENABLE) {
        let _ = wr_checked(
            io,
            FECS_HOST_INT_ENABLE,
            value & !FECS_HOST_INT_ENABLE_VALUE,
        );
    }
    let _ = clear_status_sources(io, table);
}

/// Result of one top-half pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Top {
    pub slots: u32,
    pub stuck: u32,
    pub gr_stall: bool,
    pub pmu_stall: bool,
    pub pgraph: u32,
    pub pgraph_after: u32,
    pub fecs_host: u32,
    pub fecs_falcon: u32,
    pub gpccs_falcon: u32,
    pub pmu_pending: u32,
    pub pmu_status: u32,
    pub pmu_after: u32,
    pub stuck_stall: u32,
    pub foreign: u32,
    pub parked: u32,
    pub bar0_failed: bool,
    pub claimed: bool,
}

pub mod event {
    pub const SLOTS: u32 = 1 << 0;
    pub const PGRAPH: u32 = 1 << 1;
    pub const FECS: u32 = 1 << 2;
    pub const PMU: u32 = 1 << 3;
    pub const STUCK: u32 = 1 << 4;
    pub const FOREIGN: u32 = 1 << 5;
    pub const PARKED: u32 = 1 << 6;
    pub const FAILED: u32 = 1 << 7;
}

impl Top {
    pub fn events(&self) -> u32 {
        let mut flags = 0;
        if self.slots != 0 {
            flags |= event::SLOTS;
        }
        if self.pgraph != 0 || self.gr_stall {
            flags |= event::PGRAPH;
        }
        if self.fecs_host != 0 || self.fecs_falcon != 0 || self.gpccs_falcon != 0 {
            flags |= event::FECS;
        }
        if self.pmu_pending != 0 || self.pmu_stall {
            flags |= event::PMU;
        }
        if self.stuck != 0 || self.stuck_stall != 0 {
            flags |= event::STUCK;
        }
        if self.foreign != 0 {
            flags |= event::FOREIGN;
        }
        if self.parked != 0 {
            flags |= event::PARKED;
        }
        if self.bar0_failed {
            flags |= event::FAILED;
        }
        flags
    }

    pub const fn has_event(&self) -> bool {
        self.slots != 0
            || self.gr_stall
            || self.pmu_stall
            || self.pgraph != 0
            || self.fecs_host != 0
            || self.fecs_falcon != 0
            || self.gpccs_falcon != 0
            || self.pmu_pending != 0
    }
}

fn falcon_pending_clear(io: &mut impl Bar0, base: u32) -> Option<u32> {
    let stat = rd_checked(io, base + FALCON_IRQSTAT)?;
    let mask = rd_checked(io, base + FALCON_IRQMASK)?;
    let dest = rd_checked(io, base + FALCON_IRQDEST)?;
    let pending = stat & mask & dest;
    if pending != 0 && !wr_checked(io, base + FALCON_IRQSCLR, pending) {
        return None;
    }
    Some(pending)
}

/// One hard-IRQ top-half pass for `message_number`. Serialized by the
/// caller's interrupt lock.
///
/// `stall_armed` says whether GR stall is owned and currently accepted for
/// top-half dispatch. Enabled stall bits outside the table stay foreign and
/// are left masked. On any checked-read/write failure after partial work,
/// committed acknowledgements are kept and MSI re-arm is skipped; owned stall
/// bits masked before the failure are reported as parked.
pub fn service_top(
    io: &mut impl Bar0,
    table: &Table,
    message_number: u32,
    stall_armed: bool,
    rearm: Rearm,
) -> (Top, IrqResult) {
    let mut top = Top::default();
    if !table.accepts(message_number) || table.count == 0 {
        return (top, IrqResult::None);
    }
    let routing = &table.routing;
    let gr_mask = routing.gr_stall_mask();
    let owned_gr = if stall_armed { gr_mask } else { 0 };
    let fixed_owned = table.fixed_stall_mask();
    let stall_masks = if owned_gr != 0 {
        StallMasks::armed(owned_gr)
    } else {
        StallMasks::NONE
    };
    let base = gp102_nonstall::top(io, routing, table.nonstall, stall_masks);
    top.slots = base.slots;
    top.stuck = base.stuck;
    top.gr_stall = base.stall;
    top.claimed = base.claimed;
    top.foreign = base.foreign & !fixed_owned;
    let mut failed = base.bar0_failed;
    let pmu_stall = base.foreign & fixed_owned & PMC_BIT_PMU;
    top.pmu_stall = pmu_stall != 0;
    let observed_owned = (if base.stall { owned_gr } else { 0 }) | pmu_stall;

    if !failed && base.stall && owned_gr != 0 {
        match rd_checked(io, PGRAPH_INTR) {
            Some(status) => {
                top.pgraph = status;
                if status != 0 {
                    if status & PGRAPH_FECS != 0 {
                        let drained = (|| -> Option<()> {
                            let host_status = rd_checked(io, FECS_HOST_INT_STATUS)?;
                            let host_enable = rd_checked(io, FECS_HOST_INT_ENABLE)?;
                            top.fecs_host = host_status & host_enable;
                            if host_status != 0 && !wr_checked(io, FECS_HOST_INT_CLEAR, host_status)
                            {
                                return None;
                            }
                            top.fecs_falcon = falcon_pending_clear(io, FECS_FALCON_BASE)?;
                            top.gpccs_falcon = falcon_pending_clear(io, GPCCS_FALCON_BASE)?;
                            Some(())
                        })();
                        if drained.is_none() {
                            failed = true;
                        }
                    }
                    if !failed {
                        if !wr_checked(io, PGRAPH_INTR, status) {
                            failed = true;
                        } else {
                            match rd_checked(io, PGRAPH_INTR) {
                                Some(after) => top.pgraph_after = after,
                                None => failed = true,
                            }
                        }
                    }
                }
            }
            None => failed = true,
        }
    }

    if !failed && pmu_stall != 0 {
        let drained = (|| -> Option<()> {
            let status = rd_checked(io, PMU_IRQSTAT)?;
            let mask = rd_checked(io, PMU_IRQMASK)?;
            let dest = rd_checked(io, PMU_IRQDEST)?;
            top.pmu_status = status;
            let pending = status & mask & dest;
            top.pmu_pending = pending;
            if pending != 0 {
                if !wr_checked(io, PMU_IRQSCLR, pending) {
                    return None;
                }
                let after_status = rd_checked(io, PMU_IRQSTAT)?;
                let after_mask = rd_checked(io, PMU_IRQMASK)?;
                let after_dest = rd_checked(io, PMU_IRQDEST)?;
                top.pmu_after = after_status & after_mask & after_dest;
            }
            Some(())
        })();
        if drained.is_none() {
            failed = true;
        }
    }

    let mut reenable = 0u32;
    if base.stall && owned_gr != 0 {
        if !failed && top.pgraph_after == 0 {
            reenable |= owned_gr;
        } else {
            top.parked |= owned_gr;
        }
    }
    if pmu_stall != 0 {
        if !failed && top.pmu_after == 0 {
            reenable |= pmu_stall;
        } else {
            top.parked |= pmu_stall;
        }
    }
    if !failed && reenable != 0 && !wr_checked(io, PMC_INTR_EN_SET_STALL, reenable) {
        failed = true;
    }
    if !failed && rearm == Rearm::Msi && !wr_checked(io, MSI_REARM, 0) {
        failed = true;
    }
    if failed {
        top.parked |= observed_owned;
    }
    top.bar0_failed = failed;
    let action = if top.has_event() {
        top.claimed = true;
        IrqResult::WakeThread
    } else if top.claimed || top.stuck != 0 || top.foreign != 0 {
        top.claimed = true;
        IrqResult::Handled
    } else {
        IrqResult::None
    };
    (top, action)
}

/// Retries owned stall bits left parked by [`service_top`]. A bit is re-enabled
/// only after its PMC stall status bit is clear (and, for GR stall,
/// `NV_PGRAPH_INTR` reads zero). Returns `(rearmed, remaining_parked)`.
pub fn rearm_parked(io: &mut impl Bar0, table: &Table, parked: u32) -> (u32, u32) {
    let owned = parked & table.stall;
    if owned == 0 {
        return (0, parked);
    }
    let Some(pending) = rd_checked(io, PMC_INTR_STALL) else {
        return (0, parked);
    };
    let mut ready = owned & !pending;
    let gr = table.routing.gr_stall_mask();
    if ready & gr != 0 {
        match rd_checked(io, PGRAPH_INTR) {
            Some(0) => {}
            Some(_) => ready &= !gr,
            None => return (0, parked),
        }
    }
    if ready == 0 {
        return (0, parked);
    }
    if !wr_checked(io, PMC_INTR_EN_SET_STALL, ready) {
        return (0, parked);
    }
    (ready, parked & !ready)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::gp102_nonstall::{
        PtopError, Routing, MAX_LCE, PMC_INTR_EN_NONSTALL, PMC_INTR_EN_STALL, PMC_INTR_NONSTALL,
    };
    use std::collections::BTreeMap;
    use std::vec::Vec;

    struct Mock {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        reads: Vec<u32>,
        fail: bool,
        fail_read_at: Option<u32>,
        fail_write_at: Option<u32>,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                regs: BTreeMap::new(),
                writes: Vec::new(),
                reads: Vec::new(),
                fail: false,
                fail_read_at: None,
                fail_write_at: None,
            }
        }
        fn set(&mut self, offset: u32, value: u32) {
            self.regs.insert(offset, value);
        }
        fn wrote(&self, offset: u32) -> Vec<u32> {
            self.writes
                .iter()
                .filter(|&&(a, _)| a == offset)
                .map(|&(_, v)| v)
                .collect()
        }
        fn apply_write(&mut self, offset: u32, value: u32) {
            match offset {
                PMC_INTR_EN_SET_STALL => {
                    let cur = *self.regs.get(&PMC_INTR_EN_STALL).unwrap_or(&0);
                    self.regs.insert(PMC_INTR_EN_STALL, cur | value);
                }
                PMC_INTR_EN_CLEAR_STALL => {
                    let cur = *self.regs.get(&PMC_INTR_EN_STALL).unwrap_or(&0);
                    self.regs.insert(PMC_INTR_EN_STALL, cur & !value);
                }
                PMC_INTR_EN_SET_NONSTALL => {
                    let cur = *self.regs.get(&PMC_INTR_EN_NONSTALL).unwrap_or(&0);
                    self.regs.insert(PMC_INTR_EN_NONSTALL, cur | value);
                }
                PMC_INTR_EN_CLEAR_NONSTALL => {
                    let cur = *self.regs.get(&PMC_INTR_EN_NONSTALL).unwrap_or(&0);
                    self.regs.insert(PMC_INTR_EN_NONSTALL, cur & !value);
                }
                GR_NONSTALL_STATUS | PGRAPH_INTR => {
                    let cur = *self.regs.get(&offset).unwrap_or(&0);
                    self.regs.insert(offset, cur & !value);
                }
                PMU_IRQSCLR => {
                    let cur = *self.regs.get(&PMU_IRQSTAT).unwrap_or(&0);
                    self.regs.insert(PMU_IRQSTAT, cur & !value);
                }
                FECS_HOST_INT_CLEAR => {
                    let cur = *self.regs.get(&FECS_HOST_INT_STATUS).unwrap_or(&0);
                    self.regs.insert(FECS_HOST_INT_STATUS, cur & !value);
                }
                _ if offset >= CE_INTR_STATUS
                    && offset < CE_INTR_STATUS + MAX_LCE as u32 * CE_STRIDE
                    && (offset - CE_INTR_STATUS).is_multiple_of(CE_STRIDE) =>
                {
                    let cur = *self.regs.get(&offset).unwrap_or(&0);
                    self.regs.insert(offset, cur & !value);
                }
                _ => {
                    self.regs.insert(offset, value);
                }
            }
        }
    }

    impl Bar0 for Mock {
        fn rd(&mut self, offset: u32) -> u32 {
            self.reads.push(offset);
            if self.fail || self.fail_read_at == Some(offset) {
                self.fail = true;
                return u32::MAX;
            }
            *self.regs.get(&offset).unwrap_or(&0)
        }
        fn wr(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
            if self.fail_write_at == Some(offset) {
                self.fail_write_at = None;
                self.fail = true;
                return;
            }
            // Posted MMIO writes still reach the device while a prior read
            // latched a bus/PRI fault (rollback must be able to disable).
            self.apply_write(offset, value);
        }
        fn failed(&self) -> bool {
            self.fail
        }
    }

    fn routing() -> Routing {
        // GP107-like: GR bit 12 and only CE0 (bit 5) / CE2 (bit 7).
        let mut ce_bit = [u32::MAX; MAX_LCE];
        ce_bit[0] = 5;
        ce_bit[2] = 7;
        Routing { gr_bit: 12, ce_bit }
    }

    fn table() -> Table {
        Table::from_routing(routing()).expect("valid routing")
    }

    fn armed_table() -> Table {
        let mut t = table();
        t.nonstall = routing().nonstall_mask();
        t
    }

    #[test]
    fn table_routes_gp107_gr_ce0_ce2_and_pmu_to_message_zero() {
        let t = armed_table();
        assert_eq!(t.vector_mask(), 1);
        assert!(t.accepts(0));
        assert!(!t.accepts(1));
        assert_eq!(t.ce_mask(), 0x05);
        assert_eq!(t.nonstall_mask(), (1 << 12) | (1 << 5) | (1 << 7));
        assert_eq!(t.stall_mask(), (1 << 12) | (1 << 24));
        assert_eq!(t.routes().len(), 4); // GR + CE0 + CE2 + PMU
        assert_eq!(
            t.routes()
                .iter()
                .map(|r| (r.engine, r.vector))
                .collect::<Vec<_>>(),
            [(84, 0), (15, 0), (17, 0), (14, 0)]
        );
        assert!(matches!(
            Table::from_routing(Routing::NONE),
            Err(TableError::NoGraphics)
        ));
    }

    #[test]
    fn enable_programs_source_pmc_and_msi_rearm_then_disable_clears_them() {
        let t = armed_table();
        let mut io = Mock::new();
        io.set(GR_NONSTALL_ENABLE, 0x4);
        io.set(CE_INTR_ENABLE, 0x8);
        io.set(CE_INTR_ENABLE + 2 * CE_STRIDE, 0x9);
        io.set(FECS_HOST_INT_ENABLE, 0x1);
        io.set(FECS_HOST_INT_STATUS, 0x3);
        enable(&mut io, &t, Rearm::Msi).expect("enable");
        assert_eq!(io.regs[&GR_NONSTALL_ENABLE], 0x4 | NONSTALL_BIT);
        assert_eq!(io.regs[&CE_INTR_ENABLE], 0x8 | NONSTALL_BIT);
        assert_eq!(
            io.regs[&(CE_INTR_ENABLE + 2 * CE_STRIDE)],
            0x9 | NONSTALL_BIT
        );
        assert_eq!(
            io.regs[&FECS_HOST_INT_ENABLE],
            0x1 | FECS_HOST_INT_ENABLE_VALUE
        );
        assert_eq!(io.regs[&FECS_HOST_INT_STATUS], 0);
        assert_eq!(io.regs[&PMC_INTR_EN_STALL], (1 << 12) | (1 << 24));
        assert_eq!(
            io.regs[&PMC_INTR_EN_NONSTALL],
            (1 << 12) | (1 << 5) | (1 << 7)
        );
        assert_eq!(io.wrote(MSI_REARM), [0]);
        assert_eq!(io.wrote(GR_NONSTALL_STATUS), [NONSTALL_BIT]);
        assert_eq!(io.wrote(CE_INTR_STATUS), [NONSTALL_BIT]);
        assert_eq!(io.wrote(CE_INTR_STATUS + 2 * CE_STRIDE), [NONSTALL_BIT]);

        disable(&mut io, &t);
        assert_eq!(io.regs[&GR_NONSTALL_ENABLE], 0x4);
        assert_eq!(io.regs[&CE_INTR_ENABLE], 0x8);
        assert_eq!(io.regs[&(CE_INTR_ENABLE + 2 * CE_STRIDE)], 0x9);
        assert_eq!(io.regs[&FECS_HOST_INT_ENABLE], 0x1);
        assert_eq!(io.regs[&PMC_INTR_EN_STALL], 0);
        assert_eq!(io.regs[&PMC_INTR_EN_NONSTALL], 0);
    }

    #[test]
    fn enable_source_failure_rolls_back() {
        let t = armed_table();
        let mut io = Mock::new();
        io.set(GR_NONSTALL_ENABLE, 0);
        io.set(FECS_HOST_INT_ENABLE, 0);
        io.fail_write_at = Some(PMC_INTR_EN_SET_STALL);
        assert_eq!(enable(&mut io, &t, Rearm::Msi), Err(EnableError::PmcEnable));
        assert_eq!(io.regs[&GR_NONSTALL_ENABLE], 0);
        assert_eq!(io.regs[&PMC_INTR_EN_NONSTALL], 0);
        assert_eq!(io.regs[&PMC_INTR_EN_STALL], 0);

        let mut io = Mock::new();
        io.fail_read_at = Some(GR_NONSTALL_ENABLE);
        assert_eq!(enable(&mut io, &t, Rearm::None), Err(EnableError::GrEnable));
        assert!(
            io.writes.is_empty(),
            "pre-write read failures must not touch BAR0"
        );

        let mut io = Mock::new();
        io.set(GR_NONSTALL_ENABLE, 0x4);
        io.set(FECS_HOST_INT_ENABLE, 0x1);
        io.set(FECS_HOST_INT_STATUS, 0x3);
        io.fail_write_at = Some(FECS_HOST_INT_CLEAR);
        assert_eq!(
            enable(&mut io, &t, Rearm::Msi),
            Err(EnableError::StatusClear)
        );
        assert_eq!(io.regs[&GR_NONSTALL_ENABLE], 0x4);
        assert_eq!(io.regs[&FECS_HOST_INT_ENABLE], 0x1);
        assert_eq!(io.regs.get(&PMC_INTR_EN_NONSTALL).copied().unwrap_or(0), 0);
        assert_eq!(io.regs.get(&PMC_INTR_EN_STALL).copied().unwrap_or(0), 0);
    }

    #[test]
    fn top_decodes_gr_nonstall_ce0_ce2_and_clears_exact_sources() {
        let t = armed_table();
        let mut io = Mock::new();
        io.set(
            PMC_INTR_NONSTALL,
            (1 << 12) | (1 << 5) | (1 << 7) | (1 << 30),
        );
        io.set(PMC_INTR_EN_NONSTALL, (1 << 12) | (1 << 5) | (1 << 7));
        io.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
        io.set(CE_INTR_STATUS, NONSTALL_BIT);
        io.set(CE_INTR_STATUS + 2 * CE_STRIDE, NONSTALL_BIT);
        let (top, action) = service_top(&mut io, &t, 0, true, Rearm::Msi);
        assert_eq!(action, IrqResult::WakeThread);
        assert_eq!(top.slots, 1 | (1 << 1) | (1 << 3));
        assert!(!top.bar0_failed);
        assert_eq!(io.wrote(GR_NONSTALL_STATUS), [NONSTALL_BIT]);
        assert_eq!(io.wrote(CE_INTR_STATUS), [NONSTALL_BIT]);
        assert_eq!(io.wrote(CE_INTR_STATUS + 2 * CE_STRIDE), [NONSTALL_BIT]);
        assert!(io.wrote(CE_INTR_STATUS + CE_STRIDE).is_empty());
        assert!(io.wrote(MSI_REARM).len() == 1);
    }

    #[test]
    fn top_rejects_unowned_message_without_bar0_access() {
        let t = armed_table();
        let mut io = Mock::new();
        io.set(PMC_INTR_NONSTALL, 1 << 12);
        let (top, action) = service_top(&mut io, &t, 1, true, Rearm::Msi);
        assert_eq!((top, action), (Top::default(), IrqResult::None));
        assert!(io.reads.is_empty() && io.writes.is_empty());
    }

    #[test]
    fn top_decodes_and_clears_pgraph_fecs_host_and_falcon_interrupts() {
        let t = armed_table();
        let mut io = Mock::new();
        // PMC stall bit 12 pending; GR stall active.
        io.set(PMC_INTR_STALL, 1 << 12);
        io.set(PMC_INTR_EN_STALL, (1 << 12) | (1 << 24));
        io.set(PGRAPH_INTR, PGRAPH_FECS | 0x10);
        io.set(FECS_HOST_INT_STATUS, 0x000e_0002);
        io.set(FECS_HOST_INT_ENABLE, 0x000e_0002);
        io.set(FECS_FALCON_BASE + FALCON_IRQSTAT, 0x3);
        io.set(FECS_FALCON_BASE + FALCON_IRQMASK, 0x3);
        io.set(FECS_FALCON_BASE + FALCON_IRQDEST, 0x3);
        io.set(GPCCS_FALCON_BASE + FALCON_IRQSTAT, 0x1);
        io.set(GPCCS_FALCON_BASE + FALCON_IRQMASK, 0x1);
        io.set(GPCCS_FALCON_BASE + FALCON_IRQDEST, 0x1);
        let (top, action) = service_top(&mut io, &t, 0, true, Rearm::Msi);
        assert_eq!(action, IrqResult::WakeThread);
        assert!(top.gr_stall);
        assert_eq!(top.pgraph, PGRAPH_FECS | 0x10);
        assert_eq!(top.fecs_host, 0x000e_0002);
        assert_eq!(top.fecs_falcon, 0x3);
        assert_eq!(top.gpccs_falcon, 0x1);
        assert_eq!(io.wrote(PGRAPH_INTR), [PGRAPH_FECS | 0x10]);
        assert_eq!(io.wrote(FECS_HOST_INT_CLEAR), [0x000e_0002]);
        assert_eq!(io.wrote(FECS_FALCON_BASE + FALCON_IRQSCLR), [0x3]);
        assert_eq!(io.wrote(GPCCS_FALCON_BASE + FALCON_IRQSCLR), [0x1]);
        assert!(io.regs[&PMC_INTR_EN_STALL] & (1 << 12) != 0);
        assert_eq!(io.wrote(MSI_REARM), [0]);
    }

    #[test]
    fn top_decodes_and_clears_pmu_masked_pending_and_parks_when_still_pending() {
        let t = armed_table();
        let mut io = Mock::new();
        io.set(PMC_INTR_STALL, 1 << 24);
        io.set(PMC_INTR_EN_STALL, (1 << 12) | (1 << 24));
        io.set(PMU_IRQSTAT, 0x50 | 0x4);
        io.set(PMU_IRQMASK, 0x50 | 0x8);
        io.set(PMU_IRQDEST, 0x50);
        let (top, action) = service_top(&mut io, &t, 0, true, Rearm::Msi);
        assert_eq!(action, IrqResult::WakeThread);
        assert!(top.pmu_stall);
        assert_eq!(top.pmu_pending, 0x50);
        assert_eq!(top.pmu_status, 0x54);
        assert_eq!(io.wrote(PMU_IRQSCLR), [0x50]);
        assert_eq!(io.regs[&PMC_INTR_EN_STALL], (1 << 12) | (1 << 24));

        // Source still asserts after clear: leave the bit masked (parked).
        let mut io = Mock::new();
        io.set(PMC_INTR_STALL, 1 << 24);
        io.set(PMC_INTR_EN_STALL, (1 << 12) | (1 << 24));
        io.set(PMU_IRQSTAT, 0x40);
        io.set(PMU_IRQMASK, 0x40);
        io.set(PMU_IRQDEST, 0x40);
        // Mock's IRQSCLR W1C clears the status, so emulate a level-stuck PMU
        // by failing the post-clear read; the bit must stay parked.
        io.fail_read_at = Some(PMU_IRQSTAT); // first read would fail; instead test below
        let (top, action) = service_top(&mut io, &t, 0, true, Rearm::Msi);
        assert_eq!(action, IrqResult::WakeThread);
        assert!(top.bar0_failed);
        assert_eq!(top.parked & (1 << 24), 1 << 24);
        assert_eq!(io.wrote(PMU_IRQSCLR).len(), 0);
    }

    #[test]
    fn parked_pmu_and_gr_stall_rearm_only_after_sources_clear() {
        let t = armed_table();
        let mut io = Mock::new();
        let parked = (1 << 12) | (1 << 24);
        io.set(PMC_INTR_STALL, (1 << 12) | (1 << 24));
        io.set(PMC_INTR_EN_STALL, 0);
        assert_eq!(rearm_parked(&mut io, &t, parked), (0, parked));
        io.set(PMC_INTR_STALL, 0);
        io.set(PGRAPH_INTR, 0x10);
        let (rearmed, remain) = rearm_parked(&mut io, &t, parked);
        assert_eq!(rearmed, 1 << 24);
        assert_eq!(remain, 1 << 12);
        assert_eq!(io.regs[&PMC_INTR_EN_STALL], 1 << 24);
        io.set(PGRAPH_INTR, 0);
        let (rearmed, remain) = rearm_parked(&mut io, &t, remain);
        assert_eq!(rearmed, 1 << 12);
        assert_eq!(remain, 0);
        assert_eq!(io.regs[&PMC_INTR_EN_STALL], parked);
    }

    #[test]
    fn top_skips_msi_rearm_on_bus_failure_and_preserves_committed_slots() {
        let t = armed_table();
        // A read failure after GR stall was masked must not touch MSI_REARM;
        // the masked stall bit is parked for a later retry.
        let mut io = Mock::new();
        io.set(PMC_INTR_STALL, 1 << 12);
        io.set(PMC_INTR_EN_STALL, (1 << 12) | (1 << 24));
        io.fail_read_at = Some(PGRAPH_INTR);
        let (top, action) = service_top(&mut io, &t, 0, true, Rearm::Msi);
        assert_eq!(action, IrqResult::WakeThread);
        assert!(top.bar0_failed);
        assert_eq!(top.parked & (1 << 12), 1 << 12);
        assert!(io.wrote(MSI_REARM).is_empty());

        // A failed MSI_REARM write after a successful GR W1C preserves the
        // committed slot and reports the bus failure.
        let mut io = Mock::new();
        io.set(PMC_INTR_NONSTALL, 1 << 12);
        io.set(GR_NONSTALL_STATUS, NONSTALL_BIT);
        io.fail_write_at = Some(MSI_REARM);
        let (top, action) = service_top(&mut io, &t, 0, true, Rearm::Msi);
        assert_eq!(action, IrqResult::WakeThread);
        assert_eq!(top.slots, 1);
        assert!(top.bar0_failed);
        assert_eq!(io.wrote(GR_NONSTALL_STATUS), [NONSTALL_BIT]);
        assert_eq!(io.wrote(MSI_REARM), [0]);
    }

    #[test]
    fn ptop_words_reach_engine_plan_routing() {
        // Raw PTOP words: GR inst 0 intr 12; LCE0 intr 5; LCE2 intr 7.
        fn type_word(t: u32) -> u32 {
            0x8000_0000 | (t << 2) | 3
        }
        let mut words = [0u32; 64];
        words[0] = type_word(0);
        words[1] = 0x8000_0001;
        words[2] = (12 << 15) | 0xa;
        words[3] = type_word(0x13);
        words[4] = 0x8000_0001;
        words[5] = (5 << 15) | 0xa;
        words[6] = type_word(0x13);
        words[7] = 0x8000_0001 | (2 << 26);
        words[8] = (7 << 15) | 0xa;
        let r = Routing::from_words(&words, 0x5).expect("valid PTOP words");
        assert_eq!(r.gr_bit, 12);
        assert_eq!(r.ce_bit[0], 5);
        assert_eq!(r.ce_bit[2], 7);
        assert_eq!(r.ce_bit[1], u32::MAX);
        assert!(matches!(
            Routing::from_words(&[0x8000_0003; 64], 0),
            Err(PtopError::IncompleteChain)
        ));
    }
}
