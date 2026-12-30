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
use core::sync::atomic::AtomicU32;
use nv_win_abi::NvStatus;
use nv_win_core::fifo::pascal_channel::{
    self, COMPLETION_PAGE_BYTES, COMPLETION_SEMAPHORE_OFFSET, GPFIFO_BYTES, GPFIFO_ENTRIES,
    RELEASE_BYTES, USERD_BYTES, USERD_SLOTS,
};
use nv_win_core::gpu::gp106_gr_init::Topology;
use nv_win_core::gpu::pre_gsp::display_plan::{self, PostDisplayInfo};
use nv_win_core::gpu::pre_gsp::gr_plan::GrPlan;
use nv_win_core::gpu::pre_gsp::state_probe::{is_unreadable, PreGspStateProbe};
use nv_win_core::gpu::pre_gsp::wddm_plan::{self, PublicationPlan};
use nv_win_core::gpu::pre_gsp::{gr_boot, gr_ctx};
use nv_win_core::mmu::bar1_setup::{BAR1_BLOCK, BAR1_BLOCK_ENABLE};
use nv_win_core::mmu::pascal_wddm::{
    self, Bar1Plan, CHANNEL_TABLE_BYTES, INSTANCE_BYTES, ROOT_SHIM_BYTES,
};
use nv_win_core::mmu::vram::Range;
use nv_win_core::rmapi::HW_QUEUE_PACKET_CAP;
use nv_win_core::scheduler::query;
use nv_win_core::segments::HostAperture;
use nv_win_core::wddm_state::{scheduler_node, SCHEDULER_NODES};

fn performance_ticks() -> u64 {
    unsafe { crate::nt::KeQueryPerformanceCounter(core::ptr::null_mut()) as u64 }
}

const MAX_ROOTS: usize = 8;
/// Maximum per-root channel table sets retained or quarantined by the driver.
/// A table set is never freed while a WDDM root physical page may still point
/// at it; root moves therefore retire old sets until unpublish drops the owner.
const MAX_ROOT_TABLES: usize = 32;
/// Pre-GSP completion records with which work is still issued to hardware.
///
/// Windows queues at most [`HW_QUEUE_PACKET_CAP`] packets to a node, as
/// reported in `DXGK_VIDSCHCAPS`. A packet leaves that count when its
/// completion is notified, which is before its record is acknowledged here, so
/// a node can hold twice the cap for a moment. That still fits.
pub(crate) const PRE_GSP_SUBMISSIONS: usize = 256;
/// All completion records. The part above [`PRE_GSP_SUBMISSIONS`] is reached
/// only if Windows exceeds the cap; it keeps one faulted fence for each
/// submission that is then refused.
pub(crate) const PRE_GSP_RECORDS: usize = 2 * PRE_GSP_SUBMISSIONS;
const _: () =
    assert!(2 * (HW_QUEUE_PACKET_CAP as usize) * (SCHEDULER_NODES as usize) <= PRE_GSP_SUBMISSIONS);
// A channel carries one node's packets, so Windows leaves at most twice the
// packet cap unexecuted on it: each of them has a release slot.
const _: () = assert!(2 * HW_QUEUE_PACKET_CAP <= pascal_channel::RELEASE_SLOTS);
/// Pending-fence sentinel: complete immediately without waiting for hardware.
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
    /// 6 submission queue full, 7 paging commands without a paging engine,
    /// 8 a GPFIFO list in private data.
    Submit(u32),
    /// Pascal runlist submission failure detail: 1 invalid shape, 2 PRAMIN
    /// upload/flush, 3 runlist submit/pending timeout.
    Runlist(u32),
    /// Teardown could not establish hardware quiescence; GPU-visible memory
    /// and mappings were retained for a safe retry.
    Teardown(u32),
    /// WDDM POST-display/console reservation geometry or range failure:
    /// 1 invalid geometry, 2 arithmetic overflow, 3 outside BAR1, 4 outside
    /// reported VRAM, 5 unreadable display fuse, 6 GP106/Pascal reserved-region
    /// derivation failure (including an aligned reserved region reaching the
    /// 1 MiB refusal), 7 BAR1 is not in physical mode, 8 the system did not
    /// answer the POST display query, 9 an essential reservation register
    /// (`0x619f04` or `0x2a78`) did not answer.
    Display(u32),
}

/// Test-only root-replacement failure injection points. Production builds
/// compile [`injected_failure`] to `false`.
pub(crate) const ROOT_FAIL_VRAM_ALLOC: u32 = 1;
pub(crate) const ROOT_FAIL_PDE_WRITE: u32 = 2;
pub(crate) const ROOT_FAIL_GR_PREPARE: u32 = 3;
pub(crate) const ROOT_FAIL_ROOT_SHIM: u32 = 4;
pub(crate) const ROOT_FAIL_POSTED_FLUSH: u32 = 5;
pub(crate) const ROOT_FAIL_PDB_INVALIDATE: u32 = 6;
pub(crate) const ROOT_FAIL_CHANNEL_REBIND: u32 = 7;
pub(crate) const ROOT_FAIL_ROOT_MAP: u32 = 8;

pub(crate) fn injected_failure(step: u32) -> bool {
    #[cfg(test)]
    {
        root_failure::take(step)
    }
    #[cfg(not(test))]
    {
        let _ = step;
        false
    }
}

#[cfg(test)]
pub(crate) mod root_failure {
    use core::cell::Cell;
    std::thread_local! {
        static NEXT: Cell<u32> = const { Cell::new(0) };
    }
    pub(crate) fn fail_next(step: u32) {
        NEXT.with(|next| next.set(step));
    }
    pub(crate) fn take(step: u32) -> bool {
        NEXT.with(|next| {
            if next.get() == step {
                next.set(0);
                true
            } else {
                false
            }
        })
    }
}

fn display_error_detail(error: display_plan::Error) -> u32 {
    match error {
        display_plan::Error::InvalidGeometry => 1,
        display_plan::Error::Overflow => 2,
        display_plan::Error::OutsideBar1 => 3,
        display_plan::Error::OutsideFramebuffer => 4,
        display_plan::Error::ReservedRegion => 6,
        display_plan::Error::UnreadableRegister => 9,
    }
}

/// Reads the Pascal EVO VGA-workspace base (`0x619f04`) and GP106 fault-buffer
/// entry count (`0x2a78`), logs `PreGspVga`/`PreGspResv`, and returns the
/// top-of-VRAM display reservation. Readable words use the GP106
/// reserved-region chain (derived reserved region + 4-head ISO heap, with the
/// conservative `0x40000` console top extra and the 1 MiB reserved-region
/// refusal). An unreadable register word fails publication closed
/// (`Display(9)`): no fallback can prove it covers every supported hidden BAR2
/// window and alignment requirement.
#[inline(never)]
fn pascal_evo_display_reservation(
    bar0: &MappedBar0,
    fb_bytes: u64,
) -> Result<Range, display_plan::Error> {
    let raw_vga =
        nv_win_core::gpu::MmioAccess::read32(bar0, display_plan::PASCAL_EVO_VGA_WORKSPACE_BASE);
    let raw_fault =
        nv_win_core::gpu::MmioAccess::read32(bar0, nv_win_core::mmu::gp106::FAULT_BUFFER_ENTRIES);
    let vga_unreadable = display_plan::vga_register_unreadable(raw_vga);
    let fault_unreadable = display_plan::vga_register_unreadable(raw_fault);
    let vga_extra = if vga_unreadable {
        crate::klog::record(b"PreGspVga", 0, u64::from(raw_vga), 0, 0);
        None
    } else {
        match display_plan::pascal_evo_vga_workspace_extra_bytes(fb_bytes, raw_vga) {
            Ok(extra) => {
                crate::klog::record(b"PreGspVga", 1, u64::from(raw_vga), extra, 0);
                Some(extra)
            }
            Err(error) => {
                crate::klog::record(
                    b"PreGspVga",
                    0,
                    u64::from(raw_vga),
                    0,
                    u64::from(display_error_detail(error)),
                );
                return Err(error);
            }
        }
    };
    if vga_unreadable || fault_unreadable {
        crate::klog::record(
            b"PreGspResv",
            0,
            u64::from(raw_fault),
            u64::from(vga_unreadable),
            u64::from(display_error_detail(
                display_plan::Error::UnreadableRegister,
            )),
        );
        return Err(display_plan::Error::UnreadableRegister);
    }
    let vga_extra = vga_extra.unwrap_or(0);
    match display_plan::pascal_evo_reserved_display_range(fb_bytes, raw_fault, vga_extra) {
        Ok((range, reserved)) => {
            crate::klog::record(
                b"PreGspResv",
                1,
                reserved.base,
                reserved.size,
                u64::from(reserved.hidden_bytes),
            );
            pascal_evo_heap_preview(bar0, fb_bytes, reserved.size);
            Ok(range)
        }
        Err(error) => {
            crate::klog::record(
                b"PreGspResv",
                0,
                u64::from(raw_fault),
                u64::from(display_error_detail(error)),
                0,
            );
            Err(error)
        }
    }
}

/// Reads the GP106 LTC count (`0x12006c`) and LTC geometry (`0x17e3f4`),
/// derives the comptag store and internal-heap lower bound, and logs
/// `PreGspHeap` tag 1 `[ltc_count, comptag_bytes, heap_lower_bound]` or tag 0
/// `[raw_ltc, raw_geometry, detail]`. Diagnostic only; never fails publication.
#[inline(never)]
fn pascal_evo_heap_preview(bar0: &MappedBar0, fb_bytes: u64, reserved_size: u64) {
    let raw_ltc =
        nv_win_core::gpu::MmioAccess::read32(bar0, nv_win_core::mmu::placement::LTC_COUNT);
    let raw_geometry =
        nv_win_core::gpu::MmioAccess::read32(bar0, nv_win_core::mmu::placement::LTC_GEOMETRY);
    if display_plan::vga_register_unreadable(raw_ltc)
        || display_plan::vga_register_unreadable(raw_geometry)
    {
        crate::klog::record(
            b"PreGspHeap",
            0,
            u64::from(raw_ltc),
            u64::from(raw_geometry),
            0,
        );
        return;
    }
    match nv_win_core::mmu::gp106::internal_heap_lower_bound(
        fb_bytes,
        reserved_size,
        raw_ltc,
        raw_geometry,
    ) {
        Ok(preview) => {
            crate::klog::record(
                b"PreGspHeap",
                1,
                u64::from(preview.ltc_count),
                preview.comptag.map_or(0, |store| store.request.size),
                preview.bytes,
            );
        }
        Err(_) => {
            crate::klog::record(
                b"PreGspHeap",
                0,
                u64::from(raw_ltc),
                u64::from(raw_geometry),
                1,
            );
        }
    }
}

impl StageFError {
    /// Stable `PreGspPub` / `PreGspRoot` failure code: 1 not POSTed, 2 FB
    /// owner, 3 plan, 4 not published, 5 driver VRAM reserve, 6 root shim,
    /// 7 BAR1 host-aperture/USERD binding, 8 channel submission, 9 runlist
    /// submission, 10 teardown, 13 POST-display/console reservation.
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
            Self::Teardown(_) => 10,
            Self::Display(_) => 13,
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
                wddm_plan::Error::TooManyExclusions => 4,
            },
            Self::Root(detail)
            | Self::Bar1(detail)
            | Self::Submit(detail)
            | Self::Runlist(detail)
            | Self::Teardown(detail)
            | Self::Display(detail) => detail,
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
    /// The hardware can still reference the channel's memory. Set before the
    /// CCSR bind and cleared only after a verified unbind.
    pub bound: bool,
    /// The slot belongs in the next runlist.
    pub enabled: bool,
    /// New software submissions are admitted. Set only at the end of a complete
    /// SetRootPageTable and withdrawn before a shutdown touches the hardware.
    pub accepting: bool,
    /// Scheduler nodes whose work this channel has been given.
    pub nodes: u32,
    pub channel: u16,
    pub handle: u32,
    pub entries: u32,
    pub gpfifo_entries: u32,
    /// Host producer index (`GP_PUT`) tracked per channel.
    pub put: u32,
    /// The WDDM root page the slot's shim references and whose channel table
    /// set, at `tables_fb`, holds the slot's PTEs.
    pub root_pa: u64,
    pub tables_fb: u64,
    /// Windows' current root page table of this live context is at `root_pa`.
    /// A completed attach sets it; a new SetRootPageTable, the context's
    /// destruction and the slot's release end it. Counted in the table set's
    /// `live_users`.
    pub claims_root: bool,
    pub shim_fb: u64,
    pub instance_fb: u64,
    pub gpfifo_fb: u64,
    pub userd_fb: u64,
    /// The channel's release segments and the semaphore they write.
    pub completion_fb: u64,
    /// Payload of the newest release given to this channel (`GP_PUT`'s twin:
    /// both restart at 0 when an unbound channel is bound).
    pub issued: u32,
    /// Per-channel GR MAIN context VRAM lease (`main_bytes` rounded to 4 KiB),
    /// its GPU VA in the driver's private PDE2[3] window, and whether the
    /// golden image has been cloned into it.
    pub gr_ctx_fb: u64,
    pub gr_ctx_bytes: u64,
    pub gr_ctx_va: u64,
    pub gr_ctx_ready: bool,
    /// The WDDM context was destroyed while its channel could not be stopped.
    /// The slot's channel and pages stay owned.
    pub orphaned: bool,
}

impl RootSlot {
    const EMPTY: Self = Self {
        used: false,
        system: false,
        bound: false,
        enabled: false,
        accepting: false,
        nodes: 0,
        channel: 0,
        handle: 0,
        entries: 0,
        gpfifo_entries: 0,
        put: 0,
        root_pa: 0,
        tables_fb: 0,
        claims_root: false,
        shim_fb: 0,
        instance_fb: 0,
        gpfifo_fb: 0,
        userd_fb: 0,
        completion_fb: 0,
        issued: 0,
        gr_ctx_fb: 0,
        gr_ctx_bytes: 0,
        gr_ctx_va: 0,
        gr_ctx_ready: false,
        orphaned: false,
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
    /// Slots whose PTEs still live in this table set.
    pub users: u8,
    /// Slots claiming `root_pa` as their live context's current root. A root
    /// address is matched to a table set only while one does.
    pub live_users: u8,
    /// Set when a departing slot leaves the set without a claim. A retired set
    /// keeps its pages, because the WDDM root page at `root_pa` may still hold
    /// its PDE, and is never reused or matched.
    pub retired: bool,
    /// Auxiliary per-root GR leaf-table block (`GR_ROOT_TABLE_BYTES`): two
    /// global PTE pages plus one PTE page per channel slot, allocated when GR
    /// ownership is active and retained with the base table set.
    pub gr_tables_fb: u64,
}

impl RootTable {
    const EMPTY: Self = Self {
        used: false,
        root_pa: 0,
        tables_fb: 0,
        pde: 0,
        users: 0,
        live_users: 0,
        retired: false,
        gr_tables_fb: 0,
    };
}

/// One queued WDDM submission fence. `channel < 8` waits for the channel's
/// completion semaphore to reach `payload`, which its release writes only
/// after the DMA buffer has executed; [`NO_WAIT_CHANNEL`] completes
/// immediately; [`FAULT_CHANNEL`] completes immediately as a faulted packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingFence {
    pub seq: u32,
    pub fence: u32,
    pub node: u32,
    pub engine: u32,
    pub channel: u16,
    /// GPFIFO ring index of the DMA buffer's entry.
    pub slot: u16,
    /// Semaphore value the channel releases once the work has executed.
    pub payload: u32,
    /// Performance counter at admission.
    pub ticks: u64,
}

impl PendingFence {
    const EMPTY: Self = Self {
        seq: 0,
        fence: 0,
        node: 0,
        engine: 0,
        channel: 0,
        slot: 0,
        payload: 0,
        ticks: 0,
    };
}

/// The newest recorded fence of each scheduler node, taken at a reset.
pub(crate) type NewestFences = [Option<u32>; SCHEDULER_NODES as usize];

/// Outcome of one atomic pre-GSP submission admission. Every variant that
/// returns `Ok` has already reserved a completion slot; `Faulted` carries the
/// error that prevented the GPFIFO entry from being issued while the fence is
/// retained as a faulted completion.
pub(crate) enum SubmissionOutcome {
    Submitted(pascal_channel::Submission),
    CompleteImmediately,
    Faulted(StageFError),
}

/// Advances a 32-bit WDDM fence cursor using signed wrap-aware ordering.
/// Equal or older fences never move the cursor backwards. A zero cursor is
/// the "no fence completed yet" state, so a first completion near `u32::MAX`
/// (the high half of a wrap window) is accepted rather than treated as an
/// older fence than the initial zero.
pub(crate) fn advance_fence(cell: &core::sync::atomic::AtomicU32, fence: u32) {
    use core::sync::atomic::Ordering;
    cell.update(Ordering::AcqRel, Ordering::Acquire, |old| {
        if (old == 0 && fence != 0) || (fence.wrapping_sub(old) as i32) > 0 {
            fence
        } else {
            old
        }
    });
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
    root_tables: [RootTable; MAX_ROOT_TABLES],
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
    pending: [PendingFence; PRE_GSP_RECORDS],
    pending_len: u16,
    next_seq: u32,
    /// Performance counter at the last hardware completion of each node.
    progress: [u64; SCHEDULER_NODES as usize],
    /// Changes inside the synchronized callback of every reset. A completion
    /// batch collected before the reset carries the old value and is dropped.
    reset_epoch: AtomicU32,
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
        root_tables: [RootTable::EMPTY; MAX_ROOT_TABLES],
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
        pending: [PendingFence::EMPTY; PRE_GSP_RECORDS],
        pending_len: 0,
        next_seq: 0,
        progress: [0; SCHEDULER_NODES as usize],
        reset_epoch: AtomicU32::new(0),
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
        excluded: &[Range],
    ) -> Result<PublicationPlan, StageFError> {
        if probe.posted() != Some(true) {
            return Err(StageFError::NotPosted);
        }
        wddm_plan::publication(
            probe,
            bar1_bytes,
            system_memory_bytes,
            host,
            reserved_bytes,
            excluded,
        )
        .map_err(StageFError::Plan)
    }

    /// Read-only probe + reversible `FbOwner::discover` (restores selectors)
    /// followed by the publication plan, returning the live VRAM owner so
    /// publication can retain it. Kept out of line so the exclusion scratch and
    /// owner construction do not inflate the kernel StartDevice stack frame.
    #[inline(never)]
    pub(crate) fn prepare_owned(
        bar0: &mut MappedBar0,
        bar1_bytes: u64,
        system_memory_bytes: u64,
        host: Option<HostAperture>,
        reserved_bytes: u64,
    ) -> Result<(PublicationPlan, FbOwner), StageFError> {
        let mut plan = PublicationPlan::EMPTY;
        let owner = Self::prepare_owned_with_display(
            bar0,
            bar1_bytes,
            system_memory_bytes,
            host,
            reserved_bytes,
            0,
            None,
            false,
            &mut plan,
        )?;
        Ok((plan, owner))
    }

    /// As [`Self::prepare_owned`], additionally converting a WDDM POST-display
    /// framebuffer (`DxgkCbAcquirePostDisplayOwnership`) into one local-VRAM
    /// console range that neither Windows nor the driver may use. The VRAM
    /// address is the offset in BAR1, which holds only while BAR1 is in
    /// physical mode. Invalid geometry, a framebuffer that is not inside BAR1
    /// and a translated or unreadable BAR1 fail closed.
    /// When `display_present` is true (Pascal display fuse unfused), the
    /// GP106/Pascal display reservation is excluded as a top-of-VRAM range and
    /// removed from the driver VRAM heap. The Pascal EVO
    /// `NV_PDISP_VGA_WORKSPACE_BASE` register at `0x619f04` (`_nv060396rm`) and
    /// the GP106 fault-buffer entry count at `0x2a78` are read once; readable
    /// words derive the stock reserved region (display instance + BAR1/BAR2
    /// instance blocks + BAR2 page levels + `_nv044084rm` VGA extra) plus the
    /// 4-head ISO heap and log `PreGspVga`/`PreGspResv`. When the reserved
    /// region derives, a diagnostic `PreGspHeap` lower bound is computed from
    /// the LTC count (`0x12006c`) and geometry (`0x17e3f4`). An unreadable
    /// word or an underivable region fails closed; fused-off display skips the
    /// reads. `plan` is written only on success, in place: it is too large to
    /// be copied through a return value on a kernel stack.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_owned_with_display(
        bar0: &mut MappedBar0,
        bar1_bytes: u64,
        system_memory_bytes: u64,
        host: Option<HostAperture>,
        reserved_bytes: u64,
        bar1_physical: u64,
        post_display: Option<&PostDisplayInfo>,
        display_present: bool,
        plan: &mut PublicationPlan,
    ) -> Result<FbOwner, StageFError> {
        let probe = PreGspStateProbe::read(&*bar0);
        if probe.posted() != Some(true) {
            return Err(StageFError::NotPosted);
        }
        let mut owner = FbOwner::discover(&mut *bar0).map_err(StageFError::Fb)?;
        let protected = owner.protected();
        let mut excluded = [Range { start: 0, end: 0 }; 4];
        let mut count = 0usize;
        for range in protected.into_iter().flatten() {
            excluded[count] = range;
            count += 1;
        }
        if let Some(info) = post_display {
            let fb_bytes = probe
                .vram_bytes()
                .ok_or(StageFError::Plan(wddm_plan::Error::VramUnknown))?;
            match info.vram_range(bar1_physical, bar1_bytes, fb_bytes) {
                Ok(Some(range)) => {
                    let block = nv_win_core::gpu::MmioAccess::read32(&*bar0, BAR1_BLOCK);
                    if is_unreadable(block) || block & BAR1_BLOCK_ENABLE != 0 {
                        crate::klog::record(b"PreGspCons", 0, 7, u64::from(block), 0);
                        return Err(StageFError::Display(7));
                    }
                    owner.exclude(range).map_err(StageFError::Fb)?;
                    crate::klog::record(
                        b"PreGspCons",
                        1,
                        range.start,
                        range.end,
                        range.end - range.start,
                    );
                    excluded[count] = range;
                    count += 1;
                }
                Ok(None) => {
                    crate::klog::record(b"PreGspCons", 0, 0, 0, 0);
                }
                Err(error) => {
                    crate::klog::record(
                        b"PreGspCons",
                        0,
                        u64::from(display_error_detail(error)),
                        0,
                        0,
                    );
                    return Err(StageFError::Display(display_error_detail(error)));
                }
            }
        }
        if display_present {
            let fb_bytes = probe
                .vram_bytes()
                .ok_or(StageFError::Plan(wddm_plan::Error::VramUnknown))?;
            match pascal_evo_display_reservation(&*bar0, fb_bytes) {
                Ok(range) => {
                    owner.exclude(range).map_err(StageFError::Fb)?;
                    crate::klog::record(
                        b"PreGspDispRes",
                        1,
                        range.start,
                        range.end,
                        range.end - range.start,
                    );
                    excluded[count] = range;
                    count += 1;
                }
                Err(error) => {
                    crate::klog::record(
                        b"PreGspDispRes",
                        0,
                        u64::from(display_error_detail(error)),
                        0,
                        0,
                    );
                    return Err(StageFError::Display(display_error_detail(error)));
                }
            }
        }
        // Matched, not `map_err(..)?`: that would hold a second copy of the plan.
        match wddm_plan::publication(
            &probe,
            bar1_bytes,
            system_memory_bytes,
            host,
            reserved_bytes,
            &excluded[..count],
        ) {
            Ok(built) => *plan = built,
            Err(error) => return Err(StageFError::Plan(error)),
        }
        Ok(owner)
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
        plan: &PublicationPlan,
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
        self.plan = *plan;
        self.owner = owner;
        self.gr = GrOwner::EMPTY;
        self.root_count = 0;
        self.roots = [RootSlot::EMPTY; MAX_ROOTS];
        self.root_tables = [RootTable::EMPTY; MAX_ROOT_TABLES];
        self.bar1_plan = bar1_plan;
        self.bar1_bound = false;
        self.previous_block = 0;
        self.previous_userd = 0;
        self.runlist_entries = 0;
        self.pending_len = 0;
        self.next_seq = 0;
        self.progress = [0; SCHEDULER_NODES as usize];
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
                accepting: false,
                nodes: 0,
                channel: 0,
                handle: 0,
                entries: 0,
                gpfifo_entries: GPFIFO_ENTRIES,
                put: 0,
                root_pa: 0,
                tables_fb: 0,
                claims_root: false,
                shim_fb: pages.shim_fb,
                instance_fb: pages.instance_fb,
                gpfifo_fb: pages.gpfifo_fb,
                userd_fb: userd_pool_fb,
                completion_fb: pages.completion_fb,
                issued: 0,
                gr_ctx_fb: 0,
                gr_ctx_bytes: 0,
                gr_ctx_va: 0,
                gr_ctx_ready: false,
                orphaned: false,
            };
            self.root_count = 1;
            Ok(())
        })();
        if let Err(error) = result {
            let mut unmapped = MappedBar0::unmapped();
            let _ = self.unpublish(&mut unmapped);
            return Err(error);
        }
        Ok(())
    }

    /// Stops every bound channel and only then restores GR/BAR1 and drops the
    /// persistent VRAM owner. If any channel cannot be proved stopped, GR is
    /// left running, BAR1 remains bound, all channel metadata and the owner are
    /// retained, and the error is returned so StopDevice/RemoveDevice fails
    /// safely and can be retried. Idempotent after a successful call.
    #[inline(never)]
    pub(crate) fn unpublish(&mut self, bar0: &mut MappedBar0) -> Result<(), StageFError> {
        if !self.published && self.owner.is_empty() && !self.bar1_window.is_mapped() {
            return Ok(());
        }
        let mut first_error: Option<StageFError> = None;
        for index in 0..MAX_ROOTS {
            let slot = self.roots[index];
            if !slot.used || !slot.bound {
                continue;
            }
            if let Err(error) = self.stop_slot(bar0, index) {
                crate::klog::record(
                    b"PreGspChan",
                    u64::MAX,
                    u64::from(error.code()),
                    u64::from(error.detail()),
                    u64::from(slot.handle),
                );
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Some(error) = first_error {
            // Keep GR, BAR1, runlist and every VRAM lease intact. Channels
            // already stopped remain stopped (bound=false); a retry retries
            // only the remaining ones.
            return Err(error);
        }
        // Channels are off the runlist before GR is taken down. A GR restore
        // failure leaves the owner and BAR1 binding intact: the GPU may still
        // walk the saved staging/table memory until restore verifies.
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
            } else {
                self.gr = GrOwner::EMPTY;
            }
            if detail != 0 {
                return Err(StageFError::Teardown(detail));
            }
        }
        if self.bar1_bound {
            if let Err(error) = crate::pascal_mmu::restore_userd_bar1(
                bar0,
                self.previous_block,
                self.previous_userd,
            ) {
                crate::klog::record(
                    b"PreGspBar1",
                    0,
                    u64::from(self.previous_block),
                    u64::from(self.previous_userd),
                    0,
                );
                return Err(error);
            }
            self.bar1_bound = false;
            self.previous_block = 0;
            self.previous_userd = 0;
        }
        unsafe { self.bar1_window.unmap() };
        self.published = false;
        self.plan = PublicationPlan::EMPTY;
        self.owner = FbOwner::empty();
        self.root_count = 0;
        self.roots = [RootSlot::EMPTY; MAX_ROOTS];
        self.root_tables = [RootTable::EMPTY; MAX_ROOT_TABLES];
        self.userd_pool_fb = 0;
        self.bar1_fb = 0;
        self.bar1_plan = Bar1Plan::EMPTY;
        self.gr = GrOwner::EMPTY;
        self.runlist_fb = 0;
        self.runlist_entries = 0;
        self.pending_len = 0;
        self.next_seq = 0;
        self.progress = [0; SCHEDULER_NODES as usize];
        Ok(())
    }

    /// Surprise removal: hardware is physically gone. Release driver-owned
    /// software state and VRAM bookkeeping without any MMIO access. No
    /// hardware-visible memory is reused because the device cannot return.
    pub(crate) fn abandon_after_surprise_removal(&mut self) {
        unsafe { self.bar1_window.unmap() };
        self.published = false;
        self.plan = PublicationPlan::EMPTY;
        self.owner = FbOwner::empty();
        self.gr = GrOwner::EMPTY;
        self.bar1_bound = false;
        self.previous_block = 0;
        self.previous_userd = 0;
        self.root_count = 0;
        self.roots = [RootSlot::EMPTY; MAX_ROOTS];
        self.root_tables = [RootTable::EMPTY; MAX_ROOT_TABLES];
        self.userd_pool_fb = 0;
        self.bar1_fb = 0;
        self.bar1_plan = Bar1Plan::EMPTY;
        self.runlist_fb = 0;
        self.runlist_entries = 0;
        self.pending_len = 0;
        self.next_seq = 0;
        self.progress = [0; SCHEDULER_NODES as usize];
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

    /// True while at least one queued fence still represents work that may
    /// execute on hardware. Zero-length and failed submissions are software
    /// notifications only and must not by themselves block a reset.
    #[allow(dead_code)]
    pub(crate) fn has_hardware_pending(&self) -> bool {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.pending[..usize::from(self.pending_len)]
            .iter()
            .any(|record| record.channel < USERD_SLOTS as u16)
    }

    /// Number of queued software-only (zero-length or faulted) notifications.
    #[allow(dead_code)]
    pub(crate) fn notification_pending(&self) -> usize {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.pending[..usize::from(self.pending_len)]
            .iter()
            .filter(|record| record.channel == NO_WAIT_CHANNEL || record.channel == FAULT_CHANNEL)
            .count()
    }

    /// Reads the channel's CCSR status through the current mapping.
    fn channel_idle(&self, bar0: &mut MappedBar0, channel: u16) -> bool {
        let Ok(status) = crate::pascal_mmu::read_channel_status(bar0, channel) else {
            return false;
        };
        crate::pascal_mmu::channel_status_idle(status)
    }

    /// Conservative Pascal hardware quiescence check: no queued hardware
    /// fence is unverified, every used channel has fetched all submitted
    /// GPFIFO entries (`GP_GET == GP_PUT`), executed its newest release and
    /// reports idle CCSR state, and the graphics engine is idle. A
    /// zero-length/fault notification alone does not fail this check. Returns
    /// false when any piece of evidence is unreadable rather than assuming
    /// idle.
    pub(crate) fn hardware_quiescent(&mut self, bar0: &mut MappedBar0) -> bool {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        for i in 0..usize::from(self.pending_len) {
            let record = self.pending[i];
            if record.channel >= USERD_SLOTS as u16 {
                continue;
            }
            let Some(slot) = self
                .roots
                .iter()
                .find(|slot| slot.used && slot.channel == record.channel)
            else {
                return false;
            };
            let userd =
                slot.userd_fb + u64::from(nv_win_core::gpu::legacy_hal::fifo::USERD_GP_GET_OFFSET);
            let Ok(gp_get) = crate::pascal_mmu::read_u32(bar0, userd) else {
                return false;
            };
            if gp_get >= GPFIFO_ENTRIES
                || gp_get == u32::from(record.slot)
                || !self.channel_idle(bar0, slot.channel)
            {
                return false;
            }
        }
        self.channels_idle_locked(bar0, u32::MAX) && self.gr_quiescent(bar0)
    }

    /// Every bound channel that was given work of `nodes` has fetched its
    /// whole ring, executed its newest release and is idle in CCSR. An unbound
    /// channel fetches nothing. `u32::MAX` includes the channels that were
    /// given none.
    fn channels_idle_locked(&self, bar0: &mut MappedBar0, nodes: u32) -> bool {
        self.roots[..usize::from(self.root_count)]
            .iter()
            .filter(|slot| {
                slot.used && slot.bound && (nodes == u32::MAX || slot.nodes & nodes != 0)
            })
            .all(|slot| {
                let userd = slot.userd_fb
                    + u64::from(nv_win_core::gpu::legacy_hal::fifo::USERD_GP_GET_OFFSET);
                crate::pascal_mmu::read_u32(bar0, userd) == Ok(slot.put)
                    && self
                        .observed_release(bar0, slot)
                        .is_some_and(|done| pascal_channel::released(done, slot.issued))
                    && self.channel_idle(bar0, slot.channel)
            })
    }

    /// Checks the discovered graphics engine state without writing any
    /// register. This mirrors the nonblocking core of the referenced
    /// `_nv033729rm` idle check (`gr_golden::wait_gr_idle`): `PMC_ENABLE.GR`
    /// clear means the engine is held in reset, otherwise
    /// `NV_PGRAPH_STATUS`, `GR_CUR_CTX` and `GR_ACTIVITY_PENDING` must be
    /// readable and either no context is loaded or no activity is pending.
    /// Any unreadable register fails closed instead of assuming idle.
    fn gr_quiescent(&self, bar0: &mut MappedBar0) -> bool {
        use nv_win_core::gpu::MmioAccess;
        let readable = |word: u32| word != u32::MAX && (word >> 20) != 0xbad;
        let pmc = MmioAccess::read32(bar0, 0x0000_0200);
        if !readable(pmc) {
            return false;
        }
        if pmc & (1 << 12) == 0 {
            return true;
        }
        let status = MmioAccess::read32(bar0, 0x0040_0700);
        let cur = MmioAccess::read32(bar0, 0x0040_9b00);
        if !readable(status) || !readable(cur) {
            return false;
        }
        if cur & 0x8000_0000 == 0 {
            return true;
        }
        let pending = MmioAccess::read32(bar0, 0x0040_060c);
        readable(pending) && pending & 1 == 0
    }

    /// Progress of the oldest hardware work of `node` that has not executed,
    /// fetched or not, for DxgkDdiQueryEngineStatus. `None` if a register or
    /// semaphore needed to judge it is unreadable.
    pub(crate) fn node_progress(
        &mut self,
        bar0: &mut MappedBar0,
        node: usize,
    ) -> Option<query::Progress> {
        if !self.engine_status_readable(bar0) {
            return None;
        }
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let mut issue_ticks = None;
        for record in &self.pending[..usize::from(self.pending_len)] {
            if record.channel >= USERD_SLOTS as u16
                || scheduler_node(record.node, record.engine) != Some(node)
            {
                continue;
            }
            let done = self.observed_release(bar0, &self.roots[usize::from(record.channel)])?;
            if !pascal_channel::released(done, record.payload) {
                issue_ticks = Some(record.ticks);
                break;
            }
        }
        Some(query::Progress {
            submitted: u32::from(issue_ticks.is_some()),
            processed: 0,
            issue_ticks,
            completion_ticks: self.progress[node],
            limit_ms: query::timeout_ms(false, false, false),
        })
    }

    pub(crate) fn reset_epoch(&self) -> &AtomicU32 {
        &self.reset_epoch
    }

    /// Per-engine recovery of one node. No Pascal engine reset sequence is
    /// verified, so this succeeds only if the node has nothing left to
    /// reset: its channels have executed everything and are idle, and so is
    /// GR. Then only software notifications remain, `commit` settles them with
    /// the node's newest recorded fence, and they are dropped. Other nodes,
    /// their channels and their records are not touched. On `false` nothing
    /// has changed.
    pub(crate) fn reset_node(
        &mut self,
        bar0: &mut MappedBar0,
        node: usize,
        commit: impl FnOnce(&NewestFences) -> bool,
    ) -> bool {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published
            || !self.channels_idle_locked(bar0, 1 << node)
            || !self.gr_quiescent(bar0)
            || !commit(&self.newest_fences_locked())
        {
            return false;
        }
        let mut write = 0usize;
        for read in 0..usize::from(self.pending_len) {
            let record = self.pending[read];
            if scheduler_node(record.node, record.engine) != Some(node) {
                self.pending[write] = record;
                write += 1;
            }
        }
        self.pending_len = write as u16;
        true
    }

    /// Adapter-wide recovery of a removed device: nothing is left that could
    /// read or write memory, so only the software records are ended. The
    /// synchronized commit must succeed before pending fences are cleared; on
    /// failure the pending records and scheduler state stay intact for a retry
    /// and the caller must not report a successful reset.
    pub(crate) fn end_removed(&mut self, commit: impl FnOnce(&NewestFences) -> bool) -> bool {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !commit(&self.newest_fences_locked()) {
            return false;
        }
        self.pending_len = 0;
        true
    }

    fn newest_fences_locked(&self) -> NewestFences {
        let mut newest = [None; SCHEDULER_NODES as usize];
        for record in &self.pending[..usize::from(self.pending_len)] {
            if let Some(node) = scheduler_node(record.node, record.engine) {
                newest[node] = Some(record.fence);
            }
        }
        newest
    }

    /// True while the pre-GSP hardware status registers needed to judge
    /// engine progress are readable. Used by DxgkDdiQueryEngineStatus so an
    /// unreadable/bus-faulted device is not reported responsive.
    pub(crate) fn engine_status_readable(&mut self, bar0: &mut MappedBar0) -> bool {
        use nv_win_core::gpu::MmioAccess;
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        for slot in &self.roots[..usize::from(self.root_count)] {
            if !slot.used {
                continue;
            }
            if crate::pascal_mmu::read_channel_status(bar0, slot.channel).is_err() {
                return false;
            }
        }
        let readable = |word: u32| word != u32::MAX && (word >> 20) != 0xbad;
        let pmc = MmioAccess::read32(bar0, 0x0000_0200);
        if !readable(pmc) {
            return false;
        }
        if pmc & (1 << 12) != 0 {
            let status = MmioAccess::read32(bar0, 0x0040_0700);
            let cur = MmioAccess::read32(bar0, 0x0040_9b00);
            if !readable(status) || !readable(cur) {
                return false;
            }
            if cur & 0x8000_0000 != 0 {
                let pending = MmioAccess::read32(bar0, 0x0040_060c);
                if !readable(pending) {
                    return false;
                }
            }
        }
        true
    }

    /// Adapter-wide recovery. Stops every bound channel after hardware
    /// quiescence is verified. `commit` then settles the scheduler with the
    /// newest recorded fence of every node, and all records are dropped. If a
    /// channel cannot be proved stopped the caller must fail the reset
    /// conservatively; memory and metadata stay intact.
    pub(crate) fn quiesce_for_reset(
        &mut self,
        bar0: &mut MappedBar0,
        commit: impl FnOnce(&NewestFences) -> bool,
    ) -> bool {
        if !self.hardware_quiescent(bar0) {
            return false;
        }
        for index in 0..MAX_ROOTS {
            let slot = self.roots[index];
            if !slot.used || !slot.bound {
                continue;
            }
            if self.stop_slot(bar0, index).is_err() {
                return false;
            }
        }
        if self.runlist_entries != 0 && self.publish_runlist(bar0).is_err() {
            return false;
        }
        if !self.hardware_quiescent(bar0) {
            return false;
        }
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !commit(&self.newest_fences_locked()) {
            return false;
        }
        self.pending_len = 0;
        true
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
    /// the driver-reserved window `[local_bytes, fb_bytes)` above the Windows
    /// segment. The owner's heap already leaves out every excluded range in it.
    /// A refused lease is released before return.
    pub(crate) fn allocate_vram(
        &mut self,
        bytes: u64,
        alignment: u64,
    ) -> Result<FbAllocation, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if injected_failure(ROOT_FAIL_VRAM_ALLOC) {
            return Err(StageFError::Reserve);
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
        const SIZES: [u64; 4] = [
            ROOT_SHIM_BYTES,
            INSTANCE_BYTES,
            GPFIFO_BYTES,
            COMPLETION_PAGE_BYTES,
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
        Ok(ChannelAllocation {
            shim_fb: pages[0],
            instance_fb: pages[1],
            gpfifo_fb: pages[2],
            completion_fb: pages[3],
        })
    }

    fn release_channel_pages(&mut self, pages: &ChannelAllocation) {
        for (address, bytes) in [
            (pages.completion_fb, COMPLETION_PAGE_BYTES),
            (pages.gpfifo_fb, GPFIFO_BYTES),
            (pages.instance_fb, INSTANCE_BYTES),
            (pages.shim_fb, ROOT_SHIM_BYTES),
        ] {
            let _ = self.owner.release_range(address, bytes);
        }
    }

    /// A quarantined slot belongs to a destroyed context: a later context that
    /// is given the same handle value never finds it.
    fn slot_index(&self, system: bool, handle: u32) -> Option<usize> {
        self.handle_index(handle)
            .filter(|&index| self.roots[index].system == system)
    }

    fn handle_index(&self, handle: u32) -> Option<usize> {
        self.roots[..usize::from(self.root_count)]
            .iter()
            .position(|slot| slot.used && !slot.orphaned && slot.handle == handle)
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
    /// index, used by the pre-GSP CPU page-table update path. Only a live,
    /// non-retired table with at least one live WDDM context proves that the
    /// physically addressed root still belongs to the allocation this driver
    /// installed it into. A retired table or one held only by orphaned
    /// DestroyContext quarantine is deliberately skipped so a reused physical
    /// root page never inherits stale ownership from matching PDE content.
    pub(crate) fn root_entry_for_pa(&self, root_pa: u64) -> Option<u64> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if !self.published || root_pa == 0 {
            return None;
        }
        self.root_tables
            .iter()
            .find(|table| {
                table.used
                    && !table.retired
                    && table.root_pa == root_pa
                    && table.users > 0
                    && table.live_users > 0
            })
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
                self.release_channel_pages(&pages);
                return Err(StageFError::Root(2));
            };
            let Some(ctx) = gr_ctx::MainContext::new(va, self.gr.context.main) else {
                self.release_channel_pages(&pages);
                return Err(StageFError::Root(7));
            };
            let wanted = u64::from(ctx.map_bytes());
            match self.allocate_vram(wanted, 0x1000) {
                Ok(mut lease) => {
                    if lease.bytes() != wanted || lease.address() & 0xfff != 0 {
                        let _ = self.release_vram(&mut lease);
                        self.release_channel_pages(&pages);
                        return Err(StageFError::Root(7));
                    }
                    gr_ctx_fb = lease.address();
                    gr_ctx_bytes = lease.bytes();
                    gr_ctx_va = va;
                }
                Err(error) => {
                    self.release_channel_pages(&pages);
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
            accepting: false,
            nodes: 0,
            channel,
            handle,
            entries: 0,
            gpfifo_entries: GPFIFO_ENTRIES,
            put: 0,
            root_pa: 0,
            tables_fb: 0,
            claims_root: false,
            shim_fb: pages.shim_fb,
            instance_fb: pages.instance_fb,
            gpfifo_fb: pages.gpfifo_fb,
            userd_fb,
            completion_fb: pages.completion_fb,
            issued: 0,
            gr_ctx_fb,
            gr_ctx_bytes,
            gr_ctx_va,
            gr_ctx_ready: false,
            orphaned: false,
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
        if injected_failure(ROOT_FAIL_GR_PREPARE) {
            return Err(StageFError::Root(7));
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

    /// Rolls back a target table prepared during a failed root transition.
    /// Newly installed root PDEs are cleared only through a freshly supplied
    /// new-root mapping; pages are released only after the clear is verified.
    /// A shared target table only drops this channel's GR mapping.
    fn rollback_attach_target(
        &mut self,
        bar0: &mut MappedBar0,
        root: &mut crate::pascal_mmu::RootPage,
        table_index: usize,
        channel: u16,
        new_table: bool,
    ) {
        let table = self.root_tables[table_index];
        if new_table {
            if root.write_channel_entry(0).is_ok() {
                let _ = self
                    .owner
                    .release_range(table.tables_fb, CHANNEL_TABLE_BYTES);
                if table.gr_tables_fb != 0 {
                    let _ = self
                        .owner
                        .release_range(table.gr_tables_fb, pascal_wddm::GR_ROOT_TABLE_BYTES);
                }
                self.root_tables[table_index] = RootTable::EMPTY;
            } else {
                // The new root may still point at the table pages. Keep them
                // allocated and mark the set quarantined until unpublish.
                self.root_tables[table_index].root_pa = 0;
                self.root_tables[table_index].users = 0;
                self.root_tables[table_index].live_users = 0;
                self.root_tables[table_index].retired = true;
            }
        } else if table.gr_tables_fb != 0 {
            let _ = crate::pascal_mmu::clear_gr_context(
                bar0,
                table.tables_fb,
                table.gr_tables_fb,
                channel,
            );
        }
    }

    fn attach_root_locked(
        &mut self,
        bar0: &mut MappedBar0,
        root: &mut crate::pascal_mmu::RootPage,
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
        // Share a table set found by address only while a context claims it.
        let claimed = self.root_tables.iter().position(|table| {
            table.used && !table.retired && table.root_pa == root_pa && table.live_users > 0
        });
        let own = self.root_tables.iter().position(|table| {
            table.used
                && !table.retired
                && table.root_pa == root_pa
                && table.tables_fb == slot.tables_fb
        });
        // Windows passes this context the root its set was built for: the
        // callback's page is valid and resident, so re-install the same PDE in
        // case it holds a newly allocated root. Another context's claim on the
        // address wins over the slot's own set.
        if let Some(table_index) = own
            && claimed.is_none_or(|found| found == table_index)
        {
            let pde = self.root_tables[table_index].pde;
            root.write_channel_entry(pde)?;
            if self.gr.owned {
                self.prepare_gr_channel_locked(bar0, index, table_index)?;
            }
            self.claim_root(index, table_index);
            return Ok(slot.tables_fb);
        }
        let existing = claimed;
        let new_table = existing.is_none();
        let table_index = match existing {
            Some(found) => found,
            None => {
                let Some(found) = self.root_tables.iter().position(|table| !table.used) else {
                    return Err(StageFError::Root(2));
                };
                found
            }
        };
        if !new_table {
            let pde = self.root_tables[table_index].pde;
            root.write_channel_entry(pde)?;
        } else {
            let tables_fb = self.allocate_vram(CHANNEL_TABLE_BYTES, 0x1000)?.address();
            let prepared = (|| -> Result<u64, StageFError> {
                crate::pascal_mmu::write_root_tables(bar0, tables_fb)?;
                let pde =
                    pascal_wddm::channel_root_entry(tables_fb).map_err(|_| StageFError::Root(3))?;
                root.write_channel_entry(pde)?;
                Ok(pde)
            })();
            match prepared {
                Ok(pde) => {
                    self.root_tables[table_index] = RootTable {
                        used: true,
                        root_pa,
                        tables_fb,
                        pde,
                        users: 0,
                        live_users: 0,
                        retired: false,
                        gr_tables_fb: 0,
                    };
                }
                Err(error) => {
                    // If the PDE write was attempted and failed its readback,
                    // the write may have landed. Keep the pages quarantined in
                    // the table slot rather than releasing a possibly dangling
                    // pointer. Errors before any root access still leak only
                    // until unpublish, never into another allocation.
                    self.root_tables[table_index] = RootTable {
                        used: true,
                        root_pa: 0,
                        tables_fb,
                        pde: 0,
                        users: 0,
                        live_users: 0,
                        retired: true,
                        gr_tables_fb: 0,
                    };
                    return Err(error);
                }
            }
        }
        if self.gr.owned
            && let Err(error) = self.prepare_gr_channel_locked(bar0, index, table_index)
        {
            self.rollback_attach_target(bar0, root, table_index, slot.channel, new_table);
            return Err(error);
        }
        // Detach the old table reference only after the new root's PDE and
        // GR mappings are ready. The old WDDM root physical page is never
        // mapped or written here; its table set is retired with its pages held.
        if slot.root_pa != 0 && slot.tables_fb != 0 {
            let Some(old_index) = self.root_tables.iter().position(|table| {
                table.used && table.root_pa == slot.root_pa && table.tables_fb == slot.tables_fb
            }) else {
                self.rollback_attach_target(bar0, root, table_index, slot.channel, new_table);
                return Err(StageFError::Root(1));
            };
            let old_table = self.root_tables[old_index];
            let shared_live = old_table.live_users > u8::from(slot.claims_root);
            if shared_live {
                if old_table.gr_tables_fb != 0
                    && let Err(error) = crate::pascal_mmu::clear_gr_context(
                        bar0,
                        old_table.tables_fb,
                        old_table.gr_tables_fb,
                        slot.channel,
                    )
                {
                    if slot.gr_ctx_fb != 0 && slot.gr_ctx_bytes != 0 {
                        let _ = crate::pascal_mmu::map_gr_context(
                            bar0,
                            old_table.tables_fb,
                            old_table.gr_tables_fb,
                            slot.channel,
                            slot.gr_ctx_fb,
                            slot.gr_ctx_bytes,
                        );
                    }
                    self.rollback_attach_target(bar0, root, table_index, slot.channel, new_table);
                    return Err(error);
                }
                if let Err(error) =
                    crate::pascal_mmu::clear_slot_mappings(bar0, old_table.tables_fb, slot.channel)
                {
                    // Restore the old slot mappings best effort; the slot stays
                    // attached to the old root so no dangling state is created.
                    let pages = Self::channel_pages(&slot, old_table.tables_fb);
                    let _ = crate::pascal_mmu::write_slot_mappings(bar0, &pages);
                    if old_table.gr_tables_fb != 0 && slot.gr_ctx_fb != 0 && slot.gr_ctx_bytes != 0
                    {
                        let _ = crate::pascal_mmu::map_gr_context(
                            bar0,
                            old_table.tables_fb,
                            old_table.gr_tables_fb,
                            slot.channel,
                            slot.gr_ctx_fb,
                            slot.gr_ctx_bytes,
                        );
                    }
                    self.rollback_attach_target(bar0, root, table_index, slot.channel, new_table);
                    return Err(error);
                }
            }
            self.drop_root_claim(index);
            self.root_tables[old_index].users = self.root_tables[old_index].users.saturating_sub(1);
            if self.root_tables[old_index].live_users == 0 {
                self.root_tables[old_index].retired = true;
            }
            // Deliberately keep old_table.tables_fb/gr_tables_fb allocated:
            // the old WDDM root page may still contain its PDE and cannot be
            // safely cleared through a cached physical address.
        }
        self.root_tables[table_index].users = self.root_tables[table_index].users.saturating_add(1);
        let tables_fb = self.root_tables[table_index].tables_fb;
        self.roots[index].root_pa = root_pa;
        self.roots[index].tables_fb = tables_fb;
        self.claim_root(index, table_index);
        Ok(tables_fb)
    }

    /// Records that Windows' current root of the slot's context is the one of
    /// `table_index`. Idempotent. Caller holds the state lock.
    fn claim_root(&mut self, index: usize, table_index: usize) {
        if !self.roots[index].claims_root {
            self.roots[index].claims_root = true;
            self.root_tables[table_index].live_users =
                self.root_tables[table_index].live_users.saturating_add(1);
        }
    }

    /// Ends the slot's claim, if it has one. The slot's PTEs stay in the table
    /// set. Idempotent. Caller holds the state lock.
    fn drop_root_claim(&mut self, index: usize) {
        let slot = self.roots[index];
        if !slot.claims_root {
            return;
        }
        self.roots[index].claims_root = false;
        if let Some(table) = self
            .root_tables
            .iter_mut()
            .find(|table| table.used && table.tables_fb == slot.tables_fb)
        {
            table.live_users = table.live_users.saturating_sub(1);
        }
    }

    /// Attaches the slot for `handle` to the channel table set of the WDDM
    /// root `root_pa`, creating and installing the per-root 12 KiB table set
    /// on first use. A context already attached to the same root reinstalls
    /// the same PDE in the freshly supplied root; moving to another root
    /// detaches from the old table set without ever touching the old root
    /// physical page. Only the new root page, valid during the DDI, is mapped.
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
        let result = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            self.attach_root_locked(bar0, &mut root, handle, root_pa)
        };
        unsafe { root.unmap() };
        result
    }

    /// Detaches one slot's in-table PTE references. The WDDM root page is
    /// never touched; a set left without a claim is retired with its pages
    /// held until unpublish. On any clear failure the table reference counts
    /// and slot stay untouched so callers can quarantine the slot and its
    /// pages safely.
    fn detach_root_of_slot(
        &mut self,
        bar0: &mut MappedBar0,
        slot_index: usize,
    ) -> Option<StageFError> {
        let slot = self.roots[slot_index];
        if slot.root_pa == 0 || slot.tables_fb == 0 {
            return None;
        }
        let index = self.root_tables.iter().position(|table| {
            table.used && table.root_pa == slot.root_pa && table.tables_fb == slot.tables_fb
        })?;
        let table = self.root_tables[index];
        if table.gr_tables_fb != 0
            && let Err(fail) = crate::pascal_mmu::clear_gr_context(
                bar0,
                table.tables_fb,
                table.gr_tables_fb,
                slot.channel,
            )
        {
            // Best effort restore of the slot's GR mapping on failure.
            if slot.gr_ctx_fb != 0 && slot.gr_ctx_bytes != 0 {
                let _ = crate::pascal_mmu::map_gr_context(
                    bar0,
                    table.tables_fb,
                    table.gr_tables_fb,
                    slot.channel,
                    slot.gr_ctx_fb,
                    slot.gr_ctx_bytes,
                );
            }
            return Some(fail);
        }
        // Clear this slot's PTEs whenever another claiming slot may still walk
        // the same table set. Without one the whole set is retired below and
        // never reused, so its PTEs need no rewrite and no old root access.
        let shared_live = table.live_users > u8::from(slot.claims_root);
        if shared_live
            && let Err(fail) =
                crate::pascal_mmu::clear_slot_mappings(bar0, table.tables_fb, slot.channel)
        {
            // Restore both the slot mappings and its GR context entry so a
            // retry starts from the original live mapping.
            let pages = Self::channel_pages(&slot, table.tables_fb);
            let _ = crate::pascal_mmu::write_slot_mappings(bar0, &pages);
            if table.gr_tables_fb != 0 && slot.gr_ctx_fb != 0 && slot.gr_ctx_bytes != 0 {
                let _ = crate::pascal_mmu::map_gr_context(
                    bar0,
                    table.tables_fb,
                    table.gr_tables_fb,
                    slot.channel,
                    slot.gr_ctx_fb,
                    slot.gr_ctx_bytes,
                );
            }
            return Some(fail);
        }
        self.drop_root_claim(slot_index);
        self.root_tables[index].users = table.users.saturating_sub(1);
        if self.root_tables[index].live_users == 0 {
            self.root_tables[index].retired = true;
        }
        // Table pages and any auxiliary GR pages stay allocated until the
        // owner is dropped. Releasing them could leave a PDE dangling in a
        // WDDM root allocation whose physical lifetime is VidMm's.
        None
    }

    /// First step of a root update of `handle`: it takes no submission and no
    /// longer claims its old root, which Windows replaces when
    /// SetRootPageTable returns, whatever the outcome. Only a completed attach
    /// claims a root again and only [`Self::open_submissions`] admits work.
    pub(crate) fn begin_root_replacement(&mut self, handle: u32) {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        if let Some(index) = self.handle_index(handle) {
            self.roots[index].accepting = false;
            self.drop_root_claim(index);
        }
    }

    /// Aborts a failed root replacement after [`Self::begin_root_replacement`]:
    /// stops the channel when bound (a failed stop leaves it bound and
    /// quarantined), retires the slot's root claim and table reference without
    /// touching any former WDDM root page, and leaves the slot disabled, not
    /// accepting and with no current root. Shared tables stay live for other
    /// claiming contexts and lose only this slot's mappings once its channel is
    /// no longer bound. A later successful SetRootPageTable recovers the slot.
    #[inline(never)]
    pub(crate) fn abort_root_replacement(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<(), StageFError> {
        let Some(index) = self.handle_index(handle) else {
            return Ok(());
        };
        let stop_result = if self.roots[index].bound {
            self.stop_slot(bar0, index)
        } else {
            Ok(())
        };
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let Some(index) = self.handle_index(handle) else {
            return stop_result;
        };
        let slot = self.roots[index];
        self.roots[index].accepting = false;
        self.roots[index].enabled = false;
        self.drop_root_claim(index);
        if slot.tables_fb != 0
            && let Some(table_index) = self
                .root_tables
                .iter()
                .position(|table| table.used && table.tables_fb == slot.tables_fb)
        {
            let table = self.root_tables[table_index];
            self.root_tables[table_index].users = table.users.saturating_sub(1);
            if self.root_tables[table_index].live_users == 0 {
                self.root_tables[table_index].retired = true;
            }
            // A shared table still belongs to other live contexts: drop this
            // channel's per-channel entries only after the channel stopped.
            if !self.roots[index].bound && !self.root_tables[table_index].retired {
                if table.gr_tables_fb != 0 && slot.gr_ctx_fb != 0 && slot.gr_ctx_bytes != 0 {
                    let _ = crate::pascal_mmu::clear_gr_context(
                        bar0,
                        table.tables_fb,
                        table.gr_tables_fb,
                        slot.channel,
                    );
                }
                let _ = crate::pascal_mmu::clear_slot_mappings(bar0, table.tables_fb, slot.channel);
            }
        }
        // Never leave the failed slot pointing at a former WDDM root or its
        // table set: a stale physical address must not authorize reuse.
        self.roots[index].root_pa = 0;
        self.roots[index].tables_fb = 0;
        self.roots[index].claims_root = false;
        stop_result
    }

    /// Last step of a root update: the channel is enabled in CCSR and on the
    /// published runlist, with a claimed root table.
    pub(crate) fn open_submissions(&mut self, handle: u32) -> Result<(), StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let index = self.handle_index(handle).ok_or(StageFError::Root(2))?;
        let slot = &mut self.roots[index];
        if !slot.bound
            || !slot.enabled
            || !slot.claims_root
            || slot.root_pa == 0
            || slot.tables_fb == 0
        {
            return Err(StageFError::Root(6));
        }
        slot.accepting = true;
        Ok(())
    }

    /// Takes hardware ownership of the slot before its first CCSR write, so a
    /// bind that fails half way is stopped and quarantined like any other
    /// channel instead of being released under the GPU.
    pub(crate) fn begin_bind(&mut self, handle: u32) -> Result<(), StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let index = self.handle_index(handle).ok_or(StageFError::Root(2))?;
        let slot = &mut self.roots[index];
        if !slot.bound {
            slot.put = 0;
            slot.issued = 0;
        }
        slot.bound = true;
        Ok(())
    }

    /// Records the WDDM root table and bound channel state for a context slot.
    /// A newly bound channel starts at `GP_PUT` 0; one that was already bound
    /// keeps its ring position. The slot joins the next runlist but takes no
    /// submission yet.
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
        if self.roots[index].root_pa != 0
            && (self.roots[index].root_pa != root_pa
                || self.roots[index].tables_fb == 0
                || !self.roots[index].claims_root)
        {
            return Err(StageFError::Root(1));
        }
        if self.roots[index].root_pa == 0 {
            self.roots[index].root_pa = root_pa;
        }
        self.roots[index].entries = entries;
        if !self.roots[index].bound {
            self.roots[index].put = 0;
            self.roots[index].issued = 0;
        }
        self.roots[index].bound = true;
        self.roots[index].enabled = true;
        Ok(())
    }

    /// Disables a bound channel in CCSR, verifies it is idle via CCSR status,
    /// and publishes the runlist without it. Its ring, USERD and queued fences
    /// stay valid. Submission and runlist eligibility are withdrawn before the
    /// first register access and stay withdrawn on every failure; the slot
    /// then stays bound, because the GPU can still own its memory.
    #[inline(never)]
    pub(crate) fn suspend_channel(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<(), StageFError> {
        let index = self.handle_index(handle).ok_or(StageFError::Root(2))?;
        self.suspend_slot(bar0, index)
    }

    fn suspend_slot(&mut self, bar0: &mut MappedBar0, index: usize) -> Result<(), StageFError> {
        let channel = {
            let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
            let slot = &mut self.roots[index];
            slot.accepting = false;
            slot.enabled = false;
            slot.channel
        };
        crate::pascal_mmu::disable_channel(bar0, channel)?;
        self.publish_runlist(bar0)
    }

    /// Suspends, verifies idle and idle-unbinds `handle`'s channel. Its queued
    /// hardware fences stop waiting on the slot, which may be recycled: those
    /// whose release executed stay completed, the others become faulted.
    /// Does nothing for a slot that is not bound. After any failure the slot
    /// stays bound with its pages, channel metadata and pending records held.
    #[inline(never)]
    pub(crate) fn stop_channel(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<(), StageFError> {
        let Some(index) = self.handle_index(handle) else {
            return Ok(());
        };
        self.stop_slot(bar0, index)
    }

    /// [`Self::stop_channel`] by slot, the only way to a quarantined channel.
    fn stop_slot(&mut self, bar0: &mut MappedBar0, index: usize) -> Result<(), StageFError> {
        let slot = self.roots[index];
        if !slot.bound {
            return Ok(());
        }
        self.suspend_slot(bar0, index)?;
        crate::pascal_mmu::unbind_channel(bar0, slot.channel)?;
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.roots[index].bound = false;
        let observed = self.observed_release(bar0, &self.roots[index]);
        for record in &mut self.pending[..usize::from(self.pending_len)] {
            if record.channel == slot.channel {
                record.channel = if observed
                    .is_some_and(|done| pascal_channel::released(done, record.payload))
                {
                    NO_WAIT_CHANNEL
                } else {
                    FAULT_CHANNEL
                };
            }
        }
        Ok(())
    }

    /// Marks a destroyed WDDM context's retained slot as orphaned. The slot
    /// keeps `bound`, its pages and queued metadata because the GPU may still
    /// reference them, but it takes no submission, joins no runlist and no
    /// longer claims its WDDM root. Unpublish retries its shutdown.
    pub(crate) fn quarantine_channel(&mut self, handle: u32) {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let Some(index) = self.handle_index(handle) else {
            return;
        };
        let slot = self.roots[index];
        self.roots[index].orphaned = true;
        self.roots[index].accepting = false;
        self.roots[index].enabled = false;
        self.drop_root_claim(index);
        if slot.tables_fb != 0
            && let Some(table) = self
                .root_tables
                .iter_mut()
                .find(|table| table.used && table.tables_fb == slot.tables_fb)
            && table.live_users == 0
        {
            table.retired = true;
        }
    }

    /// Releases one context's channel slot: detaches its in-table PTEs and
    /// returns its GPFIFO, instance, root-shim and GR context pages to the
    /// persistent VRAM owner. The WDDM root physical page is never mapped or
    /// written here; retired table sets keep their pages until unpublish. The
    /// caller stops the channel first ([`Self::stop_channel`]). A detach error
    /// leaves the slot and all its pages held for quarantine/retry.
    #[inline(never)]
    pub(crate) fn release_root(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
    ) -> Result<Option<RootSlot>, StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        let Some(index) = self.handle_index(handle) else {
            return Ok(None);
        };
        let slot = self.roots[index];
        if slot.bound {
            return Err(StageFError::Root(6));
        }
        if let Some(error) = self.detach_root_of_slot(bar0, index) {
            return Err(error);
        }
        self.roots[index] = RootSlot::EMPTY;
        while self.root_count > 0 && !self.roots[usize::from(self.root_count - 1)].used {
            self.root_count -= 1;
        }
        let mut ranges = [
            (slot.completion_fb, COMPLETION_PAGE_BYTES),
            (slot.gpfifo_fb, GPFIFO_BYTES),
            (slot.instance_fb, INSTANCE_BYTES),
            (slot.shim_fb, ROOT_SHIM_BYTES),
            (slot.gr_ctx_fb, slot.gr_ctx_bytes),
        ];
        let mut error = None;
        for (address, bytes) in ranges.iter_mut() {
            if *address == 0 || *bytes == 0 {
                continue;
            }
            if let Err(fail) = self.owner.release_range(*address, *bytes)
                && error.is_none()
            {
                error = Some(StageFError::Fb(fail));
            }
        }
        match error {
            Some(fail) => Err(fail),
            None => Ok(Some(slot)),
        }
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
    /// (against the caller's `limit` and what the published segment admits),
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
        if segment_end > limit || !self.plan.segments.admits(fb, bytes) {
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

    /// Invalidates Pascal TLB entries for WDDM root `root_pa` and requested
    /// VA range `[start_va, end_va]`: one per-PDB all-VA invalidate for every
    /// channel root shim attached to that root, or the global all-PDB/all-VA
    /// invalidate when no channel is attached. Pascal GMMU v2 has no per-VA
    /// range trigger, so each attached PDB is flushed over all VAs (a safe
    /// superset of the requested range). Caller holds `gsp_lock` (PASSIVE);
    /// this takes only the runtime state spinlock to snapshot the shim list,
    /// then issues MMIO unlocked.
    #[inline(never)]
    pub(crate) fn flush_tlb_root(
        &mut self,
        bar0: &mut impl nv_win_core::gpu::MmioAccess,
        root_pa: u64,
        start_va: u64,
        end_va: u64,
    ) -> Result<(), NvStatus> {
        if !self.published {
            return Err(NvStatus(0x40));
        }
        let (pdbs, count) = self.root_flush_pdbs(root_pa);
        if count == 0 {
            return crate::pascal_mmu::flush_all(&mut *bar0);
        }
        for pdb in &pdbs[..count] {
            crate::pascal_mmu::invalidate_channel_range(&mut *bar0, *pdb, start_va, end_va)?;
        }
        Ok(())
    }

    fn build_runlist(
        &self,
        out: &mut [u32; MAX_RUNLIST_CHANNELS * 4],
    ) -> Result<usize, StageFError> {
        let mut count = 0usize;
        for slot in &self.roots[..usize::from(self.root_count)] {
            if !slot.used || !slot.bound || !slot.enabled || slot.orphaned {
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

    /// Programs two Pascal GPFIFO entries at the channel's production index:
    /// `pushbuffer_va`/`length_bytes`, then the release segment that writes the
    /// next payload once that work has executed. Advances `GP_PUT` past both
    /// and rings the Pascal BAR1 USERD doorbell. Callers hold the state
    /// spinlock.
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
            || !slot.accepting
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
        let free = (gp_get + slot.gpfifo_entries - slot.put - 1) % slot.gpfifo_entries;
        let observed = self
            .observed_release(bar0, &slot)
            .ok_or(StageFError::Submit(4))?;
        if free < 2 || !pascal_channel::release_slot_free(observed, slot.issued) {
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
        let payload = pascal_channel::next_payload(slot.issued);
        let release_va = crate::pascal_mmu::write_release_segment(
            bar0,
            slot.completion_fb,
            slot.channel,
            payload,
        )?;
        let release = pascal_channel::prepare_submission(
            submission.put,
            gp_get,
            slot.gpfifo_entries,
            release_va,
            RELEASE_BYTES,
            false,
            false,
        )
        .ok_or(StageFError::Submit(3))?;
        for entry in [submission, release] {
            crate::pascal_mmu::write_gpfifo_entry(
                bar0,
                slot.gpfifo_fb,
                entry.gpfifo_offset,
                entry.entry,
            )
            .map_err(|_| StageFError::Submit(4))?;
        }
        if !crate::pascal_mmu::flush_posted_writes(bar0) {
            return Err(StageFError::Submit(4));
        }
        let doorbell =
            pascal_channel::userd_put_offset(slot.channel).ok_or(StageFError::Submit(1))?;
        if !self.bar1_window.write32(doorbell, release.put) {
            return Err(StageFError::Submit(5));
        }
        self.roots[index].put = release.put;
        self.roots[index].issued = payload;
        Ok(pascal_channel::Submission {
            put: release.put,
            ..submission
        })
    }

    /// The release payload `slot`'s channel has executed up to, or `None` if
    /// its completion semaphore cannot be read or holds an impossible value.
    fn observed_release(&self, bar0: &mut MappedBar0, slot: &RootSlot) -> Option<u32> {
        let word =
            crate::pascal_mmu::read_u32(bar0, slot.completion_fb + COMPLETION_SEMAPHORE_OFFSET)
                .ok()?;
        pascal_channel::observed_payload(word, slot.issued)
    }

    /// Issues `pushbuffer_va`/`length_bytes` and its release on the channel,
    /// advances `GP_PUT` and rings the Pascal BAR1 USERD doorbell (write of
    /// `GP_PUT` to the channel's slot). `GP_GET` and the completion semaphore
    /// are read through PRAMIN before the ring and release-slot checks.
    /// Requires the BAR1 USERD binding and a bound, enabled channel. The
    /// result describes the DMA buffer's entry and the new `GP_PUT`.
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

    /// Pre-GSP `DxgkDdiSubmitCommand` path. The completion record is reserved
    /// under the state lock before any GPFIFO or doorbell write, and holds the
    /// hardware fence, a zero-length marker, or a faulted fence when the work
    /// is not issued. Beyond [`PRE_GSP_SUBMISSIONS`] records nothing more is
    /// issued: the rest of the queue keeps one record for every fence refused
    /// that way. `Submit(6)` means that even that is full and no record of
    /// this fence exists, which the caller must report.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(crate) fn submit_command_atomic(
        &mut self,
        bar0: &mut MappedBar0,
        handle: u32,
        pushbuffer_va: u64,
        length_bytes: u32,
        fence_id: u32,
        node_ord: u32,
        engine_ord: u32,
    ) -> Result<SubmissionOutcome, StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.reserve_record_locked(node_ord, engine_ord)?;
        let mut record = PendingFence {
            seq: self.next_seq.wrapping_add(1),
            fence: fence_id,
            node: node_ord,
            engine: engine_ord,
            channel: NO_WAIT_CHANNEL,
            slot: 0,
            payload: 0,
            ticks: performance_ticks(),
        };
        let outcome = if length_bytes == 0 {
            SubmissionOutcome::CompleteImmediately
        } else {
            let issued = match self.handle_index(handle) {
                _ if usize::from(self.pending_len) >= PRE_GSP_SUBMISSIONS => {
                    Err(StageFError::Submit(6))
                }
                None => Err(StageFError::Submit(1)),
                Some(index) => self
                    .submit_gpfifo_locked(bar0, handle, pushbuffer_va, length_bytes, false)
                    .map(|submission| {
                        self.roots[index].nodes |= 1 << node_ord;
                        let slot = self.roots[index];
                        (slot.channel, slot.issued, submission)
                    }),
            };
            match issued {
                Ok((channel, payload, submission)) => {
                    record.channel = channel;
                    record.payload = payload;
                    record.slot =
                        (submission.gpfifo_offset / pascal_channel::GPFIFO_ENTRY_BYTES) as u16;
                    SubmissionOutcome::Submitted(submission)
                }
                Err(error) => {
                    record.channel = FAULT_CHANNEL;
                    SubmissionOutcome::Faulted(error)
                }
            }
        };
        self.commit_record_locked(record);
        Ok(outcome)
    }

    /// Queues a faulted fence for input that never reaches the GPFIFO path.
    /// Errors as [`Self::submit_command_atomic`].
    pub(crate) fn submit_failed_command(
        &mut self,
        fence_id: u32,
        node_ord: u32,
        engine_ord: u32,
    ) -> Result<(), StageFError> {
        let _guard = unsafe { (&*(&raw const self.lock)).lock_raise_to_dpc() };
        self.reserve_record_locked(node_ord, engine_ord)?;
        self.commit_record_locked(PendingFence {
            seq: self.next_seq.wrapping_add(1),
            fence: fence_id,
            node: node_ord,
            engine: engine_ord,
            channel: FAULT_CHANNEL,
            slot: 0,
            payload: 0,
            ticks: performance_ticks(),
        });
        Ok(())
    }

    /// Caller holds the state lock until the record is committed.
    fn reserve_record_locked(&self, node: u32, engine: u32) -> Result<(), StageFError> {
        if !self.published || self.owner.is_empty() {
            return Err(StageFError::NotPublished);
        }
        if scheduler_node(node, engine).is_none() {
            return Err(StageFError::Submit(3));
        }
        if usize::from(self.pending_len) >= PRE_GSP_RECORDS {
            return Err(StageFError::Submit(6));
        }
        Ok(())
    }

    fn commit_record_locked(&mut self, record: PendingFence) {
        self.next_seq = record.seq;
        self.pending[usize::from(self.pending_len)] = record;
        self.pending_len += 1;
    }

    /// Collects up to `out.len()` completed fences without removing them.
    /// Order is preserved per channel and per scheduler node: a fence behind an
    /// unfinished older entry on the same channel or node is never reported,
    /// because WDDM reads fence N on a node as "everything up to N is done".
    /// Work is complete only once its release has written the channel's
    /// semaphore; `GP_GET` only shows that it was fetched. A channel whose
    /// semaphore cannot be read is unfinished; it holds back neither the other
    /// channels nor the faults of other nodes.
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
        let mut observed = [None; 8];
        let mut found = 0usize;
        for record in &self.pending[..usize::from(self.pending_len)] {
            if found >= out.len() {
                break;
            }
            let channel = usize::from(record.channel);
            let complete = if channel >= USERD_SLOTS as usize {
                true
            } else if blocked[channel] {
                false
            } else {
                let done = *observed[channel]
                    .get_or_insert_with(|| self.observed_release(bar0, &self.roots[channel]));
                blocked[channel] =
                    !done.is_some_and(|done| pascal_channel::released(done, record.payload));
                !blocked[channel]
            };
            // Admission accepts only records of a scheduler node.
            let Some(node) = scheduler_node(record.node, record.engine) else {
                continue;
            };
            if !complete {
                node_blocked[node] = true;
            } else if !node_blocked[node] {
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
            } else if record.channel < USERD_SLOTS as u16
                && let Some(node) = scheduler_node(record.node, record.engine)
            {
                self.progress[node] = performance_ticks();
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
            completion_fb: slot.completion_fb,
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
    completion_fb: u64,
}

#[cfg(test)]
#[path = "../../tests/miniport/stage_f.rs"]
mod tests;
