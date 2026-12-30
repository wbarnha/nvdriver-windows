//! Kernel-side Stage C adapters for pre-GSP Pascal bring-up.
//!
//! Provides the Windows-facing pieces for the offline-verified GP10x Stage C
//! image set: aligned non-paged coherent DMA regions (`AlignedDma`) for the WPR
//! primary/shadow, ACR/loader CPU images and the SEC2 page tables/HS image, and
//! `stage_c_prepare`, which composes the five-client WPR shadow, patches the
//! ACR HS image for the granted WPR region, prepares the SEC2 loader and builds
//! the page tables/DMA descriptor from the staged `pascal_gp10x.bin` container.
//!
//! `run_stage_c_entry` is the StartDevice hook; it is behind the
//! `Trial\PreGspStageC` registry value. With that value alone it reads BAR0
//! inputs and the ACR fuse twice, allocates/composes buffers and logs
//! `PreGspStageC`, with no register write, PRAMIN upload or Falcon start. When
//! `Trial\PreGspStageCUpload` is also present, `stage_c_upload` copies the
//! prepared WPR primary/shadow, HS image and page tables through the PRAMIN
//! window (framebuffer writes only; no Falcon start or WPR1/engine register) and
//! logs `PreGspUpload`. StartDevice still returns `STATUS_NOT_SUPPORTED`
//! (Code 43) with or without either value. `run_stage_d_entry` (behind
//! `Trial\PreGspStageD`) and `stage_f_report` (behind `Trial\PreGspStageF`) are
//! read-only diagnostic hooks that log `PreGspPmu` and `PreGspMem`.

use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
use crate::fb::{FbAllocation, FbError, FbOwner};
use crate::klog;
use crate::pci::MappedBar0;
use core::mem::size_of;
use nv_win_abi::NvStatus;
use nv_win_core::gpu::firmware_pack::Pack;
use nv_win_core::gpu::firmware_unpack::Workspace;
use nv_win_core::gpu::gp104_pmu_init;
use nv_win_core::gpu::gp106_acr::{self, WprRegion};
use nv_win_core::gpu::gp106_sec2_boot;
use nv_win_core::gpu::gp106_sec2_control;
use nv_win_core::gpu::gp106_sec2_inputs;
use nv_win_core::gpu::gp106_sec2_run;
use nv_win_core::gpu::gp106_upload;
use nv_win_core::gpu::lsf_entry::AllocationRequest;
use nv_win_core::gpu::nvdec_hs_run as hs;
use nv_win_core::gpu::pmu_fbq;
use nv_win_core::gpu::pre_gsp::engine_plan;
use nv_win_core::gpu::pre_gsp::gr_boot;
use nv_win_core::gpu::pre_gsp::gr_plan;
use nv_win_core::gpu::pre_gsp::pascal_images;
use nv_win_core::gpu::pre_gsp::pmu_acr;
use nv_win_core::gpu::pre_gsp::pmu_instance;
use nv_win_core::gpu::pre_gsp::pmu_plan::{self, BoardFlags};
use nv_win_core::gpu::pre_gsp::start::PreGspConfig;
use nv_win_core::gpu::pre_gsp::state_probe::PreGspStateProbe;
use nv_win_core::gpu::pre_gsp::wddm_plan;
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::gpu::wpr_blob::{self, Composed, Firmware as WprFirmware, Inputs as WprInputs};
use nv_win_core::gpu::ProbedIdentity;
use nv_win_core::mmu::gp106_sec2::{Mapping, STORAGE_BYTES};
use nv_win_core::mmu::placement;
use nv_win_core::mmu::pramin::Window;
use nv_win_core::mmu::vram;

/// Highest framebuffer physical address accepted by the GP107 WPR/SEC2 path (`1 << 37`).
#[allow(dead_code)]
pub(crate) const FB_MAX_PHYS: u64 = 0x1f_ffff_ffff;
/// CPU staging bound used to learn the WPR allocation request from the container.
const WPR_COMPOSE_BOUND: usize = 0x10_0000;
/// SEC2 IMEM word budget floor (2 KiB) when the hwcfg field is small.
const SEC2_MIN_IMEM_WORDS: u32 = 0x200;

/// Stable `PreGspStageC` error code/detail pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StageCError {
    pub code: u32,
    pub detail: u32,
}

impl StageCError {
    const fn new(code: u32, detail: u32) -> Self {
        Self { code, detail }
    }
}

const ERR_ROLE: u32 = 1;
const ERR_CONFIG: u32 = 2;
const ERR_ALLOC: u32 = 3;
const ERR_WPR: u32 = 4;
const ERR_ACR: u32 = 5;
const ERR_STATUS: u32 = 6;
const ERR_MAPPING: u32 = 7;
const ERR_LOADER: u32 = 8;
const ERR_UPLOAD: u32 = 9;
const ERR_PMU: u32 = 10;
const ERR_WDDM: u32 = 11;
const ERR_SEC2: u32 = 12;
const ERR_PMU_START: u32 = 13;
const ERR_FB: u32 = 14;
const ERR_ENGINE: u32 = 15;
const ERR_GR: u32 = 16;
const ERR_GR_RUN: u32 = 17;
const ERR_GR_OWN: u32 = 18;

fn fb_error(error: FbError) -> StageCError {
    let detail = match error {
        FbError::Probe(vram::Error::Register(status)) => 0x1_0000 | status.0,
        FbError::Probe(vram::Error::VprScrubRequired) => 1,
        FbError::Probe(vram::Error::Geometry) => 2,
        FbError::Probe(vram::Error::Busy) => 3,
        FbError::Probe(vram::Error::Capacity) => 4,
        FbError::Probe(vram::Error::Invalid) => 5,
        FbError::Probe(vram::Error::Foreign) => 6,
        FbError::Recovery(_) => 7,
        FbError::Heap(placement::Error::NoSpace) => 0x100,
        FbError::Heap(placement::Error::Capacity) => 0x101,
        FbError::Heap(placement::Error::Foreign) => 0x102,
        FbError::Heap(_) => 0x103,
    };
    StageCError::new(ERR_FB, detail)
}

fn pmu_error(error: pmu_plan::Error) -> StageCError {
    match error {
        pmu_plan::Error::MissingRole(role) => StageCError::new(ERR_ROLE, role.code()),
        pmu_plan::Error::Unpack(_) => StageCError::new(ERR_PMU, 1),
        pmu_plan::Error::Signature => StageCError::new(ERR_PMU, 2),
        pmu_plan::Error::Loader(_) => StageCError::new(ERR_PMU, 3),
        pmu_plan::Error::Layout => StageCError::new(ERR_PMU, 4),
        pmu_plan::Error::Buffer => StageCError::new(ERR_PMU, 5),
        pmu_plan::Error::Placement(status) => StageCError::new(ERR_PMU, status.0),
    }
}

fn engine_error(error: engine_plan::Error) -> StageCError {
    let detail = match error {
        engine_plan::Error::Cache(error) => match error {
            nv_win_core::mmu::engine_cache::Error::Owner => 1,
            nv_win_core::mmu::engine_cache::Error::Capacity => 2,
            nv_win_core::mmu::engine_cache::Error::NotPublished => 3,
            nv_win_core::mmu::engine_cache::Error::State => 4,
            nv_win_core::mmu::engine_cache::Error::NoHardware => 5,
            nv_win_core::mmu::engine_cache::Error::Discovery(_) => 6,
        },
        engine_plan::Error::Discovery(_) => 0x10,
        engine_plan::Error::Inventory(status) => 0x1_0000 | status.0,
        engine_plan::Error::NoGraphics => 0x20,
        engine_plan::Error::DuplicateGraphics => 0x21,
    };
    StageCError::new(ERR_ENGINE, detail)
}

fn gr_error(error: gr_plan::Error) -> StageCError {
    let detail = match error {
        gr_plan::Error::UnsupportedChip(chip) => 0x1_0000 | (chip & 0xffff),
        gr_plan::Error::MissingRole(role) => role.code(),
        gr_plan::Error::Signature(_) => 1,
        gr_plan::Error::Unpack(_) => 2,
        gr_plan::Error::Netlist(_) => 3,
        gr_plan::Error::Buffer => 4,
        gr_plan::Error::PageTable => 7,
    };
    StageCError::new(ERR_GR, detail)
}

const fn upload_error_detail(error: gp106_upload::Error) -> u32 {
    match error {
        gp106_upload::Error::Buffer => 1,
        gp106_upload::Error::Region => 2,
        gp106_upload::Error::Overlap => 3,
        gp106_upload::Error::Window(_) => 4,
    }
}

const fn wpr_error_detail(error: wpr_blob::Error) -> u32 {
    match error {
        wpr_blob::Error::Entry(_) => 1,
        wpr_blob::Error::Placement(_) => 2,
        wpr_blob::Error::Image(_) => 3,
        wpr_blob::Error::Images(_) => 4,
        wpr_blob::Error::Netlist(_) => 5,
        wpr_blob::Error::Unpack(_) => 6,
        wpr_blob::Error::Record(_) => 7,
        wpr_blob::Error::RecordSize(_) => 8,
        wpr_blob::Error::Clients => 9,
        wpr_blob::Error::Output => 10,
        wpr_blob::Error::Scratch => 11,
        wpr_blob::Error::ImageBytes(_) => 12,
        wpr_blob::Error::Unsigned(_) => 13,
        wpr_blob::Error::Unsupported(_) => 14,
        wpr_blob::Error::Layout(_) => 15,
    }
}

const fn hs_error_detail(error: &hs::Error) -> u32 {
    match error {
        hs::Error::Provider(status) => status.0,
        hs::Error::Unsupported => 1,
        hs::Error::Buffer => 2,
        hs::Error::Layout => 3,
        hs::Error::MissingObject => 4,
        hs::Error::Unpack(_) => 5,
        hs::Error::Signature(_) => 6,
        hs::Error::Imem(_) => 7,
        hs::Error::VprIndex => 8,
    }
}

/// Offset inside a contiguous physical allocation of `alloc_len` bytes at
/// `phys` at which `size` bytes remain and the start is `alignment`-aligned.
pub(crate) const fn align_within(
    phys: u64,
    alloc_len: usize,
    size: usize,
    alignment: usize,
) -> Option<usize> {
    if size == 0 || alignment < 4 || (alignment & (alignment - 1)) != 0 {
        return None;
    }
    let rem = phys % alignment as u64;
    let add = if rem == 0 { 0 } else { alignment as u64 - rem };
    if add > usize::MAX as u64 || phys.checked_add(add).is_none() {
        return None;
    }
    let offset = add as usize;
    match offset.checked_add(size) {
        Some(end) if end <= alloc_len => Some(offset),
        _ => None,
    }
}

/// Physically contiguous cached DMA allocation plus an aligned sub-range.
/// The whole allocation is released when this value drops.
pub(crate) struct AlignedDma {
    allocation: DmaAllocation,
    offset: usize,
    len: usize,
}

impl AlignedDma {
    /// # Safety
    /// Must be called at `IRQL <= APC_LEVEL` on a Windows x64 kernel thread
    /// (see [`DmaAllocation::alloc_coherent`]).
    pub(crate) unsafe fn alloc(size: usize, alignment: usize, max_phys: u64) -> Option<Self> {
        if alignment < 4 || (alignment & (alignment - 1)) != 0 {
            return None;
        }
        let alloc_len = size.checked_add(alignment - 1)?;
        let allocation = unsafe { DmaAllocation::alloc_coherent(alloc_len, max_phys) }?;
        let offset = align_within(allocation.phys_addr(), allocation.size(), size, alignment)?;
        Some(Self {
            allocation,
            offset,
            len: size,
        })
    }

    /// GPU-visible physical address of the aligned sub-range (CPU staging
    /// buffers no longer use this; host tests check the alignment helper).
    #[allow(dead_code)]
    pub(crate) const fn phys_addr(&self) -> u64 {
        self.allocation.phys_addr() + self.offset as u64
    }

    /// CPU view of the sub-range. No GPU engine or DMA may access it concurrently.
    pub(crate) fn as_slice(&self) -> &[u8] {
        let bytes = unsafe { self.allocation.as_bytes() };
        &bytes[self.offset..self.offset + self.len]
    }

    /// Mutable CPU view of the sub-range. Caller guarantees exclusive access.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        let bytes = unsafe { self.allocation.as_bytes_mut() };
        &mut bytes[self.offset..self.offset + self.len]
    }
}

/// Host-composed Stage C images with VRAM leases for every GPU-visible
/// structure and DMA buffers for CPU staging only. Dropping this value frees
/// the CPU DMA buffers but not the VRAM leases: call [`Self::release_vram`]
/// with the owning [`FbOwner`] before dropping it.
#[allow(dead_code)]
pub(crate) struct StageCPrepared {
    pub wpr_region: WprRegion,
    pub wpr_total_bytes: u32,
    pub wpr_clients: usize,
    pub acr_layout: hs::Layout,
    pub acr_image_bytes: usize,
    pub loader_entry: u32,
    pub loader_bytes: usize,
    pub loader_max_words: u32,
    pub mapping: Mapping,
    pub descriptor: [u8; 0x54],
    /// CPU copy of the composed WPR primary image (allocation bytes).
    pub wpr_image: AlignedDma,
    pub wpr_primary_lease: FbAllocation,
    pub wpr_shadow_lease: FbAllocation,
    pub pages_lease: FbAllocation,
    pub hs_image_lease: FbAllocation,
    pub acr: AlignedDma,
    pub loader: AlignedDma,
    /// CPU copy of the six page-table pages uploaded to `pages_lease`.
    pub pages: AlignedDma,
    /// CPU copy of the HS image uploaded to `hs_image_lease`.
    pub hs_image: AlignedDma,
}

impl StageCPrepared {
    pub(crate) fn release_vram(&mut self, fb: &mut FbOwner) {
        let _ = fb.release(&mut self.wpr_primary_lease);
        let _ = fb.release(&mut self.wpr_shadow_lease);
        let _ = fb.release(&mut self.hs_image_lease);
        let _ = fb.release(&mut self.pages_lease);
    }
}

/// Prepared Stage D PMU layout, instance image tables and VRAM lease. The
/// seven 4 KiB pages of `tables` hold the GP100-layout instance image (instance
/// block, root, three directories and two PTE leaves); the surface lives inside
/// `vram` and must be zeroed through PRAMIN before PMU start.
#[allow(dead_code)]
pub(crate) struct StageDPrepared {
    pub plan: pmu_plan::PmuPlan,
    pub tables: AlignedDma,
    pub vram: FbAllocation,
}

impl StageDPrepared {
    pub(crate) fn release_vram(&mut self, fb: &mut FbOwner) {
        let _ = fb.release(&mut self.vram);
    }
}

/// Allocates the PMU instance/surface range from the VRAM owner, decodes the
/// real PMU LS layout/image/signature into `pmu_ls_start::Inputs` with the
/// default offline board flags, and builds the GP107 instance page-table image
/// in a 7-page CPU table buffer. No register write or DMA transfer is issued.
#[inline(never)]
pub(crate) fn stage_d_prepare(
    pack: &Pack<'_>,
    chip_id: u32,
    fb: &mut FbOwner,
) -> Result<StageDPrepared, StageCError> {
    pack.validate_for_chip(chip_id)
        .map_err(|role| StageCError::new(ERR_ROLE, role.code()))?;
    let scratch_len = pmu_plan::scratch_bytes(pack).map_err(pmu_error)?;
    let mut workspace_alloc =
        unsafe { DmaAllocation::alloc_coherent(size_of::<Workspace>(), DEFAULT_DMA_MAX_PHYS) }
            .ok_or(StageCError::new(ERR_ALLOC, 10))?;
    let workspace: &mut Workspace =
        unsafe { &mut *workspace_alloc.as_mut_ptr().cast::<Workspace>() };
    let mut scratch = unsafe { AlignedDma::alloc(scratch_len, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 11))?;
    let surface = u64::from(gp104_pmu_init::SURFACE_BYTES)
        .checked_next_multiple_of(4096)
        .ok_or(StageCError::new(ERR_PMU, 6))?;
    let total = gp104_pmu_init::INSTANCE_BYTES
        .checked_add(surface)
        .ok_or(StageCError::new(ERR_PMU, 6))?;
    let mut vram = fb.allocate(total, 4096).map_err(fb_error)?;
    let start = vram.address();
    let limit = start
        .checked_add(total)
        .ok_or(StageCError::new(ERR_PMU, 6))?;
    let plan = match pmu_plan::plan(
        pack,
        start,
        limit,
        scratch.as_mut_slice(),
        workspace,
        BoardFlags::default(),
    ) {
        Ok(plan) => plan,
        Err(error) => {
            let _ = fb.release(&mut vram);
            return Err(pmu_error(error));
        }
    };
    if plan.framebuffer.end != limit {
        let _ = fb.release(&mut vram);
        return Err(StageCError::new(ERR_PMU, 7));
    }
    let table_bytes = gp104_pmu_init::INSTANCE_BYTES as usize;
    let mut tables = unsafe { AlignedDma::alloc(table_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 12))?;
    if pmu_instance::build_gp107(&plan.framebuffer, tables.as_mut_slice()).is_err() {
        let _ = fb.release(&mut vram);
        return Err(StageCError::new(ERR_PMU, 8));
    }
    Ok(StageDPrepared { plan, tables, vram })
}

/// Host-prepared GP107 six-client PMU ACR shadow: two `0x40000`-aligned VRAM
/// leases (primary composed into the CPU staging `image`, shadow reserved for
/// the upload copy).
#[allow(dead_code)]
pub(crate) struct StageDPmuAcr {
    pub primary: FbAllocation,
    pub shadow: FbAllocation,
    pub image: AlignedDma,
    pub request: AllocationRequest,
    pub total_bytes: u32,
    pub clients: usize,
    pub dpu_hwcfg: u32,
}

impl StageDPmuAcr {
    pub(crate) fn release_vram(&mut self, fb: &mut FbOwner) {
        let _ = fb.release(&mut self.primary);
        let _ = fb.release(&mut self.shadow);
    }
}

fn pmu_acr_error(error: pmu_acr::Error) -> StageCError {
    match error {
        pmu_acr::Error::Wpr(error) => StageCError::new(ERR_WPR, wpr_error_detail(error)),
        pmu_acr::Error::Region => StageCError::new(ERR_WPR, 18),
        pmu_acr::Error::Size => StageCError::new(ERR_WPR, 19),
    }
}

/// Reads the DPU configuration word (`0x627108`, read-only), checks the GP107
/// ACR shadow/protected-region constraints and composes the six-client PMU ACR
/// shadow into CPU staging bytes for `0x40000`-aligned VRAM primary/shadow
/// leases. No register write or upload is issued.
#[inline(never)]
pub(crate) fn stage_d_pmu_acr_prepare(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
    fb: &mut FbOwner,
) -> Result<StageDPmuAcr, StageCError> {
    if let Some(register) = config.first_unreadable() {
        return Err(StageCError::new(ERR_CONFIG, register));
    }
    if chip_id != pmu_acr::GP107_CHIP_ID {
        return Err(StageCError::new(ERR_CONFIG, chip_id));
    }
    pack.validate_for_chip(chip_id)
        .map_err(|role| StageCError::new(ERR_ROLE, role.code()))?;
    let dpu_hwcfg = bar0
        .read32(pmu_acr::REG_DPU_HWCFG_627108)
        .map_err(|_| StageCError::new(ERR_CONFIG, pmu_acr::REG_DPU_HWCFG_627108))?;
    if !pmu_acr::is_readable_dpu_hwcfg(dpu_hwcfg) {
        return Err(StageCError::new(ERR_CONFIG, pmu_acr::REG_DPU_HWCFG_627108));
    }
    let mut inputs = pmu_acr::inputs(config, dpu_hwcfg, 0);
    let region_bytes = pmu_acr::expected_region_bytes(&inputs);
    let mut workspace_alloc =
        unsafe { DmaAllocation::alloc_coherent(size_of::<Workspace>(), DEFAULT_DMA_MAX_PHYS) }
            .ok_or(StageCError::new(ERR_ALLOC, 20))?;
    let workspace: &mut Workspace =
        unsafe { &mut *workspace_alloc.as_mut_ptr().cast::<Workspace>() };
    let scratch_bytes = pmu_acr::scratch_bytes(pack, &inputs).map_err(pmu_acr_error)?;
    let mut scratch = unsafe { AlignedDma::alloc(scratch_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 21))?;
    let mut primary = fb
        .allocate(region_bytes as u64, pmu_acr::REGION_ALIGNMENT as u64)
        .map_err(fb_error)?;
    let mut shadow = match fb.allocate(region_bytes as u64, pmu_acr::REGION_ALIGNMENT as u64) {
        Ok(shadow) => shadow,
        Err(error) => {
            let _ = fb.release(&mut primary);
            return Err(fb_error(error));
        }
    };
    let mut image =
        match unsafe { AlignedDma::alloc(region_bytes as usize, 4, DEFAULT_DMA_MAX_PHYS) } {
            Some(image) => image,
            None => {
                let _ = fb.release(&mut primary);
                let _ = fb.release(&mut shadow);
                return Err(StageCError::new(ERR_ALLOC, 22));
            }
        };
    inputs.region_base = primary.address();
    let mut composed = Composed::EMPTY;
    if let Err(error) = pmu_acr::compose(
        pack,
        &inputs,
        workspace,
        scratch.as_mut_slice(),
        image.as_mut_slice(),
        &mut composed,
    ) {
        let _ = fb.release(&mut primary);
        let _ = fb.release(&mut shadow);
        return Err(pmu_acr_error(error));
    }
    Ok(StageDPmuAcr {
        primary,
        shadow,
        image,
        request: composed.request,
        total_bytes: composed.total_bytes,
        clients: composed.count,
        dpu_hwcfg,
    })
}

/// Gated `Trial\PreGspStageD` hook: loads the staged container, runs the
/// reversible VRAM/WPR selector discovery (`FbOwner`), decodes the PMU LS
/// layout and allocates VRAM leases for the PMU instance/surface range, then
/// reads `0x627108` and stages the six-client PMU ACR shadow in VRAM leases.
/// Logs `PreGspPmu` (`[instance, surface, image_bytes | boot_vector<<32]`) and
/// `PreGspPmuAcr` (`[primary, shadow, total_bytes | clients<<32]`), or failure
/// tags (0 load, 1 parse, 3 preparation `[code, detail, 0]`). No engine
/// register write, upload or PMU start occurs; StartDevice stays Code 43.
///
/// # Safety
/// Must be called at `PASSIVE_LEVEL` from StartDevice.
#[inline(never)]
pub(crate) unsafe fn run_stage_d_entry(identity: &ProbedIdentity, bar0: &mut MappedBar0) {
    let firmware = match unsafe { crate::firmware::load_driver_store_pascal_fw() } {
        Ok(firmware) => firmware,
        Err(status) => {
            klog::record(b"PreGspPmu", 0, status.raw() as u32 as u64, 0, 0);
            return;
        }
    };
    let pack = match Pack::parse(firmware.as_slice()) {
        Ok(pack) => pack,
        Err(error) => {
            klog::record(b"PreGspPmu", 1, u64::from(error.code()), 0, 0);
            return;
        }
    };
    let config = PreGspConfig::read(&*bar0);
    let mut fb = match FbOwner::discover(bar0) {
        Ok(fb) => fb,
        Err(error) => {
            let error = fb_error(error);
            klog::record(
                b"PreGspPmu",
                3,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            klog::record(
                b"PreGspPmuAcr",
                3,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            return;
        }
    };
    match stage_d_prepare(&pack, identity.boot_id.chip_id, &mut fb) {
        Ok(mut prepared) => {
            let bytes_and_boot = u64::from(prepared.plan.image_bytes)
                | (u64::from(prepared.plan.inputs.boot_vector) << 32);
            klog::record(
                b"PreGspPmu",
                2,
                prepared.plan.framebuffer.instance,
                prepared.plan.framebuffer.surface,
                bytes_and_boot,
            );
            prepared.release_vram(&mut fb);
            drop(prepared);
        }
        Err(error) => klog::record(
            b"PreGspPmu",
            3,
            u64::from(error.code),
            u64::from(error.detail),
            0,
        ),
    }
    match stage_d_pmu_acr_prepare(bar0, &pack, identity.boot_id.chip_id, &config, &mut fb) {
        Ok(mut prepared) => {
            let total_and_clients =
                u64::from(prepared.total_bytes) | ((prepared.clients as u64) << 32);
            klog::record(
                b"PreGspPmuAcr",
                2,
                prepared.primary.address(),
                prepared.shadow.address(),
                total_and_clients,
            );
            prepared.release_vram(&mut fb);
            drop(prepared);
        }
        Err(error) => klog::record(
            b"PreGspPmuAcr",
            3,
            u64::from(error.code),
            u64::from(error.detail),
            0,
        ),
    }
}

/// Read-only Pascal engine/FIFO discovery over BAR0 (`0x2004`, `0x2390..`,
/// `0x22700..`): snapshots the GP104 OBJFIFO/PTOP topology into pool-owned
/// `EngineCache<16>` and `Topology` storage (never on the kernel stack), builds
/// the ordered engine records and returns the WDDM engine inventory plus the
/// GR engine row. All failures fail closed as `ERR_ENGINE`.
#[inline(never)]
pub(crate) fn pre_gsp_engine_discovery(
    bar0: &mut MappedBar0,
    chip_id: u32,
) -> Result<engine_plan::EnginePlan, StageCError> {
    use nv_win_core::gpu::pre_gsp::engine_plan::MAX_RECORDS;
    use nv_win_core::gpu::timeout::GpuId;
    use nv_win_core::mmu::engine_cache::EngineCache;
    use nv_win_core::mmu::engine_discovery::Topology;
    type Cache = EngineCache<MAX_RECORDS>;
    let cache_raw = unsafe {
        crate::nt::ExAllocatePool2(
            crate::nt::POOL_FLAG_NON_PAGED,
            size_of::<Cache>(),
            crate::nt::NVWIN_POOL_TAG,
        )
    };
    if cache_raw.is_null() {
        return Err(StageCError::new(ERR_ALLOC, 40));
    }
    let scratch_raw = unsafe {
        crate::nt::ExAllocatePool2(
            crate::nt::POOL_FLAG_NON_PAGED,
            size_of::<Topology>(),
            crate::nt::NVWIN_POOL_TAG,
        )
    };
    if scratch_raw.is_null() {
        unsafe { crate::nt::ExFreePoolWithTag(cache_raw, crate::nt::NVWIN_POOL_TAG) };
        return Err(StageCError::new(ERR_ALLOC, 41));
    }
    let cache = unsafe { &mut *cache_raw.cast::<Cache>() };
    let scratch = unsafe { &mut *scratch_raw.cast::<Topology>() };
    let result = engine_plan::discover_pascal(bar0, GpuId(chip_id), cache, scratch);
    unsafe {
        crate::nt::ExFreePoolWithTag(scratch_raw, crate::nt::NVWIN_POOL_TAG);
        crate::nt::ExFreePoolWithTag(cache_raw, crate::nt::NVWIN_POOL_TAG);
    }
    result.map_err(engine_error)
}

/// Prepared Stage E GP10x GR configuration: validated plan, decoded netlist
/// scratch (kept for `NetlistInitLists`), init-list lengths, one contiguous
/// VRAM lease holding the instance block, global context buffers and hub MMU
/// debug buffers, and one VRAM lease for the GR staging page tables.
#[allow(dead_code)]
pub(crate) struct StageEPrepared {
    pub plan: gr_plan::GrPlan,
    pub netlist: AlignedDma,
    pub lengths: [usize; 4],
    pub vram: FbAllocation,
    pub table_vram: FbAllocation,
}

impl StageEPrepared {
    pub(crate) fn release_vram(&mut self, fb: &mut FbOwner) {
        let _ = fb.release(&mut self.table_vram);
        let _ = fb.release(&mut self.vram);
    }
}

/// Validates the GP10x GR plan and decodes the netlist init lists into a DMA
/// scratch buffer, returning the plan, the decoded bytes and the four list
/// lengths. No VRAM allocation or register write occurs here.
fn gr_plan_and_netlist(
    pack: &Pack<'_>,
    chip_id: u32,
) -> Result<(gr_plan::GrPlan, AlignedDma, [usize; 4]), StageCError> {
    let plan = gr_plan::plan(pack, chip_id).map_err(gr_error)?;
    let mut workspace_alloc =
        unsafe { DmaAllocation::alloc_coherent(size_of::<Workspace>(), DEFAULT_DMA_MAX_PHYS) }
            .ok_or(StageCError::new(ERR_ALLOC, 30))?;
    let workspace: &mut Workspace =
        unsafe { &mut *workspace_alloc.as_mut_ptr().cast::<Workspace>() };
    let mut netlist = unsafe { AlignedDma::alloc(plan.netlist_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 31))?;
    let lengths = {
        let lists =
            gr_plan::parse_netlist(pack, netlist.as_mut_slice(), workspace).map_err(gr_error)?;
        [
            lists.sw_nonctx.len(),
            lists.sw_bundle_init.len(),
            lists.sw_ctx_load.len(),
            lists.sw_method_init.len(),
        ]
    };
    if lengths.iter().any(|&length| length == 0) {
        return Err(StageCError::new(ERR_GR, 5));
    }
    Ok((plan, netlist, lengths))
}

/// Validates the GP10x GR roles/FECS/GPCCS/netlist, decodes the netlist into a
/// DMA scratch buffer and reserves the GR staging VRAM range (instance page,
/// bundle/pagepool/attribute global context buffers and the two hub MMU debug
/// buffers) plus the separate Pascal page-table block from `fb`. No register
/// write or upload is issued.
#[inline(never)]
pub(crate) fn stage_e_prepare(
    pack: &Pack<'_>,
    chip_id: u32,
    fb: &mut FbOwner,
) -> Result<StageEPrepared, StageCError> {
    let (plan, netlist, lengths) = gr_plan_and_netlist(pack, chip_id)?;
    let table_bytes = plan.page_table_bytes().ok_or(StageCError::new(ERR_GR, 8))?;
    let mapped = plan.mapped_bytes();
    if mapped == 0 || plan.golden_ctx_bytes == 0 {
        return Err(StageCError::new(ERR_GR, 7));
    }
    let mut vram = match fb.allocate(mapped, 0x1000) {
        Ok(vram) => vram,
        Err(error) => return Err(fb_error(error)),
    };
    if vram.bytes() < mapped {
        let _ = fb.release(&mut vram);
        return Err(StageCError::new(ERR_GR, 6));
    }
    let mut table_vram = match fb.allocate(table_bytes, 0x1000) {
        Ok(table) => table,
        Err(error) => {
            let _ = fb.release(&mut vram);
            return Err(fb_error(error));
        }
    };
    if table_vram.bytes() < table_bytes {
        let _ = fb.release(&mut vram);
        let _ = fb.release(&mut table_vram);
        return Err(StageCError::new(ERR_GR, 9));
    }
    Ok(StageEPrepared {
        plan,
        netlist,
        lengths,
        vram,
        table_vram,
    })
}

/// Result of a gated Stage E GR run: the core report or error, plus any
/// cleanup/restore failure (when set, the staging VRAM lease is not released).
struct StageERunOutcome {
    report: Result<gr_boot::GrRunReport, StageCError>,
    cleanup_error: Option<u32>,
}

/// Builds the GR instance page and Pascal page-table block into a DMA scratch
/// buffer, zeroes the staging and table VRAM ranges through PRAMIN, uploads the
/// instance page and tables, and flushes posted writes before any engine start.
#[inline(never)]
fn stage_e_upload(prepared: &StageEPrepared, bar0: &mut MappedBar0) -> Result<(), StageCError> {
    let plan = prepared.plan;
    let table_bytes = plan
        .page_table_bytes()
        .ok_or(StageCError::new(ERR_GR_RUN, 0x10))? as usize;
    let buffer_bytes = 0x1000usize
        .checked_add(table_bytes)
        .ok_or(StageCError::new(ERR_GR_RUN, 0x11))?;
    let mut pages = unsafe { AlignedDma::alloc(buffer_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 32))?;
    {
        let (instance_page, tables) = pages.as_mut_slice().split_at_mut(0x1000);
        gr_plan::build_golden_page_tables(
            &plan,
            prepared.vram.address(),
            prepared.table_vram.address(),
            instance_page,
            tables,
        )
        .map_err(|_| StageCError::new(ERR_GR_RUN, 0x12))?;
    }
    zero_fb_bytes(bar0, prepared.vram.address(), prepared.vram.bytes())
        .map_err(|_| StageCError::new(ERR_GR_RUN, 0x13))?;
    zero_fb_bytes(
        bar0,
        prepared.table_vram.address(),
        prepared.table_vram.bytes(),
    )
    .map_err(|_| StageCError::new(ERR_GR_RUN, 0x14))?;
    let bytes = pages.as_slice();
    write_fb_bytes(bar0, prepared.vram.address(), &bytes[..0x1000])
        .map_err(|_| StageCError::new(ERR_GR_RUN, 0x15))?;
    write_fb_bytes(bar0, prepared.table_vram.address(), &bytes[0x1000..])
        .map_err(|_| StageCError::new(ERR_GR_RUN, 0x16))?;
    if crate::pascal_mmu::write_u32(
        bar0,
        prepared.vram.address() + plan.golden_ctx_offset() + 0x1c,
        1,
    )
    .is_err()
    {
        return Err(StageCError::new(ERR_GR_RUN, 0x18));
    }
    if !crate::pascal_mmu::flush_posted_writes(bar0) {
        return Err(StageCError::new(ERR_GR_RUN, 0x17));
    }
    Ok(())
}

/// Runs the core GP10x FECS/GPCCS/PGRAPH/golden-context sequence over the
/// uploaded stage, then always attempts to quiesce and restore the MMU/PMC
/// state. The caller must keep FECS from using the staging pages before
/// releasing the leases; a failed restore reports `cleanup_error`.
#[inline(never)]
fn stage_e_bringup(prepared: &mut StageEPrepared, bar0: &mut MappedBar0) -> StageERunOutcome {
    let lists =
        match nv_win_core::gpu::gp104_gr_boot::NetlistInitLists::parse(prepared.netlist.as_slice())
        {
            Ok(lists) => lists,
            Err(_) => {
                return StageERunOutcome {
                    report: Err(StageCError::new(ERR_GR_RUN, 0x20)),
                    cleanup_error: None,
                }
            }
        };
    if let Err(error) = stage_e_upload(prepared, bar0) {
        return StageERunOutcome {
            report: Err(error),
            cleanup_error: None,
        };
    }
    let plan = prepared.plan;
    let instance_fb = prepared.vram.address();
    let state = {
        let mut io = crate::gr::GrIo::new(bar0);
        match gr_boot::save_mmu_state(&mut io) {
            Ok(state) => state,
            Err(error) => {
                let detail = match io.error() {
                    Some(status) => 0x1_0000 | status.0,
                    None => 0x100 | error.detail(),
                };
                return StageERunOutcome {
                    report: Err(StageCError::new(ERR_GR_RUN, detail)),
                    cleanup_error: None,
                };
            }
        }
    };
    let report = {
        let mut io = crate::gr::GrIo::new(bar0);
        let result = gr_boot::run_gr(
            &mut io,
            &lists,
            &plan.global_ctx_buffers(),
            instance_fb,
            instance_fb + plan.mmu_write_offset,
            instance_fb + plan.mmu_read_offset,
            plan.golden_ctx_bytes as u32,
        );
        let latched = io.error();
        match (result, latched) {
            (Ok(report), None) => Ok(report),
            (Ok(_), Some(status)) => Err(StageCError::new(ERR_GR_RUN, 0x1_0000 | status.0)),
            (Err(error), Some(status)) => Err(StageCError::new(
                ERR_GR_RUN,
                error.detail() | (1 << 31) | (status.0 & 0x7fff),
            )),
            (Err(error), None) => Err(StageCError::new(ERR_GR_RUN, error.detail())),
        }
    };
    let cleanup_error = {
        let mut io = crate::gr::GrIo::new(bar0);
        let cleanup = gr_boot::restore_gr_state(&mut io, &state);
        match (cleanup, io.error()) {
            (Ok(()), None) => None,
            (Err(error), _) => Some(0x100 | error.detail()),
            (Ok(()), Some(status)) => Some(0x1_0000 | status.0),
        }
    };
    StageERunOutcome {
        report,
        cleanup_error,
    }
}

/// Runs Stage E preparation and, when `run` is true and the Stage C/D chain
/// has handed over a live heap, the full FECS/GPCCS/PGRAPH/golden-context
/// bring-up over the same `FbOwner`. Logs `PreGspGr` (plan) and
/// `PreGspGrRun` (tag 1 success, tag 2 golden failure, tag 3 setup/run error,
/// tag 4 cleanup/restore error). Returns `true` when all leases were released.
#[inline(never)]
fn run_stage_e_with_fb(
    pack: &Pack<'_>,
    chip_id: u32,
    bar0: &mut MappedBar0,
    fb: &mut FbOwner,
    run: bool,
) -> bool {
    match stage_e_prepare(pack, chip_id, fb) {
        Ok(mut prepared) => {
            let sizes = u64::from(prepared.plan.bundle_bytes)
                | (u64::from(prepared.plan.attrib_bytes) << 32);
            klog::record(
                b"PreGspGr",
                2,
                prepared.vram.address(),
                prepared.plan.total_bytes,
                sizes,
            );
            let mut release = true;
            if run {
                let outcome = stage_e_bringup(&mut prepared, bar0);
                match outcome.report {
                    Ok(report) if report.ok() => {
                        let sizes_lo = u64::from(report.context.main)
                            | (u64::from(report.context.zcull) << 32);
                        let sizes_hi = u64::from(report.context.pm)
                            | (u64::from(report.context.preempt) << 32);
                        let geometry = u64::from(report.golden.step)
                            | (u64::from(report.topology.gpc_count) << 8)
                            | (u64::from(report.topology.tpc_count) << 16)
                            | (u64::from(report.topology.rop_count) << 24);
                        klog::record(b"PreGspGrRun", 1, sizes_lo, sizes_hi, geometry);
                    }
                    Ok(report) => {
                        let outcome_word = u64::from(report.golden.status.0)
                            | (u64::from(report.golden.step) << 32);
                        let diagnostics = u64::from(report.golden.fecs_mailbox0)
                            | (u64::from(report.golden.gr_status) << 32);
                        klog::record(
                            b"PreGspGrRun",
                            2,
                            outcome_word,
                            diagnostics,
                            u64::from(report.golden.unload_failed),
                        );
                    }
                    Err(error) => klog::record(
                        b"PreGspGrRun",
                        3,
                        u64::from(error.code),
                        u64::from(error.detail),
                        0,
                    ),
                }
                if let Some(detail) = outcome.cleanup_error {
                    klog::record(b"PreGspGrRun", 4, u64::from(detail), 0, 0);
                    release = false;
                }
            }
            if release {
                prepared.release_vram(fb);
            }
            drop(prepared);
            release
        }
        Err(error) => {
            klog::record(
                b"PreGspGr",
                3,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            true
        }
    }
}

/// Gated `Trial\PreGspStageE` read-only diagnostic hook: loads the staged
/// container, runs the reversible VRAM/WPR selector discovery, validates the
/// GP10x GR roles/FECS/GPCCS records, decodes the netlist and reserves the GR
/// staging VRAM range plus its page-table block. Logs `PreGspGr` tag 2
/// `[vram_address, total_bytes, bundle_bytes | attrib_bytes << 32]` or tag 3
/// `[code, detail, 0]` (tag 0 load status, tag 1 parse error). No engine
/// register write, upload or GR/FECS start occurs; StartDevice stays Code 43.
/// The full engine-writing sequence is reachable only through the chained
/// `Trial\PreGspStageERun` gate inside `run_stage_c_entry`.
///
/// # Safety
/// Must be called at `PASSIVE_LEVEL` from StartDevice.
#[inline(never)]
pub(crate) unsafe fn run_stage_e_entry(identity: &ProbedIdentity, bar0: &mut MappedBar0) {
    let firmware = match unsafe { crate::firmware::load_driver_store_pascal_fw() } {
        Ok(firmware) => firmware,
        Err(status) => {
            klog::record(b"PreGspGr", 0, status.raw() as u32 as u64, 0, 0);
            return;
        }
    };
    let pack = match Pack::parse(firmware.as_slice()) {
        Ok(pack) => pack,
        Err(error) => {
            klog::record(b"PreGspGr", 1, u64::from(error.code()), 0, 0);
            return;
        }
    };
    let mut fb = match FbOwner::discover(bar0) {
        Ok(fb) => fb,
        Err(error) => {
            let error = fb_error(error);
            klog::record(
                b"PreGspGr",
                3,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            return;
        }
    };
    let _ = run_stage_e_with_fb(&pack, identity.boot_id.chip_id, bar0, &mut fb, false);
}

fn stage_f_owner_error(error: crate::stage_f::StageFError) -> StageCError {
    match error {
        crate::stage_f::StageFError::Fb(error) => fb_error(error),
        crate::stage_f::StageFError::Reserve => StageCError::new(ERR_FB, 0x109),
        crate::stage_f::StageFError::NotPublished => StageCError::new(ERR_WDDM, 0x10),
        _ => StageCError::new(ERR_FB, 0x10a),
    }
}

/// Prepared persistent GR ownership: plan/netlist plus one combined VRAM lease
/// holding the staging buffers followed by the Pascal page-table block.
struct GrOwnPrepared {
    plan: gr_plan::GrPlan,
    netlist: AlignedDma,
    #[allow(dead_code)]
    lengths: [usize; 4],
    vram: FbAllocation,
}

fn gr_own_prepare(
    pack: &Pack<'_>,
    chip_id: u32,
    runtime: &mut crate::stage_f::PreGspRuntime,
) -> Result<GrOwnPrepared, StageCError> {
    let (plan, netlist, lengths) = gr_plan_and_netlist(pack, chip_id)?;
    let table_bytes = plan
        .page_table_bytes()
        .ok_or(StageCError::new(ERR_GR_OWN, 0x10))?;
    if plan.golden_ctx_bytes == 0 || plan.mapped_bytes() == 0 {
        return Err(StageCError::new(ERR_GR_OWN, 0x10));
    }
    let total = plan
        .mapped_bytes()
        .checked_add(table_bytes)
        .ok_or(StageCError::new(ERR_GR_OWN, 0x11))?;
    let mut vram = runtime
        .allocate_vram(total, 0x1000)
        .map_err(stage_f_owner_error)?;
    if vram.bytes() != total || vram.address() & 0xfff != 0 {
        let _ = runtime.release_vram(&mut vram);
        return Err(StageCError::new(ERR_GR_OWN, 0x12));
    }
    Ok(GrOwnPrepared {
        plan,
        netlist,
        lengths,
        vram,
    })
}

fn gr_own_upload(prepared: &GrOwnPrepared, bar0: &mut MappedBar0) -> Result<(), StageCError> {
    let plan = prepared.plan;
    let table_bytes = plan
        .page_table_bytes()
        .ok_or(StageCError::new(ERR_GR_OWN, 0x10))? as usize;
    let buffer_bytes = 0x1000usize
        .checked_add(table_bytes)
        .ok_or(StageCError::new(ERR_GR_OWN, 0x13))?;
    let mut pages = unsafe { AlignedDma::alloc(buffer_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 33))?;
    let instance_fb = prepared.vram.address();
    let tables_fb = instance_fb
        .checked_add(plan.mapped_bytes())
        .ok_or(StageCError::new(ERR_GR_OWN, 0x14))?;
    {
        let (instance_page, tables) = pages.as_mut_slice().split_at_mut(0x1000);
        gr_plan::build_golden_page_tables(&plan, instance_fb, tables_fb, instance_page, tables)
            .map_err(|_| StageCError::new(ERR_GR_OWN, 0x14))?;
    }
    zero_fb_bytes(bar0, instance_fb, prepared.vram.bytes())
        .map_err(|_| StageCError::new(ERR_GR_OWN, 0x15))?;
    let bytes = pages.as_slice();
    write_fb_bytes(bar0, instance_fb, &bytes[..0x1000])
        .map_err(|_| StageCError::new(ERR_GR_OWN, 0x16))?;
    write_fb_bytes(bar0, tables_fb, &bytes[0x1000..])
        .map_err(|_| StageCError::new(ERR_GR_OWN, 0x17))?;
    if crate::pascal_mmu::write_u32(bar0, instance_fb + plan.golden_ctx_offset() + 0x1c, 1).is_err()
    {
        return Err(StageCError::new(ERR_GR_OWN, 0x19));
    }
    if !crate::pascal_mmu::flush_posted_writes(bar0) {
        return Err(StageCError::new(ERR_GR_OWN, 0x18));
    }
    Ok(())
}

fn restore_owned_gr(bar0: &mut MappedBar0, state: &gr_boot::MmuState) -> Option<u32> {
    let mut io = crate::gr::GrIo::new(bar0);
    let cleanup = gr_boot::restore_gr_state(&mut io, state);
    match (cleanup, io.error()) {
        (Ok(()), None) => None,
        (Err(error), _) => Some(0x100 | error.detail()),
        (Ok(()), Some(status)) => Some(0x1_0000 | status.0),
    }
}

struct GrOwnRun {
    result: Result<(gr_boot::MmuState, gr_boot::GrRunReport), StageCError>,
    golden: Option<nv_win_core::gpu::gr_golden::GoldenOutcome>,
    cleanup_error: Option<u32>,
}

/// Runs the GR bring-up over the persistent lease. On success the FECS/GPCCS
/// and golden-context state is left running and the saved MMU state is
/// returned for later teardown; on failure GR/PFIFO are restored.
#[inline(never)]
fn gr_own_bringup(prepared: &GrOwnPrepared, bar0: &mut MappedBar0) -> GrOwnRun {
    let lists =
        match nv_win_core::gpu::gp104_gr_boot::NetlistInitLists::parse(prepared.netlist.as_slice())
        {
            Ok(lists) => lists,
            Err(_) => {
                return GrOwnRun {
                    result: Err(StageCError::new(ERR_GR_OWN, 0x20)),
                    golden: None,
                    cleanup_error: None,
                }
            }
        };
    if let Err(error) = gr_own_upload(prepared, bar0) {
        return GrOwnRun {
            result: Err(error),
            golden: None,
            cleanup_error: None,
        };
    }
    let plan = prepared.plan;
    let instance_fb = prepared.vram.address();
    let state = {
        let mut io = crate::gr::GrIo::new(bar0);
        match gr_boot::save_mmu_state(&mut io) {
            Ok(state) => state,
            Err(error) => {
                let detail = match io.error() {
                    Some(status) => 0x1_0000 | status.0,
                    None => 0x100 | error.detail(),
                };
                return GrOwnRun {
                    result: Err(StageCError::new(ERR_GR_OWN, detail)),
                    golden: None,
                    cleanup_error: None,
                };
            }
        }
    };
    let (result, latched) = {
        let mut io = crate::gr::GrIo::new(bar0);
        let result = gr_boot::run_gr(
            &mut io,
            &lists,
            &plan.global_ctx_buffers(),
            instance_fb,
            instance_fb + plan.mmu_write_offset,
            instance_fb + plan.mmu_read_offset,
            plan.golden_ctx_bytes as u32,
        );
        let latched = io.error();
        (result, latched)
    };
    match result {
        Ok(report) if report.ok() && latched.is_none() => GrOwnRun {
            result: Ok((state, report)),
            golden: None,
            cleanup_error: None,
        },
        Ok(report) => {
            let detail = if report.ok() {
                match latched {
                    Some(status) => 0x1_0000 | status.0,
                    None => 0x1_0000,
                }
            } else {
                0x2000_0000
                    | ((report.golden.step & 0x7) << 24)
                    | (report.golden.status.0 & 0x00ff_ffff)
            };
            let golden = if report.ok() {
                None
            } else {
                Some(report.golden)
            };
            let cleanup_error = restore_owned_gr(bar0, &state);
            GrOwnRun {
                result: Err(StageCError::new(ERR_GR_OWN, detail)),
                golden,
                cleanup_error,
            }
        }
        Err(error) => {
            let detail = match latched {
                Some(status) => error.detail() | (1 << 31) | (status.0 & 0x7fff),
                None => error.detail(),
            };
            let cleanup_error = restore_owned_gr(bar0, &state);
            GrOwnRun {
                result: Err(StageCError::new(ERR_GR_OWN, detail)),
                golden: None,
                cleanup_error,
            }
        }
    }
}

/// Persistent GR/golden-context ownership, gated by `Trial\PreGspGrOwn` on top
/// of `Trial\PreGspPublish`. Loads the staged container, reserves one combined
/// VRAM lease from the published owner, uploads the instance/page tables,
/// starts GPCCS/FECS and runs PGRAPH init + golden save; on success FECS/GPCCS
/// and the staging buffers stay owned until unpublish. Failure restores the
/// saved MMU state and releases the lease when cleanup succeeded.
#[inline(never)]
pub(crate) fn enable_gr_ownership(
    runtime: &mut crate::stage_f::PreGspRuntime,
    bar0: &mut MappedBar0,
    chip_id: u32,
) -> Result<(), StageCError> {
    let firmware = match unsafe { crate::firmware::load_driver_store_pascal_fw() } {
        Ok(firmware) => firmware,
        Err(status) => {
            let error = StageCError::new(ERR_GR_OWN, 0x1_0000 | (status.raw() as u32));
            klog::record(
                b"PreGspGrOwn",
                0,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            return Err(error);
        }
    };
    let pack = match Pack::parse(firmware.as_slice()) {
        Ok(pack) => pack,
        Err(error) => {
            let error = StageCError::new(ERR_GR_OWN, 0x100 | (error.code() & 0xff));
            klog::record(
                b"PreGspGrOwn",
                0,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            return Err(error);
        }
    };
    let mut prepared = match gr_own_prepare(&pack, chip_id, runtime) {
        Ok(prepared) => prepared,
        Err(error) => {
            klog::record(
                b"PreGspGrOwn",
                0,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            return Err(error);
        }
    };
    let instance_fb = prepared.vram.address();
    let table_bytes = prepared.plan.page_table_bytes().unwrap_or(0);
    let total_bytes = prepared.plan.total_bytes;
    let run = gr_own_bringup(&prepared, bar0);
    match run.result {
        Ok((mmu_state, report)) => {
            let vram = core::mem::replace(&mut prepared.vram, FbAllocation::empty());
            if let Err(error) = runtime.retain_gr(
                prepared.plan,
                vram,
                mmu_state,
                report.context,
                report.topology,
                report.golden.step,
            ) {
                let cleanup = restore_owned_gr(bar0, &mmu_state);
                if let Some(detail) = cleanup {
                    klog::record(b"PreGspGrOwn", 4, u64::from(detail), 0, 0);
                }
                let detail = 0x30 | (error.detail() & 0xff);
                klog::record(
                    b"PreGspGrOwn",
                    0,
                    u64::from(ERR_GR_OWN),
                    u64::from(detail),
                    0,
                );
                return Err(StageCError::new(ERR_GR_OWN, detail));
            }
            let geometry = u64::from(report.golden.step & 0xff)
                | (u64::from(report.topology.gpc_count) << 8)
                | (u64::from(report.topology.tpc_count) << 16)
                | (u64::from(report.topology.rop_count) << 24);
            klog::record(
                b"PreGspGrOwn",
                1,
                instance_fb,
                total_bytes | (table_bytes << 32),
                geometry,
            );
            klog::record(
                b"PreGspGrOwn",
                2,
                u64::from(report.context.main) | (u64::from(report.context.zcull) << 32),
                u64::from(report.context.pm) | (u64::from(report.context.preempt) << 32),
                0,
            );
            klog::record(
                b"PreGspGrOwn",
                5,
                runtime.gr_main_ctx_fb(),
                runtime.gr_main_ctx_va(),
                runtime.gr_main_ctx_capacity(),
            );
            Ok(())
        }
        Err(error) => {
            if let Some(golden) = run.golden {
                klog::record(
                    b"PreGspGrOwn",
                    3,
                    u64::from(golden.status.0) | (u64::from(golden.step) << 32),
                    u64::from(golden.fecs_mailbox0) | (u64::from(golden.gr_status) << 32),
                    u64::from(golden.unload_failed),
                );
            }
            if let Some(detail) = run.cleanup_error {
                klog::record(b"PreGspGrOwn", 4, u64::from(detail), 0, 0);
            } else {
                let _ = runtime.release_vram(&mut prepared.vram);
            }
            klog::record(
                b"PreGspGrOwn",
                0,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            Err(error)
        }
    }
}

/// Learns the WPR allocation request by composing into a CPU staging buffer.
#[inline(never)]
fn wpr_request(
    pack: &Pack<'_>,
    inputs: &WprInputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
) -> Result<AllocationRequest, StageCError> {
    let mut temp =
        unsafe { DmaAllocation::alloc_coherent(WPR_COMPOSE_BOUND, DEFAULT_DMA_MAX_PHYS) }
            .ok_or(StageCError::new(ERR_ALLOC, 3))?;
    let mut composed = Composed::EMPTY;
    WprFirmware::Gp102
        .compose_into(
            pack,
            inputs,
            workspace,
            scratch,
            unsafe { temp.as_bytes_mut() },
            &mut composed,
        )
        .map_err(|error| StageCError::new(ERR_WPR, wpr_error_detail(error)))?;
    Ok(composed.request)
}

/// Composes the full GP102/GP10x WPR shadow into `output` at `inputs.region_base`
/// and returns the request, total bytes and client count (keeps `Composed` out of
/// the caller's stack frame).
#[inline(never)]
fn wpr_compose_at(
    pack: &Pack<'_>,
    inputs: &WprInputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut [u8],
) -> Result<(AllocationRequest, u32, usize), StageCError> {
    let mut composed = Composed::EMPTY;
    WprFirmware::Gp102
        .compose_into(pack, inputs, workspace, scratch, output, &mut composed)
        .map_err(|error| StageCError::new(ERR_WPR, wpr_error_detail(error)))?;
    Ok((composed.request, composed.total_bytes, composed.count))
}

/// Builds the SEC2 Mapping and its 84-byte DMA descriptor into caller storage
/// directly (keeps both values out of the large Stage C prepare frame).
#[inline(never)]
fn build_mapping_and_descriptor(
    pages_base: u64,
    hs_base: u64,
    acr_image_bytes: usize,
    acr_layout: hs::Layout,
    pages: &mut [u8],
    out_mapping: *mut Mapping,
    out_descriptor: *mut [u8; 0x54],
) -> Result<(), StageCError> {
    let page_addresses = core::array::from_fn(|i| pages_base + (i as u64) * 4096);
    let mapping = Mapping::new(page_addresses, hs_base, acr_image_bytes as u32)
        .map_err(|_| StageCError::new(ERR_MAPPING, 1))?;
    mapping
        .prepare(pages)
        .map_err(|_| StageCError::new(ERR_MAPPING, 2))?;
    let descriptor = mapping
        .dma_descriptor(acr_layout)
        .map_err(|_| StageCError::new(ERR_MAPPING, 3))?;
    unsafe {
        core::ptr::write(out_mapping, mapping);
        core::ptr::write(out_descriptor, descriptor);
    }
    Ok(())
}

#[derive(Default)]
struct StageCLeases {
    primary: Option<FbAllocation>,
    shadow: Option<FbAllocation>,
    pages: Option<FbAllocation>,
    hs_image: Option<FbAllocation>,
}

impl StageCLeases {
    fn release(&mut self, fb: &mut FbOwner) {
        if let Some(lease) = self.hs_image.as_mut() {
            let _ = fb.release(lease);
        }
        if let Some(lease) = self.pages.as_mut() {
            let _ = fb.release(lease);
        }
        if let Some(lease) = self.shadow.as_mut() {
            let _ = fb.release(lease);
        }
        if let Some(lease) = self.primary.as_mut() {
            let _ = fb.release(lease);
        }
    }
}

/// Allocates real VRAM leases (WPR primary/shadow, six page-table pages and the
/// HS image) plus CPU DMA staging buffers, and composes the Stage C image set
/// from `pack` directly into caller-owned storage. The kernel caller places
/// `out` in pool memory to keep the 600-byte result off the kernel stack. Only
/// reads BAR0 (two ACR fuse reads via `bar0` and the caller-read config). No
/// register write, upload or Falcon start is issued; on failure every VRAM
/// lease acquired so far is released before returning.
#[inline(never)]
pub(crate) fn stage_c_prepare_into(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
    fb: &mut FbOwner,
    out: *mut StageCPrepared,
) -> Result<(), StageCError> {
    let mut leases = StageCLeases::default();
    let result = stage_c_prepare_body(bar0, pack, chip_id, config, fb, &mut leases, out);
    if result.is_err() {
        leases.release(fb);
    }
    result
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn stage_c_prepare_body(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
    fb: &mut FbOwner,
    leases: &mut StageCLeases,
    out: *mut StageCPrepared,
) -> Result<(), StageCError> {
    if let Some(register) = config.first_unreadable() {
        return Err(StageCError::new(ERR_CONFIG, register));
    }
    pack.validate_for_chip(chip_id)
        .map_err(|role| StageCError::new(ERR_ROLE, role.code()))?;
    let sizes = pascal_images::sizes(pack).map_err(|error| match error {
        pascal_images::Error::MissingRole(role) => StageCError::new(ERR_ROLE, role.code()),
        _ => StageCError::new(ERR_STATUS, 0),
    })?;

    // All-zero Workspace is valid by its contract; keep it off the kernel stack.
    let mut workspace_alloc =
        unsafe { DmaAllocation::alloc_coherent(size_of::<Workspace>(), DEFAULT_DMA_MAX_PHYS) }
            .ok_or(StageCError::new(ERR_ALLOC, 1))?;
    let workspace: &mut Workspace =
        unsafe { &mut *workspace_alloc.as_mut_ptr().cast::<Workspace>() };

    let nvdec = (config.nvdec_select & 1 != 0).then_some(1u32);
    let mut wpr_inputs = WprInputs {
        region_base: 0,
        pmu_debug_word: config.debug_word,
        nvdec_select_word: nvdec,
        pmu_hwcfg: config.pmu_hwcfg,
        sec2_hwcfg: config.sec2_hwcfg,
        dpu_hwcfg: 0,
    };
    let scratch_bytes = WprFirmware::Gp102
        .scratch_bytes(pack, nvdec)
        .map_err(|error| StageCError::new(ERR_WPR, wpr_error_detail(error)))?;
    let mut scratch = unsafe { AlignedDma::alloc(scratch_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 2))?;

    // First composition only learns the exact WPR allocation request.
    let request = wpr_request(pack, &wpr_inputs, workspace, scratch.as_mut_slice())?;
    let allocation_bytes = request.allocation_bytes as usize;
    let alignment = request.alignment as usize;
    let logical_bytes = request.logical_bytes as usize;
    if allocation_bytes == 0 || logical_bytes == 0 || logical_bytes > allocation_bytes {
        return Err(StageCError::new(ERR_WPR, 16));
    }
    leases.primary = Some(
        fb.allocate(allocation_bytes as u64, alignment as u64)
            .map_err(fb_error)?,
    );
    leases.shadow = Some(
        fb.allocate(allocation_bytes as u64, alignment as u64)
            .map_err(fb_error)?,
    );
    let mut wpr_image = unsafe { AlignedDma::alloc(allocation_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 4))?;

    // Compose the real image for the granted VRAM primary address.
    wpr_inputs.region_base = leases
        .primary
        .as_ref()
        .ok_or(StageCError::new(ERR_FB, 0x104))?
        .address();
    let (got_request, wpr_total_bytes, wpr_clients) = wpr_compose_at(
        pack,
        &wpr_inputs,
        workspace,
        scratch.as_mut_slice(),
        &mut wpr_image.as_mut_slice()[..logical_bytes],
    )?;
    if got_request != request || wpr_total_bytes != request.logical_bytes {
        return Err(StageCError::new(ERR_WPR, 17));
    }
    let region = WprRegion {
        primary: leases
            .primary
            .as_ref()
            .ok_or(StageCError::new(ERR_FB, 0x104))?
            .address(),
        shadow: leases
            .shadow
            .as_ref()
            .ok_or(StageCError::new(ERR_FB, 0x105))?
            .address(),
        bytes: request.allocation_bytes,
        attributes: request.attributes,
    };

    // ACR HS load image, patched with the final WPR placement.
    let mut acr = unsafe { AlignedDma::alloc(sizes.acr_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 6))?;
    let (acr_layout, acr_image_bytes) = {
        let image = gp106_acr::prepare(bar0, pack, workspace, acr.as_mut_slice())
            .map_err(|error| StageCError::new(ERR_ACR, hs_error_detail(&error)))?
            .map_err(|status| StageCError::new(ERR_STATUS, status.0))?;
        gp106_acr::patch_wpr(image.bytes, image.layout, region)
            .map_err(|error| StageCError::new(ERR_ACR, hs_error_detail(&error)))?;
        (image.layout, image.bytes.len())
    };

    // SEC2 HS loader, validated by the same leaf the runner uses.
    let configured_words = (config.sec2_hwcfg & 0x1ff) << 6;
    let max_words = if configured_words < SEC2_MIN_IMEM_WORDS {
        SEC2_MIN_IMEM_WORDS
    } else {
        configured_words
    };
    let mut loader = unsafe { AlignedDma::alloc(sizes.loader_bytes, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 7))?;
    let (loader_entry, loader_bytes) = {
        let code = gp106_acr::prepare_loader(pack, workspace, loader.as_mut_slice(), max_words)
            .map_err(|error| StageCError::new(ERR_ACR, hs_error_detail(&error)))?
            .map_err(|status| StageCError::new(ERR_STATUS, status.0))?;
        let entry = code.entry;
        let bytes = code.code.len();
        drop(code);
        gp106_sec2_boot::Loader::new(&loader.as_slice()[..bytes], entry, max_words)
            .map_err(|_| StageCError::new(ERR_LOADER, 0))?;
        (entry, bytes)
    };

    // SEC2 address space: six 4 KiB VRAM pages plus the page-aligned VRAM HS image.
    leases.pages = Some(fb.allocate(STORAGE_BYTES as u64, 4096).map_err(fb_error)?);
    let hs_bytes = acr_image_bytes
        .checked_next_multiple_of(4096)
        .ok_or(StageCError::new(ERR_MAPPING, 4))?;
    leases.hs_image = Some(fb.allocate(hs_bytes as u64, 4096).map_err(fb_error)?);
    let mut pages = unsafe { AlignedDma::alloc(STORAGE_BYTES, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 8))?;
    let hs_image = unsafe { AlignedDma::alloc(hs_bytes as usize, 4, DEFAULT_DMA_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 9))?;
    let pages_base = leases
        .pages
        .as_ref()
        .ok_or(StageCError::new(ERR_FB, 0x106))?
        .address();
    let hs_base = leases
        .hs_image
        .as_ref()
        .ok_or(StageCError::new(ERR_FB, 0x107))?
        .address();
    unsafe {
        build_mapping_and_descriptor(
            pages_base,
            hs_base,
            acr_image_bytes,
            acr_layout,
            pages.as_mut_slice(),
            core::ptr::addr_of_mut!((*out).mapping),
            core::ptr::addr_of_mut!((*out).descriptor),
        )?;
    }

    if leases.primary.is_none()
        || leases.shadow.is_none()
        || leases.pages.is_none()
        || leases.hs_image.is_none()
    {
        return Err(StageCError::new(ERR_FB, 0x108));
    }
    unsafe {
        let p = out;
        let Some(v) = leases.primary.take() else {
            return Err(StageCError::new(ERR_FB, 0x104));
        };
        core::ptr::addr_of_mut!((*p).wpr_primary_lease).write(v);
        let Some(v) = leases.shadow.take() else {
            return Err(StageCError::new(ERR_FB, 0x105));
        };
        core::ptr::addr_of_mut!((*p).wpr_shadow_lease).write(v);
        let Some(v) = leases.pages.take() else {
            return Err(StageCError::new(ERR_FB, 0x106));
        };
        core::ptr::addr_of_mut!((*p).pages_lease).write(v);
        let Some(v) = leases.hs_image.take() else {
            return Err(StageCError::new(ERR_FB, 0x107));
        };
        core::ptr::addr_of_mut!((*p).hs_image_lease).write(v);
        core::ptr::addr_of_mut!((*p).wpr_region).write(region);
        core::ptr::addr_of_mut!((*p).wpr_total_bytes).write(wpr_total_bytes);
        core::ptr::addr_of_mut!((*p).wpr_clients).write(wpr_clients);
        core::ptr::addr_of_mut!((*p).acr_layout).write(acr_layout);
        core::ptr::addr_of_mut!((*p).acr_image_bytes).write(acr_image_bytes);
        core::ptr::addr_of_mut!((*p).loader_entry).write(loader_entry);
        core::ptr::addr_of_mut!((*p).loader_bytes).write(loader_bytes);
        core::ptr::addr_of_mut!((*p).loader_max_words).write(max_words);
        core::ptr::addr_of_mut!((*p).wpr_image).write(wpr_image);
        core::ptr::addr_of_mut!((*p).acr).write(acr);
        core::ptr::addr_of_mut!((*p).loader).write(loader);
        core::ptr::addr_of_mut!((*p).pages).write(pages);
        core::ptr::addr_of_mut!((*p).hs_image).write(hs_image);
    }
    Ok(())
}

/// Test convenience wrapper around [`stage_c_prepare_into`] returning the
/// prepared set by value.
#[cfg(test)]
pub(crate) fn stage_c_prepare(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
    fb: &mut FbOwner,
) -> Result<StageCPrepared, StageCError> {
    let mut slot = core::mem::MaybeUninit::<StageCPrepared>::uninit();
    stage_c_prepare_into(bar0, pack, chip_id, config, fb, slot.as_mut_ptr())?;
    Ok(unsafe { slot.assume_init() })
}

/// Uploads the prepared WPR primary/shadow, ACR HS image and SEC2 page tables
/// through the PRAMIN window to their real VRAM addresses. Writes framebuffer
/// memory only; no Falcon is started and no WPR1/engine register is programmed.
#[inline(never)]
pub(crate) fn stage_c_upload(
    prepared: &mut StageCPrepared,
    bar0: &mut MappedBar0,
) -> Result<(), StageCError> {
    let mapping = prepared.mapping;
    let region = prepared.wpr_region;
    let acr_image = &prepared.acr.as_slice()[..prepared.acr_image_bytes];
    let pages = prepared.pages.as_slice();
    let mut window = Window::new();
    gp106_upload::upload(
        bar0,
        &mut window,
        &mapping,
        region,
        gp106_upload::Images {
            hs: acr_image,
            wpr: prepared.wpr_image.as_mut_slice(),
            logical_bytes: prepared.wpr_total_bytes,
            pages,
        },
    )
    .map_err(|error| StageCError::new(ERR_UPLOAD, upload_error_detail(error)))
}

fn sec2_inputs_error(error: gp106_sec2_inputs::Error) -> StageCError {
    let detail = match error {
        gp106_sec2_inputs::Error::Register(status) => 0x1_0000 | status.0,
        gp106_sec2_inputs::Error::Pbdma => 2,
        gp106_sec2_inputs::Error::Format => 3,
        gp106_sec2_inputs::Error::Absent => 4,
        gp106_sec2_inputs::Error::Changed => 5,
    };
    StageCError::new(ERR_SEC2, detail)
}

fn sec2_run_error(error: gp106_sec2_run::Error) -> StageCError {
    let detail = match error {
        gp106_sec2_run::Error::State => 0x10,
        gp106_sec2_run::Error::EnableMask => 0x11,
        gp106_sec2_run::Error::Service(status) => 0x1_0000 | status.0,
        gp106_sec2_run::Error::Executed(status) => 0x2_0000 | status.0,
        gp106_sec2_run::Error::Loader(_) => 0x12,
    };
    StageCError::new(ERR_SEC2, detail)
}

/// Outcome of one gated SEC2 HS runner attempt. `verified` is true only when
/// the run completed with OK, `State::finish` completed with OK, the state
/// recorded completion, the IRQ mask was restored and every runner resource
/// was retired; only then may the Stage D PMU start run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sec2Receipt {
    pub run: NvStatus,
    pub finish: NvStatus,
    pub saved_irq: u32,
    pub word_582: u32,
    pub verified: bool,
}

/// Inputs for the kernel SEC2 runner: PTOP/FIFO-derived enable mask, raw
/// PMC_BOOT_0 from register 0 and no host-managed interrupt object yet.
#[inline(never)]
fn stage_c_sec2_inputs(
    bar0: &mut MappedBar0,
) -> Result<gp106_sec2_control::ResetInputs, StageCError> {
    let boot0 = bar0
        .read32(0)
        .map_err(|_| StageCError::new(ERR_SEC2, 0x15))?;
    if boot0 == u32::MAX || boot0 & 0xfff0_0000 == 0xbad0_0000 {
        return Err(StageCError::new(ERR_SEC2, 0x15));
    }
    let sec2 = gp106_sec2_inputs::read(&mut *bar0).map_err(sec2_inputs_error)?;
    Ok(gp106_sec2_control::ResetInputs {
        enable_mask: sec2.enable_mask,
        boot0,
        interrupt_managed: false,
    })
}

/// Runs the SEC2 HS runner over the uploaded Stage C mapping and descriptor
/// and always attempts `State::finish` so the saved DMA-index interrupt mask
/// is restored and partial ownership is retired. No error from the runner is
/// treated as success: non-OK executed statuses remain visible in the receipt
/// and `verified` stays false.
#[inline(never)]
fn run_stage_c_runner(
    bar0: &mut MappedBar0,
    prepared: &StageCPrepared,
) -> Result<Sec2Receipt, StageCError> {
    let inputs = stage_c_sec2_inputs(bar0)?;
    let loader = gp106_sec2_boot::Loader::new(
        &prepared.loader.as_slice()[..prepared.loader_bytes],
        prepared.loader_entry,
        prepared.loader_max_words,
    )
    .map_err(|_| StageCError::new(ERR_SEC2, 0x13))?;
    let mapping = prepared.mapping;
    let mut io = crate::sec2::KernelSec2Io::new(&mut *bar0, mapping, true);
    let mut state = gp106_sec2_run::State::new();
    let mut fields = gp106_sec2_control::ResetFields::default();
    let outcome = gp106_sec2_run::run(
        &mut io,
        &mut state,
        &mut fields,
        inputs,
        &mapping,
        &prepared.descriptor,
        &loader,
    );
    let finish = state.finish(&mut io);
    let saved_irq = state.saved_irq.unwrap_or(0);
    let word_582 = u32::from(fields.word_582);
    let status = match outcome {
        Ok(status) => status,
        Err(gp106_sec2_run::Error::Executed(status))
        | Err(gp106_sec2_run::Error::Service(status)) => status,
        Err(error) => return Err(sec2_run_error(error)),
    };
    let finish_status = finish.map_err(sec2_run_error)?;
    let verified = status == NvStatus::OK
        && finish_status == NvStatus::OK
        && state.completion == Some(NvStatus::OK)
        && state.irq_restored
        && !state.resources.running
        && !state.resources.mapped
        && !state.resources.pinned
        && !state.resources.space
        && !state.resources.instance;
    Ok(Sec2Receipt {
        run: status,
        finish: finish_status,
        saved_irq,
        word_582,
        verified,
    })
}

struct PraminBar<'a>(&'a mut MappedBar0);

impl nv_win_core::mmu::pramin::Registers for PraminBar<'_> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
}

/// Zeroes a 4-byte-aligned VRAM range through the PRAMIN window. On a failed
/// window transfer the window state is recovered before returning.
#[inline(never)]
fn zero_fb_bytes(bar0: &mut MappedBar0, address: u64, bytes: u64) -> Result<(), ()> {
    if address & 3 != 0 || bytes & 3 != 0 || address.checked_add(bytes).is_none() {
        return Err(());
    }
    let zeros = [0u8; 256];
    let mut window = Window::new();
    let mut done = 0u64;
    let mut bus = PraminBar(bar0);
    while done < bytes {
        let chunk = (bytes - done).min(256) as usize;
        if window
            .write(&mut bus, address + done, &zeros[..chunk])
            .is_err()
        {
            let _ = window.recover(&mut bus);
            return Err(());
        }
        done += chunk as u64;
    }
    Ok(())
}

/// Writes `bytes` to a VRAM address through the PRAMIN window, recovering the
/// window on a transfer failure.
#[inline(never)]
fn write_fb_bytes(bar0: &mut MappedBar0, address: u64, bytes: &[u8]) -> Result<(), ()> {
    if bytes.is_empty() || address & 3 != 0 || bytes.len() & 3 != 0 {
        return Err(());
    }
    let mut window = Window::new();
    let mut bus = PraminBar(bar0);
    if window.write(&mut bus, address, bytes).is_err() {
        let _ = window.recover(&mut bus);
        return Err(());
    }
    Ok(())
}

/// Zeroes a 4 KiB-aligned VRAM range through the PRAMIN window (the PMU
/// instance/surface must be clean before `gp104_pmu_init::start`).
#[inline(never)]
fn zero_fb_range(bar0: &mut MappedBar0, address: u64, bytes: u64) -> Result<(), StageCError> {
    if address & 3 != 0 || bytes & 3 != 0 {
        return Err(StageCError::new(ERR_PMU_START, 0x102));
    }
    zero_fb_bytes(bar0, address, bytes).map_err(|_| StageCError::new(ERR_PMU_START, 0x101))
}

/// Drives `gp104_pmu_init::start` with the Stage D VRAM plan, a Pascal
/// transport and 1 us poll pauses. The instance/surface VRAM range is zeroed
/// through PRAMIN first; the transport lives in a contiguous pool allocation
/// rather than on the kernel stack. Returns `(falcon_value, cpu_frequency_hz)`.
#[inline(never)]
fn pmu_start_with(
    bar0: &mut MappedBar0,
    plan: &pmu_plan::PmuPlan,
    tables: &[u8],
) -> Result<(u16, u32), StageCError> {
    zero_fb_range(
        bar0,
        plan.framebuffer.instance,
        plan.framebuffer.end - plan.framebuffer.instance,
    )?;
    let mut transport_alloc = unsafe {
        DmaAllocation::alloc_coherent(size_of::<pmu_fbq::Transport>(), DEFAULT_DMA_MAX_PHYS)
    }
    .ok_or(StageCError::new(ERR_PMU_START, 0x100))?;
    let transport_ptr = transport_alloc.as_mut_ptr().cast::<pmu_fbq::Transport>();
    unsafe { core::ptr::write(transport_ptr, pmu_fbq::Transport::for_pascal()) };
    let transport = unsafe { &mut *transport_ptr };
    let mut io = crate::pmu::PmuIo::new(&mut *bar0, &plan.framebuffer, tables)
        .map_err(|status| StageCError::new(ERR_PMU_START, status.0))?;
    let receipt = gp104_pmu_init::start(&mut io, &plan.inputs, transport, || unsafe {
        crate::nt::KeStallExecutionProcessor(1)
    })
    .map_err(|status| StageCError::new(ERR_PMU_START, status.0))?;
    drop(transport_alloc);
    let frequency = u32::from_le_bytes(receipt.arguments[0..4].try_into().unwrap_or([0; 4]));
    Ok((receipt.falcon_value, frequency))
}

/// Stage D PMU start, called only after a verified SEC2 receipt. Allocates the
/// Stage D instance/surface VRAM lease and CPU table image, drives
/// `pmu_start_with`, and returns the still-held prepared set so a chained
/// Stage E run can allocate the GR staging range without reusing the live PMU
/// surface. The caller releases the VRAM lease after any chained Stage E run;
/// on failure the lease is released here.
#[inline(never)]
fn run_stage_d_pmu_start(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
    fb: &mut FbOwner,
) -> Result<(StageDPrepared, u16, u32), StageCError> {
    if let Some(register) = config.first_unreadable() {
        return Err(StageCError::new(ERR_PMU_START, register));
    }
    let mut prepared = stage_d_prepare(pack, chip_id, fb)?;
    match pmu_start_with(bar0, &prepared.plan, prepared.tables.as_slice()) {
        Ok((falcon, frequency)) => Ok((prepared, falcon, frequency)),
        Err(error) => {
            prepared.release_vram(fb);
            Err(error)
        }
    }
}

/// StartDevice hook for the Stage C preparation. Called only when
/// `Trial\PreGspStageC` is present; it first runs the reversible VRAM/WPR
/// selector discovery (`FbOwner`) to allocate real VRAM for WPR primary/shadow,
/// the six SEC2 page-table pages and the HS image. Logs `PreGspStageC` with a
/// result code, WPR addresses and total/clients (success) or error
/// code/detail (failure).
/// When `upload` is true (`Trial\PreGspStageCUpload` also present), the prepared
/// images are uploaded through the PRAMIN window and `PreGspUpload` is logged.
/// When `run_sec2` is also true (`Trial\PreGspStageCRun`), the kernel SEC2
/// runner executes and logs `PreGspSec2`; `run_pmu` (`Trial\PreGspStageDRun`)
/// starts the Stage D PMU only after `PreGspSec2` reports verified receipts.
/// When `run_gr` is also true (`Trial\PreGspStageERun` plus Stage E and all
/// preceding gates present), Stage E runs on the same `FbOwner` while the
/// Stage D placement is still leased, and logs `PreGspGr`/`PreGspGrRun`.
/// Without those Trial values no register write or Falcon start occurs, and
/// the returned StartDevice status stays Code 43.
///
/// # Safety
/// Must be called at `PASSIVE_LEVEL` from StartDevice with a live BAR0 mapping.
#[inline(never)]
pub(crate) unsafe fn run_stage_c_entry(
    identity: &ProbedIdentity,
    bar0: &mut MappedBar0,
    upload: bool,
    run_sec2: bool,
    run_pmu: bool,
    run_gr: bool,
) {
    let firmware = match unsafe { crate::firmware::load_driver_store_pascal_fw() } {
        Ok(firmware) => firmware,
        Err(status) => {
            klog::record(b"PreGspStageC", 0, status.raw() as u32 as u64, 0, 0);
            return;
        }
    };
    let pack = match Pack::parse(firmware.as_slice()) {
        Ok(pack) => pack,
        Err(error) => {
            klog::record(b"PreGspStageC", 1, u64::from(error.code()), 0, 0);
            return;
        }
    };
    let config = PreGspConfig::read(bar0);
    let mut fb = match FbOwner::discover(bar0) {
        Ok(fb) => fb,
        Err(error) => {
            let error = fb_error(error);
            klog::record(
                b"PreGspStageC",
                3,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
            return;
        }
    };
    let Some(mut storage) = (unsafe {
        DmaAllocation::alloc_coherent(size_of::<StageCPrepared>(), DEFAULT_DMA_MAX_PHYS)
    }) else {
        klog::record(b"PreGspStageC", 4, u64::from(ERR_ALLOC), 30, 0);
        return;
    };
    let prepared = unsafe { &mut *storage.as_mut_ptr().cast::<StageCPrepared>() };
    if let Err(error) = stage_c_prepare_into(
        bar0,
        &pack,
        identity.boot_id.chip_id,
        &config,
        &mut fb,
        prepared,
    ) {
        klog::record(
            b"PreGspStageC",
            3,
            u64::from(error.code),
            u64::from(error.detail),
            0,
        );
        return;
    }
    let region = prepared.wpr_region;
    let total_and_clients =
        u64::from(prepared.wpr_total_bytes) | ((prepared.wpr_clients as u64) << 32);
    klog::record(
        b"PreGspStageC",
        2,
        region.primary,
        region.shadow,
        total_and_clients,
    );
    if upload {
        match stage_c_upload(prepared, bar0) {
            Ok(()) => {
                klog::record(
                    b"PreGspUpload",
                    1,
                    region.primary,
                    region.shadow,
                    u64::from(prepared.wpr_total_bytes),
                );
                if run_sec2 {
                    match run_stage_c_runner(bar0, prepared) {
                        Ok(receipt) => {
                            let packed = u64::from(receipt.saved_irq)
                                | (u64::from(receipt.word_582) << 32)
                                | (u64::from(receipt.verified) << 63);
                            klog::record(
                                b"PreGspSec2",
                                1,
                                u64::from(receipt.run.0),
                                u64::from(receipt.finish.0),
                                packed,
                            );
                            if run_pmu {
                                if receipt.verified {
                                    match run_stage_d_pmu_start(
                                        bar0,
                                        &pack,
                                        identity.boot_id.chip_id,
                                        &config,
                                        &mut fb,
                                    ) {
                                        Ok((mut stage_d, falcon, frequency)) => {
                                            klog::record(
                                                b"PreGspPmuStart",
                                                1,
                                                u64::from(falcon),
                                                u64::from(frequency),
                                                0,
                                            );
                                            if run_gr {
                                                let _ = run_stage_e_with_fb(
                                                    &pack,
                                                    identity.boot_id.chip_id,
                                                    bar0,
                                                    &mut fb,
                                                    true,
                                                );
                                            }
                                            stage_d.release_vram(&mut fb);
                                        }
                                        Err(error) => {
                                            klog::record(
                                                b"PreGspPmuStart",
                                                0,
                                                u64::from(error.code),
                                                u64::from(error.detail),
                                                0,
                                            );
                                            if run_gr {
                                                klog::record(
                                                    b"PreGspGrRun",
                                                    3,
                                                    u64::from(ERR_GR_RUN),
                                                    0x11,
                                                    0,
                                                );
                                            }
                                        }
                                    }
                                } else {
                                    klog::record(
                                        b"PreGspPmuStart",
                                        0,
                                        u64::from(ERR_PMU_START),
                                        1,
                                        0,
                                    );
                                    if run_gr {
                                        klog::record(
                                            b"PreGspGrRun",
                                            3,
                                            u64::from(ERR_GR_RUN),
                                            0x10,
                                            0,
                                        );
                                    }
                                }
                            } else if run_gr {
                                klog::record(b"PreGspGrRun", 3, u64::from(ERR_GR_RUN), 0x12, 0);
                            }
                        }
                        Err(error) => klog::record(
                            b"PreGspSec2",
                            0,
                            u64::from(error.code),
                            u64::from(error.detail),
                            0,
                        ),
                    }
                }
            }
            Err(error) => klog::record(
                b"PreGspUpload",
                0,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            ),
        }
    } else if run_sec2 {
        klog::record(b"PreGspSec2", 0, u64::from(ERR_SEC2), 0x14, 0);
    }
    prepared.release_vram(&mut fb);
    unsafe { core::ptr::drop_in_place(prepared) };
    drop(storage);
}

/// Read-only Stage F WDDM memory accounting from the BAR0 VRAM report and BAR1
/// size. This is scaffolding for the future pre-GSP publication path; no
/// adapter state is modified.
#[inline(never)]
pub(crate) fn stage_f_plan(
    bar0: &MappedBar0,
    bar1_bytes: u64,
    reserved_bytes: u64,
) -> Result<wddm_plan::WddmMemoryPlan, StageCError> {
    let probe = PreGspStateProbe::read(bar0);
    wddm_plan::plan(&probe, bar1_bytes, reserved_bytes, &[]).map_err(|error| {
        StageCError::new(
            ERR_WDDM,
            match error {
                wddm_plan::Error::VramUnknown => 1,
                wddm_plan::Error::Bar1Missing => 2,
                wddm_plan::Error::VramTooSmall => 3,
                wddm_plan::Error::TooManyExclusions => 4,
            },
        )
    })
}

/// Provisional Pascal segment budgets derived from the read-only memory plan.
/// No adapter state is published.
#[inline(never)]
pub(crate) fn stage_f_segments(
    bar0: &MappedBar0,
    bar1_bytes: u64,
    host: Option<nv_win_core::segments::HostAperture>,
) -> Result<wddm_plan::SegmentPlan, StageCError> {
    let memory = stage_f_plan(bar0, bar1_bytes, 0)?;
    Ok(memory.segments(host))
}

/// Gated `Trial\PreGspStageF` log hook: records the VRAM, reference local span
/// and reference driver-own division the WDDM publication path would use, plus
/// the provisional Pascal segment budgets (`PreGspSeg`).
#[inline(never)]
pub(crate) fn stage_f_report(
    bar0: &MappedBar0,
    bar1_bytes: u64,
    host: Option<nv_win_core::segments::HostAperture>,
) {
    match stage_f_plan(bar0, bar1_bytes, 0) {
        Ok(plan) => klog::record(
            b"PreGspMem",
            1,
            plan.fb_bytes,
            plan.reference_local_span,
            plan.reference_division_own,
        ),
        Err(error) => klog::record(
            b"PreGspMem",
            0,
            u64::from(error.code),
            u64::from(error.detail),
            0,
        ),
    }
    match stage_f_segments(bar0, bar1_bytes, host) {
        Ok(seg) => {
            let flags = u64::from(seg.local_flags)
                | (u64::from(seg.aperture_flags) << 32)
                | (u64::from(seg.host_aperture.is_some()) << 63);
            klog::record(b"PreGspSeg", 1, seg.local_bytes, seg.aperture_bytes, flags);
        }
        Err(error) => klog::record(
            b"PreGspSeg",
            0,
            u64::from(error.code),
            u64::from(error.detail),
            0,
        ),
    }
}

#[cfg(test)]
#[path = "../../tests/miniport/pregsp.rs"]
mod tests;
