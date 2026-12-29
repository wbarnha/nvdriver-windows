//! Stage F pre-GSP WDDM publication state, persistent VRAM owner and Pascal
//! root-shim bookkeeping.
//!
//! `PreGspRuntime` is stored in `WddmAdapterContext` (all-zero is the
//! unpublished default) and is activated only by the explicit
//! `Trial\PreGspPublish` gate after `prepare_owned` succeeds: read-only probe,
//! reversible VRAM/WPR owner discovery, and `wddm_plan::publication` over the
//! BAR1 size, system memory and optional host aperture. Activation retains the
//! `FbOwner` and reserves one 4 KiB Pascal PDE3 root-shim page from the
//! driver's reserved VRAM window (`local_bytes..fb_bytes`); SetRootPageTable
//! later allocates further shim pages from the same persistent owner. Nothing
//! in this module writes an engine register or publishes an adapter by itself.

use crate::fb::{FbAllocation, FbError, FbOwner};
use crate::pci::MappedBar0;
use nv_win_core::fifo::pascal_channel::{GPFIFO_BYTES, GPFIFO_ENTRIES, USERD_PAGE_BYTES};
use nv_win_core::gpu::pre_gsp::state_probe::PreGspStateProbe;
use nv_win_core::gpu::pre_gsp::wddm_plan::{self, PublicationPlan};
use nv_win_core::mmu::pascal_wddm::{INSTANCE_BYTES, ROOT_SHIM_BYTES};
use nv_win_core::segments::HostAperture;

const MAX_ROOTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageFError {
    NotPosted,
    Fb(FbError),
    Plan(wddm_plan::Error),
    NotPublished,
    Reserve,
    /// Pascal root-shim failure detail: 1 invalid root, 2 slot exhaustion,
    /// 3 shim encoding, 4 PRAMIN write.
    Root(u32),
}

impl StageFError {
    /// Stable `PreGspPub` / `PreGspRoot` failure code: 1 not POSTed, 2 FB
    /// owner, 3 plan, 4 not published, 5 driver VRAM reserve, 6 root shim.
    pub(crate) const fn code(self) -> u32 {
        match self {
            Self::NotPosted => 1,
            Self::Fb(_) => 2,
            Self::Plan(_) => 3,
            Self::NotPublished => 4,
            Self::Reserve => 5,
            Self::Root(_) => 6,
        }
    }

    pub(crate) const fn detail(self) -> u32 {
        match self {
            Self::NotPosted | Self::NotPublished | Self::Reserve => 0,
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
            Self::Root(detail) => detail,
        }
    }
}

/// One WDDM context's Pascal MMU/channel allocation: PDE3 root-shim page and
/// instance-block page in the driver VRAM window, plus its CCSR channel id.
/// All-zero is unused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RootSlot {
    pub used: bool,
    pub system: bool,
    pub bound: bool,
    pub enabled: bool,
    pub channel: u16,
    pub handle: u32,
    pub entries: u32,
    pub gpfifo_entries: u32,
    pub root_pa: u64,
    pub shim_fb: u64,
    pub instance_fb: u64,
    pub gpfifo_fb: u64,
    pub userd_fb: u64,
}

impl RootSlot {
    const EMPTY: Self = Self {
        used: false,
        system: false,
        bound: false,
        enabled: false,
        channel: 0,
        handle: 0,
        entries: 0,
        gpfifo_entries: 0,
        root_pa: 0,
        shim_fb: 0,
        instance_fb: 0,
        gpfifo_fb: 0,
        userd_fb: 0,
    };
}

/// All-zero-valid unpublished Stage F state; zeroed pool memory is `EMPTY`.
pub(crate) struct PreGspRuntime {
    pub published: bool,
    pub plan: PublicationPlan,
    owner: FbOwner,
    roots: [RootSlot; MAX_ROOTS],
    root_count: u8,
}

impl Default for PreGspRuntime {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl PreGspRuntime {
    pub(crate) const EMPTY: Self = Self {
        published: false,
        plan: PublicationPlan::EMPTY,
        owner: FbOwner::empty(),
        roots: [RootSlot::EMPTY; MAX_ROOTS],
        root_count: 0,
    };

    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        !self.published
            && self.plan == PublicationPlan::EMPTY
            && self.owner.is_empty()
            && self.root_count == 0
    }

    /// Pure plan builder: requires a POSTed card and a valid VRAM/BAR1 budget.
    #[allow(dead_code)]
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
    /// followed by the publication plan, returning the live VRAM owner so
    /// publication can retain it.
    pub(crate) fn prepare_owned(
        bar0: &mut MappedBar0,
        bar1_bytes: u64,
        system_memory_bytes: u64,
        host: Option<HostAperture>,
        reserved_bytes: u64,
    ) -> Result<(PublicationPlan, FbOwner), StageFError> {
        let probe = PreGspStateProbe::read(&*bar0);
        if probe.posted() != Some(true) {
            return Err(StageFError::NotPosted);
        }
        let owner = FbOwner::discover(&mut *bar0).map_err(StageFError::Fb)?;
        let plan = wddm_plan::publication(
            &probe,
            bar1_bytes,
            system_memory_bytes,
            host,
            reserved_bytes,
        )
        .map_err(StageFError::Plan)?;
        Ok((plan, owner))
    }

    /// Plan-only helper used by diagnostics/tests; the owner is dropped.
    #[allow(dead_code)]
    pub(crate) fn prepare(
        bar0: &mut MappedBar0,
        bar1_bytes: u64,
        system_memory_bytes: u64,
        host: Option<HostAperture>,
        reserved_bytes: u64,
    ) -> Result<PublicationPlan, StageFError> {
        let (plan, _owner) =
            Self::prepare_owned(bar0, bar1_bytes, system_memory_bytes, host, reserved_bytes)?;
        Ok(plan)
    }

    /// Activates a publication plan with its persistent VRAM owner. Reserves
    /// the system-context Pascal root-shim page from the driver VRAM window;
    /// any failure leaves the runtime unpublished.
    #[inline(never)]
    pub(crate) fn activate(
        &mut self,
        plan: PublicationPlan,
        owner: FbOwner,
    ) -> Result<(), StageFError> {
        if self.published
            || owner.is_empty()
            || plan.memory.fb_bytes == 0
            || plan.segments.local_bytes == 0
        {
            return Err(StageFError::NotPublished);
        }
        self.published = true;
        self.plan = plan;
        self.owner = owner;
        self.root_count = 0;
        match self.allocate_channel_pages() {
            Ok((shim_fb, instance_fb, gpfifo_fb, userd_fb)) => {
                self.roots[0] = RootSlot {
                    used: true,
                    system: true,
                    bound: false,
                    enabled: false,
                    channel: 0,
                    handle: 0,
                    entries: 0,
                    gpfifo_entries: GPFIFO_ENTRIES,
                    root_pa: 0,
                    shim_fb,
                    instance_fb,
                    gpfifo_fb,
                    userd_fb,
                };
                self.root_count = 1;
                Ok(())
            }
            Err(error) => {
                self.unpublish();
                Err(error)
            }
        }
    }

    /// Removes publication state and drops the persistent VRAM owner. Active
    /// root-shim reservations live in that owner and disappear with it.
    pub(crate) fn unpublish(&mut self) {
        self.published = false;
        self.plan = PublicationPlan::EMPTY;
        self.owner = FbOwner::empty();
        self.root_count = 0;
    }

    /// Persistent driver VRAM owner, valid only while published.
    pub(crate) fn owner_bytes(&self) -> u64 {
        self.owner.bytes()
    }

    #[allow(dead_code)]
    pub(crate) fn owner_free_ranges(&self) -> &[(u64, u64)] {
        self.owner.free_ranges()
    }

    /// Allocates from the persistent VRAM owner, refusing any lease outside
    /// the driver-reserved window `[local_bytes, fb_bytes)` (the top 256 MiB
    /// on the 4 GiB GP107 plan). A refused lease is released before return.
    pub(crate) fn allocate_vram(
        &mut self,
        bytes: u64,
        alignment: u64,
    ) -> Result<FbAllocation, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let mut lease = self
            .owner
            .allocate(bytes, alignment)
            .map_err(StageFError::Fb)?;
        let start = lease.address();
        let end = start.checked_add(lease.bytes());
        if end.is_none_or(|end| {
            start < self.plan.segments.local_bytes || end > self.plan.memory.fb_bytes
        }) {
            let _ = self.owner.release(&mut lease);
            return Err(StageFError::Reserve);
        }
        Ok(lease)
    }

    #[allow(dead_code)]
    pub(crate) fn release_vram(&mut self, lease: &mut FbAllocation) -> Result<(), StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        self.owner.release(lease).map_err(StageFError::Fb)
    }

    fn allocate_channel_pages(&mut self) -> Result<(u64, u64, u64, u64), StageFError> {
        const SIZES: [u64; 4] = [
            ROOT_SHIM_BYTES,
            INSTANCE_BYTES,
            GPFIFO_BYTES,
            USERD_PAGE_BYTES,
        ];
        let mut pages = [0u64; 4];
        for (index, &bytes) in SIZES.iter().enumerate() {
            match self.allocate_vram(bytes, bytes) {
                Ok(lease) => pages[index] = lease.address(),
                Err(error) => {
                    for (earlier, &earlier_bytes) in SIZES[..index].iter().enumerate() {
                        let _ = self.owner.release_range(pages[earlier], earlier_bytes);
                    }
                    return Err(error);
                }
            }
        }
        Ok((pages[0], pages[1], pages[2], pages[3]))
    }

    fn slot_index(&self, system: bool, handle: u32) -> Option<usize> {
        self.roots[..usize::from(self.root_count)]
            .iter()
            .position(|slot| slot.used && slot.system == system && slot.handle == handle)
    }

    pub(crate) fn root_shim(&self, system: bool, handle: u32) -> Option<u64> {
        let index = self.slot_index(system, handle)?;
        let slot = self.roots[index];
        slot.used.then_some(slot.shim_fb)
    }

    pub(crate) fn root_for_handle(&self, handle: u32) -> Option<RootSlot> {
        self.roots[..usize::from(self.root_count)]
            .iter()
            .find(|slot| slot.used && slot.handle == handle)
            .copied()
    }

    #[allow(dead_code)]
    pub(crate) fn roots(&self) -> &[RootSlot] {
        &self.roots[..usize::from(self.root_count)]
    }

    /// Returns the context's channel slot, reserving a PDE3 root-shim page and
    /// a Pascal instance-block page from the persistent driver window on first
    /// use. The slot index is the Pascal CCSR channel id.
    #[inline(never)]
    pub(crate) fn ensure_channel(
        &mut self,
        system: bool,
        handle: u32,
    ) -> Result<RootSlot, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if let Some(index) = self.slot_index(system, handle) {
            return Ok(self.roots[index]);
        }
        let Some(index) = self.roots.iter().position(|slot| !slot.used) else {
            return Err(StageFError::Root(2));
        };
        let (shim_fb, instance_fb, gpfifo_fb, userd_fb) = self.allocate_channel_pages()?;
        let channel = u16::try_from(index).map_err(|_| StageFError::Root(2))?;
        self.roots[index] = RootSlot {
            used: true,
            system,
            bound: false,
            enabled: false,
            channel,
            handle,
            entries: 0,
            gpfifo_entries: GPFIFO_ENTRIES,
            root_pa: 0,
            shim_fb,
            instance_fb,
            gpfifo_fb,
            userd_fb,
        };
        if index >= usize::from(self.root_count) {
            self.root_count = (index + 1) as u8;
        }
        Ok(self.roots[index])
    }

    #[allow(dead_code)]
    pub(crate) fn ensure_root_shim(
        &mut self,
        system: bool,
        handle: u32,
    ) -> Result<u64, StageFError> {
        Ok(self.ensure_channel(system, handle)?.shim_fb)
    }

    /// Records the WDDM root table and bound channel state for a context slot.
    pub(crate) fn record_root(
        &mut self,
        system: bool,
        handle: u32,
        root_pa: u64,
        entries: u32,
    ) -> Result<(), StageFError> {
        let Some(index) = self.slot_index(system, handle) else {
            return Err(StageFError::Root(2));
        };
        self.roots[index].root_pa = root_pa;
        self.roots[index].entries = entries;
        self.roots[index].bound = true;
        self.roots[index].enabled = true;
        Ok(())
    }

    /// Releases one context's channel slot: marks it unused and returns its
    /// instance-block and root-shim pages to the persistent VRAM owner. The
    /// caller unbinds CCSR first. Release errors leave the slot reusable and
    /// only the failed range held until StopDevice drops the owner.
    #[inline(never)]
    pub(crate) fn release_root(&mut self, handle: u32) -> Result<Option<RootSlot>, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let Some(index) = self.roots[..usize::from(self.root_count)]
            .iter()
            .position(|slot| slot.used && slot.handle == handle)
        else {
            return Ok(None);
        };
        let slot = self.roots[index];
        self.roots[index] = RootSlot::EMPTY;
        while self.root_count > 0 && !self.roots[usize::from(self.root_count - 1)].used {
            self.root_count -= 1;
        }
        let mut error = None;
        for (address, bytes) in [
            (slot.userd_fb, USERD_PAGE_BYTES),
            (slot.gpfifo_fb, GPFIFO_BYTES),
            (slot.instance_fb, INSTANCE_BYTES),
            (slot.shim_fb, ROOT_SHIM_BYTES),
        ] {
            if let Err(fail) = self.owner.release_range(address, bytes) {
                error = Some(fail);
            }
        }
        match error {
            Some(fail) => Err(StageFError::Fb(fail)),
            None => Ok(Some(slot)),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/stage_f.rs"]
mod tests;
