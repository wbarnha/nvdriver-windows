//! Stage F pre-GSP WDDM publication state and plan builder.
//!
//! `PreGspRuntime` is stored in `WddmAdapterContext` (all-zero is the
//! unpublished default) and is activated only by the explicit
//! `Trial\PreGspPublish` gate after `prepare` succeeds: read-only probe,
//! reversible VRAM/WPR owner discovery, and `wddm_plan::publication` over
//! the BAR1 size, system memory and optional host aperture. Nothing in this
//! module writes an engine register or publishes an adapter by itself, and
//! the temporary owner created by `prepare` is dropped (no VRAM lease is
//! retained) so later boot stages still allocate from the full heap.

use crate::fb::{FbError, FbOwner};
use crate::pci::MappedBar0;
use nv_win_core::gpu::pre_gsp::state_probe::PreGspStateProbe;
use nv_win_core::gpu::pre_gsp::wddm_plan::{self, PublicationPlan};
use nv_win_core::segments::HostAperture;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageFError {
    NotPosted,
    Fb(FbError),
    Plan(wddm_plan::Error),
}

impl StageFError {
    /// Stable `PreGspPub` failure code: 1 not POSTed, 2 FB owner, 3 plan.
    pub(crate) const fn code(self) -> u32 {
        match self {
            Self::NotPosted => 1,
            Self::Fb(_) => 2,
            Self::Plan(_) => 3,
        }
    }

    pub(crate) const fn detail(self) -> u32 {
        match self {
            Self::NotPosted => 0,
            Self::Fb(error) => match error {
                FbError::Probe(_) => 1,
                FbError::Recovery(_) => 2,
                FbError::Heap(_) => 3,
            },
            Self::Plan(error) => match error {
                wddm_plan::Error::VramUnknown => 1,
                wddm_plan::Error::Bar1Missing => 2,
                wddm_plan::Error::VramTooSmall => 3,
            },
        }
    }
}

/// All-zero-valid unpublished Stage F state; zeroed pool memory is `EMPTY`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreGspRuntime {
    pub published: bool,
    pub plan: PublicationPlan,
}

impl PreGspRuntime {
    pub(crate) const EMPTY: Self = Self {
        published: false,
        plan: PublicationPlan::EMPTY,
    };

    /// Pure plan builder: requires a POSTed card and a valid VRAM/BAR1 budget.
    pub(crate) fn plan_from_probe(
        probe: &PreGspStateProbe,
        bar1_bytes: u64,
        system_memory_bytes: u64,
        host: Option<HostAperture>,
        reserved_bytes: u64,
    ) -> Result<PublicationPlan, StageFError> {
        if probe.posted() != Some(true) {
            return Err(StageFError::NotPosted);
        }
        wddm_plan::publication(probe, bar1_bytes, system_memory_bytes, host, reserved_bytes)
            .map_err(StageFError::Plan)
    }

    /// Read-only probe + reversible `FbOwner::discover` (restores selectors)
    /// followed by the publication plan. The temporary heap is dropped; the
    /// returned plan accounts for `reserved_bytes` as driver reserve.
    pub(crate) fn prepare(
        bar0: &mut MappedBar0,
        bar1_bytes: u64,
        system_memory_bytes: u64,
        host: Option<HostAperture>,
        reserved_bytes: u64,
    ) -> Result<PublicationPlan, StageFError> {
        let probe = PreGspStateProbe::read(&*bar0);
        if probe.posted() != Some(true) {
            return Err(StageFError::NotPosted);
        }
        // Proves the VRAM/WPR owner is constructible on this card and restores
        // the selector registers. No allocation is retained after return.
        {
            let _owner = FbOwner::discover(&mut *bar0).map_err(StageFError::Fb)?;
        }
        wddm_plan::publication(
            &probe,
            bar1_bytes,
            system_memory_bytes,
            host,
            reserved_bytes,
        )
        .map_err(StageFError::Plan)
    }

    pub(crate) fn activate(&mut self, plan: PublicationPlan) {
        self.plan = plan;
        self.published = true;
    }

    pub(crate) fn unpublish(&mut self) {
        *self = Self::EMPTY;
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/stage_f.rs"]
mod tests;
