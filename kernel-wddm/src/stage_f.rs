//! Stage F pre-GSP WDDM publication state, persistent VRAM owner, Pascal
//! channel/root-table bookkeeping, runlist membership and submission fences.
//!
//! `PreGspRuntime` is stored in `WddmAdapterContext` (all-zero is the
//! unpublished default) and is activated only by the explicit
//! `Trial\PreGspPublish` gate after `prepare_owned` succeeds: read-only probe,
//! reversible VRAM/WPR owner discovery, and `wddm_plan::publication` over the
//! BAR1 size, system memory and optional host aperture. Activation retains the
//! `FbOwner`, reserves a 4 KiB Pascal PDE3 root-shim page and channel pages
//! per slot, a 4 KiB BAR1 USERD pool, a 4 KiB runlist page and the Pascal BAR1
//! host-aperture/USERD table block from the driver's reserved VRAM window
//! (`local_bytes..fb_bytes`). `SetRootPageTable` later allocates a per-root
//! 3-page PDE1/PDE0/PTE table set, installs its PDE2 entry through a mapped
//! WDDM root page, and publishes the channel on runlist 0. Nothing in this
//! module publishes an adapter by itself.

use crate::fb::{FbAllocation, FbError, FbOwner};
use crate::pascal_mmu::{Bar1Window, ChannelPages, USERD_POOL_BYTES};
use crate::pci::MappedBar0;
use nv_win_abi::NvStatus;
use nv_win_core::fifo::pascal_channel::{
    self, GPFIFO_BYTES, GPFIFO_ENTRIES, USERD_BYTES, USERD_SLOTS,
};
use nv_win_core::gpu::gp106_gr_init::Topology;
use nv_win_core::gpu::pre_gsp::gr_plan::GrPlan;
use nv_win_core::gpu::pre_gsp::state_probe::PreGspStateProbe;
use nv_win_core::gpu::pre_gsp::wddm_plan::{self, PublicationPlan};
use nv_win_core::gpu::pre_gsp::{gr_boot, gr_ctx};
use nv_win_core::mmu::pascal_wddm::{
    self, Bar1Plan, CHANNEL_TABLE_BYTES, INSTANCE_BYTES, ROOT_SHIM_BYTES,
};
use nv_win_core::segments::HostAperture;
use nv_win_core::wddm_state::{scheduler_node, SCHEDULER_NODES};

const MAX_ROOTS: usize = 8;
/// Outstanding pre-GSP submission fences kept in the completion queue.
pub(crate) const PRE_GSP_SUBMISSIONS: usize = 256;
/// Pending-fence sentinel: complete immediately without waiting for GP_GET.
pub(crate) const NO_WAIT_CHANNEL: u16 = u16::MAX;
/// Pending-fence sentinel: complete immediately with a faulted packet.
pub(crate) const FAULT_CHANNEL: u16 = u16::MAX - 1;
const RUNLIST_PAGE_BYTES: u64 = 4096;
const MAX_RUNLIST_CHANNELS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageFError {
    NotPosted,
    Fb(FbError),
    Plan(wddm_plan::Error),
    NotPublished,
    Reserve,
    /// Pascal channel/root-shim failure detail: 1 invalid root/channel/alignment,
    /// 2 slot/table exhaustion, 3 shim/table/RAMFC encoding, 4 PRAMIN write,
    /// 5 WDDM root-table mapping/write, 6 CCSR status/enable, 7 GR context or
    /// GR table layout/geometry, 8 GR table/context PRAMIN write,
    /// `0x1000 | status` TLB invalidate.
    Root(u32),
    /// Pascal BAR1 host-aperture/USERD table owner failure detail: 1 existing/
    /// unreadable register state or unbound owner, 2 geometry/layout/range,
    /// 3 PRAMIN upload, 4 bind poll/verify, 5 TLB invalidate/flush, 6 BAR1
    /// window mapping, 7 USERD base verify.
    Bar1(u32),
    /// Pascal channel submission failure detail: 1 channel not bound/enabled,
    /// 2 ring full, 3 GPFIFO entry encoding, 4 PRAMIN/GP_GET, 5 doorbell write,
    /// 6 submission queue full.
    Submit(u32),
    /// Pascal runlist submission failure detail: 1 invalid shape, 2 PRAMIN
    /// upload/flush, 3 runlist submit/pending timeout.
    Runlist(u32),
}

impl StageFError {
    /// Stable `PreGspPub` / `PreGspRoot` failure code: 1 not POSTed, 2 FB
    /// owner, 3 plan, 4 not published, 5 driver VRAM reserve, 6 root shim,
    /// 7 BAR1 host-aperture/USERD binding, 8 channel submission, 9 runlist
    /// submission.
    pub(crate) const fn code(self) -> u32 {
        match self {
            Self::NotPosted => 1,
            Self::Fb(_) => 2,
            Self::Plan(_) => 3,
            Self::NotPublished => 4,
            Self::Reserve => 5,
            Self::Root(_) => 6,
            Self::Bar1(_) => 7,
            Self::Submit(_) => 8,
            Self::Runlist(_) => 9,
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
            Self::Root(detail)
            | Self::Bar1(detail)
            | Self::Submit(detail)
            | Self::Runlist(detail) => detail,
        }
    }
}

/// One WDDM context's Pascal channel allocation: PDE3 root-shim page, Pascal
/// instance-block page, 4 KiB GPFIFO ring page and its slice of the shared
/// USERD pool, plus the per-root channel table set and CCSR channel id.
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
    /// Host producer index (`GP_PUT`) tracked per channel.
    pub put: u32,
    pub root_pa: u64,
    pub tables_fb: u64,
    pub shim_fb: u64,
    pub instance_fb: u64,
    pub gpfifo_fb: u64,
    pub userd_fb: u64,
    /// Per-channel GR MAIN context VRAM lease (`main_bytes` rounded to 4 KiB),
    /// its GPU VA in the driver's private PDE2[3] window, and whether the
    /// golden image has been cloned into it.
    pub gr_ctx_fb: u64,
    pub gr_ctx_bytes: u64,
    pub gr_ctx_va: u64,
    pub gr_ctx_ready: bool,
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
        put: 0,
        root_pa: 0,
        tables_fb: 0,
        shim_fb: 0,
        instance_fb: 0,
        gpfifo_fb: 0,
        userd_fb: 0,
        gr_ctx_fb: 0,
        gr_ctx_bytes: 0,
        gr_ctx_va: 0,
        gr_ctx_ready: false,
    };
}

/// One address space's 3-page Pascal channel table set (PDE1, PDE0, PTE page
/// at `tables_fb`) installed into the WDDM root page `root_pa` at
/// [`pascal_wddm::CHANNEL_PD2_INDEX`]. Contexts sharing a process root share
/// one table set and get distinct PTE slots inside the PTE page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RootTable {
    pub used: bool,
    pub root_pa: u64,
    pub tables_fb: u64,
    /// Encoded single Pascal video-memory PDE2 word installed in the root.
    pub pde: u64,
    pub users: u8,
    /// Auxiliary per-root GR leaf-table block (`GR_ROOT_TABLE_BYTES`): two
    /// global PTE pages plus one PTE page per channel slot, allocated when GR
    /// ownership is active and released with the base table set.
    pub gr_tables_fb: u64,
}

impl RootTable {
    const EMPTY: Self = Self {
        used: false,
        root_pa: 0,
        tables_fb: 0,
        pde: 0,
        users: 0,
        gr_tables_fb: 0,
    };
}

/// One queued WDDM submission fence. `channel < 8` waits for the channel's
/// `GP_GET` to advance past `slot`; [`NO_WAIT_CHANNEL`] completes immediately;
/// [`FAULT_CHANNEL`] completes immediately as a faulted packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingFence {
    pub seq: u32,
    pub fence: u32,
    pub node: u32,
    pub engine: u32,
    pub channel: u16,
    pub slot: u16,
}

impl PendingFence {
    const EMPTY: Self = Self {
        seq: 0,
        fence: 0,
        node: 0,
        engine: 0,
        channel: 0,
        slot: 0,
    };
}

/// One completed submission fence handed to the pre-GSP poller for
/// `DxgkCbNotifyInterrupt` delivery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompletedFence {
    pub seq: u32,
    pub fence: u32,
    pub node: u32,
    pub engine: u32,
    pub faulted: bool,
    pub channel: u16,
}

impl CompletedFence {
    pub(crate) const EMPTY: Self = Self {
        seq: 0,
        fence: 0,
        node: 0,
        engine: 0,
        faulted: false,
        channel: 0,
    };
}

/// Persistent Pascal GR/golden-context ownership. The VRAM lease holds the
/// instance page/global context buffers/hub MMU debug buffers contiguously
/// followed by the page-table block (`table_bytes`); `mmu_state` is the saved
/// pre-bring-up PMC/hub snapshot used to quiesce GR on unpublish.
pub(crate) struct GrOwner {
    pub(crate) owned: bool,
    pub(crate) plan: GrPlan,
    pub(crate) table_bytes: u64,
    pub(crate) vram: FbAllocation,
    pub(crate) mmu_state: gr_boot::MmuState,
    pub(crate) context: gr_boot::GrContextSizes,
    pub(crate) topology: Topology,
    pub(crate) golden_step: u32,
}

impl GrOwner {
    pub(crate) const EMPTY: Self = Self {
        owned: false,
        plan: GrPlan::EMPTY,
        table_bytes: 0,
        vram: FbAllocation::empty(),
        mmu_state: gr_boot::MmuState::EMPTY,
        context: gr_boot::GrContextSizes::EMPTY,
        topology: Topology::EMPTY,
        golden_step: 0,
    };
}

/// All-zero-valid unpublished Stage F state; zeroed pool memory is `EMPTY`.
pub(crate) struct PreGspRuntime {
    pub published: bool,
    pub plan: PublicationPlan,
    owner: FbOwner,
    /// Persistent GR/golden context owned by this publication.
    gr: GrOwner,
    roots: [RootSlot; MAX_ROOTS],
    root_count: u8,
    root_tables: [RootTable; MAX_ROOTS],
    userd_pool_fb: u64,
    /// BAR1 table block base (PD3/PD2/PD1/PD0/big tables, small table, instance).
    bar1_fb: u64,
    bar1_plan: Bar1Plan,
    bar1_bound: bool,
    previous_block: u32,
    previous_userd: u32,
    bar1_window: Bar1Window,
    runlist_fb: u64,
    runlist_entries: u32,
    /// Serializes pre-GSP channel/root/queue state between PASSIVE setup and
    /// DISPATCH-level submissions/polling. Never held across an OS mapping.
    lock: crate::sync::SpinLock,
    /// Serializes runlist submission sequences (`0x2270`/`0x2274`/`0x2284`).
    runlist_lock: crate::sync::SpinLock,
    pending: [PendingFence; PRE_GSP_SUBMISSIONS],
    pending_len: u16,
    next_seq: u32,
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
        gr: GrOwner::EMPTY,
        roots: [RootSlot::EMPTY; MAX_ROOTS],
        root_count: 0,
        root_tables: [RootTable::EMPTY; MAX_ROOTS],
        userd_pool_fb: 0,
        bar1_fb: 0,
        bar1_plan: Bar1Plan::EMPTY,
        bar1_bound: false,
        previous_block: 0,
        previous_userd: 0,
        bar1_window: Bar1Window::EMPTY,
        runlist_fb: 0,
        runlist_entries: 0,
        lock: crate::sync::SpinLock::uninit(),
        runlist_lock: crate::sync::SpinLock::uninit(),
        pending: [PendingFence::EMPTY; PRE_GSP_SUBMISSIONS],
        pending_len: 0,
        next_seq: 0,
    };

    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        !self.published
            && self.plan == PublicationPlan::EMPTY
            && self.owner.is_empty()
            && !self.gr.owned
            && !self.gr.vram.is_held()
            && self.root_count == 0
            && self.userd_pool_fb == 0
            && self.bar1_fb == 0
            && self.bar1_plan.is_empty()
            && !self.bar1_bound
            && !self.bar1_window.is_mapped()
            && self.runlist_fb == 0
            && self.runlist_entries == 0
            && self.pending_len == 0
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
    /// the shared USERD pool page, the Pascal BAR1 host-aperture/USERD table
    /// block, runlist page and system-context Pascal channel pages from the
    /// driver VRAM window; any failure leaves the runtime unpublished.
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
        let bar1_plan = pascal_wddm::bar1_plan(plan.memory.bar1_bytes, plan.segments.host_aperture)
            .ok_or(StageFError::Bar1(2))?;
        unsafe {
            self.lock.init();
            self.runlist_lock.init();
        }
        self.published = true;
        self.plan = plan;
        self.owner = owner;
        self.gr = GrOwner::EMPTY;
        self.root_count = 0;
        self.roots = [RootSlot::EMPTY; MAX_ROOTS];
        self.root_tables = [RootTable::EMPTY; MAX_ROOTS];
        self.bar1_plan = bar1_plan;
        self.bar1_bound = false;
        self.previous_block = 0;
        self.previous_userd = 0;
        self.runlist_entries = 0;
        self.pending_len = 0;
        self.next_seq = 0;
        let result = (|| -> Result<(), StageFError> {
            let userd_pool_fb = self.allocate_vram(USERD_POOL_BYTES, 0x1000)?.address();
            let bar1_fb = self
                .allocate_vram(
                    bar1_plan.allocation_bytes(),
                    pascal_wddm::BAR1_HOST_PAGE_BYTES,
                )?
                .address();
            let runlist_fb = self
                .allocate_vram(RUNLIST_PAGE_BYTES, RUNLIST_PAGE_BYTES)?
                .address();
            let pages = self.allocate_channel_pages()?;
            self.userd_pool_fb = userd_pool_fb;
            self.bar1_fb = bar1_fb;
            self.runlist_fb = runlist_fb;
            self.roots[0] = RootSlot {
                used: true,
                system: true,
                bound: false,
                enabled: false,
                channel: 0,
                handle: 0,
                entries: 0,
                gpfifo_entries: GPFIFO_ENTRIES,
                put: 0,
                root_pa: 0,
                tables_fb: 0,
                shim_fb: pages.shim_fb,
                instance_fb: pages.instance_fb,
                gpfifo_fb: pages.gpfifo_fb,
                userd_fb: userd_pool_fb,
                gr_ctx_fb: 0,
                gr_ctx_bytes: 0,
                gr_ctx_va: 0,
                gr_ctx_ready: false,
            };
            self.root_count = 1;
            Ok(())
        })();
        if let Err(error) = result {
            let mut unmapped = MappedBar0::unmapped();
            self.unpublish(&mut unmapped);
            return Err(error);
        }
        Ok(())
    }

    /// Stops every bound channel, removes publication state, restores the BAR1
    /// USERD registers if bound, unmaps the BAR1 window and drops the persistent
    /// VRAM owner. Active reservations live in that owner and disappear with it.
    pub(crate) fn unpublish(&mut self, bar0: &mut MappedBar0) {
        for index in 0..MAX_ROOTS {
            let slot = self.roots[index];
            if !slot.bound {
                continue;
            }
            if let Err(error) = self.stop_channel(bar0, slot.handle) {
                crate::klog::record(
                    b"PreGspChan",
                    u64::MAX,
                    u64::from(error.code()),
                    u64::from(error.detail()),
                    u64::from(slot.handle),
                );
            }
        }
        // Channels are off the runlist before GR is taken down.
        if self.gr.owned {
            let detail = {
                let mut io = crate::gr::GrIo::new(bar0);
                let cleanup = gr_boot::restore_gr_state(&mut io, &self.gr.mmu_state);
                match (cleanup, io.error()) {
                    (Ok(()), None) => 0,
                    (Err(error), _) => 0x100 | error.detail(),
                    (Ok(()), Some(status)) => 0x1_0000 | status.0,
                }
            };
            if detail != 0 {
                crate::klog::record(b"PreGspGrOwn", 4, u64::from(detail), 0, 0);
            }
        }
        self.gr = GrOwner::EMPTY;
        if self.bar1_bound
            && crate::pascal_mmu::restore_userd_bar1(bar0, self.previous_block, self.previous_userd)
                .is_err()
        {
            crate::klog::record(
                b"PreGspBar1",
                0,
                u64::from(self.previous_block),
                u64::from(self.previous_userd),
                0,
            );
        }
        unsafe { self.bar1_window.unmap() };
        self.bar1_bound = false;
        self.previous_block = 0;
        self.previous_userd = 0;
        self.published = false;
        self.plan = PublicationPlan::EMPTY;
        self.owner = FbOwner::empty();
        self.root_count = 0;
        self.roots = [RootSlot::EMPTY; MAX_ROOTS];
        self.root_tables = [RootTable::EMPTY; MAX_ROOTS];
        self.userd_pool_fb = 0;
        self.bar1_fb = 0;
        self.bar1_plan = Bar1Plan::EMPTY;
        self.runlist_fb = 0;
        self.runlist_entries = 0;
        self.pending_len = 0;
        self.next_seq = 0;
    }

    /// Persistent driver VRAM owner, valid only while published.
    pub(crate) fn owner_bytes(&self) -> u64 {
        self.owner.bytes()
    }

    #[allow(dead_code)]
    pub(crate) fn owner_free_ranges(&self) -> &[(u64, u64)] {
        self.owner.free_ranges()
    }

    #[allow(dead_code)]
    pub(crate) fn userd_pool_fb(&self) -> u64 {
        self.userd_pool_fb
    }

    #[allow(dead_code)]
    pub(crate) fn bar1_fb(&self) -> u64 {
        self.bar1_fb
    }

    #[allow(dead_code)]
    pub(crate) fn bar1_plan(&self) -> Bar1Plan {
        self.bar1_plan
    }

    #[allow(dead_code)]
    pub(crate) fn bar1_userd_va(&self) -> u64 {
        self.bar1_plan.userd_va
    }

    #[allow(dead_code)]
    pub(crate) fn runlist_fb(&self) -> u64 {
        self.runlist_fb
    }

    #[allow(dead_code)]
    pub(crate) fn runlist_entries(&self) -> u32 {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.runlist_entries
    }

    #[allow(dead_code)]
    pub(crate) fn pending_count(&self) -> usize {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        usize::from(self.pending_len)
    }

    #[allow(dead_code)]
    pub(crate) fn has_pending(&self) -> bool {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.pending_len != 0
    }

    #[allow(dead_code)]
    pub(crate) fn bar1_bound(&self) -> bool {
        self.bar1_bound
    }

    /// Reads one word of the mapped BAR1 USERD window (diagnostics/tests).
    #[allow(dead_code)]
    pub(crate) fn bar1_window_word(&self, offset: u32) -> Option<u32> {
        self.bar1_window.read32(offset)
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

    /// Retains a combined GR staging/table VRAM lease and its brought-up
    /// golden-context state. Invalid geometry or range releases the lease and
    /// leaves any earlier ownership untouched.
    #[inline(never)]
    pub(crate) fn retain_gr(
        &mut self,
        plan: GrPlan,
        mut vram: FbAllocation,
        mmu_state: gr_boot::MmuState,
        context: gr_boot::GrContextSizes,
        topology: Topology,
        golden_step: u32,
    ) -> Result<(), StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let Some(table_bytes) = plan.page_table_bytes() else {
            let _ = self.release_vram(&mut vram);
            return Err(StageFError::Reserve);
        };
        let Some(total) = plan.mapped_bytes().checked_add(table_bytes) else {
            let _ = self.release_vram(&mut vram);
            return Err(StageFError::Reserve);
        };
        let start = vram.address();
        let end = start.checked_add(vram.bytes());
        let valid = !self.gr.owned
            && !plan.is_empty()
            && plan.golden_ctx_bytes != 0
            && vram.is_held()
            && vram.bytes() == total
            && start & 0xfff == 0
            && start >= self.plan.segments.local_bytes
            && end.is_some_and(|end| end <= self.plan.memory.fb_bytes);
        if !valid {
            let _ = self.release_vram(&mut vram);
            return Err(StageFError::Reserve);
        }
        self.gr = GrOwner {
            owned: true,
            plan,
            table_bytes,
            vram,
            mmu_state,
            context,
            topology,
            golden_step,
        };
        Ok(())
    }

    pub(crate) fn gr_owned(&self) -> bool {
        self.gr.owned
    }

    #[allow(dead_code)]
    pub(crate) fn gr_instance_fb(&self) -> u64 {
        if self.gr.owned {
            self.gr.vram.address()
        } else {
            0
        }
    }

    #[allow(dead_code)]
    pub(crate) fn gr_table_fb(&self) -> u64 {
        if self.gr.owned {
            self.gr.vram.address() + self.gr.plan.mapped_bytes()
        } else {
            0
        }
    }

    /// VRAM address of the persistent golden MAIN context image inside the
    /// combined GR lease (zero when no GR owner is retained).
    #[allow(dead_code)]
    pub(crate) fn gr_main_ctx_fb(&self) -> u64 {
        if self.gr.owned && self.gr.plan.golden_ctx_bytes != 0 {
            self.gr.vram.address() + self.gr.plan.golden_ctx_offset()
        } else {
            0
        }
    }

    /// GPU virtual address of the golden MAIN context image.
    #[allow(dead_code)]
    pub(crate) fn gr_main_ctx_va(&self) -> u64 {
        if self.gr.owned && self.gr.plan.golden_ctx_bytes != 0 {
            self.gr.plan.golden_ctx_va()
        } else {
            0
        }
    }

    /// Reserve capacity of the golden MAIN context region.
    #[allow(dead_code)]
    pub(crate) fn gr_main_ctx_capacity(&self) -> u64 {
        if self.gr.owned {
            self.gr.plan.golden_ctx_bytes
        } else {
            0
        }
    }

    #[allow(dead_code)]
    pub(crate) fn gr_plan(&self) -> GrPlan {
        self.gr.plan
    }

    #[allow(dead_code)]
    pub(crate) fn gr_context(&self) -> gr_boot::GrContextSizes {
        self.gr.context
    }

    #[allow(dead_code)]
    pub(crate) fn gr_topology(&self) -> Topology {
        self.gr.topology
    }

    #[allow(dead_code)]
    pub(crate) fn gr_golden_step(&self) -> u32 {
        self.gr.golden_step
    }

    #[allow(dead_code)]
    pub(crate) fn gr_table_bytes(&self) -> u64 {
        self.gr.table_bytes
    }

    fn allocate_channel_pages(&mut self) -> Result<ChannelAllocation, StageFError> {
        const SIZES: [u64; 3] = [ROOT_SHIM_BYTES, INSTANCE_BYTES, GPFIFO_BYTES];
        let mut pages = [0u64; 3];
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
        Ok(ChannelAllocation {
            shim_fb: pages[0],
            instance_fb: pages[1],
            gpfifo_fb: pages[2],
        })
    }

    fn slot_index(&self, system: bool, handle: u32) -> Option<usize> {
        self.roots[..usize::from(self.root_count)]
            .iter()
            .position(|slot| slot.used && slot.system == system && slot.handle == handle)
    }

    fn handle_index(&self, handle: u32) -> Option<usize> {
        self.roots[..usize::from(self.root_count)]
            .iter()
            .position(|slot| slot.used && slot.handle == handle)
    }

    pub(crate) fn root_shim(&self, system: bool, handle: u32) -> Option<u64> {
        let index = self.slot_index(system, handle)?;
        let slot = self.roots[index];
        slot.used.then_some(slot.shim_fb)
    }

    pub(crate) fn root_for_handle(&self, handle: u32) -> Option<RootSlot> {
        let index = self.handle_index(handle)?;
        Some(self.roots[index])
    }

    #[allow(dead_code)]
    pub(crate) fn roots(&self) -> &[RootSlot] {
        &self.roots[..usize::from(self.root_count)]
    }

    #[allow(dead_code)]
    pub(crate) fn root_tables(&self) -> &[RootTable] {
        &self.root_tables
    }

    /// PDE2 entry that must stay installed at `root_pa`'s private channel
    /// index, used by the pre-GSP CPU page-table update path.
    pub(crate) fn root_entry_for_pa(&self, root_pa: u64) -> Option<u64> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published || root_pa == 0 {
            return None;
        }
        self.root_tables
            .iter()
            .find(|table| table.used && table.root_pa == root_pa && table.users > 0)
            .map(|table| table.pde)
    }

    /// Returns the context's channel slot, reserving PDE3 root-shim, Pascal
    /// instance-block, GPFIFO ring and (while persistent GR ownership is held)
    /// per-channel GR MAIN context pages from the persistent driver window on
    /// first use, plus a 512-byte slice of the shared USERD pool. The slot
    /// index is the Pascal CCSR channel id.
    #[inline(never)]
    pub(crate) fn ensure_channel(
        &mut self,
        system: bool,
        handle: u32,
    ) -> Result<RootSlot, StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if let Some(index) = self.slot_index(system, handle) {
            return Ok(self.roots[index]);
        }
        let Some(index) = self.roots.iter().position(|slot| !slot.used) else {
            return Err(StageFError::Root(2));
        };
        let channel = u16::try_from(index).map_err(|_| StageFError::Root(2))?;
        if u32::from(channel) >= USERD_SLOTS {
            return Err(StageFError::Root(2));
        }
        let pages = self.allocate_channel_pages()?;
        let mut gr_ctx_fb = 0u64;
        let mut gr_ctx_bytes = 0u64;
        let mut gr_ctx_va = 0u64;
        if self.gr.owned {
            let Some(va) = pascal_wddm::gr_ctx_va(channel) else {
                let _ = self.owner.release_range(pages.gpfifo_fb, GPFIFO_BYTES);
                let _ = self.owner.release_range(pages.instance_fb, INSTANCE_BYTES);
                let _ = self.owner.release_range(pages.shim_fb, ROOT_SHIM_BYTES);
                return Err(StageFError::Root(2));
            };
            let Some(ctx) = gr_ctx::MainContext::new(va, self.gr.context.main) else {
                let _ = self.owner.release_range(pages.gpfifo_fb, GPFIFO_BYTES);
                let _ = self.owner.release_range(pages.instance_fb, INSTANCE_BYTES);
                let _ = self.owner.release_range(pages.shim_fb, ROOT_SHIM_BYTES);
                return Err(StageFError::Root(7));
            };
            let wanted = u64::from(ctx.map_bytes());
            match self.allocate_vram(wanted, 0x1000) {
                Ok(mut lease) => {
                    if lease.bytes() != wanted || lease.address() & 0xfff != 0 {
                        let _ = self.release_vram(&mut lease);
                        let _ = self.owner.release_range(pages.gpfifo_fb, GPFIFO_BYTES);
                        let _ = self.owner.release_range(pages.instance_fb, INSTANCE_BYTES);
                        let _ = self.owner.release_range(pages.shim_fb, ROOT_SHIM_BYTES);
                        return Err(StageFError::Root(7));
                    }
                    gr_ctx_fb = lease.address();
                    gr_ctx_bytes = lease.bytes();
                    gr_ctx_va = va;
                }
                Err(error) => {
                    let _ = self.owner.release_range(pages.gpfifo_fb, GPFIFO_BYTES);
                    let _ = self.owner.release_range(pages.instance_fb, INSTANCE_BYTES);
                    let _ = self.owner.release_range(pages.shim_fb, ROOT_SHIM_BYTES);
                    return Err(error);
                }
            }
        }
        let userd_fb = self.userd_pool_fb + u64::from(channel) * USERD_BYTES;
        self.roots[index] = RootSlot {
            used: true,
            system,
            bound: false,
            enabled: false,
            channel,
            handle,
            entries: 0,
            gpfifo_entries: GPFIFO_ENTRIES,
            put: 0,
            root_pa: 0,
            tables_fb: 0,
            shim_fb: pages.shim_fb,
            instance_fb: pages.instance_fb,
            gpfifo_fb: pages.gpfifo_fb,
            userd_fb,
            gr_ctx_fb,
            gr_ctx_bytes,
            gr_ctx_va,
            gr_ctx_ready: false,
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

    /// Allocates the per-root auxiliary GR leaf-table block on first use,
    /// maps the shared global staging range into it, clones the persistent
    /// golden MAIN image into this channel's context buffer (patching the GP107
    /// cloned-context header), and maps the channel context at its private VA.
    /// Caller holds the state spinlock. No-op while GR ownership is disabled.
    fn prepare_gr_channel_locked(
        &mut self,
        bar0: &mut MappedBar0,
        slot_index: usize,
        table_index: usize,
    ) -> Result<(), StageFError> {
        if !self.gr.owned {
            return Ok(());
        }
        let tables_fb = self.root_tables[table_index].tables_fb;
        let channel = self.roots[slot_index].channel;
        let va = pascal_wddm::gr_ctx_va(channel).ok_or(StageFError::Root(7))?;
        let ctx = gr_ctx::MainContext::new(va, self.gr.context.main).ok_or(StageFError::Root(7))?;
        let wanted = u64::from(ctx.map_bytes());
        if self.roots[slot_index].gr_ctx_fb == 0 {
            let mut lease = self.allocate_vram(wanted, 0x1000)?;
            if lease.bytes() != wanted || lease.address() & 0xfff != 0 {
                let _ = self.release_vram(&mut lease);
                return Err(StageFError::Root(7));
            }
            self.roots[slot_index].gr_ctx_fb = lease.address();
            self.roots[slot_index].gr_ctx_bytes = lease.bytes();
            self.roots[slot_index].gr_ctx_va = va;
            self.roots[slot_index].gr_ctx_ready = false;
        }
        if self.roots[slot_index].gr_ctx_bytes != wanted || self.roots[slot_index].gr_ctx_va != va {
            return Err(StageFError::Root(7));
        }
        let mut gr_tables_fb = self.root_tables[table_index].gr_tables_fb;
        if gr_tables_fb == 0 {
            let mut lease = self.allocate_vram(pascal_wddm::GR_ROOT_TABLE_BYTES, 0x1000)?;
            if lease.bytes() != pascal_wddm::GR_ROOT_TABLE_BYTES || lease.address() & 0xfff != 0 {
                let _ = self.release_vram(&mut lease);
                return Err(StageFError::Root(7));
            }
            let fb = lease.address();
            let staging = self.gr_instance_fb();
            if let Err(error) = crate::pascal_mmu::write_gr_root_tables(
                bar0,
                tables_fb,
                fb,
                staging,
                self.gr.plan.total_bytes,
            ) {
                let _ = self
                    .owner
                    .release_range(fb, pascal_wddm::GR_ROOT_TABLE_BYTES);
                return Err(error);
            }
            self.root_tables[table_index].gr_tables_fb = fb;
            gr_tables_fb = fb;
        }
        let ctx_fb = self.roots[slot_index].gr_ctx_fb;
        if !self.roots[slot_index].gr_ctx_ready {
            let golden = self.gr_main_ctx_fb();
            if golden == 0 {
                return Err(StageFError::Root(7));
            }
            crate::pascal_mmu::copy_fb_bytes(
                bar0,
                ctx_fb,
                golden,
                u64::from(self.gr.context.main),
            )?;
            crate::pascal_mmu::write_gr_context_header(bar0, ctx_fb)?;
            self.roots[slot_index].gr_ctx_ready = true;
        }
        crate::pascal_mmu::map_gr_context(bar0, tables_fb, gr_tables_fb, channel, ctx_fb, wanted)?;
        Ok(())
    }

    fn attach_root_locked(
        &mut self,
        bar0: &mut MappedBar0,
        root: &mut crate::pascal_mmu::RootPage,
        old_root: Option<&mut crate::pascal_mmu::RootPage>,
        handle: u32,
        root_pa: u64,
    ) -> Result<u64, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let Some(index) = self.handle_index(handle) else {
            return Err(StageFError::Root(2));
        };
        let slot = self.roots[index];
        if slot.root_pa == root_pa && slot.tables_fb != 0 {
            if self.gr.owned {
                if let Some(table_index) = self.root_tables.iter().position(|table| {
                    table.used && table.root_pa == root_pa && table.tables_fb == slot.tables_fb
                }) {
                    self.prepare_gr_channel_locked(bar0, index, table_index)?;
                }
            }
            return Ok(slot.tables_fb);
        }
        if slot.root_pa != 0 {
            let error = self.detach_root_of_slot(bar0, old_root, slot);
            self.roots[index].root_pa = 0;
            self.roots[index].tables_fb = 0;
            if let Some(error) = error {
                return Err(error);
            }
        }
        let table_index = if let Some(found) = self
            .root_tables
            .iter()
            .position(|table| table.used && table.root_pa == root_pa)
        {
            let users = self.root_tables[found].users;
            if users == 0 {
                // A previous clear failed and kept the table set allocated;
                // re-install the same PDE2 word for the new user.
                let pde = self.root_tables[found].pde;
                root.write_channel_entry(pde)?;
            }
            self.root_tables[found].users = users.saturating_add(1);
            found
        } else {
            let Some(table_index) = self.root_tables.iter().position(|table| !table.used) else {
                return Err(StageFError::Root(2));
            };
            let tables_fb = self.allocate_vram(CHANNEL_TABLE_BYTES, 0x1000)?.address();
            let prepared = (|| -> Result<u64, StageFError> {
                crate::pascal_mmu::write_root_tables(bar0, tables_fb)?;
                let pde =
                    pascal_wddm::channel_root_entry(tables_fb).map_err(|_| StageFError::Root(3))?;
                root.write_channel_entry(pde)?;
                Ok(pde)
            })();
            let pde = match prepared {
                Ok(pde) => pde,
                Err(error) => {
                    let _ = self.owner.release_range(tables_fb, CHANNEL_TABLE_BYTES);
                    return Err(error);
                }
            };
            self.root_tables[table_index] = RootTable {
                used: true,
                root_pa,
                tables_fb,
                pde,
                users: 1,
                gr_tables_fb: 0,
            };
            table_index
        };
        let tables_fb = self.root_tables[table_index].tables_fb;
        self.roots[index].root_pa = root_pa;
        self.roots[index].tables_fb = tables_fb;
        if let Err(error) = self.prepare_gr_channel_locked(bar0, index, table_index) {
            let attached = self.roots[index];
            self.roots[index].root_pa = 0;
            self.roots[index].tables_fb = 0;
            let _ = self.detach_root_of_slot(bar0, Some(root), attached);
            return Err(error);
        }
        Ok(tables_fb)
    }

    /// Attaches the slot for `handle` to the channel table set of the WDDM
    /// root `root_pa`, creating and installing the per-root 12 KiB table set
    /// on first use. A context already attached to the same root returns its
    /// existing table set; moving to another root detaches from the old one.
    /// The WDDM root pages are mapped/unmapped outside the state spinlock.
    #[inline(never)]
    pub(crate) fn attach_root(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
        root_pa: u64,
        num_entries: u32,
    ) -> Result<u64, StageFError> {
        if root_pa == 0
            || root_pa & 0xfff != 0
            || num_entries <= pascal_wddm::CHANNEL_PD2_INDEX
            || num_entries > 512
        {
            return Err(StageFError::Root(1));
        }
        let mut root = unsafe { crate::pascal_mmu::RootPage::map(root_pa)? };
        let old_pa = self.root_for_handle(handle).map_or(0, |slot| slot.root_pa);
        let mut old_root = if old_pa != 0 && old_pa != root_pa {
            unsafe { crate::pascal_mmu::RootPage::map(old_pa) }.ok()
        } else {
            None
        };
        let result = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            self.attach_root_locked(bar0, &mut root, old_root.as_mut(), handle, root_pa)
        };
        if let Some(page) = old_root {
            unsafe { page.unmap() };
        }
        unsafe { root.unmap() };
        result
    }

    /// Detaches one slot's root-table reference. Returns the first failure but
    /// always removes the slot's reference so the caller can continue cleanup.
    fn detach_root_of_slot(
        &mut self,
        bar0: &mut MappedBar0,
        root: Option<&mut crate::pascal_mmu::RootPage>,
        slot: RootSlot,
    ) -> Option<StageFError> {
        if slot.root_pa == 0 || slot.tables_fb == 0 {
            return None;
        }
        let Some(index) = self.root_tables.iter().position(|table| {
            table.used && table.root_pa == slot.root_pa && table.tables_fb == slot.tables_fb
        }) else {
            return None;
        };
        let table = self.root_tables[index];
        let mut error = None;
        if table.gr_tables_fb != 0 {
            if let Err(fail) = crate::pascal_mmu::clear_gr_context(
                bar0,
                table.tables_fb,
                table.gr_tables_fb,
                slot.channel,
            ) {
                error = Some(fail);
            }
        }
        if table.users > 1 {
            self.root_tables[index].users = table.users - 1;
            if let Err(fail) =
                crate::pascal_mmu::clear_slot_mappings(bar0, table.tables_fb, slot.channel)
            {
                if error.is_none() {
                    error = Some(fail);
                }
            }
        } else {
            let cleared = match root {
                Some(page) => page.write_channel_entry(0),
                None => Err(StageFError::Root(5)),
            };
            match cleared {
                Ok(()) => {
                    if let Err(fail) = self
                        .owner
                        .release_range(table.tables_fb, CHANNEL_TABLE_BYTES)
                    {
                        error = Some(StageFError::Fb(fail));
                    }
                    if table.gr_tables_fb != 0 {
                        if let Err(fail) = self
                            .owner
                            .release_range(table.gr_tables_fb, pascal_wddm::GR_ROOT_TABLE_BYTES)
                        {
                            if error.is_none() {
                                error = Some(StageFError::Fb(fail));
                            }
                        }
                    }
                    self.root_tables[index] = RootTable::EMPTY;
                }
                Err(fail) => {
                    // Keep the table pages alive so the WDDM root entry can
                    // never dangle into released VRAM.
                    self.root_tables[index].users = 0;
                    error = Some(fail);
                }
            }
        }
        error
    }

    /// Records the WDDM root table and bound channel state for a context slot.
    /// A newly bound channel starts at `GP_PUT` 0; one that was already bound
    /// keeps its ring position.
    pub(crate) fn record_root(
        &mut self,
        system: bool,
        handle: u32,
        root_pa: u64,
        entries: u32,
    ) -> Result<(), StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let Some(index) = self.slot_index(system, handle) else {
            return Err(StageFError::Root(2));
        };
        self.roots[index].root_pa = root_pa;
        self.roots[index].entries = entries;
        if !self.roots[index].bound {
            self.roots[index].put = 0;
        }
        self.roots[index].bound = true;
        self.roots[index].enabled = true;
        Ok(())
    }

    /// Disables a bound channel in CCSR and publishes the runlist without it.
    /// Its ring, USERD and queued fences stay valid. A failure leaves the slot
    /// bound, because the GPU can still own its memory.
    #[inline(never)]
    pub(crate) fn suspend_channel(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<(), StageFError> {
        let channel = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            let index = self.handle_index(handle).ok_or(StageFError::Root(2))?;
            self.roots[index].enabled = false;
            self.roots[index].channel
        };
        crate::pascal_mmu::disable_channel(bar0, channel)?;
        self.publish_runlist(bar0)
    }

    /// Suspends and unbinds `handle`'s channel. Its queued fences become
    /// faulted so they never wait on a recycled slot. Does nothing for a slot
    /// that is not bound. After a failure the channel memory must be kept.
    #[inline(never)]
    pub(crate) fn stop_channel(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<(), StageFError> {
        let Some(slot) = self.root_for_handle(handle).filter(|slot| slot.bound) else {
            return Ok(());
        };
        self.suspend_channel(bar0, handle)?;
        crate::pascal_mmu::unbind_channel(bar0, slot.channel)?;
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.roots[usize::from(slot.channel)].bound = false;
        for record in &mut self.pending[..usize::from(self.pending_len)] {
            if record.channel == slot.channel {
                record.channel = FAULT_CHANNEL;
            }
        }
        Ok(())
    }

    /// Releases one context's channel slot: detaches its per-root table
    /// reference (clearing its PTEs or the root PDE2 entry and releasing the
    /// tables when the last user leaves) and returns its GPFIFO, instance and
    /// root-shim pages to the persistent VRAM owner. The caller stops the
    /// channel first ([`Self::stop_channel`]). Release errors leave the slot
    /// reusable and only the failed range held until StopDevice drops the owner.
    #[inline(never)]
    pub(crate) fn release_root(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<Option<RootSlot>, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let slot = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            match self.handle_index(handle) {
                Some(index) => self.roots[index],
                None => return Ok(None),
            }
        };
        let mut root = if slot.root_pa != 0 {
            unsafe { crate::pascal_mmu::RootPage::map(slot.root_pa) }.ok()
        } else {
            None
        };
        let result = (|| -> Result<Option<RootSlot>, StageFError> {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            let Some(index) = self.handle_index(handle) else {
                return Ok(None);
            };
            let slot = self.roots[index];
            self.roots[index] = RootSlot::EMPTY;
            while self.root_count > 0 && !self.roots[usize::from(self.root_count - 1)].used {
                self.root_count -= 1;
            }
            let mut error = self.detach_root_of_slot(bar0, root.as_mut(), slot);
            let mut ranges = [
                (slot.gpfifo_fb, GPFIFO_BYTES),
                (slot.instance_fb, INSTANCE_BYTES),
                (slot.shim_fb, ROOT_SHIM_BYTES),
                (slot.gr_ctx_fb, slot.gr_ctx_bytes),
            ];
            for (address, bytes) in ranges.iter_mut() {
                if *address == 0 || *bytes == 0 {
                    continue;
                }
                if let Err(fail) = self.owner.release_range(*address, *bytes) {
                    if error.is_none() {
                        error = Some(StageFError::Fb(fail));
                    }
                }
            }
            match error {
                Some(fail) => Err(fail),
                None => Ok(Some(slot)),
            }
        })();
        if let Some(page) = root.as_mut() {
            unsafe { core::ptr::read(page).unmap() };
        }
        result
    }

    /// Binds the Pascal BAR1 address space (host aperture + USERD window) for
    /// the runtime's reserved table block and USERD pool. Must be called once
    /// after `activate`; `bar1_size` must match the activation plan.
    #[inline(never)]
    pub(crate) fn bind_bar1(
        &mut self,
        bar0: &mut MappedBar0,
        bar1_pa: u64,
        bar1_size: u64,
    ) -> Result<(), StageFError> {
        let (bar1_fb, userd_pool_fb, plan, host) = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            if !self.published || self.owner.is_empty() {
                return Err(StageFError::NotPublished);
            }
            if self.bar1_bound || self.bar1_window.is_mapped() {
                return Err(StageFError::Bar1(1));
            }
            (
                self.bar1_fb,
                self.userd_pool_fb,
                self.bar1_plan,
                self.plan.segments.host_aperture,
            )
        };
        if plan.is_empty() || pascal_wddm::bar1_plan(bar1_size, host) != Some(plan) {
            return Err(StageFError::Bar1(2));
        }
        let (binding, window) = crate::pascal_mmu::bind_bar1(
            bar0,
            bar1_pa,
            bar1_size,
            &plan,
            bar1_fb,
            userd_pool_fb,
            USERD_POOL_BYTES,
        )?;
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.previous_block = binding.previous_block;
        self.previous_userd = binding.previous_userd;
        self.bar1_bound = true;
        self.bar1_window = window;
        Ok(())
    }

    /// `DxgkDdiMapCpuHostAperture` run for the pre-GSP Pascal BAR1 owner:
    /// validates the host-aperture page range, the local-segment page range
    /// (against both the caller's `limit` and the published local budget),
    /// and writes the 64 KiB video-memory PTEs through PRAMIN. IRQL:
    /// PASSIVE_LEVEL; the caller serializes BAR1 users with `bar1_mutex`.
    #[inline(never)]
    pub(crate) fn map_cpu_host_aperture(
        &mut self,
        bar0: &mut MappedBar0,
        aperture_page: u32,
        segment_page: u64,
        pages: u32,
        limit: u64,
    ) -> Result<(), StageFError> {
        if !self.published || !self.bar1_bound || self.bar1_fb == 0 || self.bar1_plan.is_empty() {
            return Err(StageFError::Bar1(1));
        }
        if pages == 0
            || self.bar1_plan.aperture_bytes == 0
            || self.plan.segments.host_aperture.is_none()
        {
            return Err(StageFError::Bar1(2));
        }
        let va = u64::from(aperture_page) << 16;
        let bytes = u64::from(pages) << 16;
        if va
            .checked_add(bytes)
            .is_none_or(|end| end > self.bar1_plan.aperture_bytes)
        {
            return Err(StageFError::Bar1(2));
        }
        let fb = segment_page
            .checked_mul(pascal_wddm::BAR1_HOST_PAGE_BYTES)
            .ok_or(StageFError::Bar1(2))?;
        let segment_end = fb.checked_add(bytes).ok_or(StageFError::Bar1(2))?;
        if segment_end > limit || segment_end > self.plan.segments.local_bytes {
            return Err(StageFError::Bar1(2));
        }
        crate::pascal_mmu::write_bar1_ptes64k(
            bar0,
            &self.bar1_plan,
            self.bar1_fb,
            va,
            pages,
            Some(fb),
        )
    }

    /// `DxgkDdiUnmapCpuHostAperture` run for the pre-GSP Pascal BAR1 owner:
    /// validates the host-aperture page range and clears the 64 KiB PTEs
    /// through PRAMIN. The TLB invalidate is deferred to the next map call, as
    /// on stock. IRQL: PASSIVE_LEVEL; caller holds `bar1_mutex`.
    #[inline(never)]
    pub(crate) fn unmap_cpu_host_aperture(
        &mut self,
        bar0: &mut MappedBar0,
        aperture_page: u32,
        pages: u32,
    ) -> Result<(), StageFError> {
        if !self.published || !self.bar1_bound || self.bar1_fb == 0 || self.bar1_plan.is_empty() {
            return Err(StageFError::Bar1(1));
        }
        if pages == 0
            || self.bar1_plan.aperture_bytes == 0
            || self.plan.segments.host_aperture.is_none()
        {
            return Err(StageFError::Bar1(2));
        }
        let va = u64::from(aperture_page) << 16;
        let bytes = u64::from(pages) << 16;
        if va
            .checked_add(bytes)
            .is_none_or(|end| end > self.bar1_plan.aperture_bytes)
        {
            return Err(StageFError::Bar1(2));
        }
        crate::pascal_mmu::write_bar1_ptes64k(bar0, &self.bar1_plan, self.bar1_fb, va, pages, None)
    }

    /// Invalidates the bound Pascal BAR1 PDB after host-aperture PTE updates
    /// (HUB_ONLY, all VA). IRQL: PASSIVE_LEVEL; caller holds `bar1_mutex`.
    #[inline(never)]
    pub(crate) fn invalidate_bar1(&mut self, bar0: &mut MappedBar0) -> Result<(), StageFError> {
        if !self.published || !self.bar1_bound || self.bar1_fb == 0 || self.bar1_plan.is_empty() {
            return Err(StageFError::Bar1(1));
        }
        crate::pascal_mmu::invalidate_bar1_pdb(bar0, self.bar1_fb)
    }

    /// Unique VRAM root-shim PDBs of the channel slots attached to WDDM root
    /// `root_pa`. A FlushTlb request for that root targets each attached
    /// channel's own PDE3 root shim instead of invalidating all PDBs.
    #[inline(never)]
    pub(crate) fn root_flush_pdbs(&self, root_pa: u64) -> ([u64; MAX_ROOTS], usize) {
        let mut pdbs = [0u64; MAX_ROOTS];
        let mut count = 0usize;
        if root_pa == 0 || root_pa & 0xfff != 0 {
            return (pdbs, 0);
        }
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published {
            return (pdbs, 0);
        }
        for slot in &self.roots[..usize::from(self.root_count)] {
            if !slot.used || slot.root_pa != root_pa || slot.shim_fb == 0 {
                continue;
            }
            let mut duplicate = false;
            for existing in &pdbs[..count] {
                if *existing == slot.shim_fb {
                    duplicate = true;
                    break;
                }
            }
            if !duplicate && count < MAX_ROOTS {
                pdbs[count] = slot.shim_fb;
                count += 1;
            }
        }
        (pdbs, count)
    }

    /// Invalidates Pascal TLB entries for WDDM root `root_pa`: one per-PDB
    /// all-VA invalidate for every channel root shim attached to that root,
    /// or the global all-PDB/all-VA invalidate when no channel is attached.
    /// Caller holds `gsp_lock` (PASSIVE); this takes only the runtime state
    /// spinlock to snapshot the shim list, then issues MMIO unlocked.
    #[inline(never)]
    pub(crate) fn flush_tlb_root(
        &mut self,
        bar0: &mut impl nv_win_core::gpu::MmioAccess,
        root_pa: u64,
    ) -> Result<(), NvStatus> {
        if !self.published {
            return Err(NvStatus(0x40));
        }
        let (pdbs, count) = self.root_flush_pdbs(root_pa);
        if count == 0 {
            return crate::pascal_mmu::flush_all(&mut *bar0);
        }
        for pdb in &pdbs[..count] {
            crate::pascal_mmu::invalidate_channel_pdb(&mut *bar0, *pdb)?;
        }
        Ok(())
    }

    fn build_runlist(
        &self,
        out: &mut [u32; MAX_RUNLIST_CHANNELS * 4],
    ) -> Result<usize, StageFError> {
        let mut count = 0usize;
        for slot in &self.roots[..usize::from(self.root_count)] {
            if !slot.used || !slot.bound || !slot.enabled {
                continue;
            }
            let descriptor =
                pascal_channel::runlist_descriptor(slot.channel, slot.instance_fb, slot.userd_fb)
                    .ok_or(StageFError::Runlist(1))?;
            out[count * 4..count * 4 + 4].copy_from_slice(&descriptor);
            count += 1;
        }
        Ok(count)
    }

    /// Rebuilds the Pascal runlist image from all bound+enabled slots (one
    /// single-channel TSG per channel) and publishes it on runlist 0.
    #[inline(never)]
    pub(crate) fn publish_runlist(&mut self, bar0: &mut MappedBar0) -> Result<(), StageFError> {
        let _run = unsafe { (&*(&raw const self.runlist_lock)).lock_raise_to_dpc() };
        let mut words = [0u32; MAX_RUNLIST_CHANNELS * 4];
        let (runlist_fb, count) = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            if !self.published || self.runlist_fb == 0 {
                return Err(StageFError::NotPublished);
            }
            let count = self.build_runlist(&mut words)?;
            (self.runlist_fb, count)
        };
        crate::pascal_mmu::submit_runlist(bar0, runlist_fb, &words[..count * 4])?;
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.runlist_entries = (count * 2) as u32;
        Ok(())
    }

    /// Programs one Pascal GPFIFO entry for `pushbuffer_va`/`length_bytes` at
    /// the channel's current production index, advances `GP_PUT` and rings
    /// the Pascal BAR1 USERD doorbell. Callers hold the state spinlock.
    fn submit_gpfifo_locked(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
        pushbuffer_va: u64,
        length_bytes: u32,
        wait_sync: bool,
    ) -> Result<pascal_channel::Submission, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let Some(index) = self.handle_index(handle) else {
            return Err(StageFError::Submit(1));
        };
        let slot = self.roots[index];
        if !slot.bound
            || !slot.enabled
            || !self.bar1_bound
            || !self.bar1_window.is_mapped()
            || slot.gpfifo_entries == 0
            || slot.put >= slot.gpfifo_entries
        {
            return Err(StageFError::Submit(1));
        }
        let gp_get = crate::pascal_mmu::read_u32(
            bar0,
            slot.userd_fb + u64::from(nv_win_core::gpu::legacy_hal::fifo::USERD_GP_GET_OFFSET),
        )
        .map_err(|_| StageFError::Submit(4))?;
        if gp_get >= slot.gpfifo_entries {
            return Err(StageFError::Submit(4));
        }
        if slot.put.wrapping_add(1) % slot.gpfifo_entries == gp_get {
            return Err(StageFError::Submit(2));
        }
        let submission = pascal_channel::prepare_submission(
            slot.put,
            gp_get,
            slot.gpfifo_entries,
            pushbuffer_va,
            length_bytes,
            slot.system,
            wait_sync,
        )
        .ok_or(StageFError::Submit(3))?;
        crate::pascal_mmu::write_gpfifo_entry(
            bar0,
            slot.gpfifo_fb,
            submission.gpfifo_offset,
            submission.entry,
        )
        .map_err(|_| StageFError::Submit(4))?;
        if !crate::pascal_mmu::flush_posted_writes(bar0) {
            return Err(StageFError::Submit(4));
        }
        let doorbell =
            pascal_channel::userd_put_offset(slot.channel).ok_or(StageFError::Submit(1))?;
        if !self.bar1_window.write32(doorbell, submission.put) {
            return Err(StageFError::Submit(5));
        }
        self.roots[index].put = submission.put;
        Ok(submission)
    }

    /// Places one Pascal GPFIFO entry for `pushbuffer_va`/`length_bytes` at the
    /// channel's current production index, advances `GP_PUT` and rings the
    /// Pascal BAR1 USERD doorbell (write of `GP_PUT` to the channel's slot).
    /// `GP_GET` is read from the channel's USERD slot through PRAMIN before
    /// the ring-full check. Requires the BAR1 USERD binding and a bound,
    /// enabled channel.
    #[allow(dead_code)]
    #[inline(never)]
    pub(crate) fn submit_gpfifo(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
        pushbuffer_va: u64,
        length_bytes: u32,
        wait_sync: bool,
    ) -> Result<pascal_channel::Submission, StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.submit_gpfifo_locked(bar0, handle, pushbuffer_va, length_bytes, wait_sync)
    }

    /// Pre-GSP `DxgkDdiSubmitCommand` path: submits a nonzero-length buffer to
    /// the context's Pascal channel and queues its WDDM fence, or queues an
    /// immediate fence for a zero-length submission (no GPFIFO entry). Returns
    /// `Ok(None)` for the zero-length case, `Ok(Some(submission))` otherwise.
    #[inline(never)]
    pub(crate) fn submit_command(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
        pushbuffer_va: u64,
        length_bytes: u32,
        fence_id: u32,
        node_ord: u32,
        engine_ord: u32,
    ) -> Result<Option<pascal_channel::Submission>, StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if usize::from(self.pending_len) >= PRE_GSP_SUBMISSIONS {
            return Err(StageFError::Submit(6));
        }
        let seq = self.next_seq.wrapping_add(1);
        if length_bytes == 0 {
            self.next_seq = seq;
            self.pending[usize::from(self.pending_len)] = PendingFence {
                seq,
                fence: fence_id,
                node: node_ord,
                engine: engine_ord,
                channel: NO_WAIT_CHANNEL,
                slot: 0,
            };
            self.pending_len += 1;
            return Ok(None);
        }
        let Some(slot_index) = self.handle_index(handle) else {
            return Err(StageFError::Submit(1));
        };
        let channel = self.roots[slot_index].channel;
        let submission =
            self.submit_gpfifo_locked(bar0, handle, pushbuffer_va, length_bytes, false)?;
        self.next_seq = seq;
        self.pending[usize::from(self.pending_len)] = PendingFence {
            seq,
            fence: fence_id,
            node: node_ord,
            engine: engine_ord,
            channel,
            slot: (submission.gpfifo_offset / pascal_channel::GPFIFO_ENTRY_BYTES) as u16,
        };
        self.pending_len += 1;
        Ok(Some(submission))
    }

    /// Queues an immediately-faulted fence when a submission cannot be issued
    /// (invalid DMA buffer address/length, missing channel, queue failure).
    pub(crate) fn queue_failed_submission(
        &mut self,
        fence_id: u32,
        node_ord: u32,
        engine_ord: u32,
    ) -> bool {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published || usize::from(self.pending_len) >= PRE_GSP_SUBMISSIONS {
            return false;
        }
        let seq = self.next_seq.wrapping_add(1);
        self.next_seq = seq;
        self.pending[usize::from(self.pending_len)] = PendingFence {
            seq,
            fence: fence_id,
            node: node_ord,
            engine: engine_ord,
            channel: FAULT_CHANNEL,
            slot: 0,
        };
        self.pending_len += 1;
        true
    }

    /// Collects up to `out.len()` completed fences without removing them.
    /// Order is preserved per channel and per scheduler node: a fence behind an
    /// unfinished older entry on the same channel or node is never reported,
    /// because WDDM reads fence N on a node as "everything up to N is done".
    /// The caller notifies dxgkrnl and then calls [`Self::ack_completions`]
    /// with the reported sequence numbers.
    #[inline(never)]
    pub(crate) fn poll_completions(
        &mut self,
        bar0: &mut MappedBar0,
        out: &mut [CompletedFence],
    ) -> Result<usize, StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published {
            return Err(StageFError::NotPublished);
        }
        let mut blocked = [false; 8];
        let mut node_blocked = [false; SCHEDULER_NODES as usize];
        let mut loaded = [false; 8];
        let mut gp_get = [0u32; 8];
        let mut found = 0usize;
        for i in 0..usize::from(self.pending_len) {
            if found >= out.len() {
                break;
            }
            let record = self.pending[i];
            let complete = if record.channel == NO_WAIT_CHANNEL || record.channel == FAULT_CHANNEL {
                true
            } else if usize::from(record.channel) < USERD_SLOTS as usize {
                let channel = usize::from(record.channel);
                if blocked[channel] {
                    false
                } else {
                    if !loaded[channel] {
                        let userd = self.userd_pool_fb
                            + u64::from(record.channel) * USERD_BYTES
                            + u64::from(nv_win_core::gpu::legacy_hal::fifo::USERD_GP_GET_OFFSET);
                        let value = crate::pascal_mmu::read_u32(bar0, userd)
                            .map_err(|_| StageFError::Submit(4))?;
                        if value >= u32::from(GPFIFO_ENTRIES) {
                            return Err(StageFError::Submit(4));
                        }
                        gp_get[channel] = value;
                        loaded[channel] = true;
                    }
                    if gp_get[channel] != u32::from(record.slot) {
                        true
                    } else {
                        blocked[channel] = true;
                        false
                    }
                }
            } else {
                true
            };
            let node = scheduler_node(record.node, record.engine);
            if !complete {
                if let Some(node) = node {
                    node_blocked[node] = true;
                }
            } else if node.is_none_or(|node| !node_blocked[node]) {
                out[found] = CompletedFence {
                    seq: record.seq,
                    fence: record.fence,
                    node: record.node,
                    engine: record.engine,
                    faulted: record.channel == FAULT_CHANNEL,
                    channel: record.channel,
                };
                found += 1;
            }
        }
        Ok(found)
    }

    /// Removes the acknowledged sequence numbers from the pending queue,
    /// preserving chronological order.
    pub(crate) fn ack_completions(&mut self, seqs: &[u32]) {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let mut write = 0usize;
        for read in 0..usize::from(self.pending_len) {
            let record = self.pending[read];
            if !seqs.contains(&record.seq) {
                self.pending[write] = record;
                write += 1;
            }
        }
        self.pending_len = write as u16;
    }

    /// Builds the PRAMIN channel page description for a slot/table set.
    pub(crate) fn channel_pages(slot: &RootSlot, tables_fb: u64) -> ChannelPages {
        ChannelPages {
            shim_fb: slot.shim_fb,
            instance_fb: slot.instance_fb,
            gpfifo_fb: slot.gpfifo_fb,
            userd_fb: slot.userd_fb,
            tables_fb,
            channel_id: slot.channel,
            gpfifo_entries: slot.gpfifo_entries,
            privileged: slot.system,
        }
    }
}

struct ChannelAllocation {
    shim_fb: u64,
    instance_fb: u64,
    gpfifo_fb: u64,
}

#[cfg(test)]
#[path = "../../tests/miniport/stage_f.rs"]
mod tests;
