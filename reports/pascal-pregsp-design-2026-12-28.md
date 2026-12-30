# Pascal GP10x pre-GSP StartDevice: stage design and wiring (GP107M target)

28 December 2026. Branch `feat/gp107-pregsp` (base `686031c`), companion to
[`gp107-pregsp-plan-2026-12-28.md`](gp107-pregsp-plan-2026-12-28.md). Hardware target:
Lenovo Thunderbolt 3 Graphics Dock, GeForce GTX 1050 Mobile (GP107M, `10de:1c8d`,
`PMC_BOOT_42` chip ID `0x137`, 4 GiB GDDR5). Upstream issue: `nvdriver/nvdriver-windows#86`.

**Evidence categories:** `[A]` static reading of the Linux `nvdriver` reference and this
tree's ports; `[V]` offline tests / build gate; no `[O]`, VM or `[H]` run exists for this
design yet. No proprietary binary or firmware blob is in the repository; the staged
container comes from the user's own 582.78 `nvlddmkm.sys` at runtime
(`tools/stage_pascal_firmware.py`).

## 1. What this change wires (and what it deliberately does not)

`start_gate::start_device_gate(family, chip_id)` now returns `StartGate::PreGspBoot` for GP10x
Pascal (`0x132` GP102, `0x134` GP104, `0x136` GP106, `0x137` GP107, `0x138` GP108). GP100
(`0x130`, separate PMU firmware), Maxwell and Volta stay `Unsupported(NoPreGspStartPath)` at
the gate, with the same `StartUnsup` + `PreGspProbe` logs as before; GSP-era families stay
`Unsupported(NoGspBootPath)`; Blackwell2 is unchanged (`LiveGspBoot`).

`kernel-wddm/src/dxgk.rs::start_runtime` sends every gate-admitted Pascal part into
`nv_win_core::gpu::pre_gsp::start::attempt_start` (`src/nvidia/src/gpu/pre_gsp/start.rs`):

1. **Card probe** (`PreGspProbe` two lines): the same ten read-only BAR0 registers as the
   refusal path (`PreGspStateProbe`, shared borrow of `MappedBar0`; zero writes).
   `NotPosted` (VBIOS devinit bit clear in `NV_PTOP_SCRATCH0` `0x2240c` bit 1) stops here.
   The four configuration inputs are then read read-only and logged as `PreGspCfg`:
   `0x10ac08` (debug/fuse word), `0x10a108` (PMU hwcfg), `0x87108` (SEC2 hwcfg) and
   `0x21644` (NVDEC select). An all-ones/`0xbadf....` answer from the first three stops
   with `InputsUnreadable(register)` (code 7); `0x21644` is optional because the four-client
   image is valid without NVDEC (`Inputs` probe stage = 3).
2. **Firmware** (`PreGspFw` klog record, plus `PreGspStop` on failure): PASSIVE-level
   `firmware::load_driver_store_pascal_fw()` reads `\SystemRoot\System32\drivers\pascal_gp10x.bin`,
   then `firmware_pack::Pack::parse` validates the `NVRSFW01` structure and
   `Pack::validate_for_chip(chip_id)` checks the required roles: all 22 GP10x roles for every
   GP10x chip, plus the 21 GP102 roles for GP102. A missing file, parse error or missing role
   stops with its code/name in `PreGspStop`.
3. **Hardware boot**: not wired yet. The attempt stops at `HardwareBootNotWired` and returns
   the same `STATUS_NOT_SUPPORTED` (Code 43) as the old refusal. `finish_start` -> `stop_runtime`
   unwinds BAR0/adapter state; no GSP command, FLR/SBR, WPR lock or register write runs.

The logs give the first VM run a complete record of where a card stops (`PreGspProbe`,
`PreGspFw`, `PreGspStop` with chip ID, stage, reason code, detail). This is a fail-closed
preflight, not a working Pascal adapter: no WDDM adapter is published.

## 2. Firmware role map (`pascal_gp10x.bin`, 43 records)

| Stage | Roles (`firmware_pack.rs`) | Linux reference use |
| --- | --- | --- |
| SEC2 HS bootloader | `Gp102Role::AcrBlCode` / `AcrBlHeader` (bundle `0x11401d8`), `Gp10xRole::AcrLoadImage/Layout/SigProd/SigDebug/PatchLocation/PatchIndex` (bundle `0x1143150`) | `gp107_firmware::prepare_image` (`acr/ucode_load`, `acr/bl`), `gp107_acr::parse_stock_load` / `prepare_load` |
| WPR shadow (FECS/GPCCS/SEC2/DPU/NVDEC) | `Gp10xRole::Sec2LsImage/Desc/Sig` (`0x1153af0`/`0x1153b08`/`0x1153b20`), `DpuLsImage/Desc/Sig`, `NvdecLsImage/Desc/Sig`, `PmuHsBlHeader/Code` | `gp107_wpr::compose` / `compose_pmu_clients`, `gp107_firmware::compose_full_pmu` |
| PMU LS | `Gp10xRole::PmuLsLayout` (`0x114f680`), `PmuLsImage` (`0x114f698`), `PmuLsSig` (`0x114b120`) | `gp107_pmu.rs` PMU start/shutdown, `pmu_ls_start`, `pmu_surface_size`, `pmu_fbq` |
| ACR unload | `Gp10xRole::AcrUnloadBlHeader/Code` (bundle `0x11432e0`), `Gp102Role::AcrUnloadImage/Layout/SigProd/SigDebug/PatchLocation/PatchIndex` | `gp107_acr::prepare_unload`, `acr_unload` |
| GR (GP102 pack records; validated for GP10x Stage E) | `Gp102Role::GrNetlist`, `FecsBl/BlDesc/Sig`, `GpccsBl/BlDesc/Sig` | `gr_plan`/`gr_boot`, `gp104_gr_boot`, `gp106_gr_init` |
| Scrubber (GP102 pack, later) | `Gp102Role::ScrubberImage/Layout/Patch*/Sig*` | VPR scrubber (needed only once VPR/display path exists) |

`Pack::validate_for_chip(0x137)` therefore requires the 22 GP10x roles and accepts a
container without the GP102 pack; GP102 (`0x132`) requires both sets. The 582.78 staging tool
writes all 43 roles today.

## 3. Real hardware boot stages still to implement

Linux references: `nvdriver/nvdriver` master `adapter_start.rs::boot_maxwell_pascal_pre_gsp_inner`
and the `gp107-laptop` branch (`src/nvidia/kernel/gp107_firmware.rs`, `gp107_pmu.rs`;
`src/nvidia/src/gpu/gp107_acr.rs`, `gp107_wpr.rs`, `gp107_sec2.rs`, `gp107_pmu_init.rs`,
`gp107_gr.rs`). The ports already in this repository (tests/offline only) are the parts to
compose; none are called from StartDevice yet.

### Stage A - card state, devinit, MC
- Precondition already checked: `NV_PTOP_SCRATCH0` devinit bit (`0x2240c` bit 1) must be set.
  Stock/OVMF POST leaves it set on a warm PCI function; the probe on the dock GPU is the
  first live datum to collect. Cold cards need devinit; existing offline ports:
  `gpu/vbios_devinit.rs`, `gpu/vbios_devinit/`, `gpu/gp100_cold_post.rs`,
  `gpu/gp100_cold_devinit.rs`, `gpu/gp100_vbios_devinit.rs`. A cold (un-POSTed) card must
  fail closed (`NotPosted`) until a validated devinit sequence exists.
- MC reset/enable (OBJMC: `PMC_ENABLE` mask per engine) follows stock's GP10x order; the
  toy `pre_gsp/mc.rs` is only a fixture and must not be wired to hardware.

### Stage B - WPR layout and bus-master resources
Linux GP107 reserves (see `gp107_firmware.rs` constants): WPR shadow/load region `0x40000`
bytes (`REGION_BYTES`, 128 KiB aligned), ACR unload region sized by `AcrFirmware::image_size()`,
PMU region `0x100000` bytes, plus a protected address (PMU framebuffer/instance area) and
the ACR-owned pages; all addresses must avoid the protected/VGA/ROM/InfoROM ranges from the
probe (`wpr_bounds` reads `0x100cd4` after selector writes on Linux; Windows currently reads
only the current selector). WPR1 locking uses `NV_PFB_PRI_MMU_WPR1_ADDR_LO/HI`
(`0x1fa820`/`0x1fa824`) and must be cleared by ACR unload in the rollback path.
- Frame-buffer/instance allocations: SEC2 needs an instance block, root/directory/page
  tables and a mapped HS image (`gp106_sec2_run::Services::create_space/map_image` in this
  tree; `gp107_firmware.rs::instance_image`, `gp107_sec2`); PMU needs its own instance
  pages and `0x400_0000`-style surface (`gp104_pmu_init::Framebuffer::place`,
  `pmu_surface_size`).
- Transfers: `gp106_upload` (PRAMIN window copy) and the BAR2 windows
  (`acr_load_bar2`, `mmu/bar2_setup`, `mmu/gp106_bar2_tables`). Windows needs the real
  DMA/IOMMU services (non-paged pool, MDL/physical
  addresses, WDDM DMA adapter or `MmAllocateContiguousMemory` equivalent) and BAR1/BAR2 map
  access; `kernel-wddm` already owns BAR0/BAR1/BAR2 mapped ranges from StartDevice and has
  DMA/MDL modules (`kernel-wddm/src/dma*.rs`, `bar1.rs`).
- Windows unwind rule: every partial allocation (WPR, instance pages, command buffers) is
  tracked and freed in the error path; `finish_start` -> `stop_runtime` is the single
  failed-start unwind. Never require a reboot to recover from a failed StartDevice.

**Offline groundwork landed (`src/nvidia/src/gpu/pre_gsp/pascal_images.rs`, `[V]`):**
host-side composition from the staged 43-role container using the existing
`gp106_acr` / `gp106_wpr` / `wpr_blob` ports. `sizes(pack)` returns the required caller
buffer sizes and requires all 22 GP10x roles plus `Gp102Role::AcrBlCode`/`AcrBlHeader`
(the tagged `0x11401d8` SEC2 loader pair, which the staging tool takes from
`gp102-r580-l2`). `compose` produces, into caller-owned buffers and without any register
write:

- ACR HS load image via `gp106_acr::prepare` (two `0x10ac08` fuse reads through the
  caller's `RegisterIo`) followed by `gp106_acr::patch_wpr` with the final primary/shadow
  region (`allocation_bytes`, attributes from the WPR request);
- SEC2 HS bootloader via `gp106_acr::prepare_loader`;
- PMU + SEC2 WPR shadow via `gp106_wpr::request` + `gp106_wpr::compose_into`.

Measured on the real 582.78 container (`NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`,
debug word `0` and `1<<20`, `hwcfg` `0x400e0100`/`0x20420100`): ACR image 17,152 bytes,
layout `[0, 256, 11008, 4096, 1, 256, 10752, 256, 0]`; SEC2 loader 512 bytes, entry
`0xfd`; WPR request logical `0x82000`, allocation `0xa0000`, alignment `0x20000`,
attributes `[12, 12]`, total `0x82000`, clients PMU (`0`) and SEC2 (`7`).

`wpr_blob::Firmware::Gp102` adds the GP102/GP10x record table for the staged container
(`gp102-gr` netlist/FECS/GPCCS records plus the shared GP10x NVDEC/PMU/SEC2 records), so
`wpr_blob::compose` now builds the full five-client WPR shadow from `pascal_gp10x.bin`:
NVDEC (`0x11471c0`/`0x1147190`/`0x11475f8`), GPCCS (`0x114a478`/`0x114a568`/`0x1149c98`),
FECS (`0x11492f0`/`0x11493f8`/`0x1148ae0`), PMU (`0x114f698`/`0x114f680`/`0x114b120`) and
SEC2 (`0x1153af0`/`0x1153b08`/`0x1153b20`). Measured with the real container for debug
word `0` and `1<<20`, `hwcfg` `0x400e0100`/`0x20420100`, region base `0x17fe00000`:
five clients → `0xc6000` logical bytes, `0xe0000` allocation, `0x20000` alignment; without
NVDEC → four clients (`GPCCS`, `FECS`, `PMU`, `SEC2`), `0x8d000` / `0xa0000`. The alternate
NVDEC record selection (`0x21644` bit 0 clear) is refused as
`Unsupported::NvdecAlternateRecords` because the container does not carry those records.
This five-client set has no DPU; GP107's display processor is a separate auxiliary client of
the PMU ACR task. Hardware `hwcfg` values must be read from `0x10a108`/`0x87108` on the live
card; the composed image contents do not depend on the WPR1/protected-range reads that remain
Stage A/B work.

**GP107 six-client PMU ACR shadow (`wpr_blob::Firmware::Gp107`, `stage_gp107`, `[V]` 2026-12-29):**
ported from the Linux GP107 reference (`gp107_wpr::compose_pmu_clients`): the `Gp102` records
plus the display-processor client from the shared container — `DpuLsDesc` `0x114c290`
(layout length `0x294`, version word at `+8` must be `4`), `DpuLsImage` `0x114c278`
(72,960 decoded bytes), `DpuLsSig` `0x1147a60` (Falcon 1). With NVDEC registered the client
order is NVDEC (4), GPCCS (3), FECS (2), DPU (1), PMU (0), SEC2 (7); the DPU is a packed
monolithic image with lazy-bootstrap policy (owner Seven, `falcon_3a2` set, PMU is the only
non-lazy client), `dma_context = 0`, `required = false`, and DMEM arguments at
`dmem_bytes(dpu_hwcfg) - 0x20` (`_nv051216rm`, e.g. `0xffe0` for `dpu_hwcfg = 0x400e_0100`
read from register `0x627108` on GP107). The DPU is dropped when NVDEC is not registered
(four-client compute image GPCCS/FECS/PMU/SEC2, `0xc0000`), and the alternate NVDEC
selection stays refused (`Unsupported::NvdecAlternateRecords`). Region rounding for
`Firmware::Gp107` follows `WPR_ALIGNMENT = 0x40000` in the reference instead of the generic
LSF 4 KiB/`0x20000` request: the six-client image is `0x100000` logical = allocation bytes,
`0x40000` alignment, attributes `[12, 12]`, matching the reference
`PMU_REGION_BYTES = 0x100000` and ACR `prepare_load` 256 KiB shadow/protected alignment.
Measured on the real 582.78 container: six clients, total `0x100000`, DPU LSB `0x44800`,
image `0x45000`, boot descriptor `0x56d00`, boot descriptor `argc = 1` and `argv = 0xffe0`;
client LSBs `0x300` (NVDEC), `0x39300` (GPCCS), `0x3df00` (FECS), `0x44800` (DPU),
`0x56e00` (PMU), `0xa0600` (SEC2). `stage_gp107` reserves both `0x100000` regions from
`mmu::placement::InternalHeap` at `0x40000` alignment, composes at the granted primary
address, rolls back on `NoSpace`, and release returns the free range. The real runtime PMU
ACR still needs an input adapter (read `dpu_hwcfg` from `0x627108`, reserve `0x100000`
aligned regions, stage the 6-client shadow, and issue the ACR load); the scaffold performs no
hardware writes.

**Region staging (`wpr_blob::stage_gp102`, `[V]`):** the GP104 staging path is generalized
to `StagedRegions` (`Gp104Regions` / `Gp102Regions` aliases). `stage_gp102` reserves the
primary and shadow WPR allocations from the caller's `mmu::placement::InternalHeap` at the
request's `0xe0000` allocation and `0x20000` alignment, composes the five-client image (or
four without NVDEC) at the granted primary address, and releases both grants if
composition fails (`NoSpace` leaves the heap unchanged). On the real container, staging at
primary `0x1defe0000` grants `0x1defe0000` / `0x1def00000`; release returns the free range
`0x1def00000..0x1df0c0000`, and the four-client case grants `0x1defe0000` / `0x1def40000`
with a `0xa0000` region. DPU stays outside the five-client `Gp102` image set; the separate
six-client GP107 PMU ACR shadow is composed by `Firmware::Gp107` / `stage_gp107` (above).

**Stage C upload glue verified offline (`pascal_images::tests::staged_container_images_pass_stage_c_pramin_upload_with_mock_memory`, `[V]`):**
on the real container this chains `wpr_blob::stage_gp102` (five-client WPR primary/shadow
grants), `gp106_acr::prepare` + `patch_wpr` (ACR HS image, two fuse reads) and
`prepare_loader`, the SEC2 `Mapping` (six page-table pages + HS image, `prepare` and
`dma_descriptor`), and `gp106_upload::upload` through `pramin::Window` into the shared
mock framebuffer/register service (`tests/gp106-runtime/pramin.rs`). It asserts the
primary/shadow regions hold the composed 0xc6000 bytes, the HS image and all six page
tables land at their mapping addresses, the descriptor has the `0x20 == 1` runner
precondition, and region release returns the heap. The same real values then run through
`gp106_sec2_run::run` with the mock Bus
(`gp106_sec2_run_tests::staged_gp10x_container_runs_mapped_sec2_hs_runner_with_mock_bus`):
the success case creates/maps/binds/loads/starts/halts and retires every resource, restores
the saved IRQ mask (`BASE+4 = 0x200`), writes `boot0` to `BASE+0x84`; a second submission on
the spent state is refused without IO; a `map_image` failure keeps instance/space/pinned
ownership and `State::finish` retires it. The real kernel still needs the BAR0/PRAMIN
register adapter, real non-paged/DMA allocations and the `gp106_sec2_run` service
implementations before this path may write hardware.

### Stage C - SEC2/ACR (signed HS ucode)
1. Compose the WPR shadow image in host memory from the role records (existing offline
   composer: `gp106_wpr.rs` + `wpr_blob.rs` + `lsf_*`/`firmware_unpack`; GP107-specific
   client set from `gp107_wpr`).
2. Allocate and populate FB regions; lock WPR1; fill the HS ACR load image with
   `acr_image`/`gp107_acr`-equivalent preparation using the prod/debug signature selected by
   the fuse/debug word (`gp106_acr::Image`).
3. Reset SEC2, bind its instance block, load the HS bootloader into IMEM
   (`gp106_sec2_boot`, `gp106_sec2_run`, `gp106_sec2_control`), start it, and poll mailbox 0
   for the 4 s HS halt budget using the real kernel microsecond clock and pause (the toy
   `pre_gsp/falcon.rs` timeout behaviour is covered by `bdf874a`; do not busy-wait at
   DISPATCH_LEVEL).
4. Check mailbox 0 == 0 (`gp106_sec2_run` reply handling; non-zero is a failure without
   retry loops). Later teardown must run the ACR unload image on PMU/SEC2 to clear WPR1
   (`acr_unload.rs`, `pmu_unload.rs`).

**Kernel adapters landed (`kernel-wddm/src/pci.rs`, `kernel-wddm/src/pregsp.rs`, `[V]`):**
`MappedBar0` now implements `RegisterIo` (range-checked fallible reads/writes, out-of-range
`NV_ERR_INVALID_ARGUMENT`). `pregsp::AlignedDma` wraps `DmaAllocation` (`MmAllocateContiguousMemorySpecifyCache`
+ `MmGetPhysicalAddress`) and aligns a sub-range inside a contiguous DMA allocation via the
pure `align_within` helper (WPR primary/shadow at the request's 128 KiB alignment below
`1<<37`). `pregsp::stage_c_prepare` allocates all buffers in DMA memory (`WprFirmware::Gp102`
compose request temp -> exact primary/shadow, ACR HS image, SEC2 loader, 6 page-table pages,
page-aligned HS image, workspace in zeroed pool-backed memory), reads the ACR fuse through
`MappedBar0`'s `RegisterIo`, composes five clients at the granted primary address, patches
the HS image, builds the SEC2 `Mapping` page tables and descriptor and validates the loader
with `gp106_sec2_boot::Loader::new`. It performs no register write, PRAMIN upload or Falcon
start. StartDevice calls `run_stage_c_entry` only when the `Trial\PreGspStageC` value is
present (absent on an installed system); it logs `PreGspStageC` (result code, primary/shadow
physical addresses, total bytes/clients, or error code/detail) and frees every allocation
before returning. Host-mock tests (`tests/miniport/pregsp.rs`) cover `RegisterIo` round-trip
and bounds, `align_within`, `AlignedDma` alignment/distinctness/pool balance, and full
preparation on the real 582.78 container: WPR `0xe0000` region at 128 KiB-aligned distinct
addresses, 5 clients / `0xc6000` bytes, ACR 17,152 bytes, loader 512 bytes / entry `0xfd`,
descriptor `0x20 == 1`, six page addresses, no overlapping spans, heap/pool returned.

**Gated Stage C upload and kernel Stage D/F adapters landed (`kernel-wddm/src/pregsp.rs`,
`kernel-wddm/src/dxgk.rs`, `tests/miniport/pregsp.rs`, `[V]` 2026-12-29):**
`pregsp::stage_c_upload(prepared, bar0)` drives `gp106_upload::upload` through a
`pramin::Window` with the prepared WPR/ACR/SEC2 buffers and logs `PreGspUpload`
`[1, primary_bytes, shadow_bytes, total]` on success or `[0, code, detail, 0]` on failure
(`ERR_UPLOAD = 9` maps `pramin`/upload errors). It is gated in StartDevice by
`Trial\PreGspStageC` plus `Trial\PreGspStageCUpload`; with the upload gate absent the
preparation path stays read-only, and with it present the path only writes PRAMIN-visible
framebuffer memory (no Falcon start, no WPR1/FB register writes). The host-mock test
`stage_c_upload_runs_through_pramin_window_on_host_mock` uses an 8 MiB synthetic flat BAR0
mapping with distinct physical DMA addresses and the real container: upload succeeds,
WPR total stays `0xc6000`, and dropping the prepared set returns the pool balance.

Stage D kernel adapter: `pregsp::stage_d_prepare(pack, chip_id)` validates the role set,
allocates a zeroed contiguous DMA range (`INSTANCE_BYTES + 4096-aligned SURFACE_BYTES`,
`0x20f000` bytes) for the PMU instance/surface, allocates scratch + workspace, and calls
`pre_gsp::pmu_plan::plan` with the DMA base/limit and default board flags. It checks the
returned framebuffer ends exactly at the DMA range end, so `plan.inputs.instance_address` /
`surface_address` / `surface_bytes` refer to live DMA memory; no register or DMA transfer is
issued. `pre_gsp/pmu_instance.rs` builds the GP107 GP100 small-page instance image into the
first seven pages (`instance` block + root + three directories + two PTE leaf tables; root
pointer at `0x200`, GP107 `VA_LIMIT = 0x23ff_ffff` at `0x208`, PTE directory entries at
`0x4208`/`0x4218` for region index `0x20`, 520 4 KiB PTEs for the `0x207a00` surface starting
at 4 KiB page 5; the remaining `0x208000` bytes of the buffer stay zero). The same builder is
used by the kernel `PmuIo` adapter below. `stage_d_prepare_places_pmu_layout_with_kernel_dma`
covers the real container (`0x20f000` buffer, 4 KiB-aligned instance, `+0x7000` surface,
`+0x20f000` end, boot vector `0x5e00`, OS word `0x0249_8436`, image 300,288 B, loader
255/300,032 B, sig v2, instance table bytes checked against `pmu_instance::build_gp107`,
surface zeroed, pool balanced). `run_stage_d_entry(identity, bar0)` is the StartDevice
diagnostic hook behind `Trial\PreGspStageD`: it loads/parses the container, calls
`stage_d_prepare`, logs `PreGspPmu` tag 2 `[instance_address, surface_address, image_bytes |
boot_vector << 32]` (or tag 3 `[code, detail, 0]`; tag 0 load status / tag 1 parse error),
then reads `0x627108` (read-only), checks it is readable (not all-ones or `0xbadf..`), requires
GP107 die id `0x137`, allocates two `0x40000`-aligned DMA regions (`0x100000`/`0xc0000`
depending on NVDEC select) and composes the six-client GP107 PMU ACR shadow via
`pre_gsp::pmu_acr::compose`, logging `PreGspPmuAcr` tag 2 `[primary, shadow, total_bytes |
clients << 32]` or tag 3 `[code, detail, 0]`. Allocations drop before return; still Code 43,
no writes.

**PMU ACR input adapter (`pre_gsp/pmu_acr.rs`, `[V]`):** `REG_DPU_HWCFG_627108 = 0x627108`,
`GP107_CHIP_ID = 0x137`, `FULL_REGION_BYTES = 0x100000`, `COMPUTE_REGION_BYTES = 0xc0000`,
`REGION_ALIGNMENT = 0x40000`; `inputs()` turns `PreGspConfig` + `dpu_hwcfg` into
`wpr_blob::Inputs` (NVDEC select bit -> `Some(1)`/`None`), `check_region(shadow, protected,
size)` reproduces the GP107 ACR descriptor constraints (size != 0, shadow/protected/size
`0x40000`-aligned, `protected = shadow + size`, `(protected + size) >> 8 <= u32::MAX`), and
`compose()` checks the composed request is exactly the expected GP107 region
(`0x100000`/`0x40000`/attrs `[12,12]`, six clients; `0xc0000`, four clients without NVDEC).
The real-container test covers both modes plus misaligned/short-buffer refusals.

**Gated SEC2 HS runner + Stage D PMU start wiring (`kernel-wddm/src/sec2.rs`,
`kernel-wddm/src/pregsp.rs`, `[V]` 2026-12-29):** `KernelSec2Io<'a, R: RegisterIo>`
implements the runner's `RegisterIo`, `gp106_sec2_control::Io` (QPC deadlines, 4 s budget,
`delay_us` via `KeStallExecutionProcessor`), `gp106_sec2_tlb::Io` (flush/invalidate timer,
thread-timeout reset, idle timeout diagnostic), `control::Retire` (idempotent ownership
stage transitions) and `gp106_sec2_run::Services`. `create_space` records the instance/space/
pinned stages already owned by Stage C; `map_image` requires the uploaded flag and runs
`gp106_sec2_tlb::publish` (framebuffer flush, PDB invalidate at `mapping.address(1)`, flush);
`Service`/`Executed` statuses are kept distinct. `run_stage_c_runner` reads `PMC_BOOT_0`
(register 0) and the PTOP/FIFO SEC2 inputs (`gp106_sec2_inputs::read`), builds
`boot::Loader` from the prepared loader bytes, runs `gp106_sec2_run::run`, always calls
`State::finish`, and marks `Sec2Receipt.verified` only when run and finish both return OK,
`state.completion == Some(OK)`, the IRQ mask was restored and every resource retired.
`run_stage_c_entry` gates this behind `Trial\PreGspStageC` + `PreGspStageCUpload` +
`PreGspStageCRun`, logging `PreGspSec2` tag 1 `[run_status, finish_status, saved_irq |
word_582<<32 | verified<<63]` (or tag 2/tag 0 style failures as `[0, ERR_SEC2, detail,
0]`). `run_stage_d_pmu_start` is called only when `Trial\PreGspStageDRun` is present **and**
the SEC2 receipt is verified (`PreGspPmuStart` `[1, falcon_value, cpu_frequency_hz, 0]`
or `[0, code, detail, 0]`; without a verified receipt it logs `[0, 13, 1, 0]` and does not
touch the PMU). It allocates the Stage D plan/tables and drives `gp104_pmu_init::start`
through `pmu::PmuIo` with a `Transport::for_pascal` stored in a contiguous pool allocation
(not the kernel stack; `run_stage_c_entry` likewise places the 600-byte `StageCPrepared`
in pool memory via `stage_c_prepare_into`). Host tests in `tests/miniport/sec2.rs` run the
full `gp106_sec2_run::run` success flow on a simulated register bus (reset, bind, PDB
publish, loader, start, halt, IRQ restore, retirement), the unuploaded-mapping refusal with
`State::finish` recovery, direct service/retire contract and failing-register error mapping.
**Real VRAM/FB ownership landed (`kernel-wddm/src/fb.rs`, `pregsp.rs`, `[V]` 2026-12-29):**
`FbOwner::discover` runs the core `vram::Probe::discover` sequence through the `RegisterIo`
BAR0 backend (reversible writes of the VPR/WPR selector registers `0x100cd0`/`0x100cd4`,
restored before return; a failed probe attempts recovery and reports `Probe` vs
`Recovery` distinctly) and builds `mmu::gp106_bootstrap::Heap<8>` over usable VRAM minus
the VGA range (`0x40000`) and both discovered WPR-protected ranges. `FbAllocation` tokens
expose only the VRAM `address`/`bytes` and must be released through the same owner;
`FbOwner::release` is idempotent and leaves a failed release retained. Stage C now allocates
real VRAM leases for WPR primary/shadow (`0xe0000`/`0x20000` for the GP10x five-client
image), the six SEC2 page-table pages (`0x6000`) and the page-aligned HS image
(`0x5000`), composes the image into a CPU staging buffer with `region_base =
primary.address()`, patches the ACR image with the VRAM WPR addresses, builds the
`Mapping`/descriptor from the VRAM page addresses, and uploads the CPU copies to those VRAM
addresses through PRAMIN (`gp106_upload::upload`). On failure every lease acquired so far
is released; `StageCPrepared::release_vram(&mut FbOwner)` releases the four leases on
completion (host tests verify free-range equality before/after and every span avoiding the
VGA/WPR ranges, alignment and non-overlap). Stage D `stage_d_prepare` allocates the PMU
instance/surface (`0x20f000`) as a real VRAM lease and keeps only the seven-page instance
image in a CPU table buffer (built by `pmu_instance::build_gp107`); the `PmuIo`/PRAMIN
transfer path writes the tables and surface address into that VRAM range, and
`pmu_start_with` zeroes the `0x20f000` VRAM range through PRAMIN before PMU start.
`stage_d_pmu_acr_prepare` likewise allocates the two `0x100000`/`0x40000`-aligned GP107
PMU ACR shadow leases in VRAM with a CPU image staging buffer. `ERR_FB = 14` reports owner
failures (`PreGspStageC`/`PreGspPmu` failure records). Host tests `tests/miniport/fb.rs`
cover discovery selector restore, heap exclusion of VGA/WPR ranges, aligned allocations
for all five use cases, release/double-release/exhaustion and probe/recovery failures;
`tests/miniport/pregsp.rs` covers Stage C/D/ACR placement, release and low-VRAM failure.
**Live caveat:** the VRAM heap reserves only VGA `0x40000` and discovered WPR protected
ranges — it does not yet reserve display/console/BAR pages beyond that, so the live path
still assumes exclusive framebuffer ownership with the stock driver unbound; the GP107
PTOP/SEC2 input read and PMU start sequence are not hardware-verified; and Stage C/D
gates now perform reversible selector-register writes. `PreGspStageCRun` /
`PreGspStageDRun` remain diagnostic Trial gates only and must not be enabled on this laptop
before hardware test-plan approval.

**Kernel PMU transport adapter (`kernel-wddm/src/pmu.rs`, `[V]`):** `PmuIo<'a, 't, R:
RegisterIo>` owns a `pramin::Window` and references the seven-page instance image; it
implements `pmu_ls_start::Io`, `pmu_fbq::Io`, `RegisterIo` and `gr_level::FuseDiagnostics`
following the Linux GP107 `PmuIo`: `instance_block_init` writes page 0 to
`instance`, `address_space_map(Surface)` writes page 1 (root) to `instance + 0x1000` and
returns `SURFACE_VA = 0x4000000`, `surface_store_address` writes pages 2..7 to
`instance + 0x2000`, flushes (fence, PRAMIN read at `instance + 0x200`, write `BUS_FLUSH
0x70000 = 1`, poll `& 3 == 0`), invalidates the GP100 PDB (`0x100c80` wait `0x00ff0000`,
`0x100cb8`/`0x100cec` = low/high 32 bits of `(instance + 0x1000) >> 8`, `0x100cbc =
0x80000001`, wait `0x100c80 & 0x8000`), stores the surface address at
`surface + 0x10600` and flushes again; `surface_read`/`surface_write` enforce 4-byte
alignment and `SURFACE_BYTES` bounds; deadlines use `KeQueryPerformanceCounter` with the
2 s budget; gating features `0x13`/second return 0 at `PMU_ENGINE` and record only when
enabled; clock/fuse providers call `pmu_level::clock_domain_13_khz`/`fuse_slot_150`;
`interrupt_pass` samples `IRQSTAT` message/halt/external-error bits. Host tests
(`tests/miniport/pmu.rs`) use a simulated PRAMIN register bus and verify page-write ordering
(page 0, then page 1, then pages 2..7), flush/PDB register writes, surface round-trip and
bounds, feature/page-size policies, interrupt status, deadlines, placement validation and
error mapping. The adapter is not yet wired into StartDevice: live PMU transport must wait
until Stage C receipts prove the SEC2/ACR path owns the Falcon.

### Stage D - PMU LS start
1. Build the PMU LS image from `PmuLsLayout/Image/Sig` in the WPR region.
2. Load LS PMU DMEM/surface, start PMU (non-halting start), write the PMU INIT message/queues
   (`pmu_ls_start`, `gp104_pmu_init`, `pmu_fbq`, `pmu_irq_service` in this tree).
3. Wait for the PMU ACK/INIT reply and parse HPQ/LPQ/MSGQ (the toy `pre_gsp/pmu.rs` models the
   39-byte `0x0f` INIT frame only as a fixture). Any missing ACK stops closed.

**Stage D offline glue landed (`pre_gsp/pmu_plan.rs`, `[V]`):** `plan` extracts
`Gp10xRole::PmuLsLayout`/`PmuLsImage`/`PmuLsSig` from the staged container, checks the
signature is Falcon 0, decodes the 940-byte loader layout into caller scratch (parsed with
`lsf_entry::Loader::parse`, bounds checked against the image), places the instance/surface
range with `gp104_pmu_init::Framebuffer::place`, and builds `pmu_ls_start::Inputs` with the
GP107 boot vector `0x5e00`, OS word `0x0249_8436` and caller-supplied board flags. The
env-gated test in `pmu_ls_start_tests` drives the real container plan through
`gp104_pmu_init::start` with a combined `pmu_ls_start::Io` + `pmu_fbq::Io` scripted model:
the PMU load completes, INIT (unit 0x0f, Falcon value `0x1234`) is delivered, the receipt
carries `cpu_frequency_hz = 540_000_000`, `surface_address = 0x400_0000` and
`surface_params = (1 << 29) | surface_bytes`; a firmware-rejected INIT returns
`INVALID_STATE`, marks the transport failed and leaves it not ready. Real container facts:
PMU image 300,288 bytes, bootloader 255 bytes, app 300,032 bytes, signature version 2,
framebuffer `0x100000000` / `0x100007000` / `0x10020f000`. The board flags
(`gcx`, `lpwr_gating`, `buffer`, `second_surface`, GPU fuse bits) still need live/REA
values; the offline baseline uses all-false. Real PMU start still needs the kernel PMU
input adapter and DMA/instance services.

### Stage E - FECS/GPCCS and GR
1. Send signed FECS and GPCCS bootstrap commands through the SEC2 EMEM command/message queue
   (`gp104_sec2.rs`), using the FECS/GPCCS bootloader/descriptor/signature roles.
2. Start FECS/GPCCS, wait for mailbox readiness, query the ten context sizes (main 0x10,
   zcull 0x16, PM 0x25, preemption 0x1a, etc.; `gr_fecs_start.rs`, `gp106_gr_init.rs`,
   `gp104_gr_boot.rs`, `gr_golden.rs`, `gr_netlist.rs`).
3. PGRAPH init: topology, SW non-context lists, golden context; one compute channel ready is
   the first meaningful live milestone. GP107M uses the GP107/GP108 devinit/GR sequence
   (`pre_gsp::vbios_devinit::uses_gp107_sequence`, `ChipId::Gp107` in this tree), not GP102's
   GDDR5X/GR tables.

**Stage E offline glue landed (`pre_gsp/gr_plan.rs`, `[V]`):** `validate_fecs_and_gpccs`
checks the FECS (`0x11492f0/0x11493f8/0x1148ae0`, Falcon 2) and GPCCS
(`0x114a478/0x114a568/0x1149c98`, Falcon 3) bootloader/metadata/signature records;
`parse_netlist` decodes the `Gp102Role::GrNetlist` record (90,504 bytes) through
`firmware_unpack` and parses it with `gp104_gr_boot::NetlistInitLists::parse`. The
env-gated test in `gp104_gr_boot_tests` drives the real netlist through
`gp104_gr_boot::init_gr` and `create_golden` with the mock P4 GR model (`MockP4Gr`):
4 GPCs / 20 TPCs / 8 ROPs, `sw_nonctx` 2,472 B, `sw_bundle_init` 7,680 B, `sw_ctx_load`
6,216 B, `sw_method_init` 12,288 B, golden outcome `(OK, step 7, unload_failed=false)`, and
FECS/GPCCS `wpr_blob` plan assembly was already covered by the Stage B test.
`gr_plan::plan(pack, chip_id)` now also builds the GP10x GR staging plan (GP106-family global
context buffer sizes, 4 KiB instance block, contiguous offsets and GPU staging VAs) and
`kernel-wddm` `stage_e_prepare` / `Trial\PreGspStageE` (`PreGspGr`) decodes the real netlist
into DMA scratch and reserves/releases the GR VRAM leases without any engine register write
(see the engine/FIFO discovery + Stage E paragraph above).

**Stage E FECS/GPCCS start + golden context landed (`pre_gsp/gr_boot.rs`,
`pre_gsp/gr_plan.rs`, `[V]` host-mocked, behind chained `Trial\PreGspStageERun`):**
`gr_plan::plan` appends the two 0x20000 hub MMU debug buffers after the attribute CB
(`mmu_write_offset = 0x22c000`, `mmu_read_offset = 0x24c000`, staging `total_bytes = 0x26c000`)
and a fixed 2 MiB golden MAIN context region (`golden_ctx_bytes = 0x200000` at offset
`0x26c000`, mapped `0x46c000`). Staging and golden/MAIN live in the driver-owned PDE2[3] ->
PDE1[511] subtree at `GR_STAGING_VA_BASE = 0xFF_E020_0000` (PDE0 index 1; golden/MAIN VA
`0xFF_E046_C000`, PDE0 index 2), so the golden image's global-buffer VAs map identically into
every WDDM root. `gr_plan::build_golden_page_tables` writes the 4 KiB instance page (Pascal v2
PDB at `+0x200` pointing at the table block, 49-bit VA limit at `+0x208`) plus a 7-page table
block (PDE3 root -> PDE2[3] -> PDE1[511] -> dual PDE0 slots 1/2/3 small-table halves -> three
small PTE pages) mapping `GR_STAGING_VA_BASE..+0x46c000` to the staging+MAIN VRAM, and writes
the FECS WFI pointer (`0x210/0x214 = (golden_ctx_va & !0xfff) | 4`) and RAMFC target
(`0xac = 0x1_0000`). The upload path writes golden header `+0x1c = 1` at
`instance_fb + golden_ctx_offset()` before FECS golden save. `gr_boot::start_fecs_gpccs`
clears `FECS_CTXSW_CONTROL` bit 31, clears mailbox 0, starts loaded GPCCS then FECS
(CPUCTL or alias), waits for mailbox-0 readiness, rejects mailbox-6 `0x16..=0x18`, pushes the
watchdog (`0x21`, `0x7fffffff`), writes host interrupt enable `0xe0002`, and queries methods
`0x10`/`0x16`/`0x25`/`0x1a` with a `4 KiB..=12 MiB` validation. `run_gr` rejects a FECS MAIN
context size above `main_ctx_capacity` (the fixed 2 MiB golden/MAIN region) with
`RunError::ContextTooLarge` (detail `0x50`) before the golden save. `gr_boot::run_gr` also cycles
GR+PFIFO in `PMC_ENABLE`, programs the hub MMU debug-buffer registers and their
`0x1fac80..` copies to the staging VRAM, runs `gp106_gr_init::init` over `sw_nonctx` (live
GP107 topology, raster/exception setup, FIFO access), then drives
`gp104_gr_boot::create_golden` (bind, init-list replay with global CBs/floorsweep,
golden save, scratch unload, idle) over the mapped instance. `save_mmu_state` /
`restore_gr_state` snapshot and restore `PMC_ENABLE`, the four hub words and four copies,
and reset GR+PFIFO so diagnostic runs stop FECS/GPCCS before releasing VRAM.
`kernel-wddm` adds `GrIo` (BAR0 adapter with latched I/O errors), `stage_e_upload` (DMA
instance+table build, PRAMIN zero/upload of staging+golden+table images, golden header
`+0x1c=1`, posted-write flush),
`stage_e_bringup` (snapshot -> `run_gr` -> unconditional cleanup) and the chained
`Trial\PreGspStageERun` gate in `run_stage_c_entry`: it is reachable only with Stage C +
CUpload + CRun + DRun + Stage E + ERun present, runs after a verified SEC2 receipt and
successful PMU start while the same `FbOwner` still holds the Stage C WPR and Stage D PMU
leases (avoiding reuse of the live PMU surface), and skips the standalone read-only Stage E
hook in that case. `PreGspStageE` alone remains read-only and reserves the mapped `0x46c000`
staging+golden lease plus the separate `0x7000` page-table lease (`PreGspGr` still logs the
staging total `0x26c000`). Logs: `PreGspGrRun` tag 1 success
`[main | zcull<<32, pm | preempt<<32, step | gpc<<8 | tpc<<16 | rop<<24]`, tag 2 golden
failure `[status | step<<32, fecs_mailbox0 | gr_status<<32, unload_failed]`, tag 3 setup/run
error `[17, detail, 0]` (`ERR_GR_RUN = 17`), tag 4 cleanup/restore error `[detail, 0, 0]`
(the leases are not released when cleanup fails). Host tests: core `gr_boot` 5
(mock GP107 sequence, invalid inputs, mailbox-6/size/over-capacity rejection, real-container
netlist, MMU snapshot/restore) + `gr_plan` 4 (including the page-table and golden-MAIN
builders) + `gr_ctx` 2; miniport `pregsp` 11 including the real-container prepare with mapped
golden+MAIN and table leases. Still host-mocked only: execution on a live WDDM channel with
persistent golden/per-channel contexts or silicon validation; the diagnostic cleanup
deliberately resets GR and discards the golden context. `Trial\PreGspStageERun` is not
approved for the dock. Validation: `target\validate-after-pascal-gr-bringup.log` ALL 6/6
gates passed; workspace lib 6128 passed / 164 ignored, miniport 485 passed, `.sys` 832,000
bytes SHA-256 `51df19a0e7bfd68e618f1a877cb5ba70836aac420e33e04bb609de75ac4e7191`, largest
stack 888 B, 0 SIMD.

**Pre-GSP Pascal hardware interrupt path landed (`pre_gsp/intr_plan.rs`,
`kernel-wddm/src/pregsp_intr.rs`, `dxgk.rs`, `[V]` host-mocked, behind
`Trial\PreGspIntr`):** `EnginePlan` now carries `routing: gp102_nonstall::Routing`,
decoded by the new pure `Routing::from_words` from the same PTOP snapshot and the
CE-present mask derived from the discovered rows (GP107 exposes GR bit 12 plus
its present LCEs, e.g. CE0/CE2, not GP102's fixed CE0..CE3). `intr_plan::Table`
builds up to 11 routes (GR0 engine 84, present LCEs 15+i, fixed PMU engine 14
on stall bit 24); all routes map to MSI/MSI-X message/vector 0 matching the INF's
`MessageNumberLimit=1`, and an unowned message number is rejected without touching
BAR0. `intr_plan::enable` RMW-enables GR non-stall (`0x400124` bit 1), each
present CE non-stall (`0x10440c + 0x80*i` bit 1), and the FECS host interrupt
(`0x409c24 |= 0xe0002`), clears stale GR/CE non-stall and FECS host status, sets
the PMC non-stall/stall enables (`0x164`/`0x160`), and writes the XVE single-MSI
re-arm (`0x88704 = 0`) only when the PCI capability chain reports MSI (MSI-X
capability `0x11` takes precedence and needs no XVE write; no MSI/X means none).
Source enables are restored on any pre-enable read/status failure; `disable`
clears PMC enables, the source bits and owned pending status.
`intr_plan::service_top` uses `gp102_nonstall::top` for GR/CE non-stall and the
masked GR stall bit, then decodes and W1C-clears `NV_PGRAPH_INTR` (`0x400100`),
FECS host status (`0x409c18` via `0x409c20`), FECS/GPCCS Falcon
`IRQSTAT & IRQMASK & IRQDEST` (via `IRQSCLR`), and PMU stall bit 24 with the PMU
Falcon pending mask/clear (`0x10a008`/`0x10a018`/`0x10a01c`/`0x10a004`). It
skips MSI re-arm on a checked-read/write/PRI fault, preserves committed
acknowledgements, and re-enables owned stall bits only when the source registers
read clear; otherwise the bits are parked and `rearm_parked` retries them after
`PMC_INTR_STALL` is clear (and `PGRAPH_INTR == 0` for GR stall).
Kernel `pregsp_intr::State` (zero-valid, SynchronizationEvent opened at device
start, atomic live/closed/armed/fired/parked, per-start counters and a capped
64-record top snapshot) and `RawBar0Io` (latches out-of-range/PRI-fault reads).
`pre_gsp_publish` behind `Trial\PreGspIntr` configures the route table from
`plan.routing` and the PCI interrupt capability mode before publication; a
missing GR route fails closed (`PreGspIntrCfg [0, detail, 0, 0]`,
`PreGspPub` code 11). The pre-GSP completion worker arms the hardware under
`DxgkCbSynchronizeExecution` message 0 once access is bound, logs `PreGspIntrEn`
`[1, nonstall_mask, stall_mask, rearm]` or `[0, code, 0, 0]`, retries parked
bits through the synchronized switch, logs `PreGspIntrTop` `[flags, slots |
stuck<<32, pgraph | pgraph_after<<32, parked | foreign<<32]` and
`PreGspIntrSrc` `[fecs_host, fecs_falcon | gpccs_falcon<<32, pmu_status,
pmu_pending]`, and waits on the adapter wake event with the existing 100 us/1 ms
timeout fallback. `dxgk_ddi_interrupt_routine` services live pre-GSP message
numbers and queues the DPC on any claimed event; `dxgk_ddi_dpc_routine` signals
the worker event through `deferred()`. `stop_runtime_for` joins the worker and
masks under the interrupt lock (`close`/`mask_hw`/`disarm`), and
`release_device_info` resets the state. `PreGspIntrCfg` tag 1 logs
`[gr_bit, ce_mask | nonstall<<32, stall | rearm<<32 | vector_mask<<40]`.
Host tests: core `intr_plan` 10 (GP107 route table/message filter, enable/disable
rollback, GR/CE/PGRAPH/FECS/GPCCS/PMU decode and clear, parked rearm, bus-failure
re-arm skip, PTOP words) + `engine_plan` routing assertion; miniport
`pregsp_intr` 4 (capability mode, lifecycle enable/service/deferred/mask,
unmapped fail-closed, no-work deferred), `contracts` ISR/DPC integration, and
`stage_f` tracked-fence wake/completion after hardware GR non-stall + GP_GET
advance. Still host-mocked only: live GP107 delivery and PGRAPH exception
recovery are not silicon-verified; persistent PGRAPH faults remain parked rather
than resetting the channel. `Trial\PreGspIntr` requires `Trial\PreGspPublish` and
is not approved for the dock. Validation: `target\validate-after-pascal-intr.log`
ALL 6/6 gates passed; workspace lib 6138 passed / 164 ignored, miniport 491
passed, `.sys` 839,168 bytes SHA-256
`d50c4cd9884e4b8875337322da5d01919c90bb684847899af85a2a99b5ecd3bc`, largest
stack 888 B, 0 SIMD.

**Persistent GR/golden-context ownership landed (`kernel-wddm/src/stage_f.rs`,
`pregsp.rs`, `dxgk.rs`, `[V]` host-mocked, behind `Trial\PreGspGrOwn` on top of
`Trial\PreGspPublish`):** `PreGspRuntime` gains `GrOwner`: one combined persistent
VRAM lease (`0x46c000` mapped staging+golden+MAIN plus `0x7000` page tables =
`0x473000`, 4 KiB aligned) holding the GR instance/global context buffers/hub MMU
debug buffers followed contiguously by the fixed 2 MiB golden MAIN context region
and the Pascal page-table block, plus the saved `MmuState`, context sizes,
topology and golden step. `pregsp::gr_plan_and_netlist` shares the GP10x
role/FECS/GPCCS/netlist validation and decode with Stage E;
`pregsp::enable_gr_ownership` loads the staged `pascal_gp10x.bin`, reserves the
lease from the published `PreGspRuntime::allocate_vram`, builds and PRAMIN-uploads
the instance, golden/MAIN page tables and header `+0x1c=1` over the combined
zeroed range (posted flush), saves the PMC/hub snapshot, and runs `gr_boot::run_gr`
(GR+PFIFO cycle, hub MMU debug buffers, `gp106_gr_init::init`, GPCCS then FECS
start, context-size/capacity discovery and golden-context creation). On success it
calls `PreGspRuntime::retain_gr` and does **not** call `restore_gr_state`:
FECS/GPCCS and the golden context stay owned until unpublish. On failure it
restores the saved MMU state (resetting GR/PFIFO), releases the lease when cleanup
succeeded, logs `PreGspGrOwn` tag 0 (`ERR_GR_OWN = 18`), optional golden
diagnostics tag 3 and cleanup tag 4, and `pre_gsp_publish` logs `PreGspPub` code
12, unpublishes and returns Code 43 (fail closed). `PreGspRuntime::unpublish`
restores the saved `MmuState` before dropping the owner (cleanup failure logs
`PreGspGrOwn` tag 4). Logs: `PreGspGrOwn` tag 1 `[1, instance_fb, staging_bytes
| table_bytes<<32, golden_step | gpc<<8 | tpc<<16 | rop<<24]` (staging `0x26c000`,
table block `0x7000`), tag 2 `[2, main | zcull<<32, pm | preempt<<32, 0]`, tag 5
`[golden_fb, golden_va, capacity]`, tag 3 `[status | step<<32, fecs_mailbox0 |
gr_status<<32, unload_failed]`, tag 4 `[detail, 0, 0]`, tag 0 `[18, detail, 0,
0]` (a MAIN image over the 2 MiB region reports `RunError::ContextTooLarge` detail
`0x50`; a latched bus failure adds `1 << 31 | (status & 0x7fff)` to the detail). `PreGspGrRun` tag 3 also
carries detail `0x50` for that capacity rejection. Host tests: miniport `stage_f`
retain/unpublish MMU restore and invalid lease release, and env-gated
`pregsp::gr_own_prepare_reserves_combined_lease_and_uploads_tables` (real
container combined lease + PRAMIN upload of instance, golden/MAIN page tables and
`+0x1c` header). Validation: `target\validate-after-pascal-gr-own.log` ALL 6/6
gates passed; workspace lib 6138 passed / 164 ignored, miniport 494 passed, `.sys`
845,824 bytes SHA-256
`7816e4a05250ae1eeb4417b250d7e7b19ade58d608277e99b3618c5b6e4214c5`, largest
stack 888 B, 0 SIMD.

**Per-channel GR MAIN context creation over the persistent golden owner landed
(`src/nvidia/src/gpu/pre_gsp/gr_ctx.rs`, `gr_plan.rs`, `gr_boot.rs`,
`src/nvidia/src/mmu/pascal_wddm.rs`, `kernel-wddm/src/pascal_mmu.rs`,
`stage_f.rs`, `dxgk.rs`, `[V]` host-mocked, behind `Trial\PreGspGrOwn` + `Trial\PreGspPublish`):**
`gr_ctx.rs` holds the pure GP107 rules: `MainContext::new(va, main_bytes)` accepts
4-byte-multiple FECS MAIN sizes `[4 KiB, 2 MiB]` rounded up to 4 KiB pages,
`wfi_ptr(va)` encodes `(va & !0xfff) | 4` and `(va >> 32) & 0xff` for the 40-bit
GP-entry segment, and `CLONED_HEADER_WORDS` patches a cloned golden image at
`+0x10/+0x14/+0x18 = 0`, `+0x1c = 1`, `+0x20/+0x28/+0x2c = 0`, `+0x84 = 0`
(compute WFI), `+0xf4/+0xf8 = 0` while keeping the saved global-buffer VAs
unchanged. `pascal_wddm` reserves the private GR windows in the driver's own
PDE2[3] -> PDE1[511] subtree: `GR_GLOBAL_VA_BASE = CHANNEL_VA_BASE + 0x20_0000`
(PDE0 index 1, two 2 MiB leaf tables, max `GR_GLOBAL_BYTES = 4 MiB`) for the
staging/global contexts, and `GR_CTX_VA_BASE = CHANNEL_VA_BASE + 0x0400_0000`
(PDE0 index 32, stride 2 MiB, eight slots `GR_CTX_VA_BASE + 2 MiB * channel`) for
per-channel MAIN contexts. Each root table set gains an auxiliary block of
`GR_ROOT_TABLE_PAGES = 10` / `GR_ROOT_TABLE_BYTES = 0xA000` (two global PTE
pages + one PTE page per channel slot), allocated with the root set and released
with it. `pascal_mmu::write_gr_root_tables` zeroes the aux block, maps the
`0x26c000` staging range from the persistent GR lease at `GR_GLOBAL_VA_BASE`
through PDE0 small-table half entries 1/2, and zeros/installs the per-root table
entries through PRAMIN under `PRAMIN_LOCK`; `map_gr_context` / `clear_gr_context`
install and remove a channel's PTE page/PDE0 entry (slot `32 + channel`);
`copy_fb_bytes` clones the FECS-saved golden image; `write_gr_context_header`
patches the cloned header words; `write_gr_channel_binding` commits the instance
WFI pointer `0x210/0x214` and read-modify-writes `RAMFC + 0xac |= 0x1_0000`
(preserving other target bits). `PreGspRuntime::ensure_channel` allocates the
per-channel MAIN lease (`gr_ctx_fb/gr_ctx_bytes/gr_ctx_va/gr_ctx_ready` on
`RootSlot`) while GR is owned; `attach_root` -> `prepare_gr_channel_locked`
allocates the per-root aux block on first use, writes the global mappings, clones
the golden image into the channel buffer, patches the header, and maps the
context; a second context on the same WDDM root shares the root/aux block and
gets its own leaf page and lease. `DxgkDdiSetRootPageTable` after
`write_channel` + posted flush binds `write_gr_channel_binding`, flushes posted
writes, and runs a per-PDB Pascal TLB invalidate of the channel's root shim
(`pascal_mmu::invalidate_channel_pdb`) before CCSR bind/enable; a failure logs
`PreGspRoot` code 6 detail 7/8 (or `0x1000 | NvStatus` on flush failure) and
returns without enabling the channel.
Success logs `PreGspGrCtx` tag 1 `[channel, gr_ctx_fb, gr_ctx_va]`.
`detach_root_of_slot` clears the GR context mapping; the last root user clears
the root PDE2 entry and releases both the 12 KiB base table set and the `0xA000`
aux block; `release_root` clears/returns the per-channel MAIN lease; `unpublish`
restores the saved MMU state before dropping the owner. Host tests: core
`gr_ctx` 2, `pascal_wddm` 14, `gr_plan` 4, `gr_boot` 5; miniport 498 total
including `pascal_mmu` GR root/context table and clone/header/binding PRAMIN
tests, `stage_f::gr_owned_channel_clones_maps_and_releases_its_main_context`
(per-channel leases, shared root aux block, release restores free ranges),
`contracts::pre_gsp_set_root_binds_gr_context_when_persistent_gr_ownership_is_held`,
and env-gated real-container `gr_own_prepare`. Still host-mocked only: no silicon
run has bound a cloned per-channel GR context; `Trial\PreGspGrOwn`,
`Trial\PreGspPublish`, `Trial\PreGspIntr`, `Trial\PreGspStageE` and
`Trial\PreGspStageERun` are not approved for the dock. Validation:
`target\validate-after-pascal-gr-ctx.log` ALL 6/6 gates passed; workspace lib
6142 passed / 164 ignored, miniport 498 passed, `.sys` 856,576 bytes SHA-256
`0eb0b334f5bb44f774c901033258a781aa4533380ca83abf0e3f0b1948e59df1`, largest
stack 888 B, 0 SIMD.

**Per-PDB Pascal TLB invalidation for WDDM channels landed
(`kernel-wddm/src/pascal_mmu.rs`, `stage_f.rs`, `dxgk/page_table.rs`,
`dxgk.rs`, `[V]` host-mocked, behind `Trial\PreGspPublish`):**
`pascal_mmu::invalidate_channel_pdb` issues the stock `_nv040941rm` /
`_nv040663rm` per-PDB all-VA sequence for a channel's VRAM root shim: programs
`0x100cb8`/`0x100cec` with the shim address, triggers `0x100cbc = 0x8000_00c1`
(TRIGGER | ALL_VA | SYS_MEMBAR | ACK_GLOBALLY, ALL_PDB and HUB_ONLY clear),
polls PRI FIFO space/empty bounded by `TLB_POLL_LIMIT`, then drains posted
writes. Invalid VRAM PDBs fail before any write with `NV_ERR_INVALID_ARGUMENT`
(0x1f); FIFO space/empty/flush failures return `0x40`/`0x65`. The shared
`invalidate_pdb_registers` helper now also backs `invalidate_bar1_pdb` with
HUB_ONLY (`0x8000_00c5`) and preserves its `StageFError::Bar1(2/5)` mapping.
`PreGspRuntime::root_flush_pdbs` snapshots (under the runtime state spinlock)
the unique PDE3 root-shim PDBs of channel slots attached to WDDM root
`root_pa`; `flush_tlb_root` (called by `DxgkDdiBuildPagingBuffer` FlushTlb
under `gsp_lock`) issues one per-PDB all-VA invalidate per attached channel
shim and falls back to the global all-PDB/all-VA `flush_all` only when the
request names no attached root (zero, unbound, or invalid root). The GR
binding flush in `DxgkDdiSetRootPageTable` also targets only the bound
channel's shim instead of all PDBs. Failure logging is unchanged
(`PreGspTlb` `[nv_status, h_context, start_va, end_va]`). Host tests:
miniport 501 total including
`pascal_mmu::channel_pdb_invalidation_targets_one_shim_without_all_pdb`
(invalid address, no FIFO space, empty-poll timeout, unmapped BAR0),
`stage_f::flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally`
(two channels sharing one root invalidate both shims in order, another root
only its shim, unknown root falls back global, no-spaces error),
`contracts::pre_gsp_flush_tlb_targets_attached_channel_root_shim_pdb` (full
BuildPagingBuffer DDI targeted/fallback/fail-closed flow), and updated
`contracts::pre_gsp_set_root_binds_gr_context_when_persistent_gr_ownership_is_held`.
Still host-mocked only: silicon verification plus the Trial gates remain open.
Validation: `target\validate-after-pascal-channel-tlb.log` ALL 6/6 gates passed;
workspace lib 6142 passed / 164 ignored, miniport 501 passed, `.sys` 857,600
bytes SHA-256
`42477062b3e5768417ccafe509e58ad0f009111939fcadbeeb5f18949c236638`, largest
stack 888 B, 0 SIMD.

**Pascal GMMU v2 FlushTlb VA-range handling (`legacy_hal.rs`, `pascal_mmu.rs`,
`stage_f.rs`, `dxgk/page_table.rs`, `[V]` host-tested behind
`Trial\PreGspPublish`):** Pascal GMMU v2 has no per-VA range TLB invalidate
primitive. `_nv040941rm` / `_nv040663rm` program only the PDB
(`0x100cb8`/`0x100cec`) and the `0x100cbc` trigger fields ALL_VA, ALL_PDB,
REPLAY, SYS_MEMBAR, ACK_TYPE and CACHE_LEVEL; no VA base/size register exists
in the Pascal MMIO interface. Targeted VA invalidation
(`MEM_OP_C/D` `MMU_TLB_INVALIDATE_TARGETED`) belongs to the Turing/Ampere
host-channel classes (`C46F`/`C56F`), not Pascal GMMU v2.
`mmu_v2_pascal::supports_va_range_invalidate()` now records that fact
(`false`), and `PreGspRuntime::flush_tlb_root` passes the WDDM `FlushTlb`
`start_virtual_address`/`end_virtual_address` through
`pascal_mmu::invalidate_channel_range`, which deliberately issues the per-PDB
all-VA invalidate as a safe superset for every attached channel root shim
(global fallback remains all-PDB/all-VA). Host tests: core
`pascal_mmu_v2_levels_pde_pte_tlb_and_fault_buffer_match_rea` asserts the
capability flag; miniport
`pascal_mmu::channel_range_invalidation_falls_back_to_per_pdb_all_va` covers
narrow, zero/global and 32-bit-crossing ranges (all program the shim PDB and
`0x8000_00c1`; invalid shims fail before writes) and
`stage_f::flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally`
now varies the range across targeted/global/error paths. Silicon verification
of the all-VA fallback and the Trial gates remain open. Validation:
`target\validate-after-pascal-tlb-range.log` ALL 6/6 gates passed; workspace lib
6146 passed / 164 ignored, miniport 529 passed, `.sys` 873,984 bytes SHA-256
`0f76316713504367c3252da34148c9ef80fbed305806cc06aaa22933430cea40`, largest
stack 1000 B, 0 SIMD.

**Pascal 2 MiB large-page encoding for WDDM CPU page tables landed
(`src/nvidia/src/mmu/pascal_wddm.rs`, `rmapi/mod.rs`, `[V]` host-tested,
behind `Trial\PreGspPublish`):** `CAPS_FLAGS` is now `0xdd` (adds the
`LargePageSupported` bit 6); `fill_gpu_mmu_caps` advertises it for Pascal while
keeping `leaf_page_table_size_64k = 0x100`. `pascal_wddm::write` at level
Middle now accepts `DXGK_PTE` entries with the large flag (`0x400`) from either
source bank, requires a placement (`Error::MissingAllocation` when absent,
matching the v3 writer), validates 2 MiB alignment and the 37-bit video /
58-bit system address limits before any store, and encodes one Pascal v2 PTE
in the low 8 bytes of the 16-byte dual PDE0 slot (valid bit 0, aperture bits
2:1, volatile bit 3, read-only bit 6, atomic-disable bit 7, frame address in
bits 32:8/53:8) with the high 8 bytes cleared to 0. A large entry in the
secondary/64 KiB bank writes the same low-half PTE; a primary zero entry still
clears both halves as before. The v3 `kind`-tagged 2 MiB leaf form is not used
on Pascal (kind 0, matching existing Pascal PTE rules); expanded dual-PDE banks
remain refused. Host tests: core `pascal_wddm` 14 including
`middle_large_entries_encode_pascal_2m_ptes_in_the_low_half` (primary and
secondary banks, read-only, system aperture, missing placement, misaligned and
out-of-range addresses before writes) and the `rmapi` caps assertion (`0xdd`);
miniport 502 including
`contracts::pre_gsp_pascal_large_page_update_encodes_a_2m_pte_in_the_low_half`
(full BuildPagingBuffer DDI with a real allocation placement, missing-placement
refusal and misaligned refusal). Still host-mocked only: silicon verification
and WDDM large-page allocation behaviour remain open. Validation:
`target\validate-after-pascal-2m-pages.log` ALL 6/6 gates passed; workspace lib
6142 passed / 164 ignored, miniport 502 passed, `.sys` 858,112 bytes SHA-256
`74065fcd7538ec631a9bcf0561983b1bf8708379cc3a21ce6866689c81696018`, largest
stack 888 B, 0 SIMD.

**Stage F Windows-segment exclusions landed (`wddm_plan.rs`, `fb.rs`,
`stage_f.rs`, `pregsp.rs`, `[V]` host-tested):** `wddm_plan::ExcludedRanges`
tracks up to six disjoint physical VRAM intervals and merges
overlapping/adjacent inputs. The legacy VGA/display aperture
`[0, VGA_DISPLAY_BYTES)` (256 KiB, `VGA_DISPLAY_RANGE`) is always excluded;
callers add discovered WPR/VPR protected ranges and any display/firmware
reservations via the new `excluded` slice on `wddm_plan::plan` /
`publication` / `PreGspRuntime::plan_from_probe`. Ranges are clipped to
`fb_bytes`, dropped when empty, and a seventh disjoint interval fails closed with
`Error::TooManyExclusions` (Plan detail 4). `WddmMemoryPlan` now carries
`excluded_bytes`, and `windows_local_upper_bound = fb_bytes - reserved_bytes -
excluded_bytes`, so the local segment descriptor and all WDDM budgets shrink by
the union. `FbOwner::discover` retains and exposes the two discovered WPR
protected ranges through `FbOwner::protected()`; `prepare_owned` passes both to
`publication`. Active VPR still fails `FbOwner::discover` with
`vram::Error::VprScrubRequired` (restoring the original selectors), so no plan is
built over a locked VPR; a scrubbed/inactive VPR has no protected range.
`stage_f_plan`/`stage_f_report` are read-only and therefore apply only the
fixed VGA/display exclusion. Host tests: core `wddm_plan` 5 (including
`wpr_vpr_and_display_ranges_merge_clip_and_fail_closed`); miniport 503 including
`pregsp::stage_f_plan_excludes_discovered_wpr_and_vga_display_ranges`, the
`fb` active-VPR refusal/protected-range assertions, and updated Stage F/contract
segment budgets (a flat mock 4 GiB board with the 256 MiB GP107 reserve now
reports 3840 MiB - 256 KiB; a real discovery additionally subtracts both WPR
ranges, e.g. 3840 MiB - 768 KiB for two 256 KiB WPRs in `tests/miniport/fb.rs`,
and additional display reservations can be merged). Still host-tested only:
the Pascal EVO VGA-workspace register is not derived (the NvDisplay
`NV_PDISP_VGA_WORKSPACE_BASE` at `0x625f04` is not used for Pascal EVO), and
WPR/VPR exclusions are not silicon-verified. Validation:
`target\validate-after-pascal-segment-exclusions.log` ALL 6/6 gates passed;
workspace lib 6143 passed / 164 ignored, miniport 503 passed, `.sys` 860,672
bytes SHA-256 `bdaa7574218870da72f001010b092b294a6f18ae5916084c034afcd925d5bf91`,
largest stack 984 B (after keeping `PreGspRuntime::prepare_owned` out of line),
0 SIMD.

**Stage F POST-display/console reservation discovery landed (`display_plan.rs`,
`stage_f.rs`, `dxgk.rs`, `[V]` host-tested behind `Trial\PreGspPublish`):**
`nv_win_core::gpu::pre_gsp::display_plan` decodes the WDDM
`DXGK_DISPLAY_INFORMATION` subset (`Width`, `Height`, `Pitch`, `ColorFormat`,
`PhysicAddress`) and maps an active POST framebuffer inside the linear BAR1
aperture to a local VRAM console range of `Pitch * Height` bytes rounded up to
64 KiB (the RM console granularity). A zeroed/no-POST result or a physical
address outside BAR1 adds no range; invalid geometry, range crossing BAR1, or a
range exceeding reported VRAM fails closed (`display_plan::Error`; mapped to
`StageFError::Display` 1-4 and `PreGspPub` code 13). `dxgk.rs` captures
`DxgkCbAcquirePostDisplayOwnership` from `DXGKRNL_INTERFACE` `+0xd8` only when
`version >= WDDM2_0` and `size >= 0xe0`; `pre_gsp_post_display` reads
`NV_FUSE_STATUS_OPT_DISPLAY` `0x21c04` (unreadable fails closed Display 5,
fused-off skips acquisition), calls the callback at PASSIVE_LEVEL, records
`PreGspDisp` `[state, status|width<<32, height|pitch<<32, physical]`, and stages
the result in `WddmAdapterContext`. Calling Acquire claims POST display
ownership; `DxgkDdiStopDeviceAndReleasePostDisplayOwnership` now refuses with
`STATUS_NOT_SUPPORTED` (`PostRelNo`) behind an explicit false readiness gate
because no verified current HPD/DDC connectivity source exists, leaving
Dxgkrnl to call `StopDevice`; the ported target/mode helpers and read-only
`post_display_current` preflight are tested for future handoff but never
authorize a release while the gate is false.
`PreGspRuntime::prepare_owned_with_display` appends the console range to the
discovered WPR exclusions (with the fixed VGA aperture, up to six disjoint
intervals are tracked), removes console/display ranges from the driver VRAM
heap, logs `PreGspCons` `[1, start, end, bytes]` or failure/zero, and passes the
union into `wddm_plan::publication`. Read-only
`stage_f_report`/`stage_f_plan` remain unchanged (VGA + WPR diagnostic path only
without the WDDM callback). Host tests: core `display_plan` 4 (absent/invalid
metadata, 64 KiB rounding/BAR1 mapping, OutsideBar1/OutsideFramebuffer/overflow
fail-closed, Pascal EVO internal display reservation constants); miniport
`contracts::post_display_interface_tail_needs_version_and_extent_and_fuse_gates_discovery`
(interface tail version/size gate, `+0xd8` callback, display fuse gating,
callback failure) and
`contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`
(console + internal display subtraction, outside-BAR1 no-op, fused-off no
internal reservation, invalid geometry/VRAM fail-closed). Still open: the
Pascal EVO VGA-workspace register (`0x625f04` is NvDisplay, not EVO) is not
derived, real `DxgkCbAcquirePostDisplayOwnership` framebuffer data on the dock
is unverified, and the console/internal exclusions are host-tested only.
Validation: `target\validate-after-pascal-display-console.log` ALL 6/6 gates
passed; workspace lib 6146 passed / 164 ignored, miniport 527 passed, `.sys`
872,448 bytes SHA-256
`048f7604eea7a4935e630e63776109ebf23d4c8b8ebcf7b732531e1df1286994`, largest
stack 1000 B, 0 SIMD.

**Stage F Pascal EVO internal display reservations landed (`display_plan.rs`,
`wddm_plan.rs`, `stage_f.rs`, `fb.rs`, `gp106_bootstrap.rs`, `[V]` host-tested
behind `Trial\PreGspPublish`):** `display_plan` now derives the GP106/Pascal
display-engine reservations: 64 KiB display-instance memory
(`DisplayInstanceMemory+0x48` / GM107 `memmgrPreInitReservedMemory_GM107`) plus
the 4-head ISO heap `up((heads << 19) + 0x4_0000, 0x1_0000)` = `0x24_0000`
(`_nv043815rm`), total `0x25_0000`. `pascal_evo_internal_display_range(fb)`
returns a conservative top-of-VRAM range `[fb - 0x25_0000, fb)` (exact stock
placement puts instance memory at the top of the reserved region and the ISO
heap in the internal heap; those placement inputs are not otherwise modelled in
Stage F). `pre_gsp_post_display` now returns whether display is fused on;
`prepare_owned_with_display` excludes the internal range when display is
present (fused-off adds nothing), logs `PreGspDispRes` tag 1 `[start, end,
bytes, 0]` or tag 0 failure, and `FbOwner::exclude` removes both console and
internal ranges from the driver heap free list. `wddm_plan::MAX_EXCLUDED_RANGES`
is raised from 4 to 6 (seventh disjoint interval still fails closed). The
NvDisplay `NV_PDISP_VGA_WORKSPACE_BASE` register (`0x625f04`) is not read or
reserved for Pascal EVO because that register is NvDisplay-specific. Host
tests: core `display_plan`
`pascal_evo_internal_display_reservations_cover_instance_and_iso_heap`;
miniport `fb::fb_owner_excludes_extra_display_range_from_free_list` and updated
`contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`
(display-present/headless paths). Still open: Pascal EVO VGA-workspace register
and live placement verification on silicon. Validation:
`target\validate-after-pascal-internal-display.log` ALL 6/6 gates passed;
workspace lib 6147 passed / 164 ignored, miniport 530 passed, `.sys` 874,496
bytes SHA-256
`c4fbb25fd1e749d365191003de61f15b14ad0588f252877bee4ea88b8a700eb3`, largest
stack 1016 B, 0 SIMD.

**Stage F Pascal EVO VGA-workspace reservation landed (`placement.rs`,
`display_plan.rs`, `stage_f.rs`, `[V]` host-tested behind `Trial\PreGspPublish`):**
Local 580.178.04 text evidence resolves the EVO register that was previously
open. `_nv060396rm` returns `0x00619f04` and is the EVO counterpart of
NvDisplay's `_nv060397rm` (`0x00625f04`): the EVO capability readers
`_nv060407rm` / `_nv060402rm` read `0x619xxx` where the NvDisplay readers
`_nv060409rm` / `_nv060404rm` read the identical layout at `0x625xxx`
(`+0xC000`). The shared `_nv060370rm` reader and `_nv060437rm` writer fetch the
register offset from `OBJVGA+0x138`; the reader decodes
`base = ((reg >> 8) & 0xffffff) << 16`, valid = bit 3 and status = bits `[1:0]`
(status is skipped when the caller passes a null status pointer, as
`_nv044084rm` does). `_nv044084rm` adds `fb_size - base` to
`MemorySystem+0x1388` when it is at most `0xfffff`, otherwise `0x1_0000`;
`_nv043997rm` adds that to the reserved region. New
`placement::EVO_VGA_WORKSPACE_BASE = 0x619f04` (re-exported as
`display_plan::PASCAL_EVO_VGA_WORKSPACE_BASE`), `vga_register_unreadable`,
`pascal_evo_vga_workspace_extra_bytes(fb, reg)` and
`pascal_evo_display_range(fb, extra)` implement that derivation. Stage F reads
`0x619f04` once when display is fused on: a readable register logs `PreGspVga`
tag 1 `[raw, extra, 0]`; an unreadable register (`0xffffffff` or `0xbadXXXXX`)
logs tag 0 `[raw, 0x100000, 0]` and conservatively reserves the 1 MiB worst
case. The VGA extra is added to the `0x250000` display-instance + ISO-heap base,
rounded to 64 KiB, excluded from the driver heap and logged in `PreGspDispRes`
tag 1 `[start, end, bytes]`; fused-off display skips the read. NvDisplay
`0x625f04` remains unused for Pascal EVO. Host tests: core
`display_plan::pascal_evo_vga_workspace_register_derivation_matches_stock`
(register decode, invalid/PRI/zero-FB, 64 KiB clamp, combined range rounding)
and miniport
`contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`
(valid top-256 KiB workspace -> `0x290000` range, fused-off ignores the
register, unreadable -> `0x350000`). Still open: live `0x619f04` value and
placement on the dock GPU, and `PreGspVga`/`PreGspDispRes` are host-tested
only. Validation: `target\validate-after-pascal-evo-vga.log` ALL 6/6 gates
passed; workspace lib 6148 passed / 164 ignored, miniport 530 passed, `.sys`
874,496 bytes SHA-256
`aace6b103a0bee91f63510ae7e60fc56a0ee3a28ab12a2639bbf0d763c1f87d4`, largest
stack 1016 B, 0 SIMD.

**Superseded 2026-12-30 (round-3 consolidation):** the unreadable-register
fallbacks described in the entries below (`0x250000`, `0x290000` plus VGA extra,
`0x350000`, `0x390000`) were removed: any fallback could be smaller than the
derived reservation, so a driver allocation could land inside the display
reservation. The current implementation has distinct diagnostics: an unreadable
`0x619f04` or `0x2a78` fails publication with `StageFError::Display(9)`
(`Error::UnreadableRegister`), while readable inputs whose derived/checked
reservation fails (including the aligned reserved region reaching 1 MiB) fail
with `Display(6)` (`Error::ReservedRegion`) or `Display(2)`/`Display(4)` for
overflow/VRAM insufficiency. No fallback range exists. Reference combined
reservations on 2 GiB and 4 GiB cards: `0x2a0000` with zero VGA extra, `0x2e0000`
with 256 KiB (`0x40000`), `0x330000` with `0x90000` (reserved `0xf0000`, below
the 1 MiB limit); `0xa0000` or `0xf0000` VGA extra reaches reserved
`0x100000`/`0x150000` and fails `Display(6)`. `display_plan`, `gp106` and
`placement` use checked arithmetic for the VGA-extra megabyte rounding, hidden
BAR2 bytes and `init_reserved` top; the tests cover 2/4 GiB, hidden windows
through 0x40000 entries (20 tables, combined `0x2b0000`), all reference VGA
extras, overflow, WPR/VPR and overlapping/adjacent exclusions, and real driver
allocations never intersecting the display reservation.

**Stage F GP106/Pascal reserved-region derivation landed (`gp106.rs`,
`display_plan.rs`, `stage_f.rs`, `[V]` host-tested behind `Trial\PreGspPublish`):**
The display reservation now uses the GP106 reserved-region chain instead of a
fixed 64 KiB display-instance prefix. `gp106::reserved_region` takes the
`0x2a78` fault-buffer entry count, computes `_nv039315rm` hidden BAR2 bytes
(`round_up(entries * 0x20, 4 KiB)` with `HiddenConfig::PHYSICAL`), the default
visible limit `0x1ffffff` / hidden range, `bar2_setup::level_sizes` (4 directory
pages + one 4 KiB table per 2 MiB of span), and runs
`pre_init_reserved_from_offset` (display prefix 0x10000, BAR1/BAR2 instance
blocks 0x1000 each, page directory/tables) plus `_nv043997rm` (`init_reserved`
with the readable `_nv044084rm` VGA extra; `_nv043823rm` still refuses an
aligned reserved size >= 1 MiB with status `0x1a`). The new
`display_plan::pascal_evo_reserved_display_range` combines that derived
reserved region with the 4-head ISO heap `0x240000`. Stage F reads `0x2a78` once when display is
fused on: readable `0x619f04` and `0x2a78` words log `PreGspResv` tag 1
`[reserved_base, reserved_size, hidden_bytes]` and use the derived combined
range (baseline `0x30000 + 0x240000 = 0x270000` with no hidden window; `0x2b0000`
with a 256 KiB VGA extra); an unreadable VGA or fault word logs `PreGspResv`
tag 0 `[raw_2a78, vga_unreadable, 0]` and falls back to the previous
`0x250000` + VGA-extra range (`0x350000` for unreadable VGA). A readable input
whose derivation fails (e.g., reserved region >= 1 MiB) logs `PreGspResv` tag 0
and fails closed as `StageFError::Display(6)` (`PreGspPub` code 13).
`PreGspDispRes` logs the resulting range. Host tests: core
`gp106::tests::reserved_region_matches_stock_chain_for_display_and_vga_extra`
and
`display_plan::pascal_evo_reserved_display_range_uses_gp106_reserved_chain`;
miniport
`contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`
(baseline `0x270000`, 256 KiB VGA -> `0x2b0000`, fused-off ignored, unreadable
VGA -> `0x350000`, unreadable `0x2a78` -> `0x250000`, `0xf0000` extra -> Display
6). Still open: live `0x2a78`/reserved-region values on the dock, the
`GPU+0x98e` display-console top-extra path, and full internal-heap/attribute
sizing. Validation: `target\validate-after-pascal-reserved-region.log` ALL 6/6
gates passed; workspace lib 6150 passed / 164 ignored, miniport 530 passed,
`.sys` 877,056 bytes SHA-256
`f9431f2545ea95cc9b48bb5c0aa184bb9d5786b26d0fe898dae983289ae536d2`, largest
stack 1016 B, 0 SIMD.

**Stage F comptag/internal-heap lower-bound preview landed (`gp106.rs`,
`stage_f.rs`, `[V]` host-tested behind `Trial\PreGspPublish`):**
`gp106::internal_heap_lower_bound` runs the stock GP106 comptag and internal-heap
producers on the live LTC count (`0x12006c` low five bits), LTC geometry
(`0x17e3f4`) and the derived reserved region size: `_nv045238rm` geometry
(unit/multiplier/per-line), `_nv044284rm`/`_nv044460rm` comptag sizing on the
pre-reserved usable size with GP106's `0x800`/`0x10000` alignments, then
`_nv043815rm` on the post-reserved usable size with the known runlist
(`0x70000`), USERD (`0x200000`) and smaller context (`0x700000`) terms. The
attribute buffer, framebuffer fault/fault-method buffers, access map and
PMA/context upper-bound terms are not yet derived and contribute zero or the
smaller value, so the result is explicitly a lower bound (e.g., synthetic GP106
6 GiB / 6 LTC / `0x401c0002` / `0x30000` reserved -> comptag `0x480000`,
internal heap `0x1cb0000`; 4 GiB -> comptag `0x300000`, heap `0x16f0000`).
Stage F calls it from the derived-reserved-region path, logs `PreGspHeap` tag 1
`[ltc_count, comptag_bytes, heap_lower_bound]` or tag 0 `[raw_ltc, raw_geometry,
0/1]` for unreadable/invalid inputs, and never fails publication on this
diagnostic record. Host test:
`gp106::tests::internal_heap_lower_bound_matches_stock_comptag_and_heap_chain`.
Still open: attribute-buffer/fault/PMA terms and live LTC values on the dock.
Validation: `target\validate-after-pascal-heap-lower-bound.log` ALL 6/6 gates
passed; workspace lib 6151 passed / 164 ignored, miniport 530 passed, `.sys`
878,080 bytes SHA-256
`a5ff3456924bf678a3a95fab47ae2c16932c119d6c27c30cb5fe613ecb31917f`, largest
stack 1016 B, 0 SIMD.

**Stage F Pascal EVO display-instance size corrected (`display_plan.rs`,
`gp106_tests.rs`, `contracts.rs`, `[V]` host-tested):** The earlier 64 KiB
display-instance constant was taken from NvDisplay v03_00 `_nv037477rm`
(`[rdx]=0x10000`, `[rcx]=0x2000`). The paired EVO function `_nv037476rm` returns
`[rdx]=0x8000` (32 KiB) and `[rcx]=0x1000` (4 KiB); the two families also carry
parallel range-check/hash/register-encode helpers (`_nv037482rm`/`_nv037479rm`/
`_nv037470rm` vs `_nv037483rm`/`_nv037480rm`/`_nv037471rm`). Pascal EVO uses the
EVO variant, so `PASCAL_EVO_DISPLAY_INSTANCE_BYTES` is now `0x8000` and
`pascal_evo_internal_display_bytes` is `0x248000` (32 KiB + 4-head ISO heap
`0x240000`). The fallback range still rounds that to 64 KiB (`0x250000` +
VGA extra); the derived GP106 reserved region with hidden window `0x20000`
becomes pre-init `0x1f000` -> `0x20000` aligned (baseline combined range
`0x260000`; `0x2a0000` with a 256 KiB VGA extra). Host tests updated:
`display_plan` internal/VGA/reserved-range tests, `gp106` EVO-prefix case
(`pre_init.bar1_instance = 0x8000`, `page_directory = 0xa000`, `size = 0x1f000`),
and miniport contracts (`0x260000`, `0x2a0000`, fallback `0x350000`/`0x250000`).
Validation: `target\validate-after-pascal-evo-instance.log` ALL 6/6 gates passed;
workspace lib 6151 passed / 164 ignored, miniport 530 passed, `.sys` 878,080 bytes
SHA-256 `e28cdf99fe7a86bbcfc6e3d31fe04d996e09b484131d1f818f4e87aca56bc201`,
largest stack 1016 B, 0 SIMD.

**Stage F display-console maximum top extra included conservatively
(`display_plan.rs`, `stage_f.rs`, `contracts.rs`, `[V]` host-tested):**
`_nv044084rm` reads the display-console size/alignment from `OBJDISP+0x1068`,
rejects sizes above `0x40000`, inserts the bottom console region `[0, size)`
when `GPU+0x990` is set, and adds the size into `MemorySystem+0x1388` when
`GPU+0x98e` is set. The `OBJDISP+0x1068` slot binding and those GPU config
flags are not derived pre-GSP, so
`display_plan::PASCAL_EVO_CONSOLE_MAX_BYTES = 0x40000` is now added to the
derived reserved-region extra and to the unreadable-register fallback; the
bottom `[0, size)` region remains covered by the fixed 256 KiB
`VGA_DISPLAY_RANGE`. Derived baseline becomes `0x20000 + 0x40000 = 0x60000`
reserved + `0x240000` ISO heap = `0x2a0000`; a 256 KiB VGA extra gives
`0x2e0000`; fallback gives `0x290000` with no VGA extra and `0x390000` for an
unreadable VGA register. Host tests updated: `display_plan` reserved-range and
conservative-range assertions and miniport contracts (`0x2a0000`, `0x2e0000`,
`0x390000`, `0x290000`, huge extra -> Display 6). Still open: live
`OBJDISP+0x1068`/GPU flag values and exact console size/alignment. Validation:
`target\validate-after-pascal-console-max.log` ALL 6/6 gates passed; workspace
lib 6151 passed / 164 ignored, miniport 530 passed, `.sys` 878,080 bytes
SHA-256 `04aeae89e7a887c6f84c668ed962b08fd3a14b8eb900dffaaed16154285195ee`,
largest stack 1016 B, 0 SIMD.

### Stage F - WDDM adapter publication
Only after the pre-GSP receipt proves MC/ACR/PMU/FECS and memory are owned can StartDevice
attempt the existing WDDM publication path (VidMm VRAM/MMU segments, BARs, interrupts,
`query_adapter_info`, paging). The Blackwell2 path (`try_start_live` -> GSP RPCs) is not a
model for this: no GSP session exists on pre-GSP Pascal. This is the largest open piece of
#86; until it exists StartDevice returns `STATUS_NOT_SUPPORTED` and the GPU stays Code 43.

**Stage F read-only scaffolding landed (`pre_gsp/wddm_plan.rs`, `pregsp::stage_f_plan` /
`stage_f_report`, `[V]` 2026-12-29):** `wddm_plan::plan(probe, bar1_bytes, reserved_bytes)`
turns the read-only `PreGspStateProbe` VRAM decode (`0x100ce0`, e.g. `0x2b` -> 4 GiB) and
BAR1 size into the memory accounting the future Pascal publication needs: `fb_bytes`,
caller-supplied `reserved_bytes`, and `windows_local_upper_bound = fb_bytes - reserved_bytes`
(rejected below a 256 MiB local budget), plus reference values from the GSP-era
`segments::division`/`local_span`/`aperture_bytes` helpers so the pre-GSP division can be
compared against them once REA pins it down. `pregsp::stage_f_plan(bar0, bar1_bytes,
reserved_bytes)` reads the probe through `MappedBar0`; `stage_f_report(bar0, bar1_bytes, host)` logs
`PreGspMem` `[1, fb_bytes, reference_local_span, reference_division_own]` or
`[0, code, detail, 0]` (`ERR_WDDM = 11`; detail 1 `VramUnknown`, 2 `Bar1Missing`, 3
`VramTooSmall`), then derives `SegmentPlan` via `stage_f_segments(bar0, bar1_bytes, host)`
and logs `PreGspSeg` `[1, local_bytes, aperture_bytes, local_flags | aperture_flags << 32 |
host_present << 63]` (or `[0, code, detail, 0]`). `wddm_plan::SegmentFormat` /
`SegmentPlan::write_segment` reproduce the type 2 (`0x38`), type 5 (`0x48`) and type 11
(`0x58`) descriptor layouts with the provisional Pascal budgets: local segment =
`windows_local_upper_bound & !0xffff` (4 GiB board with the 256 MiB GP107 reserve ->
3840 MiB), coherent aperture = existing default 8 GiB, flags `0x0010_0091` aperture /
`0x0008_0800` local (+`0x2000` host aperture only in the modern descriptor; legacy types 2/5
never export the host aperture). `dxgk::write_pre_gsp_segments(seg, q_type, ptr, stride,
count)` publishes the same descriptors for types 2/5/11 from a `SegmentPlan` without the
R620 `coherent_aperture_bytes` check or an RM session (null/short/bad-type arguments return
`INVALID_PARAMETER`); it is available to the future Pascal `query_segments` branch and is
covered by host tests. StartDevice calls the hook only when `Trial\PreGspStageF` is present
and passes `nv_win_core::mmu::pascal_wddm::bar1_host_aperture(ctx.bar1_pa, ctx.bar1_size)`
(`Some` for a BAR1 large enough, e.g. 224 MiB aperture on a 256 MiB BAR1); the path only reads registers and writes klog records
— no adapter, segment, VidMm allocation or DXGK callback result changes, and StartDevice
still returns Code 43. Host tests cover the 4 GiB plan (`local_span`/`division` reference
fields), segment budgets/descriptors in all three formats, the dxgk writer, unreadable VRAM
and missing BAR1. Remaining Stage F work (design): replace the GSP-derived `ctx.fb_bytes` /
`rm_server.system_memory_bytes` / `coherent_aperture_bytes` assumption in `dxgk.rs`
(`query_segments` and UMDRIVERPRIVATE wide-memory fields require `GspAbiVersion::R620`,
which Pascal does not have), publish a Pascal adapter-info/VRAM/segment set from this plan,
wire BAR1 host aperture and the pre-GSP identity without a GSP session, and add
StopDevice/RemoveDevice unwinding.

**Stage F publication wiring landed behind `Trial\PreGspPublish` (`kernel-wddm/src/stage_f.rs`,
`dxgk.rs`, `wddm_plan.rs`; `[V]` host tests):** `wddm_plan::publication(probe, bar1_bytes,
system_memory_bytes, host, reserved_bytes)` returns `PublicationPlan { memory, segments,
system_memory_bytes }`; `GP107_RESERVED_BYTES = 256 MiB` initially left a 4 GiB GP107 board a
3840 MiB Windows local segment (now reduced by the VGA/display aperture and discovered
WPR/VPR ranges as described above). `stage_f::PreGspRuntime` (`published`, `plan`; all-zero is the
unpublished default) is stored in `WddmAdapterContext::pre_gsp`. With `Trial\PreGspPublish`
present, `pre_gsp_publish` requires a POSTed card (read-only `PreGspStateProbe`), runs the
reversible `FbOwner::discover` selector probe (the owner is retained on activation), builds the plan from
`ctx.bar1_size`, `rm_server.system_memory_bytes` and
`pascal_wddm::bar1_host_aperture(ctx.bar1_pa, ctx.bar1_size)` (256 MiB BAR1 -> 224 MiB
host aperture, published in the Modern local-segment descriptor), runs the
read-only VBIOS probes, sets `ctx.adapter.identity`, `rm_server.set_vram_total(fb_bytes)`,
`ctx.fb_bytes = fb_bytes`, `reservation_extra = 0`, `preemption_caps` from
`native_preemption_for_model`, resets the interrupt vector map to zero (no GSP/DPC/engine
interrupt is programmed), activates `ctx.pre_gsp`, logs `PreGspPub` `[1, fb_bytes, local_bytes,
aperture_bytes]` or `[0, code, detail, 0]` (code 1 not POSTed, 2 FB owner, 3 plan; detail 1-3
nested), and completes GPU init with the fuse-derived hardware GPU UUID (see the next
paragraph; zero placeholder fallback when any fuse/PMC read is unreadable). Any failed
precondition leaves the adapter unpublished and StartDevice still returns
`STATUS_NOT_SUPPORTED`; absent the gate nothing changes.

**Hardware fuse GPU UUID wired into Stage F publication landed (`dxgk.rs`, `[V]` host-tested
behind `Trial\PreGspPublish`):** `pre_gsp_publish` now calls `complete_pre_gsp_gpu_init`
instead of passing `[0; 16]`. `pre_gsp_gpu_uuid` reads the nine silicon fuse + PMC boot words
through BAR0 (`0x2125c..0x21274`, `0x0`, `0xa00`) and calls
`nv_win_core::rmapi::gpu::try_compute_gpu_uuid_from_fuses` (the 580.178.04 `_nv048788rm`
SHA-1 over vendor/fab/lot0/lot1/wafer/x/y + `PMC_BOOT_0`/`PMC_BOOT_42`). Any unreadable or
sentinel read (`0xffff_ffff` or `0xbadfXXXX`, via `state_probe::is_unreadable`) returns
`None` instead of hashing failed words. `complete_pre_gsp_gpu_init` logs `PreGspUuid` tag 1
`[uuid_lo, uuid_hi, 0]` (the 16 UUID bytes as two little-endian `u64` halves) and completes
GPU init with that UUID; on `None` it logs tag 0 and keeps the zero placeholder so UUID/GID
controls answer `NOT_READY` rather than a colliding hash, while publication still succeeds.
Both helpers are `#[inline(never)]` so the fuse scratch stays out of `pre_gsp_publish`'s
stack frame. Host test:
`contracts::pre_gsp_uuid_uses_fuse_sha1_and_falls_back_on_unreadable_reads` (mock BAR0 ->
GV100 silicon vector, GID `0x2080014a` returns the 16-byte UUID; PRI-error and bus-loss
reads fall back to zero and GID returns `NOT_READY`). Live fuse values/UUID on the dock
remain unverified; `Trial\PreGspPublish` is still host-tested only. Validation:
`target\validate-after-pascal-uuid.log` ALL 6/6 gates passed; workspace lib 6146
passed / 164 ignored, miniport 528 passed, `.sys` 873,984 bytes SHA-256
`16c970892b7f874c830f9053280d866414da6918e7fd0c1565814b929bfa3c4c`, largest stack
1000 B, 0 SIMD.

`finish_start` skips starting the GSP completion poller when `pre_gsp.published` is set (no
`hw_exec`/`gsp_session` exists), so a successful gated publication reaches access bind and
global adapter registration instead of being unwound by a failed poller start. `query_segments`
and the allocation placement check route through the plan (`write_pre_gsp_segments` for types
2/5/11, `local_segment_budget`/`aperture_segment_budget`); `page_table::apply` and
`MapCpuHostAperture` use the same local budget. `release_device_info` logs `PreGspUnpub`
`[fb_bytes, local_bytes, 0, 0]` and clears `pre_gsp` on StopDevice/RemoveDevice, so a later
start begins unpublished. The `UMDRIVERPRIVATE` wide-memory fallback uses the populated
`vram_total`/`system_memory_bytes`; `chip_specs` now has a GP107M row (GTX 1050, 5 SMs,
128-bit, 4 GiB, clocks/power unreported pending a stock capture). Host tests cover the
publication plan, posted/VRAM/BAR1 failure codes, reversible selector restore, published
segment descriptors with no R620 identity, and GP107 specs.

**Pascal BAR1 host-aperture table owner + WDDM host-aperture DDIs (`[V]` host tests, behind
`Trial\PreGspPublish`):** `nv_win_core::mmu::pascal_wddm` gains `bar1_host_aperture(bar1_pa,
bar1_size)` (2 MiB-aligned span, top 32 MiB reserve, `HostAperture { physical: bar1_pa, pages
}`, 224 MiB for a 256 MiB BAR1), `bar1_plan(bar1_bytes, host)` (`Bar1Plan { span,
aperture_bytes, userd_va, chunks, table_bytes }`, USERD at `aperture_bytes` when a host
aperture is published and at the 2 MiB fallback otherwise), Pascal v2 BAR1 PDE3/PD2/PD1/dual
PDE0 big/small/64 KiB and 4 KiB PTE encoders, and `bar1_pte64k_address`. The plan covers the
full BAR1 span in 512 MiB chunks; table layout is `mmu::bar1::Tables` (PD3/PD2/PD1/PD0 pages,
one 64 KiB big-page table per chunk) followed by a 4 KiB small-page table and the 4 KiB
instance block. The 2 MiB dual PDE0 slot containing `userd_va` has no big half and points its
small half at the small table, so the USERD 4 KiB mapping cannot conflict with the big-page
host aperture. Activation reserves that whole allocation 64 KiB-aligned plus the 4 KiB USERD
pool from the persistent VRAM owner. `pascal_mmu::bind_bar1` zeroes and fills the tables
through PRAMIN (under the global `PRAMIN_LOCK`, batched dual-PDE0/PTE writes), writes the
instance PDB (video, VER2 + 64 KiB, whole-span VA limit `span - 1`), binds
`BAR1_BLOCK` (`0x1704` = bit 31 | instance >> 12), invalidates the BAR1 PDB with HUB_ONLY
(`0x100cb8`/`0x100cec`/`0x100cbc`, `sys_membar`, ack 1, bounded FIFO poll), maps the BAR1
USERD window at `bar1_pa + userd_va`, and publishes `BAR1_USERD_BASE` (`0x2254` = bit 28 |
`userd_va >> 12`). `write_bar1_ptes64k` maps (`fb = Some`) or clears (`None`) contiguous
64 KiB big-page PTEs for one run with all bounds validated before the first write. On a
published pre-GSP adapter `DxgkDdiMapCpuHostAperture` validates each run against the published
aperture, the local segment budget and the caller's limit, writes the big-page PTEs, then
invalidates the BAR1 PDB once; `DxgkDdiUnmapCpuHostAperture` clears the PTEs and defers the
invalidate to the next map call, matching stock. Both update
`wddm_state.add_cpu_aperture_bytes`/`sub_cpu_aperture_bytes` and log `HostApMap`/
`HostApUnmap`/`HostApMapErr`/`HostApUnmapErr`; `DxgkDdiStopDevice`/`unpublish` restores the
previous `0x1704`/`0x2254` values and unmaps the window. Host tests cover the plan and
encoders (core `pascal_wddm` 13), full table/instance layout via a full-address PRAMIN
recorder, PTE map/clear/validation, BAR1 bind/rollback/restore, the pre-GSP owner
map/unmap/invalidate lifecycle, published segment host-aperture fields, and the
`DxgkDdiMapCpuHostAperture`/`DxgkDdiUnmapCpuHostAperture` DDI contract (miniport 483 tests).
Validation: `target\validate-after-pascal-bar1-aperture.log` ALL 6/6 gates passed; `.sys`
775,168 bytes SHA-256 `9b59ee15d648556bfb0f969ceef5546557f0726a7d52c5cf76c02602bbe467e1`,
largest stack 888 B, 0 SIMD. Still host-mocked only: `Trial\PreGspPublish` is not approved for
the dock.

**Pascal engine/FIFO discovery + Stage E GP10x GR plan (`[V]` host tests, behind
`Trial\PreGspPublish` / `Trial\PreGspStageE`):** `nv_win_core::gpu::pre_gsp::engine_plan` wraps
`mmu::engine_cache::EngineCache<16>` with the GP104 OBJFIFO profile (`Profile::Gp104`) to
snapshot `0x2004`, the PBDMA runlist masks `0x2390..` and the 64 PTOP device-info words
`0x22700..` into `Topology`, build the ordered 100-byte engine records and project the hardware
rows onto `rmapi::engines::EngineInventory` (`EngineInventory::from_hardware_records` maps each
row's RM engine type through `public_id`; `EngineRecord` gains typed accessors for fifo tag,
runlist, reset/interrupt bits, MC index, MMU fault ID, device type, instance and hardware flag).
`pre_gsp_publish` runs the read-only discovery before publication, logs `PreGspEng`
`[1, hardware_count, mask_lo, mask_hi]` (or `[0, 15, detail, 0]` and `PreGspPub` code 10) and
refuses publication if the topology has no valid GR/inventory; the discovered `EngineInventory`
is stored in `ctx.rm_server.engines` so admin/UMD engine queries see the real PTOP engine set.
`gr_plan::plan(pack, chip_id)` validates the GP10x roles, FECS/GPCCS records and netlist,
derives the GP106/GP10x family global context buffer sizes (`bundle 0x3000`, `pagepool
0x20000`, `attribute 0x207c00`), lays out the 4 KiB instance page, the three global context
buffers and the two 0x20000 hub MMU debug buffers contiguously (staging `total 0x26c000`) plus
the fixed 2 MiB golden MAIN context region (`golden_ctx_bytes = 0x200000` at offset
`0x26c000`; mapped `0x46c000`), and assigns GPU virtual addresses in the driver-owned
PDE2[3] -> PDE1[511] subtree at `GR_STAGING_VA_BASE = 0xFF_E020_0000` (golden/MAIN VA
`0xFF_E046_C000`, below the 40-bit GP-entry limit and disjoint from the channel window); its
7-page Pascal page-table block (`0x7000`) maps the `0x46c000` range and programs the FECS WFI
pointer/RAMFC target. `kernel-wddm` adds
`pre_gsp_engine_discovery` (pool-owned `EngineCache<16>`/`Topology`, never on the kernel stack),
`stage_e_prepare` (real container netlist decode into DMA scratch, the mapped `0x46c000`
staging+golden VRAM lease and the `0x7000` page-table lease, released on unwind) and the
read-only `Trial\PreGspStageE` hook
`run_stage_e_entry` logging `PreGspGr` tag 2 `[vram_address, total_bytes, bundle_bytes |
attrib_bytes << 32]` (tag 3 `[code, detail, 0]`, tags 0/1 load/parse errors). The linked
FECS/GPCCS start + PGRAPH init/golden-context path and its chained `Trial\PreGspStageERun`
logging are described in the Stage E paragraph below. Host tests: core `engine_plan` 2 +
`gr_plan` 4 + `gr_boot` 5 + `gr_ctx` 2; miniport `pregsp` 11 including GP104-topology-to-inventory
discovery and real-container Stage E prepare (init-list lengths 2,472/7,680/6,216/12,288 B,
staging + table lease release). Still host-mocked only: `Trial\PreGspStageE` is a read-only
diagnostic, the `Trial\PreGspStageERun` engine sequence is not approved for the dock, and
`Trial\PreGspPublish` is not approved for the dock. Validation:
`target\validate-after-pascal-engine-gr-plan.log` ALL 6/6 gates passed; `.sys` 791,552 bytes
SHA-256 `ba7a13d0c10f619aecf62a1eb7063efe719b63fdb8a6b9d1ee17f3aadd1d230b`, largest stack
888 B, 0 SIMD.

**Stage F persistent VRAM owner + Pascal MMU/PTE backing landed (`[V]` host tests, still behind
`Trial\PreGspPublish`):** `PreGspRuntime::prepare_owned` returns the live `FbOwner`;
`activate(plan, owner)` retains it and reserves one 4 KiB Pascal PDE3 root-shim page from the
driver VRAM window `[local_bytes, fb_bytes)` (top 256 MiB on the 4 GiB board). `allocate_vram`/
`release_vram` refuse or leak-free any lease outside that window; up to 8 per-context shim
pages (system slot preallocated at activation) are tracked with `ensure_root_shim`/
`record_root`, and `unpublish` drops the owner and reservations on stop/remove. New
`nv_win_core::mmu::pascal_wddm` encodes Pascal GMMU v2 page tables for the 47-bit four-level
CPU-virtual WDDM layout: leaf PTEs (4 KiB/64 KiB, video/system-coherent/system-noncoherent),
dual PDE0 big/small halves, single upper PDEs, and the PDE3 root-shim entry pointing entry 0 at
the WDDM root table (PDE2). `fill_gpu_mmu_caps` reports Pascal flags `0xdd` (2 MiB `LargePageSupported` +
64 KiB dual PTE), `leaf_page_table_size_64k = 0x100` (32 PTEs), 47-bit/4-level
CPU_VIRTUAL;
`page_table::apply` routes pre-GSP CPU updates through the Pascal writer (rejects GPU-physical
mode, validates every entry before writing), and `page_table::flush` performs a global
all-PDB/all-VA Pascal MMIO invalidation (`0x100cb8`, `0x100cec`, `0x100cbc`, bounded wait on
`0x100c80` FIFO space/empty) under `gsp_lock`. `SetRootPageTable` for pre-GSP validates a
4 KiB-aligned system-memory root (`segment_id == 0`, 1..=512 entries), reserves the context's
shim page, writes the 32-byte shim through PRAMIN (`Window::write`, selector restored), and
records the root; failures log `PreGspRoot` and never fabricate a successful binding.
`pre_gsp_publish` logs `PreGspVram` `[system_shim, local_bytes, fb_bytes, owner_bytes]`.

**Stage F Pascal channel VA mapping, BAR1 USERD binding and GPFIFO doorbell (`[V]` host
tests):** each context slot holds a PDE3 root-shim page, a Pascal instance-block page, a
512-entry GPFIFO ring page and a 512-byte slice of the shared 4 KiB BAR1 USERD pool page
(slot index = CCSR channel id, slot 0 preallocated for the null-handle system root).
Activation also reserves the USERD pool page and a 6-page BAR1 USERD table/instance block
from the persistent driver VRAM window. `nv_win_core::fifo::pascal_channel` encodes the
Pascal RAMFC words (`0x08`/`0x0c` USERD pointer, `0x10` signature `0xface`, `0x30` acquire,
`0x48`/`0x4c` GPFIFO base/entries, `0x84` pb header, `0x94` subdevice mask, `0xe4`
privileged HCE bit, `0xe8` channel id, `0xf8`/`0xfc` timeslices), the `NVC06F_GP_ENTRY`
format (`GET`/`GET_HI`, `PRIV` bit 8, `LENGTH` dwords, `SYNC` bit 31), the ring producer
(`prepare_submission`, with full-ring, wrap and 40-bit address checks) and the per-channel
`userd_put_offset` doorbell slot offset. Because the Pascal RAMFC/GP-entry address fields
are 40 bits wide, channel mappings live in a private KMD VA window at the top of the
40-bit GPFIFO segment (`CHANNEL_VA_BASE = 0xFF_E000_0000`, PDE2 index 3, PDE1 index 511,
PDE0 index 0, PTE slots `2*channel`/`2*channel+1`). `SetRootPageTable` attaches each
context to a per-root 12 KiB Pascal table set (PDE1/PDE0/PTE pages shared by contexts of
the same WDDM root, created on first use, installed as a video PDE2 entry at root index 3
through `MmMapIoSpaceEx`, and preserved against WDDM level-3 updates in `CpuTable.store`),
writes the root shim and channel RAMFC/PDB (RAMFC GPFIFO base = channel VA, USERD pointer
= pool slot) plus the channel's two PTEs through PRAMIN, flushes posted writes, binds and
enables CCSR (`ccsr_bind_mmio`/`ccsr_enable_mmio`, polling enabled, unbinds on failure),
records the slot and logs `PreGspRoot`/`PreGspChan`. `DxgkDdiDestroyContext` disables and
unbinds CCSR, clears the slot's PTEs when the root table set is shared (or clears the root
PDE2 entry and releases the table set when the last user leaves), returns the slot pages
to the owner and logs `PreGspChan`. `PreGspPublish` also binds the unified Pascal BAR1
host-aperture/USERD table owner (see the BAR1 host-aperture paragraph above), logs
`PreGspBar1` with the dynamic `userd_va`, and restores the previous `0x1704`/`0x2254`
registers plus unmaps the window on stop/unpublish. `PreGspRuntime::submit_command` / `DxgkDdiSubmitCommand` for a published
pre-GSP adapter reads `GP_GET` through PRAMIN, encodes the `NVC06F_GP_ENTRY`, writes it into
the GPFIFO ring through PRAMIN, flushes posted writes, rings the Pascal doorbell by writing
`GP_PUT` through the BAR1 USERD window and queues the WDDM fence; a zero-length submission
queues an immediate fence. A dedicated `pre_gsp_completion_poller` thread reads each
channel's `GP_GET` (per-channel FIFO order, 256-entry pending queue), delivers
`DXGK_INTERRUPT_DMA_COMPLETED` packets through `DxgkCbSynchronizeExecution` +
`DxgkCbQueueDpc`, advances the node's `QueryCurrentFence` counter and acknowledges the queue
only after successful delivery; failed submissions complete with the faulted packet
(type 9). `SetRootPageTable` attaches the channel to the per-root shared table set and
publishes a runlist-0 image of single-channel TSGs (`runlist_descriptor`: Pascal 8-byte TSG
header + channel descriptor from the instance/USERD VRAM addresses,
`NV_PFIFO_RUNLIST_BASE`/`NV_PFIFO_RUNLIST`, bounded `0x2284` pending-bit poll);
`DestroyContext` removes the channel from runlist 0 before unbinding, converting any pending
fences to faulted. A PRAMIN spinlock serializes the shared `0x1700` window across PASSIVE
setup, DISPATCH submissions and poller reads; `PreGspRuntime` uses a state spinlock plus a
mapped `RootPage` handle so `MmMapIoSpace*` is never called under a spinlock. Submission
pushbuffers must live below the Pascal 40-bit GP-entry VA limit (a higher VA fails closed as
a faulted fence); per-channel GR context creation over the persistent golden context is now
host-tested (see the per-channel GR paragraph above) but still must be verified on silicon
before hardware is expected to execute the runlist. `gp106_bootstrap::Heap::release_range` /
`FbOwner::release_range` allow range release without long-lived tokens. Still open for live
Stage F: silicon verification of the host-tested per-channel GR context binding/execution over
the persistent FECS/GPCCS/golden ownership (`Trial\PreGspGrOwn`), the host-tested interrupt
path (PTOP/FIFO engine discovery, the Stage E netlist/GR buffer plan, `pre_gsp::intr_plan`
and kernel `pregsp_intr` behind `Trial\PreGspIntr`; channels are published on runlist 0 and
the completion worker can be woken by GR/CE/PMU/FECS hardware interrupts, with the `GP_GET`
timeout poll retained only as a lost-edge fallback), WDDM large-page allocation behaviour on
silicon beyond the host-tested 2 MiB PTE encoding, live validation of the derived
Pascal EVO VGA-workspace reservation (`0x619f04`) and GP106/Pascal
reserved-region derivation (`0x2a78` fault entries + BAR2 page levels, added to
the host-tested display-instance memory and 4-head ISO heap exclusions alongside
the VGA/display aperture, discovered WPR protected ranges, and BAR1-mapped POST
console range; active VPR fails closed), live verification of the Pascal
BAR1 host-aperture table owner / host-aperture DDIs
(host-tested), and live verification of the host-tested fuse-derived GPU UUID wire-up;
`Trial\PreGspPublish`, `Trial\PreGspGrOwn`,
`Trial\PreGspIntr`, `Trial\PreGspStageE` and `Trial\PreGspStageERun` are host-tested only and
must not be enabled on the dock until the hardware test plan's prerequisite stages are
reviewed.

**Superseded 2026-12-30** (submission and completion in the paragraph above):
both `DxgkDdiSubmitCommand` and `DxgkDdiSubmitCommandVirtual` take the pre-GSP
path, and Windows uses the virtual one for user and paging work because every
node reports GpuMmu support. Each submission appends a release entry that waits
for idle and writes a per-channel completion semaphore; a fence completes when
that semaphore reaches its payload, not when `GP_GET` advances. See
`reports/gp107-pregsp-review-2026-12-30.md`, "Third review".

## 4. Stage gates and logging

`PreGspStage` (`Card=0`, `Firmware=1`, `HardwareBoot=2`, `Inputs=3`) and `PreGspStop` codes
are stable numbers carried in the `PreGspStop` klog record:

| word | content |
| --- | --- |
| 1 | `chip_id` (e.g. `0x137`) |
| 2 | `stage | (NTSTATUS << 32)` |
| 3 | stop code: 1 `HardwareBootNotWired`, 2 `UnsupportedChip`, 3 `NotPosted`, 4 `FirmwareUnavailable`, 5 `FirmwareFormat`, 6 `FirmwareRole`, 7 `InputsUnreadable` |
| 4 | detail: chip ID, register offset, NTSTATUS, parse-error code or role code (GP10x `0..21`, GP102 `0x100..0x114`) |

`PreGspProbe` keeps the two read-only card/protection lines; `PreGspCfg` records the four
Falcon/fuse inputs (`debug_word`, `pmu_hwcfg`, `sec2_hwcfg`, `nvdec_select`); `PreGspFw` records
`loaded | parsed<<8`, record count, the first SHA-256 word of the source driver, and
`error_code<<32 | error_detail`. Diagnostic trial records (only when the corresponding
`Trial\PreGspStage*` value is present): `PreGspStageC` (Stage C preparation result/code),
`PreGspUpload` (gated PRAMIN upload result `[1, primary, shadow, total]` or
`[0, code, detail, 0]`), `PreGspPmu` (Stage D plan `[2, instance, surface, image_bytes |
boot_vector<<32]` or failure tags), `PreGspPmuAcr` (Stage D GP107 six-client shadow `[2,
primary, shadow, total_bytes | clients<<32]` or failure tags), `PreGspPmuStart` (gated PMU
start `[1, falcon_value, cpu_frequency_hz, 0]` / `[0, code, detail, 0]`), `PreGspSec2`
(gated SEC2 runner `[1, run_status, finish_status, saved_irq | word_582<<32 | verified<<63]`
or `[0, ERR_SEC2, detail, 0]`), `PreGspMem` (Stage F memory
plan `[1, fb_bytes, reference_local_span, reference_division_own]` or `[0, code, detail,
0]`), and `PreGspSeg` (Stage F provisional segment preview `[1, local_bytes,
aperture_bytes, flags]` or `[0, code, detail, 0]`). `Trial\PreGspStageE` adds `PreGspGr` tag 2
`[vram_address, total_bytes, bundle_bytes | attrib_bytes << 32]` (staging `total_bytes` stays
`0x26c000`; the lease is `0x46c000` mapped + `0x7000` tables; tag 0 load status, tag 1 parse
error, tag 3 `[code, detail, 0]` preparation failure `ERR_GR = 16`).
With the chained `Trial\PreGspStageERun` gate (Stage C + CUpload + CRun + DRun + Stage E +
ERun all present), the Stage C entry runs `PreGspGrRun` after verified SEC2 + PMU start:
tag 1 `[main | zcull<<32, pm | preempt<<32, golden_step | gpc<<8 | tpc<<16 | rop<<24]`, tag 2
golden failure `[status | step<<32, fecs_mailbox0 | gr_status<<32, unload_failed]`, tag 3
`[17, detail, 0]` (`ERR_GR_RUN = 17`; 0x10 no verified SEC2, 0x11 PMU start failed, 0x12
chained gate absent, 0x50 FECS MAIN context exceeds the 2 MiB golden/MAIN region), tag 4
`[detail, 0, 0]` cleanup/restore failure (staging leases left
unreleased). With
`Trial\PreGspPublish` also present: `PreGspEng` `[1, hardware_count, mask_lo, mask_hi]` or
failure `[0, 15, detail, 0]` (`ERR_ENGINE = 15`; detail 1-6 cache state, `0x10` topology
discovery, `0x1_0000 | NvStatus` inventory, `0x20` no graphics engine, `0x21` duplicate
graphics engine), `PreGspDisp` (state 0 unreadable fuse failure, 1 callback absent, 2
display fused off, 3 `[status|width<<32, height|pitch<<32, physical]`), `PreGspCons`
(`[1, start, end, bytes]` or tag 0 `[detail, 0, 0, 0]`), `PreGspVga` (when
display is on: tag 1 `[raw_0x619f04, extra_bytes, 0]` for a readable register,
tag 0 `[raw, 0, 0]` when unreadable, or tag 0 `[raw, 0, detail]` on checked
overflow), `PreGspResv` (tag 1 `[reserved_base, reserved_size, hidden_bytes]`
for the derived GP106/Pascal reserved region; tag 0 `[raw_2a78, vga_unreadable,
9]` when either essential register is unreadable, which fails publication as
`Display(9)`; tag 0 `[raw_2a78, detail, 0]` on derivation failure, detail 6 for
the 1 MiB reserved-region refusal, 2 overflow or 4 outside VRAM), `PreGspHeap`
(tag 1 `[ltc_count, comptag_bytes, heap_lower_bound]` from
`0x12006c`/`0x17e3f4`, or tag 0 `[raw_ltc, raw_geometry, 0]` unreadable /
`[raw_ltc, raw_geometry, 1]` derivation failure; diagnostic only),
`PreGspDispRes` (tag 1 `[start, end, bytes, 0]` for the Pascal EVO top-of-VRAM
reservation: derived reserved region + ISO heap `0x240000`; tag 0
`[detail, 0, 0, 0]` on failure, with detail 9 for unreadable registers and 6
for the reserved-region limit), `PreGspUuid` (`[1, uuid_lo, uuid_hi, 0]` or
`[0, 0, 0, 0]`), `PreGspIntr` `[intr_trial_on, bar1_bound, host_present, 16]`,
`PreGspIntrCfg` (with `Trial\PreGspIntr`: `[1, gr_bit, ce_mask | nonstall<<32, stall |
rearm<<32 | vector_mask<<40]` or `[0, detail, 0, 0]`), `PreGspIntrEn` (completion-thread
hardware enable: `[1, nonstall_mask, stall_mask, rearm_code]` or `[0, code, 0, 0]`),
`PreGspIntrTop` `[flags, slots | stuck<<32, pgraph | pgraph_after<<32, parked | foreign<<32]`,
`PreGspIntrSrc` `[fecs_host, fecs_falcon | gpccs_falcon<<32, pmu_status, pmu_pending]` (both
capped at 64 records per start), `PreIntrNoS` when the synchronized switch falls back direct, `PreGspGrOwn` (persistent GR
ownership: tag 1 `[1, instance_fb, staging_total | table_bytes<<32, golden_step | gpc<<8 |
tpc<<16 | rop<<24]` with staging `0x26c000` and table block `0x7000` for the `0x473000`
combined lease, tag 2 `[2, main | zcull<<32, pm | preempt<<32, 0]`, tag 5 `[golden_fb,
golden_va, capacity]` with capacity `0x200000`, tag 3 `[status | step<<32, fecs_mailbox0 |
gr_status<<32, unload_failed]`, tag 4 `[detail, 0, 0]` cleanup, tag 0 `[18, detail, 0, 0]`;
`ERR_GR_OWN = 18`, detail `0x50` when the FECS MAIN context exceeds the 2 MiB golden/MAIN
region), `PreGspPub` (publication result `[1,
fb_bytes, local_bytes, aperture_bytes]` or `[0, code, detail, 0]` with code 4 not published /
5 VRAM reserve / 6 root shim / 7 BAR1 host-aperture/USERD binding / 8 channel submission /
9 runlist submission / 10 engine discovery / 11 interrupt route configure / 12 persistent GR
ownership / 13 POST-display/console reservation), `PreGspVram`
`[system_shim_fb, local_bytes, fb_bytes,
owner_bytes]`, `PreGspBar1` (binding `[1, userd_pool_fb, userd_va, bar1_table_fb]`, where
`userd_va` is the published host-aperture end (224 MiB for a 256 MiB BAR1) or `0x200000`
without a host aperture; restore failure `[0, previous_block, previous_userd, 0]`, or failure
`[0, code, detail, bar1_pa]`), `HostApMap` (first 24 calls: `[first_aperture_page, first_segment_page, count, segment_id]`),
`HostApUnmap` (first 24 calls: `[first_aperture_page, count, 0, 0]`) and
`HostApMapErr`/`HostApUnmapErr` on a rejected run or BAR1 invalidate failure,
`PreGspRoot` (per-context root shim result `[1, h_context, root_pa, shim_fb]` or
tag 0 `[code, detail, 0, 0]`; with GR ownership, GR context copy/header/map failures log code 6
detail 7/8, and a TLB flush failure logs code 6 detail `0x1000 | low12(NvStatus)`;
a failed root replacement is aborted/retired and logs `PreGspHeld` if the
channel cannot be stopped),
`PreGspGrCtx` (with `Trial\PreGspGrOwn`: tag 1 `[channel, gr_ctx_fb, gr_ctx_va]` on a
published SetRootPageTable), `PreGspRunlist` (success `[1, entries, runlist_fb, 0]`, failure
`[0, code<<32 | detail, 0, 0]`), `PreGspSub` (success `[1, fence<<32 | channel, put, va]`
for a hardware submission, zero-length `[2, fence<<32 | channel, 0, 0]`, failure
`[0, code<<32 | detail, fence, va]`; paging buffers with commands and stock
GPFIFO lists fault closed), `PreGspChan` (channel bind `[1, channel, instance_fb,
h_context]`, unbind/release `[0, channel, instance_fb, h_context]`, or
`[u64::MAX, code, detail, h_context]` on failure), `PreGspTlb` `[nv_status,
h_context, start_va, end_va]` on a failed Pascal per-PDB or global fallback TLB
invalidate, `PostRelNo` `[target_id, 0/2, 0, 0]` when POST-display release
refuses, and, on stop/remove, `PreGspUnpub` `[fb_bytes, local_bytes, 0, 0]`. `PreGspStageC` tag 4 records a pool
allocation failure for the Stage C prepared set; tag 3 records preparation errors. Absent the
explicit `Trial\PreGspPublish` gate none of these changes the Code 43 result; with that gate
present and its preconditions met the adapter is published, otherwise it remains fail-closed to
Code 43. The first-hardware-test procedure, safety envelope and rollback runbook are in
`gtx1050-hardware-test-plan-2026-12-29.md`. Each future hardware stage adds its own
`PreGspStage`/stop pair and
klog receipt before the next stage is attempted; every stage refuses if its precondition or
completion token is missing.

**Round-3 consolidation (2026-12-30, host-tested `[V]` only):** the
authoritative branch `fix/gp107-pregsp-review-round-3` consolidates the
concurrent round-3 implementations while preserving
`fix/gp107-pregsp-review-round-3-opencode` unchanged for comparison. The
release-semaphore completion path is retained as primary and independently
verified at the encoding, payload/wrap, two-entry GPFIFO accounting, channel
lifetime, completion/preemption, reset-quiescence and teardown boundaries;
`GP_GET` is never treated as execution completion, and live hardware execution
remains behind the absent `Trial\PreGspPublish` readiness gate (release
behavior is host-tested, not silicon-verified). Root replacement uses one claim
model plus `abort_root_replacement` on every failed transition (stop/quarantine,
retire ownership, preserve shared tables, retain GPU-visible pages, recover on a
later complete replacement) with injected failure tests instead of a parallel
transition enum. Display reservations distinguish unreadable registers
(`Display(9)`) from invalid/1 MiB derivations (`Display(6)`), use checked
arithmetic and the values above. POST-display release retains conservative
refusal behind a permanently false readiness gate and never treats cached child
state as current connectivity; the ported target/mode helpers and
`post_display_current` preflight are tested. Removed-adapter reset propagates
failed synchronized retirement and retains pending records/epoch for retry (no
fence rewind, no device access after removal). The installer resolves each
verified adapter's exact class key (`DEVPKEY_Device_Driver` or
`Enum\<InstanceId>\Driver`), validates all intended destinations before writing,
and preserves all start/Code 43/restart gates (37 mocked cases). See
`reports/gp107-pregsp-review-2026-12-30.md`, "Round 3 consolidation".

Consolidated validation (`target\validate-after-consolidation.log`): **ALL 6/6
validation gates passed**; workspace lib 6155 passed / 164 ignored, release
miniport 581 passed, Python stage-Pascal 31 tests (1 skipped) and
install-driver 37 cases, release `.sys` 915,968 bytes SHA-256
`032bea0d8d4b0bad3471cd153794b49ae7195ee30dc248261de353bdc251c9c8`, PE gate
`passed: true`, largest stack 904 B, 0 SIMD, 0 errors (only the pre-existing
`LNK4216` linker-info warning). Consolidated commits: `8b45be3`
(kernel/core/tests), `36ec8cb` (tools), documentation on top.

## 5. Verification plan

- **Offline (`[V]`, this branch):** `firmware_pack::tests::validate_for_chip_checks_gp10x_and_gp102_roles`,
  `pre_gsp::start::tests::*` (cold GP107M, missing/invalid/incomplete GP10x/GP102 containers,
  no BAR0 writes, stop-line buffer bounds), `start_gate::tests::*` (GP10x admission, GP100 and
  other families still refused, Blackwell2 unchanged), miniport `firmware.rs` loader tests
  (staged path, missing file, read failure), full `tools\validate_all.ps1` + PE hygiene gate.
- **Disposable VM next:** Windows 11 test-signing guest with the GPU passed through; stage
  `pascal_gp10x.bin` into `C:\Windows\System32\drivers`; collect `nvwin_klog.txt`. Current
  build must show `PreGspProbe`, `PreGspFw` (43 records for the 582.78 container) and
  `PreGspStop` code 1 (`HardwareBootNotWired`) on a POSTed GP107M/GP102, and Code 43; a cold
  card shows code 3 (`NotPosted`); a missing container shows code 4 with `0xc0000034`. No
  register writes occur, so this run is safe for the card.
- **Per-stage live gates after that:** each stage is enabled only in a VM with KDNET/dump
  capture, and only when its offline receipt + firmware-role validation tests pass. Bare
  metal on the dock is the last step, never the first (AGENTS.md section 2).
