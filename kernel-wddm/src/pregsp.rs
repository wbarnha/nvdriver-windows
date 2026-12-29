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
use crate::klog;
use crate::pci::MappedBar0;
use core::mem::size_of;
use nv_win_core::gpu::firmware_pack::Pack;
use nv_win_core::gpu::firmware_unpack::Workspace;
use nv_win_core::gpu::gp104_pmu_init;
use nv_win_core::gpu::gp106_acr::{self, WprRegion};
use nv_win_core::gpu::gp106_sec2_boot;
use nv_win_core::gpu::gp106_upload;
use nv_win_core::gpu::lsf_entry::AllocationRequest;
use nv_win_core::gpu::nvdec_hs_run as hs;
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
use nv_win_core::mmu::pramin::Window;

/// Highest framebuffer physical address accepted by the GP107 WPR/SEC2 path (`1 << 37`).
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

    /// GPU-visible physical address of the aligned sub-range.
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

/// Host-composed Stage C images and their DMA backing. No register write or
/// upload has happened; dropping this value frees every allocation. Some fields
/// are consumed by the next upload step and by host tests, hence the dead-code
/// allowance for the read-only prepare hook.
#[allow(dead_code)]
pub(crate) struct StageCPrepared {
    pub wpr_region: WprRegion,
    pub wpr_total_bytes: u32,
    pub wpr_clients: usize,
    pub acr_layout: hs::Layout,
    pub acr_image_bytes: usize,
    pub loader_entry: u32,
    pub loader_bytes: usize,
    pub mapping: Mapping,
    pub descriptor: [u8; 0x54],
    pub wpr_primary: AlignedDma,
    pub wpr_shadow: AlignedDma,
    pub acr: AlignedDma,
    pub loader: AlignedDma,
    pub pages: AlignedDma,
    pub hs_image: AlignedDma,
}

/// Host-prepared Stage D PMU layout, input tables and surface. The first seven
/// 4 KiB pages of `buffer` hold the GP100-layout instance image (instance
/// block, root, three directories and two PTE leaves); the remaining pages are
/// the zeroed surface. No register is touched.
#[allow(dead_code)]
pub(crate) struct StageDPrepared {
    pub plan: pmu_plan::PmuPlan,
    pub buffer: AlignedDma,
}

/// Allocates the PMU framebuffer/instance DMA range, decodes the real PMU LS
/// layout/image/signature into `pmu_ls_start::Inputs` with the default offline
/// board flags, and builds the GP107 instance page-table image in the first
/// seven pages of the buffer. No register write or DMA transfer is issued.
#[inline(never)]
pub(crate) fn stage_d_prepare(
    pack: &Pack<'_>,
    chip_id: u32,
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
    let mut buffer = unsafe { AlignedDma::alloc(total as usize, 4096, FB_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 12))?;
    let start = buffer.phys_addr();
    let limit = start
        .checked_add(total)
        .ok_or(StageCError::new(ERR_PMU, 6))?;
    let plan = pmu_plan::plan(
        pack,
        start,
        limit,
        scratch.as_mut_slice(),
        workspace,
        BoardFlags::default(),
    )
    .map_err(pmu_error)?;
    if plan.framebuffer.end != limit {
        return Err(StageCError::new(ERR_PMU, 7));
    }
    let table_bytes = gp104_pmu_init::INSTANCE_BYTES as usize;
    pmu_instance::build_gp107(&plan.framebuffer, &mut buffer.as_mut_slice()[..table_bytes])
        .map_err(|_| StageCError::new(ERR_PMU, 8))?;
    Ok(StageDPrepared { plan, buffer })
}

/// Host-prepared GP107 six-client PMU ACR shadow: two `0x40000`-aligned DMA
/// regions (primary composed, shadow reserved for the upload copy).
#[allow(dead_code)]
pub(crate) struct StageDPmuAcr {
    pub primary: AlignedDma,
    pub shadow: AlignedDma,
    pub request: AllocationRequest,
    pub total_bytes: u32,
    pub clients: usize,
    pub dpu_hwcfg: u32,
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
/// shadow into `0x40000`-aligned DMA primary/shadow regions. No register write
/// or upload is issued.
#[inline(never)]
pub(crate) fn stage_d_pmu_acr_prepare(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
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
    let mut primary = unsafe {
        AlignedDma::alloc(
            region_bytes as usize,
            pmu_acr::REGION_ALIGNMENT as usize,
            FB_MAX_PHYS,
        )
    }
    .ok_or(StageCError::new(ERR_ALLOC, 22))?;
    let shadow = unsafe {
        AlignedDma::alloc(
            region_bytes as usize,
            pmu_acr::REGION_ALIGNMENT as usize,
            FB_MAX_PHYS,
        )
    }
    .ok_or(StageCError::new(ERR_ALLOC, 23))?;
    inputs.region_base = primary.phys_addr();
    let mut composed = Composed::EMPTY;
    pmu_acr::compose(
        pack,
        &inputs,
        workspace,
        scratch.as_mut_slice(),
        primary.as_mut_slice(),
        &mut composed,
    )
    .map_err(pmu_acr_error)?;
    Ok(StageDPmuAcr {
        primary,
        shadow,
        request: composed.request,
        total_bytes: composed.total_bytes,
        clients: composed.count,
        dpu_hwcfg,
    })
}

/// Gated `Trial\PreGspStageD` hook: loads the staged container, decodes the PMU
/// LS layout and allocates the DMA-backed instance/surface range, then reads
/// `0x627108` and stages the six-client PMU ACR shadow. Logs `PreGspPmu`
/// (`[instance, surface, image_bytes | boot_vector<<32]`) and `PreGspPmuAcr`
/// (`[primary, shadow, total_bytes | clients<<32]`), or failure tags (0 load,
/// 1 parse, 3 preparation `[code, detail, 0]`). No register write, DMA transfer
/// or PMU start occurs; StartDevice stays Code 43.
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
    match stage_d_prepare(&pack, identity.boot_id.chip_id) {
        Ok(prepared) => {
            let bytes_and_boot = u64::from(prepared.plan.image_bytes)
                | (u64::from(prepared.plan.inputs.boot_vector) << 32);
            klog::record(
                b"PreGspPmu",
                2,
                prepared.plan.framebuffer.instance,
                prepared.plan.framebuffer.surface,
                bytes_and_boot,
            );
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
    match stage_d_pmu_acr_prepare(bar0, &pack, identity.boot_id.chip_id, &config) {
        Ok(prepared) => {
            let total_and_clients =
                u64::from(prepared.total_bytes) | ((prepared.clients as u64) << 32);
            klog::record(
                b"PreGspPmuAcr",
                2,
                prepared.primary.phys_addr(),
                prepared.shadow.phys_addr(),
                total_and_clients,
            );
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

/// Allocates the DMA regions and composes the Stage C image set from `pack`.
/// Only reads BAR0 (two ACR fuse reads via `bar0` and the caller-read config).
/// No register write, PRAMIN upload or Falcon start is issued.
#[inline(never)]
pub(crate) fn stage_c_prepare(
    bar0: &mut MappedBar0,
    pack: &Pack<'_>,
    chip_id: u32,
    config: &PreGspConfig,
) -> Result<StageCPrepared, StageCError> {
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
    let mut wpr_primary = unsafe { AlignedDma::alloc(allocation_bytes, alignment, FB_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 4))?;
    let wpr_shadow = unsafe { AlignedDma::alloc(allocation_bytes, alignment, FB_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 5))?;

    // Compose the real image at the granted primary physical address.
    wpr_inputs.region_base = wpr_primary.phys_addr();
    let (got_request, wpr_total_bytes, wpr_clients) = wpr_compose_at(
        pack,
        &wpr_inputs,
        workspace,
        scratch.as_mut_slice(),
        &mut wpr_primary.as_mut_slice()[..logical_bytes],
    )?;
    if got_request != request || wpr_total_bytes != request.logical_bytes {
        return Err(StageCError::new(ERR_WPR, 17));
    }
    let region = WprRegion {
        primary: wpr_primary.phys_addr(),
        shadow: wpr_shadow.phys_addr(),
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

    // SEC2 address space: six 4 KiB pages plus the page-aligned HS image.
    let mut pages = unsafe { AlignedDma::alloc(STORAGE_BYTES, 4096, FB_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 8))?;
    let hs_bytes = acr_image_bytes
        .checked_next_multiple_of(4096)
        .ok_or(StageCError::new(ERR_MAPPING, 4))?;
    let hs_image = unsafe { AlignedDma::alloc(hs_bytes, 4096, FB_MAX_PHYS) }
        .ok_or(StageCError::new(ERR_ALLOC, 9))?;
    let page_addresses = core::array::from_fn(|i| pages.phys_addr() + (i as u64) * 4096);
    let mapping = Mapping::new(page_addresses, hs_image.phys_addr(), acr_image_bytes as u32)
        .map_err(|_| StageCError::new(ERR_MAPPING, 1))?;
    mapping
        .prepare(pages.as_mut_slice())
        .map_err(|_| StageCError::new(ERR_MAPPING, 2))?;
    let descriptor = mapping
        .dma_descriptor(acr_layout)
        .map_err(|_| StageCError::new(ERR_MAPPING, 3))?;

    Ok(StageCPrepared {
        wpr_region: region,
        wpr_total_bytes,
        wpr_clients,
        acr_layout,
        acr_image_bytes,
        loader_entry,
        loader_bytes,
        mapping,
        descriptor,
        wpr_primary,
        wpr_shadow,
        acr,
        loader,
        pages,
        hs_image,
    })
}

/// Uploads the prepared WPR primary/shadow, ACR HS image and SEC2 page tables
/// through the PRAMIN window. Writes framebuffer memory only; no Falcon is
/// started and no WPR1/engine register is programmed.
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
            wpr: prepared.wpr_primary.as_mut_slice(),
            logical_bytes: prepared.wpr_total_bytes,
            pages,
        },
    )
    .map_err(|error| StageCError::new(ERR_UPLOAD, upload_error_detail(error)))
}

/// StartDevice hook for the Stage C preparation. Called only when
/// `Trial\PreGspStageC` is present; logs `PreGspStageC` with a result code,
/// WPR addresses and total/clients (success) or error code/detail (failure).
/// When `upload` is true (`Trial\PreGspStageCUpload` also present), the prepared
/// images are uploaded through the PRAMIN window and `PreGspUpload` is logged.
/// No register write occurs unless `upload` is true; no Falcon start occurs at
/// all and the returned StartDevice status stays Code 43.
///
/// # Safety
/// Must be called at `PASSIVE_LEVEL` from StartDevice with a live BAR0 mapping.
#[inline(never)]
pub(crate) unsafe fn run_stage_c_entry(
    identity: &ProbedIdentity,
    bar0: &mut MappedBar0,
    upload: bool,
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
    match stage_c_prepare(bar0, &pack, identity.boot_id.chip_id, &config) {
        Ok(mut prepared) => {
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
                match stage_c_upload(&mut prepared, bar0) {
                    Ok(()) => klog::record(
                        b"PreGspUpload",
                        1,
                        region.primary,
                        region.shadow,
                        u64::from(prepared.wpr_total_bytes),
                    ),
                    Err(error) => klog::record(
                        b"PreGspUpload",
                        0,
                        u64::from(error.code),
                        u64::from(error.detail),
                        0,
                    ),
                }
            }
            drop(prepared);
        }
        Err(error) => {
            klog::record(
                b"PreGspStageC",
                3,
                u64::from(error.code),
                u64::from(error.detail),
                0,
            );
        }
    }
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
    wddm_plan::plan(&probe, bar1_bytes, reserved_bytes).map_err(|error| {
        StageCError::new(
            ERR_WDDM,
            match error {
                wddm_plan::Error::VramUnknown => 1,
                wddm_plan::Error::Bar1Missing => 2,
                wddm_plan::Error::VramTooSmall => 3,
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
