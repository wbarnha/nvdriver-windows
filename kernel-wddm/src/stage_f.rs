//! Stage F pre-GSP WDDM publication state, persistent VRAM owner and Pascal
//! channel/root-table bookkeeping.
//!
//! `PreGspRuntime` is stored in `WddmAdapterContext` (all-zero is the
//! unpublished default) and is activated only by the explicit
//! `Trial\PreGspPublish` gate after `prepare_owned` succeeds: read-only probe,
//! reversible VRAM/WPR owner discovery, and `wddm_plan::publication` over the
//! BAR1 size, system memory and optional host aperture. Activation retains the
//! `FbOwner`, reserves a 4 KiB Pascal PDE3 root-shim page and channel pages
//! per slot, a 4 KiB BAR1 USERD pool, and a 6-page BAR1 USERD table/instance
//! block from the driver's reserved VRAM window (`local_bytes..fb_bytes`).
//! `SetRootPageTable` later allocates a per-root 3-page PDE1/PDE0/PTE table set
//! and installs its PDE2 entry through `pascal_mmu::install_channel_root`.
//! Nothing in this module publishes an adapter by itself.

use crate::fb::{FbAllocation, FbError, FbOwner};
use crate::pascal_mmu::{Bar1Window, ChannelPages, BAR1_USERD_BIND_BYTES, USERD_POOL_BYTES};
use crate::pci::MappedBar0;
use nv_win_core::fifo::pascal_channel::{
    self, GPFIFO_BYTES, GPFIFO_ENTRIES, USERD_BYTES, USERD_SLOTS,
};
use nv_win_core::gpu::pre_gsp::state_probe::PreGspStateProbe;
use nv_win_core::gpu::pre_gsp::wddm_plan::{self, PublicationPlan};
use nv_win_core::mmu::pascal_wddm::{self, CHANNEL_TABLE_BYTES, INSTANCE_BYTES, ROOT_SHIM_BYTES};
use nv_win_core::segments::HostAperture;

const MAX_ROOTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StageFError {
    NotPosted,
    Fb(FbError),
    Plan(wddm_plan::Error),
    NotPublished,
    Reserve,
    /// Pascal channel/root-shim failure detail: 1 invalid root/channel/alignment,
    /// 2 slot/table exhaustion, 3 shim/table/RAMFC encoding, 4 PRAMIN write,
    /// 5 WDDM root-table mapping/write.
    Root(u32),
    /// Pascal BAR1 USERD binding failure detail: 1 existing/unreadable register
    /// state, 2 geometry/layout, 3 PRAMIN upload, 4 bind poll/verify,
    /// 5 TLB invalidate/flush, 6 BAR1 window mapping, 7 USERD base verify.
    Bar1(u32),
    /// Pascal channel submission failure detail: 1 channel not bound/enabled,
    /// 2 ring full, 3 GPFIFO entry encoding, 4 PRAMIN/GP_GET, 5 doorbell write.
    Submit(u32),
}

impl StageFError {
    /// Stable `PreGspPub` / `PreGspRoot` failure code: 1 not POSTed, 2 FB
    /// owner, 3 plan, 4 not published, 5 driver VRAM reserve, 6 root shim,
    /// 7 BAR1 USERD binding, 8 channel submission.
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
            Self::Root(detail) | Self::Bar1(detail) | Self::Submit(detail) => detail,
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
}

impl RootTable {
    const EMPTY: Self = Self {
        used: false,
        root_pa: 0,
        tables_fb: 0,
        pde: 0,
        users: 0,
    };
}

/// All-zero-valid unpublished Stage F state; zeroed pool memory is `EMPTY`.
pub(crate) struct PreGspRuntime {
    pub published: bool,
    pub plan: PublicationPlan,
    owner: FbOwner,
    roots: [RootSlot; MAX_ROOTS],
    root_count: u8,
    root_tables: [RootTable; MAX_ROOTS],
    userd_pool_fb: u64,
    bar1_fb: u64,
    bar1_bound: bool,
    previous_block: u32,
    previous_userd: u32,
    bar1_window: Bar1Window,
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
        root_tables: [RootTable::EMPTY; MAX_ROOTS],
        userd_pool_fb: 0,
        bar1_fb: 0,
        bar1_bound: false,
        previous_block: 0,
        previous_userd: 0,
        bar1_window: Bar1Window::EMPTY,
    };

    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        !self.published
            && self.plan == PublicationPlan::EMPTY
            && self.owner.is_empty()
            && self.root_count == 0
            && self.userd_pool_fb == 0
            && self.bar1_fb == 0
            && !self.bar1_bound
            && !self.bar1_window.is_mapped()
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
    /// the shared USERD pool page, the BAR1 USERD table/instance block and the
    /// system-context Pascal channel pages from the driver VRAM window; any
    /// failure leaves the runtime unpublished.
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
        self.roots = [RootSlot::EMPTY; MAX_ROOTS];
        self.root_tables = [RootTable::EMPTY; MAX_ROOTS];
        let result = (|| -> Result<(), StageFError> {
            let userd_pool_fb = self.allocate_vram(USERD_POOL_BYTES, 0x1000)?.address();
            let bar1_fb = self.allocate_vram(BAR1_USERD_BIND_BYTES, 0x1000)?.address();
            let pages = self.allocate_channel_pages()?;
            self.userd_pool_fb = userd_pool_fb;
            self.bar1_fb = bar1_fb;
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

    /// Removes publication state, restores the BAR1 USERD registers if bound,
    /// unmaps the BAR1 window and drops the persistent VRAM owner. Active
    /// reservations live in that owner and disappear with it.
    pub(crate) fn unpublish(&mut self, bar0: &mut MappedBar0) {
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
        if !self.published || root_pa == 0 {
            return None;
        }
        self.root_tables
            .iter()
            .find(|table| table.used && table.root_pa == root_pa && table.users > 0)
            .map(|table| table.pde)
    }

    /// Returns the context's channel slot, reserving PDE3 root-shim, Pascal
    /// instance-block and GPFIFO ring pages from the persistent driver window
    /// on first use, plus a 512-byte slice of the shared USERD pool. The slot
    /// index is the Pascal CCSR channel id.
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
        let pages = self.allocate_channel_pages()?;
        let channel = u16::try_from(index).map_err(|_| StageFError::Root(2))?;
        if u32::from(channel) >= USERD_SLOTS {
            let _ = self.owner.release_range(pages.gpfifo_fb, GPFIFO_BYTES);
            let _ = self.owner.release_range(pages.instance_fb, INSTANCE_BYTES);
            let _ = self.owner.release_range(pages.shim_fb, ROOT_SHIM_BYTES);
            return Err(StageFError::Root(2));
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

    fn new_root_table(
        &mut self,
        bar0: &mut MappedBar0,
        root_pa: u64,
    ) -> Result<usize, StageFError> {
        let Some(index) = self.root_tables.iter().position(|table| !table.used) else {
            return Err(StageFError::Root(2));
        };
        let tables_fb = self.allocate_vram(CHANNEL_TABLE_BYTES, 0x1000)?.address();
        let prepared = (|| -> Result<u64, StageFError> {
            crate::pascal_mmu::write_root_tables(bar0, tables_fb)?;
            let pde =
                pascal_wddm::channel_root_entry(tables_fb).map_err(|_| StageFError::Root(3))?;
            crate::pascal_mmu::install_channel_root(root_pa, tables_fb)?;
            Ok(pde)
        })();
        let pde = match prepared {
            Ok(pde) => pde,
            Err(error) => {
                let _ = self.owner.release_range(tables_fb, CHANNEL_TABLE_BYTES);
                return Err(error);
            }
        };
        self.root_tables[index] = RootTable {
            used: true,
            root_pa,
            tables_fb,
            pde,
            users: 1,
        };
        Ok(index)
    }

    /// Attaches the slot for `handle` to the channel table set of the WDDM
    /// root `root_pa`, creating and installing the per-root 12 KiB table set
    /// on first use. A context already attached to the same root returns its
    /// existing table set; moving to another root detaches from the old one.
    #[inline(never)]
    pub(crate) fn attach_root(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
        root_pa: u64,
        num_entries: u32,
    ) -> Result<u64, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if root_pa == 0
            || root_pa & 0xfff != 0
            || num_entries <= pascal_wddm::CHANNEL_PD2_INDEX
            || num_entries > 512
        {
            return Err(StageFError::Root(1));
        }
        let Some(index) = self.handle_index(handle) else {
            return Err(StageFError::Root(2));
        };
        let slot = self.roots[index];
        if slot.root_pa == root_pa && slot.tables_fb != 0 {
            return Ok(slot.tables_fb);
        }
        if slot.root_pa != 0 {
            let error = self.detach_root_of_slot(bar0, slot);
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
            let tables_fb = self.root_tables[found].tables_fb;
            let users = self.root_tables[found].users;
            if users == 0 {
                // A previous clear failed and kept the table set allocated;
                // re-install the same PDE2 word for the new user.
                crate::pascal_mmu::install_channel_root(root_pa, tables_fb)?;
            }
            self.root_tables[found].users = users.saturating_add(1);
            found
        } else {
            self.new_root_table(bar0, root_pa)?
        };
        let tables_fb = self.root_tables[table_index].tables_fb;
        self.roots[index].root_pa = root_pa;
        self.roots[index].tables_fb = tables_fb;
        Ok(tables_fb)
    }

    /// Detaches one slot's root-table reference. Returns the first failure but
    /// always removes the slot's reference so the caller can continue cleanup.
    fn detach_root_of_slot(
        &mut self,
        bar0: &mut MappedBar0,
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
        if table.users > 1 {
            self.root_tables[index].users = table.users - 1;
            if let Err(fail) =
                crate::pascal_mmu::clear_slot_mappings(bar0, table.tables_fb, slot.channel)
            {
                error = Some(fail);
            }
        } else {
            match crate::pascal_mmu::clear_channel_root(slot.root_pa) {
                Ok(()) => {
                    if let Err(fail) = self
                        .owner
                        .release_range(table.tables_fb, CHANNEL_TABLE_BYTES)
                    {
                        error = Some(StageFError::Fb(fail));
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
        self.roots[index].put = 0;
        self.roots[index].bound = true;
        self.roots[index].enabled = true;
        Ok(())
    }

    /// Releases one context's channel slot: detaches its per-root table
    /// reference (clearing its PTEs or the root PDE2 entry and releasing the
    /// tables when the last user leaves) and returns its GPFIFO, instance and
    /// root-shim pages to the persistent VRAM owner. The caller unbinds CCSR
    /// first. Release errors leave the slot reusable and only the failed range
    /// held until StopDevice drops the owner.
    #[inline(never)]
    pub(crate) fn release_root(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<Option<RootSlot>, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let Some(index) = self.handle_index(handle) else {
            return Ok(None);
        };
        let slot = self.roots[index];
        self.roots[index] = RootSlot::EMPTY;
        while self.root_count > 0 && !self.roots[usize::from(self.root_count - 1)].used {
            self.root_count -= 1;
        }
        let mut error = self.detach_root_of_slot(bar0, slot);
        for (address, bytes) in [
            (slot.gpfifo_fb, GPFIFO_BYTES),
            (slot.instance_fb, INSTANCE_BYTES),
            (slot.shim_fb, ROOT_SHIM_BYTES),
        ] {
            if let Err(fail) = self.owner.release_range(address, bytes) {
                if error.is_none() {
                    error = Some(StageFError::Fb(fail));
                }
            }
        }
        match error {
            Some(fail) => Err(fail),
            None => Ok(Some(slot)),
        }
    }

    /// Binds the Pascal BAR1 USERD region for the runtime's reserved USERD
    /// pool and table/instance block. Must be called once after `activate`.
    #[inline(never)]
    pub(crate) fn bind_userd_bar1(
        &mut self,
        bar0: &mut MappedBar0,
        bar1_pa: u64,
        bar1_size: u64,
    ) -> Result<(), StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if self.bar1_bound || self.bar1_window.is_mapped() {
            return Err(StageFError::Bar1(1));
        }
        let (binding, window) = crate::pascal_mmu::bind_userd_bar1(
            bar0,
            bar1_pa,
            bar1_size,
            self.bar1_fb,
            self.userd_pool_fb,
            USERD_POOL_BYTES,
        )?;
        self.previous_block = binding.previous_block;
        self.previous_userd = binding.previous_userd;
        self.bar1_bound = true;
        self.bar1_window = window;
        Ok(())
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
