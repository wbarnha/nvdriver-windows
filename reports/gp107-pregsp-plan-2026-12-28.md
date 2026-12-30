# GP107M (GeForce GTX 1050 Mobile, `10de:1c8d`) pre-GSP bring-up plan

28 December 2026. Fork `wbarnha/nvdriver-windows`, branch `feat/gp107-pregsp`, base `main` = upstream `686031c`.

## Target hardware

- **GPU:** Lenovo Thunderbolt 3 Graphics Dock, `NVIDIA GeForce GTX 1050` (GP107M, mobile), `PCI\VEN_10DE&DEV_1C8D&SUBSYS_506717AA&REV_A1`, 4 GiB Micron GDDR5, VBIOS `86.07.3c.00.46`, 640 SP / 40 TMU / 16 ROP, 1354/1494 MHz core, 7009 MHz memory, 75 W TDP reported by `furmark --gpuinfo`.
- **Host:** ThinkPad X13 Yoga Gen 1 (`20SY`), Windows 11 Pro 26H2 build 26300.10251, Intel UHD Graphics 31.0.101.2135 drives the internal panel; the dock GPU sits behind the dock's Thunderbolt 3 bridge (`8086:15d3`, dock NVM 26.0) and is hot-pluggable.
- **Stock driver on the machine:** 582.78 / 32.0.15.8278, `nvlddmkm.sys` in DriverStore `nvlti.inf_amd64_fc2271e4849237c2` (110,691,560 bytes).
- **Context:** stock 582.78 + this dock suffers sporadic Thunderbolt link drops -> `nvlddmkm` Event 14 -> GPU Code 43, hot-plug states Code 47 / xHCI Code 10, and kernel PnP-worker bugchecks on GPU disappearance (see `wbarnha/thinkpad-x13-dock-drivers` stress-test log, 2026-12-28). An alternative driver does not fix a physical/TB link drop, but it gives us control over GPU reset/removal handling and is the requested project.

## Gap analysis on `main` @ `686031c` `[A]`

| Area | Current state | Gap for GP107M |
| --- | --- | --- |
| Identity table (`src/nvidia/src/hardware.rs`, `PRODUCTS`) | Pascal entries incl. `0x1c82` GTX 1050 Ti, `0x1c03`, `0x1d01`, `0x1b06`, `0x1b00/1b02/1b38/1b80/1b81/1bb3`, `0x15f8/15f9` all `ArchFamily::Pascal`, `Route::PreGsp` | **`0x1c8d` is not in `PRODUCTS`**. `device_names.rs` already carries the 580.178.04 rows for `0x1c8d` (e.g. index 110, 116 = "NVIDIA GeForce GTX 1050" / "with Max-Q Design"). |
| INF (`packaging/inf/nvdriver_wddm.inf`) | 25 PCI IDs; Pascal targets P100 `15F8`, GTX 1080 Ti `1B06`; no `1C8D`, no `1C82` | `1C8D` entry + string needed to bind the test package to the dock GPU. |
| StartDevice gate (`src/nvidia/src/gpu/start_gate.rs`, `kernel-wddm/src/dxgk.rs` ~2922) | `start_device_gate(Pascal)` = `Unsupported(NoPreGspStartPath)`; read-only `PreGspStateProbe` logged; `dxgk_ddi_start_device` refuses before GSP/FLR; only `ArchFamily::Blackwell2` runs `try_start_live` (~2955) | No live start path for any pre-GSP family. |
| Pre-GSP boot (`src/nvidia/src/gpu/pre_gsp/`) | `boot_pre_gsp_gpu_timed` = devinit -> MC reset/enable -> ACR (WPR1, HS) -> LS PMU -> GR FECS/GPCCS start; unit-tested with fakes only; **no kernel caller**. `vbios_devinit.rs` has `ChipId::Gp107` (chip id `0x137`) and `uses_gp107_sequence()`; `state_probe.rs` mentions GP107M goldens | Wire this pipeline into StartDevice; supply `AcrWprConfig` + `pmu_init_frame` from the staged firmware; handle BARs, unwind, VRAM/MMU and WDDM publication without a GSP session. |
| Firmware (`src/nvidia/src/gpu/firmware_pack.rs`) | `NVRSFW01` container parser; `DRIVER_STORE_PASCAL_FILENAME = "pascal_gp10x.bin"`; role tables (GP10x + GP102, 43 roles) include the `gp107-acr` and `gp107-pmu` packs; real-container test gated by `NV_WIN_PASCAL_FIRMWARE` | Kernel loader must read the container from `\SystemRoot\System32\drivers\` and feed the pre-GSP boot. |

Upstream context: issue `#86` (Pascal tier, GP102 / GTX 1080 Ti). `#88`-`#91` merged (fail-closed gate, staging tool, Pascal firmware staging, read-only probe). Pascal live boot has no PR yet.

## Local verification done 2026-12-28 `[V]`

- Toolchain installed: LLVM 23.1.7 (`winget LLVM.LLVM`), WDK `10.0.26100` (`winget Microsoft.WindowsWDK.10.0.26100`; `ntoskrnl.lib` present), repo Rust `1.100.1` auto-installed by rustup from `rust-toolchain.toml`.
- `python tools\stage_pascal_firmware.py --sys <DriverStore nvlti...\nvlddmkm.sys>` against the installed 582.78 driver: source build 582.78, **43/43 roles resolved** (including `gp107-acr` and `gp107-pmu` records), container written to `target\pascal-fw\pascal_gp10x.bin` (408,896 bytes, SHA-256 `B87793F4AB0E0A142838C6098731A6508CB748DEEF5E1CCC097B142EACC7A5B4`).
- Baseline on `686031c`: `cargo fmt --check` (workspace + kernel-wddm), `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` passed (`target\validate-baseline.log`, `target\gate4-workspace-tests.log`); the first full `validate_all.ps1` run hit the 900 s shell timeout during the cold test build, so gates 5-6 were not reached in that run.

## P0 landed 2026-12-28 (branch `feat/gp107-pregsp`)

- `src/nvidia/src/hardware.rs`: added `p(0x1c8d, "NVIDIA GeForce GTX 1050", ArchFamily::Pascal, Route::PreGsp)` to `PRODUCTS` and `(0x1c8d, ArchFamily::Pascal, Route::PreGsp)` to the generation sweep in `admits_rtx_5090_and_rejects_non_nvidia`. The entry matches the existing `hardware/device_names.rs` row (generic `0x1c8d` → "NVIDIA GeForce GTX 1050", Max-Q subsystem rows unchanged).
- `packaging/inf/nvdriver_wddm.inf`: added `%NV_GTX1050M_DESC% = NvDriver_WDDM_Install, PCI\VEN_10DE&DEV_1C8D` and `NV_GTX1050M_DESC = "NVIDIA GeForce GTX 1050 (nvdriver-windows)"`, and updated the Pre-GSP section comment to `Pascal (GP100 / GP102 / GP107)`.
- `start_gate.rs` was untouched in P0: `start_device_gate(Pascal)` stayed `Unsupported(NoPreGspStartPath)`, so StartDevice failed closed (Code 43) and logged the read-only `PreGspProbe` lines, exactly as for GP102. (Changed in P1/P2 below: GP10x Pascal now enters the fail-closed preflight; Blackwell2 is unchanged.)
- Validation after P0:
  - `tools\validate_all.ps1` gates 1/6-5/6 passed (`target\validate-after-p0.log`): fmt (workspace + kernel-wddm), clippy `-D warnings`, `cargo test --workspace` + example/miniport/Python gate tests, `check_wddm_callbacks.py`, release `.sys` build (`target\wddm\nvdriver_wddm.sys`, 632,320 bytes, LNK4216 warning only).
  - Gate 6 passed when run with `C:\Program Files\LLVM\bin` on `PATH` (the `validate_all.ps1` shell did not inherit the updated user PATH, so `llvm-objdump` was not found): `check_kernel_module.py` → `passed: true`, 0 errors, imports 70 `ntoskrnl.exe` + 2 `HAL.dll`, largest stack 888 B, 0 SIMD; `test_pe_gate_cases.py` 8 OK, `test_ntoskrnl_def.py` 6 OK, `test_wddm_callbacks_gate.py` 11 OK.
  - `tools\package_driver.ps1` (no `-Sign`): `Inf2Cat /os:10_VB_X64` signability test `Errors: None`, `Warnings: None`, `target\package\nvdriver_wddm.cat` generated.

## P1/P2 preflight landed 2026-12-28 (branch `feat/gp107-pregsp`)

- `firmware_pack.rs`: `is_gp10x_chip(chip_id)` (`0x132/0x134/0x136/0x137/0x138`), `MissingPascalRole`, `Error::{code,name}`, and `Pack::validate_for_chip(chip_id)`: all 22 GP10x roles for every GP10x chip, plus the 21 GP102 roles for GP102 (`0x132`). Unit test covers a full 43-role container, GP107 without the GP102 pack, GP102 missing `gr_netlist`'s neighbours, a missing GP10x role, and GP100/unknown rejection.
- `pre_gsp/start.rs`: fail-closed preflight `attempt_start` used by StartDevice. It reads the ten `PreGspStateProbe` registers (shared borrow, zero writes), logs the two `PreGspProbe` lines, reads the four Falcon/fuse inputs `0x10ac08`/`0x10a108`/`0x87108`/`0x21644` read-only and logs `PreGspCfg`, stops `NotPosted` when `0x2240c` bit 1 is clear, stops `InputsUnreadable(register)` if one of the first three inputs is all-ones/`0xbadf....`, otherwise calls `load_pascal_firmware` (PASSIVE `load_driver_store_pascal_fw`, `\SystemRoot\System32\drivers\pascal_gp10x.bin`), parses `NVRSFW01`, runs `validate_for_chip`, logs `PreGspFw` (loaded/parsed flags, record count, source-SHA first word, error code/detail), and always stops at `HardwareBootNotWired` with `STATUS_NOT_SUPPORTED`. `PreGspStop` record = `[chip_id, stage | status<<32, code, detail]` plus a formatted `klog` line. Stages: 0 `Card`, 1 `Firmware`, 2 `HardwareBoot`, 3 `Inputs`. Codes: 1 `HardwareBootNotWired`, 2 `UnsupportedChip`, 3 `NotPosted`, 4 `FirmwareUnavailable`, 5 `FirmwareFormat`, 6 `FirmwareRole`, 7 `InputsUnreadable`. Kernel side logs `PreGspCfg` via `KernelPreGspStart::log_config`.
- `start_gate.rs`: `StartGate::PreGspBoot` and `start_device_gate(family, chip_id)`: GP10x Pascal enters the pre-GSP preflight; GP100 (`0x130`), Maxwell and Volta remain `Unsupported(NoPreGspStartPath)` with the old refusal logs; GSP-era and Blackwell2 paths unchanged. `admit_or_refuse` returns `Ok` for GP10x Pascal.
- `kernel-wddm/src/dxgk.rs`: after the gate, `ArchFamily::Pascal` calls `attempt_start` through `KernelPreGspStart` (which owns the loaded `FirmwareBuffer` and logs `PreGspProbe`, `PreGspFw`, `PreGspStop` via klog/DbgPrintEx) and returns `NOT_SUPPORTED`, unwound by `finish_start` -> `stop_runtime`. No VBIOS probes, GSP commands, FLR/SBR or writes run on this path.
- Miniport fixture test `pascal_container_loader_reads_the_staged_driver_store_file` covers the staged path string, successful read, missing file and read failure with pool balance.
- The earlier plan wording ("map roles to `AcrWprConfig` and `pmu_init_frame`", "call `boot_pre_gsp_gpu_timed`") assumed the fixture pipeline in `pre_gsp/mod.rs`; that pipeline is a fake-register unit-test model (no firmware upload, WPR/instance pages or DMA) and is **not** wired to hardware. The real GP107/GP10x flow (decoded WPR/ACR/PMU/FECS images, instance/page-table allocations, PRAMIN/BAR2 transfers, stage gates) is designed in [`pascal-pregsp-design-2026-12-28.md`](pascal-pregsp-design-2026-12-28.md).
- Validation after P1/P2 (`[V]`, final tree, `target\validate-after-pregsp-final.log`):
  - `tools\validate_all.ps1` with `C:\Program Files\LLVM\bin` on `PATH`: **ALL 6/6 GATES PASSED** (exit 0): fmt (workspace + kernel-wddm), clippy `-D warnings`, `cargo test --workspace` + examples + miniport fixture tests (443 passed in the miniport callbacks binary) + Python gate tests, `check_wddm_callbacks.py`, release `.sys` build (`LNK4216` exported `DriverEntry` warning only), PE gate `passed: true` with 644,096 bytes, largest stack 888 B, 0 SIMD, 0 errors, imports 70 `ntoskrnl.exe` + 2 `HAL.dll`.
  - Targeted: `gpu::firmware_pack` 10/10 passed (with `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`: 43 records, source SHA-256 prefix `ae938460`), `gpu::pre_gsp::start` 7/7 passed, `gpu::start_gate` 13/13 passed, miniport `firmware::tests::pascal_container_loader_reads_the_staged_driver_store_file` passed.

## Stage B offline groundwork landed 2026-12-28 (branch `feat/gp107-pregsp`)

- New `src/nvidia/src/gpu/pre_gsp/pascal_images.rs`: host-side composition of the GP10x
  image set from the staged container, with no register writes and caller-owned buffers.
  - `sizes(pack)`: requires all 22 GP10x roles plus `Gp102Role::AcrBlCode`/`AcrBlHeader`
    (the tagged `0x11401d8` SEC2 loader pair from the `gp102-r580-l2` pack) and returns
    `Sizes { acr_bytes, loader_bytes, wpr_scratch_bytes }`.
  - `request(pack, workspace, scratch)`: `gp106_wpr::request` for the PMU + SEC2 clients.
  - `compose(io, pack, inputs, acr, loader, wpr, scratch, workspace)`: `gp106_acr::prepare`
    (two `0x10ac08` fuse reads via caller `RegisterIo`) + `gp106_acr::patch_wpr` with the
    final WPR region, `gp106_acr::prepare_loader`, and `gp106_wpr::compose_into` for the
    PMU + SEC2 shadow image. Checks all buffer lengths before the first register read.
- Tests (`[V]`): synthetic pack missing `AcrBlCode` → `MissingRole(Gp102(AcrBlCode))`;
  buffer-too-small checks return `Buffer(...)` with zero fuse reads; real 582.78 container
  (`NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`): for `debug_word` `0` and
  `1<<20` with `hwcfg` `0x400e0100`/`0x20420100` → ACR image 17,152 bytes with layout
  `[0, 256, 11008, 4096, 1, 256, 10752, 256, 0]`, SEC2 loader 512 bytes / entry `0xfd`,
  WPR request `0x82000` logical / `0xa0000` allocation / `0x20000` alignment / attributes
  `[12, 12]`, composed total `0x82000`, clients PMU (`0`) then SEC2 (`7`), all trailing
  sentinels untouched.
- Full-client WPR (`wpr_blob.rs`): new `Firmware::Gp102` record table for the staged
  container (`GP102_RECORDS`: netlist `0x11482d0`, FECS `0x11492f0/0x11493f8/0x1148ae0`,
  GPCCS `0x114a478/0x114a568/0x1149c98`, NVDEC `0x11471c0/0x1147190/0x11475f8`, PMU
  `0x114f698/0x114f680/0x114b120`, SEC2 `0x1153af0/0x1153b08/0x1153b20`). `Firmware::Gp102.compose_into`
  builds the 5-client WPR shadow (NVDEC, GPCCS, FECS, PMU, SEC2) or the 4-client compute
  image (`nvdec_select_word: None`); `Some(false)` (alternate NVDEC records) returns
  `Unsupported::NvdecAlternateRecords`. Test `wpr_blob::tests::gp102_full_client_image_composes_from_staged_container`
  (env-gated on `NV_WIN_PASCAL_FIRMWARE`) passed on the real container for debug `0` and
  `1<<20` with `hwcfg` `0x400e0100`/`0x20420100`: 5 clients total/logical `0xc6000`,
  allocation `0xe0000`, alignment `0x20000`; 4 clients `0x8d000` / `0xa0000`.
- Region staging (`wpr_blob::stage_gp102`): `stage_gp104`'s placement logic is generalized
  to `StagedRegions` (`Gp104Regions`/`Gp102Regions` aliases). `stage_gp102` reserves
  primary + shadow regions from `mmu::placement::InternalHeap` (`0xe0000` allocation,
  `0x20000` alignment for 5 clients), composes at the granted primary address, and releases
  both grants on failure (`NoSpace` leaves the heap unchanged). Env-gated test
  `wpr_blob::tests::gp102_staging_reserves_both_regions_and_rolls_back_no_space` passed on
  the real container: primary `0x1defe0000`, shadow `0x1def00000` (5 clients), release
  restores `0x1def00000..0x1df0c0000`; 4-client case grants `0x1defe0000`/`0x1def40000`
  with `0xa0000`; alternate NVDEC selection fails before any grant.
- Stage C upload glue behind fakes (`pre_gsp::pascal_images::tests::staged_container_images_pass_stage_c_pramin_upload_with_mock_memory`):
  on the real container, `wpr_blob::stage_gp102` (5-client WPR primary/shadow) +
  `gp106_acr::prepare`/`patch_wpr` + `prepare_loader` + `mmu::gp106_sec2::Mapping::prepare`/`dma_descriptor`
  + `gp106_upload::upload` through `pramin::Window` into the shared mock framebuffer service.
  Asserts primary/shadow contain the composed `0xc6000` bytes, HS image and six page
  tables land at mapping addresses, descriptor `0x20 == 1`, and region release restores the
  heap. No real registers are touched.
- Stage C HS runner behind fakes (`gpu::gp106_sec2_run::tests::staged_gp10x_container_runs_mapped_sec2_hs_runner_with_mock_bus`):
  real container ACR image (17,152 B) + patched WPR + descriptor + SEC2 loader (512 B,
  entry `0xfd`) driven through `gp106_sec2_run::run` with the mock Bus: success retires
  instance/space/pinned/mapped and restores IRQ mask `0x200`, writes boot0 `0x137000a1` to
  `BASE+0x84`; re-submission is `Error::State` with no IO; `map_image` failure keeps
  ownership and `finish()` retires it. Test passed with `NV_WIN_PASCAL_FIRMWARE`.
- Kernel Stage C adapters (`kernel-wddm/src/pci.rs`, `kernel-wddm/src/pregsp.rs`):
  `MappedBar0: RegisterIo` (range-checked reads/writes), `AlignedDma` over `DmaAllocation`
  with pure `align_within`, and read-only `stage_c_prepare` (DMA-backed temp WPR compose ->
  exact 128 KiB-aligned primary/shadow, ACR HS image + `patch_wpr`, SEC2 loader, 6 page
  tables, HS image, `Mapping`/descriptor, validated loader; workspace in zero-filled pool
  memory). `Trial\PreGspStageC` gates `run_stage_c_entry` in StartDevice: logs
  `PreGspStageC`, performs no register write/upload/start, still returns Code 43.
  Host-mock tests (`tests/miniport/pregsp.rs`, `use_distinct_phys` helper): `RegisterIo`
  bounds/round-trip, `align_within`, `AlignedDma` alignment/pool balance, and full
  real-container preparation (WPR `0xe0000`, 5 clients `0xc6000`, ACR 17,152 B, loader
  512 B/entry `0xfd`, descriptor `0x20==1`, disjoint spans, pool balanced).
- Stage D PMU offline glue (`pre_gsp/pmu_plan.rs` + `pmu_ls_start_tests`): `plan` decodes
  `PmuLsLayout`, validates `PmuLsImage`/`PmuLsSig` (Falcon 0), bounds-checks the loader,
  places the PMU instance/surface with `gp104_pmu_init::Framebuffer::place` and builds
  `pmu_ls_start::Inputs` (GP107 boot vector `0x5e00`, OS word `0x0249_8436`). Env-gated
  test drives the real container plan through `gp104_pmu_init::start` with a combined
  scripted `pmu_ls_start::Io + pmu_fbq::Io` model: INIT delivered, receipt frequency
  540,000,000 Hz / surface VA `0x400_0000` / params `(1<<29)|surface_bytes`; rejected INIT
  returns `INVALID_STATE`, marks transport failed/not ready. Real container: PMU image
  300,288 B, bootloader 255 B, app 300,032 B, sig version 2, framebuffer
  `0x100000000`/`0x100007000`/`0x10020f000`.
- Stage E graphics offline glue (`pre_gsp/gr_plan.rs` + `gp104_gr_boot_tests`):
  `validate_fecs_and_gpccs` checks real FECS/GPCCS records (Falcon 2/3 signatures),
  `parse_netlist` decodes `Gp102Role::GrNetlist` (90,504 B) via `firmware_unpack` and
  parses `NetlistInitLists`. Env-gated test drives the real netlist through
  `gp104_gr_boot::init_gr` + `create_golden` with the mock P4 GR model: 4 GPC / 20 TPC /
  8 ROP, nonctx 2,472 B, bundle 7,680 B, ctx 6,216 B, method 12,288 B, golden
  `(OK, step 7, unload_failed=false)`. `gr_fecs_start` remains the GV100 sequence; GP107
  FECS/GPCCS bootstrap/start and GP107 GR tables need REA/port.
- Post-Stage-E work (2026-12-29, one follow-up commit):
  - Gated Stage C upload (`Trial\PreGspStageCUpload`): `pregsp::stage_c_upload` drives
    `gp106_upload::upload` through `pramin::Window` with the prepared WPR/ACR/SEC2 buffers,
    logs `PreGspUpload` `[1, primary, shadow, total]` / `[0, code, detail, 0]`; framebuffer
    writes only (no Falcon start, no WPR1/engine register). Host-mock test on an 8 MiB
    synthetic BAR0 map: upload succeeds, WPR total `0xc6000`, pool balanced.
  - Stage D kernel adapter (`pregsp::stage_d_prepare`): validates the container, allocates
    zeroed contiguous DMA (`INSTANCE_BYTES + 4096-aligned SURFACE_BYTES = 0x20f000`), runs
    `pmu_plan::plan` against `[start, start+0x20f000)`, checks exact placement; test verifies
    buffer size, 4 KiB-aligned instance, `+0x7000` surface, `+0x20f000` end, inputs/vector/OS
    word/image/loader/sig, zeroed buffer and pool balance. StartDevice hook
    `run_stage_d_entry` behind `Trial\PreGspStageD` logs `PreGspPmu` tag 2
    `[instance, surface, image_bytes | boot_vector<<32]` or failure tags (0 load, 1 parse,
    3 prepare `[code, detail]`); no register write or PMU transport.
  - Stage F WDDM scaffold (`pre_gsp/wddm_plan.rs`, `pregsp::stage_f_plan`/`stage_f_report`,
    `Trial\PreGspStageF`): read-only `PreGspStateProbe` VRAM decode (`0x100ce0`) + BAR1 ->
    `fb_bytes`, reserved-aware `windows_local_upper_bound` (>= 256 MiB), GSP-era reference
    `local_span`/`division`/`aperture`; logs `PreGspMem` `[1, fb_bytes, span, own]` or
    `[0, 11, detail, 0]` (detail 1 VRAM unknown, 2 BAR1 missing, 3 VRAM too small). No
    adapter publication; Code 43 unchanged. `dxgk.rs` remaining blockers documented:
    `coherent_aperture_bytes` requires GSP ABI R620, `ctx.fb_bytes` comes only from a GSP
    session, and pre-GSP segments/host aperture/interrupts need Pascal code.
  - GP107 six-client PMU ACR shadow (`wpr_blob::Firmware::Gp107`, `stage_gp107`): adds
    `FALCON_DPU = 1`, `Inputs::dpu_hwcfg` (register `0x627108`), `DPU_ARGUMENT_BYTES = 0x20`,
    `GP107_RECORDS` (`DpuLsDesc` `0x114c290` len `0x294` v4, `DpuLsImage` `0x114c278`,
    `DpuLsSig` `0x1147a60`), client order NVDEC/GPCCS/FECS/DPU/PMU/SEC2 with lazy DPU and
    DMEM arguments `dmem_bytes(dpu_hwcfg)-0x20`; GP107 rounding = 0x40000-aligned region
    (`0x100000` logical=allocation, attrs `[12,12]`; compute-only `0xc0000`). Real-container
    test verifies six clients, headers/terminator, DPU image 72,960 B / `argc=1` /
    `argv=0xffe0`, LSBs `0x300/0x39300/0x3df00/0x44800/0x56e00/0xa0600`, compute fallback,
    alternate-NVDEC refusal, `stage_gp107` `NoSpace` rollback and release.
  - Second follow-up (offline glue after the first push):
    - `pre_gsp/pmu_instance.rs`: GP107 GP100 small-page instance image builder (7 pages =
      instance block + root + 3 directories + 2 PTE leaves; root at `0x200`, VA limit
      `0x23ff_ffff` at `0x208`, PTE directory entries `0x4208`/`0x4218`, 520 PTEs for
      `0x207a00` bytes from VA `0x4000000`; rejects misalignment/range/layout/buffer size).
      `stage_d_prepare` now builds this image into the first seven DMA pages.
    - `pre_gsp/pmu_acr.rs`: `REG_DPU_HWCFG_627108`, `GP107_CHIP_ID = 0x137`,
      `is_readable_dpu_hwcfg`, `inputs` from `PreGspConfig`+`dpu_hwcfg`, `check_region`
      (0x40000-aligned shadow/protected/size, protected=shadow+size, 40-bit end),
      `compose` requiring `0x100000`/`0x40000`/6 clients (or `0xc0000`/4 without NVDEC);
      real-container test both modes.
    - `kernel-wddm/src/pmu.rs`: `PmuIo` over `RegisterIo` + `pramin::Window` implementing
      `pmu_ls_start::Io` + `pmu_fbq::Io` + `RegisterIo` + `FuseDiagnostics` (page-ordered
      instance/root/directory writes, BUS_FLUSH + GP100 PDB invalidate, surface address at
      `+0x10600`, surface bounds/round-trip, QPC 2 s deadline, feature/page-size policies,
      IRQSTAT interrupt pass, `pmu_level` clock/fuse). Host tests in `tests/miniport/pmu.rs`
      with a simulated PRAMIN bus; not wired to StartDevice yet (live PMU start waits on
      Stage C receipts).
    - Kernel Stage D entry now also reads `0x627108`, checks GP107 id, composes the
      six-client PMU ACR shadow in two `0x40000`-aligned DMA regions via
      `stage_d_pmu_acr_prepare` and logs `PreGspPmuAcr` `[2, primary, shadow, total|clients<<32]`
      (test `stage_d_pmu_acr_prepare_composes_six_client_shadow_in_dma` on real container).
    - Stage F `wddm_plan`: `SegmentFormat` (type 2/5/11), `SegmentPlan::write_segment`,
      `WddmMemoryPlan::segments(host)` with local = `windows_local_upper_bound & !0xffff`,
      default 8 GiB aperture, flags `0x0010_0091`/`0x0008_0800` (+`0x2000` host aperture in
      modern only); `pregsp::stage_f_segments` + `PreGspSeg` log; dxgk passes
      `ctx.bar1.host_aperture()`; `dxgk::write_pre_gsp_segments` writes type 2/5/11
      descriptors from the segment plan without the R620 coherent-aperture path (host-tested;
      now routed by `query_segments` when `Trial\PreGspPublish` publishes the adapter).
    - `reports/gtx1050-hardware-test-plan-2026-12-29.md`: isolated-vs-laptop test-signing
      options, phases 0-3 with trial keys and expected klog records, rollback/recovery,
      decision required; no host changes made.
  - Third follow-up (gated SEC2 runner + PMU start wiring, offline-tested):
    - `kernel-wddm/src/sec2.rs`: `KernelSec2Io` implements `RegisterIo`,
      `gp106_sec2_control::Io` (QPC 4 s deadline, `KeStallExecutionProcessor` delay),
      `gp106_sec2_tlb::Io` (flush/invalidate timer), `control::Retire` (idempotent stage
      flags) and `gp106_sec2_run::Services` (`create_space` records Stage C-owned
      instance/space/pinned, `map_image` requires uploaded mapping and calls
      `gp106_sec2_tlb::publish` for flush/PDB invalidate, returning Executed statuses as
      `Ok(status)` and Service errors as `Err`).
    - `pregsp::stage_c_sec2_inputs` reads PMC_BOOT_0 at register 0 and PTOP/FIFO SEC2
      inputs; `run_stage_c_runner` builds the `boot::Loader`, runs `gp106_sec2_run::run`,
      always calls `State::finish`, and marks `Sec2Receipt.verified` only when run/finish
      are OK, completion is OK, IRQ restored and all resources retired.
    - `run_stage_c_entry` gates this with `Trial\PreGspStageC` + `PreGspStageCUpload` +
      `Trial\PreGspStageCRun` (logs `PreGspSec2` `[1, run, finish, saved_irq |
      word_582<<32 | verified<<63]`), and `Trial\PreGspStageDRun` starts the Stage D PMU
      only after verified receipts (`PreGspPmuStart`); `run_stage_d_pmu_start` ->
      `pmu_start_with` drives `gp104_pmu_init::start` through `PmuIo` with a Pascal
      transport in pool memory. `run_stage_c_entry` now places `StageCPrepared` in pool
      memory (`stage_c_prepare_into`) so the kernel stack stays 936 B after linking the
      PMU runner code (was 1304 B with the prepared set/transport on stack).
    - Host tests `tests/miniport/sec2.rs` drive the full `gp106_sec2_run::run` success
      flow on a simulated register bus (reset, bind, PDB publish, loader, start, halt,
      IRQ restore, retirement), the unuploaded-mapping refusal + `State::finish` recovery,
      direct service/retire contract and failing-register error mapping.
    - Live caveat: Stage C framebuffer allocations are still `DmaAllocation` host-memory
      stand-ins, GP107 PTOP/SEC2 input read and PMU start are not hardware-verified;
      `PreGspStageCRun`/`PreGspStageDRun` are diagnostic Trial gates only and must not be
      enabled before a real VRAM/FB allocator owner and approved hardware test.
  - Fourth follow-up (real VRAM/FB owner):
    - `kernel-wddm/src/fb.rs`: `FbOwner::discover` runs `vram::Probe::discover` through a
      `RegisterIo`/`pramin::Registers` adapter (reversible VPR/WPR selector writes restored
      before return; probe failure attempts recovery and reports `Probe` vs `Recovery`),
      builds `gp106_bootstrap::Heap<8>` over usable VRAM minus VGA `0x40000` and both WPR
      protected ranges; `FbAllocation` tokens expose VRAM `address`/`bytes`; idempotent
      `FbOwner::release` retains failed releases. Host tests `tests/miniport/fb.rs`: 4 GiB
      discovery selector restore, heap exclusion of VGA/WPR, aligned non-overlapping WPR
      (`0xe0000`/`0x20000`), PMU (`0x20f000`/`0x1000`), pages (`0x6000`), HS (`0x5000`),
      release/double-release/exhaustion (`NoSpace`), probe/recovery failures.
    - Stage C (`stage_c_prepare_into`/`stage_c_prepare_body`) now allocates real VRAM leases
      for WPR primary/shadow, six page-table pages and HS image; composes into CPU staging
      with `region_base = primary.address()`, patches ACR with VRAM WPR addresses, builds
      `Mapping`/descriptor via `build_mapping_and_descriptor` (keeps descriptor/mapping out
      of the large frame), rolls back all leases on error, `StageCPrepared::release_vram`
      releases on completion. Host tests check VRAM alignment/no-overlap/free-range equality
      and low-VRAM `ERR_FB=14` detail `0x100` failure with no leak.
    - Stage D `stage_d_prepare` allocates PMU instance/surface in VRAM + 7-page CPU table
      image; `pmu_start_with` zeroes the VRAM range through PRAMIN (`zero_fb_range`) before
      PMU start; `stage_d_pmu_acr_prepare` allocates two VRAM `0x100000`/`0x40000`-aligned
      GP107 PMU ACR shadow leases with CPU image staging; `run_stage_d_entry` discovers
      `FbOwner` and releases leases. Stack kept at 888 B after moving mapping/descriptor
      construction into a helper and writing `StageCPrepared` fields directly.
    - Live caveat: heap excludes only VGA + discovered WPR ranges (not display/console/BAR
      pages), so live path assumes exclusive framebuffer ownership with stock driver
      unbound; Stage C/D gates now perform reversible selector writes; PTOP/SEC2/PMU
      sequence still not hardware-verified -> Trial run keys remain not approved for use.
  - Fifth follow-up (Stage F WDDM publication wiring behind `Trial\PreGspPublish`):
    - `wddm_plan::publication(probe, bar1_bytes, system_memory_bytes, host, reserved_bytes)`
      returns `PublicationPlan { memory, segments, system_memory_bytes }`;
      `GP107_RESERVED_BYTES = 256 << 20` leaves a 4 GiB GP107 3840 MiB local after rounding.
    - `kernel-wddm/src/stage_f.rs`: `PreGspRuntime` (`published`, `plan`; all-zero `EMPTY`)
      stored in `WddmAdapterContext::pre_gsp`; `prepare` requires POSTed probe, runs reversible
      `FbOwner::discover` (selectors restored, heap dropped), builds the plan; `activate`/
      `unpublish` transitions. `pre_gsp_publish` also requires Pascal arch, runs read-only
      VBIOS probes, sets identity/`set_vram_total`/`ctx.fb_bytes=firmware VRAM`/
      `reservation_extra=0`/`native_preemption_for_model`, resets the interrupt vector map to
      zero, logs `PreGspIntr` + `PreGspPub` `[1, fb_bytes, local_bytes, aperture_bytes]` (or
      `[0, code, detail, 0]` with code 1 not POSTed / 2 FB owner / 3 plan), completes GPU init
      with zero placeholder UUID (replaced by the fuse-derived hardware UUID follow-up below);
      failures leave it unpublished and Code 43.
    - `finish_start` skips the GSP completion poller when `pre_gsp.published` (no `hw_exec`/
      `gsp_session` exists), so publication reaches access bind/registration. `query_segments`
      routes types 2/5/11 through the plan, allocation placement and `page_table::apply` and
      `MapCpuHostAperture` use plan budgets; `release_device_info` logs `PreGspUnpub`
      `[fb_bytes, local_bytes, 0, 0]` and unpublishes on StopDevice/RemoveDevice.
      `chip_specs` gains a GP107M row (GTX 1050, 5 SMs, 128-bit, 4 GiB, clocks/power zero
      pending a stock capture). Host tests: `tests/miniport/stage_f.rs` (2), `contracts.rs`
      published segment descriptors without R620 identity, `wddm_plan` publication test,
      `controls.rs` GP107 specs test.
    - Live caveat: host-tested only. `Trial\PreGspPublish` publishes without engine/FIFO/MMU/
      interrupt programming, persistent VRAM reservations, a Pascal BAR1 host-aperture table
      owner (host aperture stays `None`), or a real GPU UUID (BAR1 host-aperture owner and
      fuse-derived UUID landed in later follow-ups below); must not be enabled on the dock
      until the hardware test plan prerequisites are reviewed.
  - Sixth follow-up (persistent VRAM owner + Pascal MMU/PTE backing, `[V]` host tests):
    - `stage_f::PreGspRuntime` now retains the discovered `FbOwner` (`prepare_owned`,
      `activate(plan, owner)`), preallocates one 4 KiB PDE3 root-shim page from the driver VRAM
      window `[local_bytes, fb_bytes)` (refusing out-of-window leases with `Reserve` after
      releasing them), tracks up to 8 per-context root slots (`ensure_root_shim`/`record_root`/
      `root_shim`), and drops all reservations on `unpublish`.
    - `src/nvidia/src/mmu/pascal_wddm.rs`: Pascal GMMU v2 encoder for the 47-bit 4-level
      CPU-virtual WDDM tree (leaf 4K/64K PTEs, dual PDE0 big/small halves, single upper PDEs,
      PDE3 root shim); validates every entry before writing; initially flags `0x9d` (no 2 MiB
      big pages; later `0xdd` with large-page support below), 64K leaf table 0x100 bytes.
      `fill_gpu_mmu_caps` branches on Pascal identity.
    - `kernel-wddm/src/pascal_mmu.rs`: PRAMIN 32-byte root-shim upload (`Window::write` with
      recovery) and global Pascal TLB invalidation (`0x100cb8`, `0x100cec`, `0x100cbc`, poll
      `0x100c80` space/empty). `page_table::apply` routes pre-GSP CPU updates to the Pascal
      encoder and rejects GPU-physical mode; `page_table::flush` uses the Pascal MMIO
      invalidate under `gsp_lock`; `SetRootPageTable` validates system-memory roots, reserves
      and writes a per-context shim, records it, and logs `PreGspRoot`/`PreGspTlb`.
    - Host tests: core `pascal_wddm` 8 tests; miniport `pascal_mmu` 2; `stage_f` owner/window
      test; `contracts` Pascal UpdatePageTable, SetRootPageTable shim, FlushTlb tests (467
      miniport tests total).
    - Live caveat: 2 MiB large-page support landed later in this plan (see above), WPR/display
      Windows-segment exclusion also landed in a later follow-up below, and PRAMIN/MMIO root/TLB
      writes are host-mocked only (channel binding/release follow below).
      Keep `Trial\PreGspPublish` disabled on the dock.
  - Seventh follow-up (Pascal channel PDB binding + root-slot release, `[V]` host tests):
    - `RootSlot` now owns a shim page plus a 4 KiB Pascal instance-block page from the
      persistent VRAM owner; slot index is the CCSR channel id (slot 0 preallocated system).
      `ensure_channel` reuses freed slots; `record_root` marks `bound`.
    - `pascal_wddm::channel_instance(shim_fb)` encodes Pascal v2 instance PDB (`0x200` VER2/64K/
      Video aperture, `0x204` high, `0x208` 47-bit VA limit). `pascal_mmu::write_instance_block`
      zeroes the page and writes PDB words through PRAMIN; `bind_channel`/`unbind_channel`
      write `fifo::ccsr_bind_mmio`/`ccsr_unbind_mmio` to `0x800000 + chid * 8`.
    - `SetRootPageTable` pre-GSP writes shim + instance, binds CCSR and logs `PreGspChan`
      `[1, channel, instance_fb, h_context]`; `DestroyContext` unbinds CCSR, releases instance and
      shim ranges (`FbOwner::release_range`/`gp106_bootstrap::Heap::release_range`) and logs
      `PreGspChan` `[0, channel, instance_fb, h_context]`.
    - Host tests: core `pascal_wddm` channel instance vector (9 total), miniport `pascal_mmu`
      instance/bind tests (3), `stage_f` owner/slot reuse/release, contracts SetRoot bind +
      DestroyContext release. Still open at that point: per-PDB targeted invalidation and
      2 MiB large pages (both landed in later follow-ups below), WPR/display exclusion (landed
      in a later follow-up below), engine/FIFO/GR, interrupts, BAR1 host aperture, UUID;
      host-mocked only.
  - Eighth follow-up (RAMFC/GPFIFO/USERD setup + CCSR enable/disable, `[V]` host tests):
    - `src/nvidia/src/fifo/pascal_channel.rs`: Pascal RAMFC encoder/validator (USERD pointer
      `0x08`/`0x0c`, signature `0x10`, acquire `0x30`, GPFIFO base/entries `0x48`/`0x4c`,
      PB header `0x84`, subdevice `0x94`, HCE privileged `0xe4`, channel id `0xe8`, config
      `0xf4`, timeslices `0xf8`/`0xfc`), 512-entry GPFIFO ring (4 KiB) and 4 KiB USERD page
      layout. `encode_ramfc` fills the zeroed 512-byte image.
    - `RootSlot` now owns four 4 KiB pages from the persistent owner: shim, instance, GPFIFO
      ring and USERD; slot allocation/release handles all four atomically (rolls back earlier
      pages on allocation failure and merges all four back on release).
    - `pascal_mmu::write_channel` zeroes instance/GPFIFO/USERD pages via PRAMIN, writes RAMFC
      and PDB; `enable_channel` reads CCSR status, writes `ccsr_enable_mmio`, polls the enabled
      bit with a bounded loop; `disable_channel` writes `ccsr_disable_mmio`.
      `SetRootPageTable` enables the channel after bind and unbinds on enable failure;
      `DestroyContext` disables then unbinds before releasing the slot.
    - Host tests: core `pascal_channel` 2; miniport `pascal_mmu` +2 (channel RAMFC/GPFIFO/USERD
      upload; CCSR enable/disable/timeout); `stage_f` four-page slot/release; contracts
      SetRoot/DestroyContext RAMFC, GPFIFO/USERD zeroing and CCSR status assertions.
    - Live caveat: GPFIFO ring is provisioned in driver VRAM and its RAMFC GPFIFO base is
      not yet mapped into a per-context GPU VA space; no submission/doorbell path exists and
      RAMFC/USERD/CCSR sequences are host-mocked only. Keep `Trial\PreGspPublish` disabled.
  - Ninth follow-up (channel GPU VA + BAR1 USERD binding + GPFIFO doorbell, `[V]` host tests):
    - `pascal_channel`: `encode_gp_entry`/`prepare_submission` (`NVC06F_GP_ENTRY`: GET/GET_HI,
      PRIV bit 8, LENGTH dwords, SYNC; full-ring/wrap/40-bit checks) and
      `userd_put_offset(channel)` for the 8-slot 4 KiB USERD pool.
    - `pascal_wddm`: private 40-bit KMD channel VA window (`CHANNEL_VA_BASE = 0xFF_E000_0000`,
      PDE2 index 3, PDE1 index 511, PDE0 index 0, PTE slots `2*channel`/`2*channel+1`),
      `channel_root_entry` (video PDE2 word), `channel_root_tables` (PDE1/PDE0 fixed words),
      `channel_slot_ptes` (4 KiB video PTEs for GPFIFO and USERD pages).
    - `stage_f`: shared 4 KiB USERD pool page + 6-page BAR1 USERD table/instance allocation at
      activation; per-slot shim/instance/GPFIFO pages plus shared USERD slot; per-root
      `RootTable` sets (12 KiB) shared across contexts with the same WDDM root, attached on
      `SetRootPageTable`, detached/cleared on `DestroyContext`; `bind_userd_bar1`,
      `submit_gpfifo` (reads `GP_GET` via PRAMIN, writes entry, flushes, writes `GP_PUT` doorbell
      through the BAR1 USERD window). `unpublish(&mut MappedBar0)` restores `0x1704`/`0x2254`.
    - `pascal_mmu`: PRAMIN root-table/channel/GPFIFO/PTE writers, `install_channel_root` /
      `clear_channel_root` via `MmMapIoSpaceEx` root page write with readback, BAR1 USERD
      binding (`Bar1VramSpan` 5-page table + instance PDB, bind wait, HUB_ONLY PDB invalidate,
      BAR1 window `MmMapIoSpace` at 2 MiB, `0x2254`, rollback/restore) and `Bar1Window`.
    - `dxgk`/`page_table`: pre-GSP `SetRootPageTable` attaches the root table set, flushes
      posted writes and logs `PreGspRoot`/`PreGspChan`; `CpuTable.store` preserves the private
      PDE2 entry at word 3 against WDDM level-3 updates; `destroy_context` passes the BAR1
      map to `release_root`; `pre_gsp_publish` binds BAR1 USERD and logs `PreGspBar1`
      (failure unpublishes and returns Code 43); `release_device_info` passes `bar0_map` to
      `unpublish`.
    - Host tests: core `pascal_channel` +2 and `pascal_wddm` +2; miniport `pascal_mmu` now 8
      tests (root tables, PTE writes, root entry, GPFIFO entry, BAR1 bind/rollback/restore,
      CCSR); `stage_f` shared-root/doorbell/submission test; contracts SetRoot/DestroyContext
      table/PTE/RAMFC assertions and level-3 PDE2 preservation.
    - Live caveat: all PRAMIN/MMIO/root-page writes and BAR1 USERD binding are host-mocked
      only; `submit_gpfifo` is not yet called by `DxgkDdiSubmitCommand` (no pre-GSP submission
      fence/runlist path yet), and BAR1 host aperture for the WDDM local segment is still
      `None`. Keep `Trial\PreGspPublish` disabled on the dock.
  - Tenth follow-up (pre-GSP `DxgkDdiSubmitCommand` + fence completion + runlist 0, `[V]`
    host tests):
    - `pascal_channel::runlist_descriptor`: single-channel Pascal TSG (8-byte TSG header +
      8-byte channel descriptor) composed from `single_channel_runlist` with the Pascal
      `encode_pascal_runlist_tsg`/`encode_pascal_runlist_channel` encoders.
    - `pascal_mmu`: `RootPage` temporary WDDM root mapping with `write_channel_entry`
      (readback), `submit_runlist` (writes 8-byte entries via PRAMIN, flushes, programs
      `0x2270`/`0x2274`, polls `0x2284` bit 20; empty list clears), and a global PRAMIN
      spinlock around the shared `0x1700` window (initialized once from `DriverEntry`).
    - `stage_f`: activation reserves a 4 KiB runlist page; `PreGspRuntime` has a state
      spinlock + runlist spinlock, `publish_runlist`/`remove_channel_from_runlist`,
      zero-length immediate fences, faulted completion records, `poll_completions`/
      `ack_completions` (per-scheduler-node order, 512 records; software-only records
      complete immediately while hardware-backed records are never retired from `GP_GET`),
      and `RootPage`-based attach/release so no `MmMapIoSpace*` runs under a spinlock.
      Round 3: because no verified Pascal execution-completion mechanism exists yet,
      `DxgkDdiSubmitCommand` non-zero-length (hardware-backed) work fails closed with a
      faulted completion (`Submit(7)`, no GPFIFO/doorbell write); `GP_GET` advancement is
      never treated as execution completion.
    - `dxgk`: `DxgkDdiSubmitCommand` routes published pre-GSP adapters to
      `pre_gsp_submit_command` (logs `PreGspSub`, queues faulted fences for unavailable
      hardware work and any error, still returns SUCCESS); `finish_start` starts
      `pre_gsp_completion_poller`; the poller calls `service_pre_gsp_completions`
      (8-entry batches -> `DxgkCbSynchronizeExecution` -> faulted/software packets +
      `DxgkCbQueueDpc`, advances `ctx.lanes[node*8].completed` for `QueryCurrentFence`,
      acks after delivery); `SetRootPageTable` uses an explicit `RootTransition`
      transaction (`Replacing`/`Stable`/`Failed`), publishes runlist 0, and on any failure
      aborts the transition (stops the channel when possible, retires old/new table
      ownership, clears the slot root and forbids reuse); `DestroyContext` removes the
      channel from runlist 0 before unbind/release.
    - Host tests: core `pascal_channel` now 5; `pascal_mmu` 9 (submit_runlist); `stage_f`
      covers runlist descriptors/registers, software/faulted fences, hardware record
      blocking, ring wrap, reset/teardown, and root-transition injection; contracts cover
      full SetRoot -> runlist -> faulted hardware submission -> notify/DPC ->
      `QueryCurrentFence` -> malformed VA fault -> DestroyContext runlist removal, plus
      root failure injection, shared-root preservation, end_removed synchronization, and
      POST-display release validation.
    - Live caveat: hardware-backed WDDM submissions are intentionally unavailable until
      a verified execution-completion condition exists; zero-length software fences still
      complete. Engine/FIFO/GR bring-up and hardware interrupts remain open, so submitted
      work is not expected to execute on real hardware yet. Pushbuffer VAs must be below
      1 TiB (Pascal 40-bit GP entry field); higher VAs fail closed with a faulted fence.
      All PRAMIN/MMIO/runlist/root writes remain host-mocked only; keep
      `Trial\PreGspPublish` disabled on the dock.
  - Eleventh follow-up (Pascal BAR1 host-aperture table owner + Map/UnmapCpuHostAperture,
    `[V]` host tests):
    - `pascal_wddm`: `bar1_host_aperture(bar1_pa, bar1_size)` (top 32 MiB reserve, local
      segment `DXGK_CPUHOSTAPERTURE`; 256 MiB BAR1 -> 224 MiB / 0xE00 64 KiB pages),
      `bar1_plan` (span, aperture, USERD VA at the aperture end or 2 MiB fallback, 512 MiB
      chunks, table bytes), Pascal v2 BAR1 PDE3/PD2/PD1/dual-PDE0 big+small/64 KiB+4 KiB PTE
      encoders and `bar1_pte64k_address`.
    - Table owner: activation allocates the 64 KiB-aligned BAR1 table block (PDE1/PDE0/PTE
      pages, one 64 KiB big-page table per chunk, 4 KiB small table, 4 KiB instance block)
      from the persistent VRAM owner; `pascal_mmu::bind_bar1` fills it through PRAMIN
      (dual-PDE0 batch writes), writes the instance PDB + whole-span VA limit, binds
      `0x1704`, invalidates the BAR1 PDB HUB_ONLY, maps the USERD window at
      `bar1_pa + userd_va` and publishes `0x2254 = bit 28 | userd_va >> 12`.
      `write_bar1_ptes64k` maps/clears contiguous 64 KiB video PTEs with up-front bounds
      validation. The 2 MiB dual PDE0 slot containing `userd_va` has only the small-table
      half so the 4 KiB USERD mapping cannot collide with the big-page host aperture.
    - `pre_gsp_publish` now publishes the host aperture in the local segment plan and
      `query_segments` emits the Modern descriptor's CPU host-aperture physical/pages and
      `0x2000` flag. `DxgkDdiMapCpuHostAperture`/`UnmapCpuHostAperture` pre-GSP branches
      validate aperture/segment ranges and budgets, write/clear big-page PTEs through PRAMIN,
      invalidate the BAR1 PDB once per map (unmap deferred as on stock), update
      `wddm_state` CPU-aperture bytes, and log `HostApMap`/`HostApUnmap`/`HostApMapErr`/
      `HostApUnmapErr`; stop/unpublish restores `0x1704`/`0x2254` and unmaps the window.
      `PreGspBar1` now logs `[1, userd_pool_fb, userd_va, bar1_table_fb]`.
    - Host tests: core `pascal_wddm` 13 (BAR1 plan/encoders/PTE addresses); miniport
      `pascal_mmu` 13 (full-address PRAMIN table layout, geometry checks, PTE
      map/clear/validation, bind/rollback/restore); `stage_f` host-aperture owner lifecycle;
      `contracts` published host-aperture segment fields and full
      `DxgkDdiMapCpuHostAperture`/`DxgkDdiUnmapCpuHostAperture` PTE/invalidate/counter flow
      (483 miniport tests total).
    - Live caveat: PRAMIN/MMIO/BAR1 table and host-aperture DDI paths remain host-mocked
      only; the host aperture is published for a 256 MiB BAR1 as 224 MiB with the USERD 4 KiB
      page at 224 MiB, but no real hardware has walked these tables yet. Keep
      `Trial\PreGspPublish` disabled on the dock.
  - Twelfth follow-up (Pascal engine/FIFO discovery + Stage E GP10x GR plan, `[V]` host
    tests):
    - Core `pre_gsp::engine_plan`: GP104 OBJFIFO/PTOP profile discovery through
      `EngineCache<16>` (reads `0x2004`, runlist masks `0x2390..`, 64 device words `0x22700..`),
      ordered engine rows -> `EngineInventory::from_hardware_records` (RM type via
      `public_engine_id`/`public_id` -> public engine bit) plus the GR row summary (descriptor,
      fifo tag, runlist, reset/interrupt bits, MC index, MMU fault ID, PBDMA count/IDs).
      `EngineRecord` gained typed accessors; failures (no PBDMA, invalid/unknown engine, no or
      duplicate GR) fail closed.
    - Core `gr_plan::GrPlan`/`plan(pack, chip_id)`: validates GP10x roles, FECS/GPCCS records
      and netlist; GP106/GP10x family global buffers (`bundle 0x3000`, `pagepool 0x20000`,
      `attribute 0x207c00`), 4 KiB instance page, contiguous offsets (total `0x22bc00` at
      that point; later extended) and GPU staging VAs initially at
      `GR_STAGING_VA_BASE = 0x0000_00f0_0000_0000`, later moved to the driver-owned
      PDE2[3] -> PDE1[511] subtree at `0xFF_E020_0000` (golden/MAIN `0xFF_E046_C000`) so the
      golden image's global VAs map into every WDDM root.
    - Kernel `pregsp`: `pre_gsp_engine_discovery(bar0, chip_id)` uses pool-owned cache/topology
      (no stack copies) and maps errors to `ERR_ENGINE = 15`; `stage_e_prepare` decodes the
      real container netlist into DMA scratch and reserves one 4 KiB-aligned GR VRAM lease
      (`ERR_GR = 16`); `run_stage_e_entry` behind read-only `Trial\PreGspStageE` logs
      `PreGspGr` tag 2 `[vram_address, total_bytes, bundle | attrib << 32]` and releases the
      lease. `pre_gsp_publish` runs engine discovery before publication, logs `PreGspEng`
      `[1, hardware_count, mask_lo, mask_hi]` (failure logs PreGspEng and PreGspPub code 10)
      and stores the inventory in `ctx.rm_server.engines`.
    - Host tests: core `engine_plan` 2 and `gr_plan` +1 real-container layout test; miniport
      `pregsp` 11 incl. GP104 topology -> inventory discovery and real-container Stage E
      prepare (init lists 2,472/7,680/6,216/12,288 B; lease release). All host-mocked only:
      no FECS/GPCCS bootstrap/start, PGRAPH init/golden-context run or hardware interrupts yet;
      `Trial\PreGspStageE` is read-only diagnostic and `Trial\PreGspPublish` remains disabled.
  - Thirteenth follow-up (GP10x FECS/GPCCS start + PGRAPH init/golden context over mapped
    GR page tables, `[V]` host-mocked):
    - Core `gr_plan`: appended two 0x20000 hub MMU debug buffers (`mmu_write_offset
      0x22c000`, `mmu_read_offset 0x24c000`, `total_bytes 0x26c000`) and added
      `build_page_tables` (4 KiB instance page with Pascal v2 PDB at `+0x200` + 49-bit VA
      limit at `+0x208`, 6-page block: PDE3 root -> PDE2[3] -> PDE1[384] -> dual PDE0 slots
      0/1 small halves -> two 4 KiB PTE pages) mapping the staging range; `page_table_bytes =
      0x6000` at that point (superseded by the per-channel follow-up below: staging
      `0x26c000` + fixed 2 MiB golden MAIN context region = mapped `0x46c000`, three PTE
      pages / `0x7000` table block, `GR_STAGING_VA_BASE = 0xFF_E020_0000`).
    - Core `gr_boot`: `start_fecs_gpccs` (clear `FECS_CTXSW_CONTROL` bit 31, clear mailbox 0,
      GPCCS then FECS start via CPUCTL/alias, mailbox-0 readiness, mailbox-6 `0x16..=0x18`
      rejection, watchdog `0x21=0x7fffffff`, host interrupt `0xe0002`, methods
      `0x10/0x16/0x25/0x1a` validated `4 KiB..=12 MiB`); `run_gr` also cycles GR+PFIFO in
      `PMC_ENABLE`, programs hub MMU debug buffers/copies, runs `gp106_gr_init::init` over
      `sw_nonctx`, then `gp104_gr_boot::create_golden` (bind/replay/save/unload/idle) over
      the instance page; `save_mmu_state`/`restore_gr_state` snapshot and restore PMC, hub
      words and copies while resetting GR+PFIFO.
    - Kernel: new `kernel-wddm/src/gr.rs` (`GrIo` BAR0 `gr_golden::Io` adapter with latched
      I/O errors); `stage_e_prepare` reserves the mapped `0x46c000` staging+golden lease +
      `0x7000` table lease (initially `0x26c000` + `0x6000`); `stage_e_upload` builds/uploads
      instance + golden/MAIN page tables and header `+0x1c=1` through PRAMIN after zeroing
      (flush posted writes); `stage_e_bringup` snapshots, runs `run_gr` (capacity-checked
      against the 2 MiB golden/MAIN region), always
      attempts cleanup; `run_stage_c_entry` keeps the Stage D PMU lease held across a chained
      Stage E run under `Trial\PreGspStageERun` (requires Stage C+CUpload+CRun+DRun+Stage E+
      ERun) and logs `PreGspGrRun` tag 1 (sizes + geometry), tag 2 (golden diagnostics), tag 3
      (`ERR_GR_RUN = 17` setup/run), tag 4 (cleanup; leases left unreleased on failure).
    - Host tests: core `gr_boot` 5 (mock GP107 full bring-up, invalid inputs, mailbox-6/size
      rejection, real-container netlist, MMU snapshot/restore) + `gr_plan` 3 (incl.
      page-table builder); miniport `pregsp` 11 (prepare with table lease); miniport 485
      total. Still host-mocked
      only: no hardware interrupt path, golden-context persistence into a live WDDM channel or
      silicon verification; diagnostic cleanup resets GR and discards the golden context.
      `Trial\PreGspStageERun`, `Trial\PreGspStageE` and `Trial\PreGspPublish` remain disabled
      on the dock.
    - Hardware interrupt path (`Trial\PreGspIntr`, host-mocked):
      `EnginePlan` carries `routing` decoded from PTOP (`Routing::from_words`, present-LCE
      mask from the discovered rows). Core `pre_gsp::intr_plan` builds an 11-route table
      (GR0, present LCEs, fixed PMU stall bit 24) all on message/vector 0; `enable` RMWs GR
      `0x400124` + CE `0x10440c+0x80i` + FECS host `0x409c24` and PMC enables (`0x164`/`0x160`),
      re-arms XVE single MSI `0x88704=0` only in PCI MSI mode (MSI-X capability selects no
      XVE write), and rolls back on pre-enable failures. `service_top` handles GR/CE
      non-stall, PGRAPH `0x400100`, FECS host `0x409c18` + FECS/GPCCS Falcon pending, and PMU
      Falcon pending; owned stall bits re-enable only after source clear, else park for
      `rearm_parked`. Kernel `pregsp_intr::State` + `RawBar0Io` wire `pre_gsp_publish`
      (`PreGspIntrCfg`, fail-closed `PreGspPub` code 11), the completion worker
      (`PreGspIntrEn`, synchronized enable/rearm, `PreGspIntrTop`/`PreGspIntrSrc`, wake-event
      wait with 100 us/1 ms fallback), `dxgk_ddi_interrupt_routine`/`dpc_routine` message 0
      routing, and stop mask/reset. Host tests: core `intr_plan` 10, miniport `pregsp_intr` 4,
      contracts ISR/DPC, stage_f interrupt-wake tracked-fence completion. `Trial\PreGspIntr`
      requires `Trial\PreGspPublish`; both remain host-tested only.
    - Persistent GR/golden-context ownership (`Trial\PreGspGrOwn`, host-mocked):
      `PreGspRuntime::GrOwner` retains one combined `0x473000` VRAM lease (`0x46c000` mapped
      staging + fixed 2 MiB golden MAIN context region `0x200000` at offset `0x26c000` +
      `0x7000` page tables: three 4 KiB PTE pages) with saved `MmuState`, context sizes,
      topology and golden step. `pregsp::enable_gr_ownership` loads the staged container,
      shares `gr_plan_and_netlist`, builds/PRAMIN-uploads instance+golden/MAIN tables and
      header `+0x1c=1` over the combined zeroed range, saves MMU state, runs
      `gr_boot::run_gr` (cycle, hub debug buffers, gp106 init, GPCCS/FECS start, context
      sizes/capacity check, golden creation), and retains the live FECS/GPCCS + golden state
      without `restore_gr_state`. Failure restores GR/PFIFO and releases the lease when
      cleanup succeeds; `pre_gsp_publish` logs `PreGspGrOwn` + fail-closed `PreGspPub` code
      12 and unpublishes. `unpublish` restores the saved MMU snapshot before dropping the
      owner (cleanup failure logs `PreGspGrOwn` tag 4). Logs: `PreGspGrOwn` tag 1 `[1,
      instance_fb, staging_bytes | table_bytes<<32, golden_step | gpc<<8 | tpc<<16 |
      rop<<24]` (staging `0x26c000`, table block `0x7000`), tag 2 `[2, main | zcull<<32,
      pm | preempt<<32, 0]`, tag 5 `[golden_fb, golden_va, capacity]`, tag 3 golden failure,
      tag 4 cleanup, tag 0 `[18, detail, 0, 0]` (`ERR_GR_OWN = 18`; detail `0x50` when FECS
      MAIN exceeds the 2 MiB region). Host tests: miniport `stage_f` retain/unpublish MMU
      restore and invalid-lease release; env-gated real-container
      `gr_own_prepare_reserves_combined_lease_and_uploads_tables`.
    - Per-channel GR MAIN context creation (`Trial\PreGspGrOwn`, host-mocked):
      `pre_gsp::gr_ctx` adds `MainContext::new(va, main_bytes)` (`4 KiB..=2 MiB`, 4-byte
      multiple rounded to 4 KiB pages), `wfi_ptr(va) = ((va & !0xfff) | 4, (va >> 32) & 0xff)`
      and the GP107 cloned header words `CLONED_HEADER_WORDS` (`+0x10/+0x14/+0x18=0`,
      `+0x1c=1`, `+0x20/+0x28/+0x2c=0`, `+0x84=0` compute WFI, `+0xf4/+0xf8=0`).
      `pascal_wddm` defines `GR_GLOBAL_VA_BASE = CHANNEL_VA_BASE + 0x20_0000` (PDE0 index 1,
      two 2 MiB leaf tables), `GR_CTX_VA_BASE = CHANNEL_VA_BASE + 0x0400_0000` (PDE0 index
      32, stride `0x200000`, 8 slots) and per-root aux block `GR_ROOT_TABLE_PAGES = 10` /
      `GR_ROOT_TABLE_BYTES = 0xA000` (2 global PTE pages + 8 channel PTE pages).
      `PreGspRuntime::ensure_channel` allocates the per-channel MAIN lease when GR is owned;
      `attach_root` -> `prepare_gr_channel_locked` allocates the aux block on first use,
      PRAMIN-zeros/writes the global staging PTEs at `GR_GLOBAL_VA_BASE`, clones the golden
      image (`copy_fb_bytes`), patches `CLONED_HEADER_WORDS`, and maps the channel buffer at
      its private VA through PDE0 slot `32 + channel`; contexts on the same WDDM root share
      the root/aux block. `DxgkDdiSetRootPageTable` commits `write_gr_channel_binding` (WFI
      `0x210/0x214`, RAMFC `0xac |= 0x1_0000` via read-modify-write), flushes posted writes
      and runs `pascal_mmu::invalidate_channel_pdb` for the channel shim before CCSR
      bind/enable, logging `PreGspGrCtx` tag 1 `[channel, gr_ctx_fb, gr_ctx_va]`. `detach_root_of_slot` clears the channel GR mapping;
      the last root user releases the 12 KiB base table set and `0xA000` aux block;
      `release_root` clears/returns the per-channel MAIN lease. Failure of GR bind/flush
      fails closed via `PreGspRoot` code 6 detail 7/8 or `0x1000 | NvStatus`. Host tests:
      core `gr_ctx` 2, `pascal_wddm` 14, `gr_plan` 4, `gr_boot` 5, `miniport` 498 incl.
      `pascal_mmu` PRAMIN GR tables/mapping/clone/header/binding,
      `stage_f::gr_owned_channel_clones_maps_and_releases_its_main_context` and
      `contracts::pre_gsp_set_root_binds_gr_context_when_persistent_gr_ownership_is_held`.
      Still host-mocked only; not approved for the dock.
    - Per-PDB Pascal TLB invalidation for WDDM channels (`[V]` host-mocked):
      `pascal_mmu::invalidate_channel_pdb` runs the stock per-PDB all-VA sequence
      (`0x100cb8`/`0x100cec` = channel VRAM root shim, trigger `0x100cbc = 0x8000_00c1`
      TRIGGER | ALL_VA | SYS_MEMBAR | ACK_GLOBALLY with ALL_PDB/HUB_ONLY clear, bounded
      FIFO space/empty polls, posted-write flush; invalid PDB -> `0x1f`, FIFO/flush
      failures -> `0x40`/`0x65`). `invalidate_bar1_pdb` shares the PDB programming helper
      with HUB_ONLY (`0x8000_00c5`) and keeps its `Bar1(2/5)` mapping.
      `PreGspRuntime::root_flush_pdbs` snapshots unique PDE3 shim PDBs of channel slots
      attached to WDDM root `root_pa`; `flush_tlb_root` (called by
      `DxgkDdiBuildPagingBuffer` FlushTlb under `gsp_lock`) invalidates each attached shim
      in order and falls back to global `flush_all` only when the request names no attached
      root (zero/unbound/invalid). `SetRootPageTable`'s GR binding flush now targets only
      the channel shim; `PreGspTlb` failure logging is unchanged. Host tests: miniport 501
      incl. `pascal_mmu::channel_pdb_invalidation_targets_one_shim_without_all_pdb`,
      `stage_f::flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally`,
      `contracts::pre_gsp_flush_tlb_targets_attached_channel_root_shim_pdb`, and updated
      GR-binding test. Pascal has no per-VA range trigger (next bullet); silicon validation
      remains open.
    - Pascal GMMU v2 FlushTlb VA-range handling (`[V]` host-tested):
      `mmu_v2_pascal::supports_va_range_invalidate()` returns `false`: the Pascal MMIO
      invalidate (`_nv040941rm`/`_nv040663rm`) programs only PDB `0x100cb8`/`0x100cec`
      and trigger `0x100cbc` fields ALL_VA/ALL_PDB/REPLAY/SYS_MEMBAR/ACK_TYPE/CACHE_LEVEL
      (no VA base/size register); targeted `MEM_OP_C/D` `MMU_TLB_INVALIDATE_TARGETED`
      belongs to Turing/Ampere host classes (`C46F`/`C56F`). `PreGspRuntime::flush_tlb_root`
      now accepts the WDDM `FlushTlb` `start_virtual_address`/`end_virtual_address` range
      and routes each attached channel root shim through
      `pascal_mmu::invalidate_channel_range`, which deliberately issues the per-PDB
      all-VA invalidate (`0x8000_00c1`) as a safe superset; the no-attached-root fallback
      remains global all-PDB/all-VA. Host tests: core `legacy_hal` capability assertion;
      miniport `pascal_mmu::channel_range_invalidation_falls_back_to_per_pdb_all_va`
      (narrow, zero/global and 32-bit-crossing ranges all program the shim PDB and
      `0x8000_00c1`, invalid PDB fails before writes) and updated
      `stage_f::flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally`.
    - Pascal 2 MiB large-page encoding for WDDM CPU page tables (`[V]` host-tested):
      `pascal_wddm::CAPS_FLAGS` becomes `0xdd` (`LargePageSupported` bit 6) and
      `fill_gpu_mmu_caps` advertises it for Pascal while keeping
      `leaf_page_table_size_64k = 0x100`. `pascal_wddm::write` at level Middle accepts
      `DXGK_PTE` large entries (`0x400`) from either source bank, requires a placement
      (`Error::MissingAllocation` when absent, as in the v3 writer), validates 2 MiB
      alignment plus 37-bit video / 58-bit system limits before any store, and encodes one
      Pascal v2 PTE in the low 8 bytes of the 16-byte dual PDE0 slot (valid bit0, aperture
      bits 2:1, volatile bit3, read-only bit6, atomic-disable bit7, frame address in
      bits 32:8/53:8) with the high 8 bytes zeroed. Secondary-bank large entries write the
      same low-half PTE; primary zero still clears both halves; v3 `kind` tags are not used
      (kind 0 per existing Pascal rules) and expanded dual-PDE banks remain refused. Host
      tests: core `pascal_wddm` 14 incl.
      `middle_large_entries_encode_pascal_2m_ptes_in_the_low_half` and `rmapi` caps 0xdd;
      miniport 502 incl.
      `contracts::pre_gsp_pascal_large_page_update_encodes_a_2m_pte_in_the_low_half`.
      Silicon large-page behaviour and WDDM large-page allocation policy remain open.
    - Stage F Windows-segment WPR/VPR + VGA/display exclusions (`[V]` host-tested):
      `wddm_plan::ExcludedRanges` stores up to `MAX_EXCLUDED_RANGES = 6` sorted disjoint
      physical VRAM intervals, merges overlapping/adjacent inputs, clips to `fb_bytes` for
      `bytes_within`, and returns `false` on a seventh disjoint interval (`Error::TooManyExclusions`,
      Plan detail 4). `VGA_DISPLAY_RANGE = [0, VGA_BYTES)` (256 KiB, shared with the VRAM heap's
      `gp106_bootstrap::VGA_BYTES`) is always excluded; `wddm_plan::plan`, `publication` and
      `PreGspRuntime::plan_from_probe` take an `excluded: &[Range]` slice for discovered WPR/VPR
      protected ranges and display/firmware reservations. `WddmMemoryPlan` adds `excluded_bytes`
      and computes `windows_local_upper_bound = fb_bytes - reserved_bytes - excluded_bytes`
      before the 256 MiB minimum check, so `SegmentPlan`/published local descriptors and all WDDM
      budgets shrink by the union. `FbOwner` retains the two discovered WPR protected ranges
      (`FbOwner::protected()`), and `PreGspRuntime::prepare_owned` passes them to
      `wddm_plan::publication`; active VPR still fails `FbOwner::discover` with
      `vram::Error::VprScrubRequired` after restoring selectors, so no plan exists over a locked
      VPR. Read-only `pregsp::stage_f_plan`/`stage_f_report` apply the fixed VGA/display exclusion
      only. Host tests: core `wddm_plan` 5 incl.
      `wpr_vpr_and_display_ranges_merge_clip_and_fail_closed` (overlap merging, clipping,
      overflow fail-closed, VGA/display + WPR + display subtraction); miniport 503 incl.
      `pregsp::stage_f_plan_excludes_discovered_wpr_and_vga_display_ranges`,
      `fb` protected-range + active-VPR refusal assertions, updated Stage F budgets and
      `contracts` published segment descriptors (flat mock: 3840 MiB - 256 KiB locally; real
      discovery additionally subtracts WPR ranges). Pascal EVO display-instance/ISO
      reservations and the VGA-workspace register are covered in the next bullet.
    - Stage F POST-display/console reservation discovery (`[V]` host-tested behind
      `Trial\PreGspPublish`): new core `gpu::pre_gsp::display_plan` decodes the WDDM
      `DXGK_DISPLAY_INFORMATION` subset (width/height/pitch/color format/physical address),
      maps an active POST framebuffer inside the linear BAR1 aperture to local VRAM, rounds
      `Pitch * Height` up to 64 KiB (RM console granularity), and returns `Ok(None)` for
      absent/outside-BAR1 displays while invalid geometry/overflow/BAR1/VRAM crossings fail
      closed (`display_plan::Error` -> `StageFError::Display` 1..4, `PreGspPub` code 13).
      `dxgk.rs` captures `DxgkCbAcquirePostDisplayOwnership` from `DXGKRNL_INTERFACE +0xd8`
      when `version >= WDDM2_0` and `size >= 0xe0`; `pre_gsp_post_display` reads
      `NV_FUSE_STATUS_OPT_DISPLAY` `0x21c04` (unreadable fails closed Display 5; fused-off
      skips acquisition), calls the callback, logs `PreGspDisp`
      `[state, status|width<<32, height|pitch<<32, physical]`, and stores the info in
      `WddmAdapterContext`. `PreGspRuntime::prepare_owned_with_display` subtracts the
      console range alongside VGA and WPR exclusions, logs `PreGspCons`
      `[1, start, end, bytes]` (or 0/failure), and keeps read-only `stage_f_report` unchanged.
      Calling Acquire claims POST display ownership; existing
      `DxgkDdiStopDeviceAndReleasePostDisplayOwnership`/StopDevice releases it. Host tests:
      core `display_plan` 3 (absent/invalid geometry, BAR1 mapping/64 KiB rounding,
      OutsideBar1/OutsideFramebuffer/overflow fail-closed) and miniport
      `contracts::post_display_interface_tail_needs_version_and_extent_and_fuse_gates_discovery`,
      `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`.
      Live `AcquirePostDisplayOwnership` data and the Pascal EVO VGA-workspace register
      remain open; display-instance/ISO reservations landed in the next bullet.
    - Stage F Pascal EVO internal display reservations (`[V]` host-tested behind
      `Trial\PreGspPublish`): `display_plan` derives 64 KiB display-instance memory
      (`DisplayInstanceMemory+0x48` / GM107 `memmgrPreInitReservedMemory_GM107`) plus the
      4-head ISO heap `up((4 << 19) + 0x4_0000, 0x1_0000) = 0x24_0000` (`_nv043815rm`),
      total `0x25_0000`. `pascal_evo_internal_display_range(fb)` returns the conservative
      top-of-VRAM range `[fb - 0x25_0000, fb)`; `pre_gsp_post_display` returns display
      fused-on state, `prepare_owned_with_display` excludes the range only when display is
      present, logs `PreGspDispRes` `[1, start, end, bytes]` / failure `[0, detail, 0, 0]`,
      and removes console/internal ranges from the driver heap (`FbOwner::exclude` /
      `gp106_bootstrap::Heap::exclude`). `wddm_plan::MAX_EXCLUDED_RANGES` is now 6.
      NvDisplay's `NV_PDISP_VGA_WORKSPACE_BASE` (`0x625f04`) is not read for Pascal EVO.
      Host tests: core `display_plan` 4; miniport
      `fb::fb_owner_excludes_extra_display_range_from_free_list` and updated
      `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`.
    - Stage F Pascal EVO VGA-workspace reservation (`[V]` host-tested behind
      `Trial\PreGspPublish`): local 580.178.04 text evidence resolves the EVO
      `NV_PDISP_VGA_WORKSPACE_BASE` register at `0x619f04` (`_nv060396rm`, paired with
      NvDisplay `_nv060397rm` `0x625f04`; EVO readers `_nv060407rm`/`_nv060402rm` mirror
      NvDisplay `_nv060409rm`/`_nv060404rm` at `-0xC000`). `placement::EVO_VGA_WORKSPACE_BASE`
      and `display_plan::pascal_evo_vga_workspace_extra_bytes` implement the
      `_nv060370rm`/`_nv044084rm` decode (`base = ((reg >> 8) & 0xffffff) << 16`, valid
      bit 3, extra `fb - base` clamped to 64 KiB above `0xfffff`).
      `prepare_owned_with_display` reads `0x619f04` when display is fused on, logs
      `PreGspVga` tag 1 `[raw, extra, 0]` for a readable register; an unreadable register
      logs tag 0 `[raw, 0, 0]` and fails publication closed with `Display(9)` (the earlier
      `0x100000` worst-case fallback was removed in round 3). The VGA extra is added to
      the derived reserved-region extra, the combined top-of-VRAM range is excluded from
      the driver heap, and logged in `PreGspDispRes`; fused-off display skips the read.
      NvDisplay `0x625f04` is still not used for Pascal EVO. Host tests cover valid
      workspace, fused-off ignore, and unreadable registers failing closed. Live register
      value/placement remains unverified on silicon.
    - Stage F GP106/Pascal reserved-region derivation (`[V]` host-tested behind
      `Trial\PreGspPublish`): `gp106::reserved_region` computes `_nv039315rm` hidden
      BAR2 bytes from the `0x2a78` fault-buffer entry count
      (`round_up(entries * 0x20, 4 KiB)`, `HiddenConfig::PHYSICAL`), the default
      visible limit `0x1ffffff`, `bar2_setup::level_sizes` (4 directory pages + one
      4 KiB table per 2 MiB), `pre_init_reserved_from_offset` (display prefix
      `0x10000`, BAR1/BAR2 instance blocks, page directory/tables) and `_nv043997rm`
      (`init_reserved` with the readable `_nv044084rm` VGA extra; `_nv043823rm`
      refuses an aligned size >= 1 MiB with status `0x1a`).
      `display_plan::pascal_evo_reserved_display_range` combines the derived reserved
      region with the 4-head ISO heap `0x240000`. Stage F reads `0x2a78` when display
      is fused on: readable `0x619f04`/`0x2a78` words log `PreGspResv` tag 1
      `[reserved_base, reserved_size, hidden_bytes]` and use the derived range
      (after the round-3 console-max/EVO corrections: baseline `0x2a0000` with no
      hidden window, `0x2e0000` with a 256 KiB VGA extra); unreadable words log
      `PreGspResv` tag 0 `[raw_2a78, vga_unreadable, 9]` and fail closed with
      `StageFError::Display(9)` (no fallback reservation; the earlier `0x250000` +
      VGA-extra fallback was removed in round 3). Readable inputs that fail
      derivation (including an aligned reserved region reaching the 1 MiB limit)
      log `PreGspResv` tag 0 and fail closed as `StageFError::Display(6)`
      (`PreGspPub` code 13). Host tests: core `gp106`
      `reserved_region_matches_stock_chain_for_display_and_vga_extra` and
      `display_plan` `pascal_evo_reserved_display_range_uses_gp106_reserved_chain`;
      miniport contracts cover baseline `0x2a0000`, 256 KiB VGA -> `0x2e0000`,
      `0x90000` VGA -> `0x330000` (reserved `0xf0000`), `0xa0000`/`0xf0000` ->
      Display 6, fused-off ignore, unreadable VGA/fault registers -> Display 9,
      and driver allocations not overlapping the display range. Live
      `0x2a78`/reserved values on the dock remain unverified; the `GPU+0x98e`
      display-console top-extra path and full internal-heap/attribute sizing remain
      open.
    - Stage F comptag/internal-heap lower-bound preview (`[V]` host-tested behind
      `Trial\PreGspPublish`): `gp106::internal_heap_lower_bound` runs the stock
      comptag and internal-heap producers on the live LTC count (`0x12006c` low 5
      bits), LTC geometry (`0x17e3f4`) and the derived reserved region size:
      `_nv045238rm` geometry, `_nv044284rm`/`_nv044460rm` comptag sizing on the
      pre-reserved usable size with GP106 `0x800`/`0x10000` alignments, then
      `_nv043815rm` on the post-reserved usable size with the known runlist
      `0x70000`, USERD `0x200000` and smaller context `0x700000` terms. Attribute
      buffer, fault/fault-method buffers, access map and PMA/context upper bound
      are not yet derived and contribute zero or the smaller value, so the result
      is explicitly a lower bound (synthetic 6 GiB / 6 LTC / `0x401c0002` /
      `0x30000` reserved -> comptag `0x480000`, heap `0x1cb0000`; 4 GiB ->
      comptag `0x300000`, heap `0x16f0000`). Stage F calls it after a derived
      reserved region and logs `PreGspHeap` tag 1 `[ltc_count, comptag_bytes,
      heap_lower_bound]` or tag 0 `[raw_ltc, raw_geometry, 0/1]`; diagnostic only,
      never fails publication. Host test: core `gp106`
      `internal_heap_lower_bound_matches_stock_comptag_and_heap_chain`. Live LTC
      values and the remaining heap terms remain open.
    - Stage F Pascal EVO display-instance size correction (`[V]` host-tested): the
      earlier 64 KiB constant used NvDisplay v03_00 `_nv037477rm` (`[rdx]=0x10000`,
      `[rcx]=0x2000`). The paired EVO function `_nv037476rm` returns
      `[rdx]=0x8000` (32 KiB) and `[rcx]=0x1000` (4 KiB), with parallel
      range-check/hash/register-encode helpers (`_nv037482rm`/`_nv037479rm`/
      `_nv037470rm` vs `_nv037483rm`/`_nv037480rm`/`_nv037471rm`).
      `PASCAL_EVO_DISPLAY_INSTANCE_BYTES` is now `0x8000`; internal display bytes
      `0x248000` (rounded to 64 KiB only in the legacy internal-display helper).
      Derived GP106 reserved region with hidden window `0x20000`:
      pre-init `0x1f000` -> `0x20000` aligned; after the round-3 console-max
      inclusion the baseline combined range is `0x2a0000` (`0x2e0000` with a
      256 KiB VGA extra). Host tests updated: `display_plan` internal/VGA/
      reserved-range tests, `gp106` EVO-prefix case, and miniport contracts.
    - Stage F display-console maximum top extra included conservatively (`[V]`
      host-tested): `_nv044084rm` reads console size/alignment from
      `OBJDISP+0x1068`, rejects sizes >0x40000, inserts bottom `[0,size)` when
      `GPU+0x990` set, and adds size to `MemorySystem+0x1388` when `GPU+0x98e`
      set. Slot binding/GPU flags not derived pre-GSP, so
      `PASCAL_EVO_CONSOLE_MAX_BYTES=0x40000` is added to the derived reserved
      extra; bottom `[0,size)` remains covered by fixed 256 KiB
      `VGA_DISPLAY_RANGE`. Baseline `0x20000+0x40000=0x60000` reserved +
      0x240000 ISO = 0x2a0000; 256 KiB VGA extra -> 0x2e0000; 0x90000 VGA extra
      -> reserved 0xf0000 + ISO = 0x330000; at/above the 1 MiB reserved limit
      -> Display 6; unreadable reservation registers -> Display 9 (fail closed,
      no fallback). Tests updated: `display_plan` reserved-range tests, miniport
      contracts (`0x2a0000`, `0x2e0000`, `0x330000`, `0xa0000`/`0xf0000` ->
      Display 6, unreadable -> Display 9, overlap/adjacent/allocations).
    - Round-3 corrective pass (`[V]` host-tested, branch
      `fix/gp107-pregsp-review-round-3`): unreadable reservation geometry no longer
      falls back to an under-sized range (`0x290000`/`0x390000` removed); it fails
      publication closed with `Display(9)`. Reserved-region derivation uses checked
      arithmetic (`hidden` bytes, megabyte rounding, `init_reserved` top calculation)
      and keeps the 1 MiB refusal on the reserved region separate from the ISO heap.
      Hardware-backed WDDM submissions fail closed as faulted (`Submit(7)`) without
      GPFIFO/doorbell writes and `GP_GET` never retires hardware fences; zero-length
      software fences, per-node ordering, wrap, reset and duplicate prevention remain.
      Root replacement is transactional (`RootTransition`, `abort_root_transition`,
      shared-root preservation, fresh-table reuse after failure). `end_removed`
      propagates synchronization failure and clears pending fences only after commit.
      Installer UMD wiring resolves each matched device instance through
      `Enum\<InstanceId>\Driver` to its exact display class key and validates every
      destination before writing. POST-display release revalidates target id, tracked
      child connectivity, display fuse, BAR1/published binding, POSTed state, current
      VRAM/BAR1 range and published exclusion coverage before returning ownership.
    - Stage F hardware GPU UUID wiring (`[V]` host-tested behind `Trial\PreGspPublish`):
      `pre_gsp_publish` now calls `complete_pre_gsp_gpu_init` instead of passing `[0; 16]`.
      `dxgk::pre_gsp_gpu_uuid` reads the nine silicon fuse + PMC boot words through BAR0
      (`0x2125c..0x21274`, `0x0`, `0xa00`) and calls
      `rmapi::gpu::try_compute_gpu_uuid_from_fuses` (580.178.04 `_nv048788rm` SHA-1:
      vendor/fab/lot0/lot1/wafer/x/y + `PMC_BOOT_0`/`PMC_BOOT_42`). Unreadable/sentinel
      reads (`0xffff_ffff`, PRI `0xbadfXXXX` via `state_probe::is_unreadable`) return `None`
      rather than hashing failed words; `complete_pre_gsp_gpu_init` logs `PreGspUuid` tag 1
      `[uuid_lo, uuid_hi, 0]` (two little-endian `u64` halves) and completes GPU init with
      the UUID, or logs tag 0 and keeps the zero placeholder so UUID/GID controls answer
      `NOT_READY`. Both helpers are `#[inline(never)]` to keep the fuse scratch out of
      `pre_gsp_publish`'s stack frame. Host test: miniport
      `contracts::pre_gsp_uuid_uses_fuse_sha1_and_falls_back_on_unreadable_reads` (mock BAR0
      -> GV100 silicon vector, GID `0x2080014a` returns the 16-byte UUID; PRI-error and
      bus-loss reads fall back to zero and GID returns `NOT_READY`). Live fuse values/UUID
      on the dock remain unverified; `Trial\PreGspPublish` stays host-tested only.
- Gap: the six-client PMU ACR shadow, SEC2 runner/PMU start, VRAM owner, persistent GR
  ownership, host-mocked per-channel GR context creation, per-PDB channel TLB invalidation,
  host-tested 2 MiB large-page PTE encoding, host-tested Stage F VGA/display, WPR/VPR,
  POST-display/console, Pascal EVO display-instance/ISO, EVO VGA-workspace (`0x619f04`)
  and GP106/Pascal reserved-region (`0x2a78` + BAR2 levels) segment exclusions and
  interrupt path are staged/wired offline, but live hardware readiness still needs
  exclusive framebuffer ownership/display reservation policy (the derived EVO
  VGA-workspace and GP106 reserved-region values and WDDM POST
  console/display-instance/ISO ranges are host-tested only; NvDisplay `0x625f04` is
  not used), kernel DMA/IOMMU + BAR2/PRAMIN ownership, and hardware verification of
  the GP107 PTOP/SEC2/PMU/GR/interrupt sequences, per-channel GR context binding and
  large-page allocation behaviour.
- Validation after Stage B (`[V]`, `target\validate-after-stageb-final.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace + miniport 443 tests + Python gate tests, release `.sys`
  644,096 bytes, PE gate `passed: true`, largest stack 888 B, 0 SIMD);
  `gpu::pre_gsp::pascal_images` 3/3 passed with `NV_WIN_PASCAL_FIRMWARE` pointing at the
  staged container (and the two synthetic tests pass without it).
- Validation after full-client WPR (`[V]`, `target\validate-after-gp102wpr-final.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace + miniport 443 tests + Python gate tests, release `.sys`
  644,096 bytes, PE gate `passed: true`, largest stack 888 B, 0 SIMD);
  `wpr_blob::tests::gp102_full_client_image_composes_from_staged_container` passed with
  `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`.
- Validation after region staging (`[V]`, `target\validate-after-stage-gp102-final.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace + miniport 443 tests + Python gate tests, release `.sys`
  644,096 bytes, PE gate `passed: true`, largest stack 888 B, 0 SIMD);
  `wpr_blob::tests::gp102_full_client_image_composes_from_staged_container` and
  `wpr_blob::tests::gp102_staging_reserves_both_regions_and_rolls_back_no_space` passed on
  the real container.
- Validation after Stage C preflight inputs + upload glue (`[V]`,
  `target\validate-after-stagec-final.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace + miniport 443 tests +
  Python gate tests, release `.sys` 645,120 bytes, PE gate `passed: true`, largest stack
  888 B, 0 SIMD); `gpu::pre_gsp::start` 10 tests (incl. `PreGspCfg` reads,
  `InputsUnreadable` code 7, optional `0x21644`); `gpu::pre_gsp::pascal_images` 4 tests
  incl. real-container Stage C PRAMIN upload with mock memory.
- Validation after Stage C HS runner test (`[V]`, `target\validate-after-stagec-hs.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace + miniport 443 tests + Python gate tests, release `.sys`
  645,120 bytes, PE gate `passed: true`, largest stack 888 B, 0 SIMD);
  `gp106_sec2_run::tests::staged_gp10x_container_runs_mapped_sec2_hs_runner_with_mock_bus`
  passed with `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`.
- Validation after kernel Stage C adapters (`[V]`,
  `target\validate-after-kernel-stagec-final.log`): `tools\validate_all.ps1` with LLVM on
  `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace + miniport 447
  tests incl. 4 new `pregsp::tests` + Python gate tests, release `.sys` 689,152 bytes, PE
  gate `passed: true`, largest stack 952 B, 0 SIMD); `pregsp::tests::stage_c_prepare_composes_with_kernel_adapters_and_host_mocks`
  passed with `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`.
- Validation after Stage D PMU offline glue (`[V]`, `target\validate-after-stage-d-pmu.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace + miniport 447 tests + Python gate tests, release `.sys`
  689,152 bytes, PE gate `passed: true`, largest stack 952 B, 0 SIMD);
  `pmu_plan` tests + `pmu_ls_start_tests::staged_container_pmu_plan_starts_and_delivers_init_with_mocks`
  passed with `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin` (PMU image
  300,288 B, bootloader 255 B, app 300,032 B, signature version 2, framebuffer
  `0x100000000`/`0x100007000`/`0x10020f000`).
- Validation after Stage E graphics glue (`[V]`, `target\validate-after-stage-e-gr.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace + miniport 447 tests + Python gate tests, release `.sys`
  689,152 bytes, PE gate `passed: true`, largest stack 952 B, 0 SIMD);
  `gr_plan` tests + `gp104_gr_boot::tests::staged_container_netlist_drives_init_gr_and_create_golden`
  passed with `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin` (4 GPC/20 TPC/
  8 ROP, nonctx 2,472 B, bundle 7,680 B, ctx 6,216 B, method 12,288 B, golden OK step 7).
- Validation after Stage C upload / Stage D+F kernel adapters / GP107 six-client PMU ACR
  shadow (`[V]`, `target\validate-after-stage-f.log`): `tools\validate_all.ps1` with LLVM on
  `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace tests + miniport
  450 tests + Python gate tests, release `.sys` 697,856 bytes, PE gate `passed: true`,
  largest stack 952 B, 0 SIMD). With `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`:
  miniport `pregsp` 7 tests (including `stage_d_prepare_places_pmu_layout_with_kernel_dma`,
  `stage_f_plan_uses_probe_vram_and_bar1`,
  `stage_c_upload_runs_through_pramin_window_on_host_mock`),
  `wpr_blob::tests::gp107_six_client_image_composes_and_stages_from_staged_container`
  (six clients, `0x100000`/`0x40000`, DPU 72,960 B `argc=1`/`argv=0xffe0`, compute fallback
  `0xc0000`, staging rollback/release), and `gp102_full_client...` passed.
- Validation after second follow-up (PMU instance/ACR glue, kernel `PmuIo`, Stage F segment
  preview/dxgk writer, hardware test plan) (`[V]`, `target\validate-after-stage-f2.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace tests + miniport 453 tests + Python gate tests, release `.sys`
  701,952 bytes, PE gate `passed: true`, largest stack 952 B, 0 SIMD). With
  `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`: core `pmu_instance` 2 tests,
  `pmu_acr` 3 tests, `wddm_plan` 3 tests, miniport `pregsp` 8 tests (including
  `stage_d_pmu_acr_prepare_composes_six_client_shadow_in_dma`,
  `stage_d_prepare_places_pmu_layout_with_kernel_dma`, `stage_f_plan_uses_probe_vram_and_bar1`)
  and `tests/miniport/pmu.rs` 2 tests (simulated PRAMIN bus) passed.
- Validation after gated SEC2 runner + Stage D PMU start wiring (`[V]`,
  `target\validate-after-sec2-run.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace tests + miniport 455 tests
  incl. 2 `sec2` simulated-bus tests + Python gate tests, release `.sys` 723,968 bytes,
  PE gate `passed: true`, largest stack 936 B after moving `StageCPrepared` to pool memory
  via `stage_c_prepare_into` and `Transport` to a pool allocation — was 1304 B with them
  on the stack, 0 SIMD).
- Validation after real VRAM/FB owner (`[V]`, `target\validate-after-fb-owner.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace tests + miniport 458 tests + Python gate tests, release `.sys`
  730,624 bytes, PE gate `passed: true`, largest stack 888 B, 0 SIMD). With
  `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`: miniport `fb` 2 tests,
  `pregsp` 9 tests (including low-VRAM rollback and VRAM lease placement/release for Stage
  C/D/ACR) passed. 0 Rust warnings in the kernel build.
- Validation after Stage F publication wiring (`[V]`, `target\validate-after-stage-f-publish.log`):
  `tools\validate_all.ps1` with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy
  `-D warnings`, workspace tests incl. `wddm_plan::publication` + GP107 `chip_specs`, miniport
  461 tests incl. `stage_f` 2 and `pre_gsp_published_segments_use_segment_plan_without_gsp_identity`,
  Python gate tests, release `.sys` 734,208 bytes SHA-256
  `40901a946307be89b07d0e4e6d0d577d844020310be570efa0ac5d42b854048b`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors). `Trial\PreGspPublish` remains host-tested only and is
  not enabled on the dock.
- Validation after persistent VRAM owner + Pascal MMU/PTE backing (`[V]`,
  `target\validate-after-pascal-mmu.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace tests incl. `mmu::pascal_wddm`
  8 tests and Pascal `fill_gpu_mmu_caps`, miniport 467 tests incl. `pascal_mmu` 2, `stage_f`
  owner/reserve test, Pascal UpdatePageTable/SetRootPageTable/FlushTlb contracts, Python gate
  tests, release `.sys` 744,960 bytes SHA-256
  `44e0b492e88130a6eac6b4a25340d6c462fb4e77412a018a0ca4f2dacdfb30c8`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` remains host-tested only and is not enabled on
  the dock.
- Validation after Pascal channel PDB binding + root-slot release (`[V]`,
  `target\validate-after-pascal-channel.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace tests incl. 9
  `mmu::pascal_wddm` tests, miniport 469 tests incl. Pascal instance-block upload/CCSR
  bind/unbind and SetRootPageTable + DestroyContext channel tests, Python gate tests, release
  `.sys` 748,032 bytes SHA-256
  `316fc1261fe9f33ac8174317fe7f0b96cd6f67880834e555ee48ec0777489a7c`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` remains host-tested only and is not enabled on
  the dock.
- Validation after Pascal RAMFC/GPFIFO/USERD + CCSR enable/disable (`[V]`,
  `target\validate-after-pascal-ramfc.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace tests incl. 2
  `fifo::pascal_channel` tests, miniport 470 tests incl. RAMFC/GPFIFO/USERD upload, CCSR
  enable/disable/timeout and four-page slot release, Python gate tests, release `.sys`
  751,616 bytes SHA-256
  `7d1e9d498eefefea2d44f2c24a80ee40f39fad09386a9430b0034bfad5f2409e`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` remains host-tested only and is not enabled on
  the dock.
- Validation after Pascal channel GPU VA + BAR1 USERD binding + GPFIFO doorbell (`[V]`,
  `target\validate-after-pascal-va-doorbell.log`): `tools\validate_all.ps1` with LLVM on
  `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6116 passed / 164
  ignored incl. 4 `fifo::pascal_channel` and 11 `mmu::pascal_wddm` tests, miniport 476 tests
  incl. shared-root table sets, PTE/RAMFC upload, BAR1 USERD bind/rollback/restore, GPFIFO
  entry/doorbell submission and level-3 PDE2 preservation, Python gate tests, release `.sys`
  757,248 bytes SHA-256
  `67ee8da5a1e579f7285243e2e1780b382c79e53ab21ef5e891d2d3124053fc9e`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` remains host-tested only and is not enabled on
  the dock.
- Validation after pre-GSP SubmitCommand + fence completion + runlist 0 (`[V]`,
  `target\validate-after-pascal-submit.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6117 passed / 164
  ignored incl. 5 `fifo::pascal_channel` and 11 `mmu::pascal_wddm` tests, miniport 478 tests
  incl. `submit_runlist`, runlist descriptor/register flow, `submit_command`/zero-length/
  faulted fences, `poll_completions`/`ack_completions`, `DxgkDdiSubmitCommand` -> notify/DPC
  -> `QueryCurrentFence` -> DestroyContext runlist removal, Python gate tests, release `.sys`
  770,048 bytes SHA-256
  `9c2d03abe30cd4a30eaaedfdb08addc2392f144e67b7a47f993351140d12bb89`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` remains host-tested only and is not enabled on
  the dock.
- Validation after Pascal BAR1 host-aperture table owner + Map/UnmapCpuHostAperture
  (`[V]`, `target\validate-after-pascal-bar1-aperture.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6119
  passed / 164 ignored incl. 13 `mmu::pascal_wddm` tests, miniport 483 tests incl. BAR1 table
  layout/PTE map-clear/bind/rollback/restore, host-aperture owner lifecycle, published
  host-aperture segment fields and the `DxgkDdiMapCpuHostAperture`/`UnmapCpuHostAperture`
  contract, Python gate tests, release `.sys` 775,168 bytes SHA-256
  `9b59ee15d648556bfb0f969ceef5546557f0726a7d52c5cf76c02602bbe467e1`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` remains host-tested only and is not enabled on
  the dock.
- Validation after Pascal engine/FIFO discovery + Stage E GP10x GR plan (`[V]`,
  `target\validate-after-pascal-engine-gr-plan.log`): `tools\validate_all.ps1` with LLVM on
  `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6122 passed / 164
  ignored incl. 2 `engine_plan` + `gr_plan` real-container layout tests, miniport 485 tests
  incl. GP104 topology->inventory discovery and real-container Stage E prepare, Python gate
  tests, release `.sys` 791,552 bytes SHA-256
  `ba7a13d0c10f619aecf62a1eb7063efe719b63fdb8a6b9d1ee17f3aadd1d230b`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspPublish` and `Trial\PreGspStageE` remain host-tested only
  and are not enabled on the dock.
- Validation after GP10x FECS/GPCCS start + PGRAPH init/golden context (`[V]`,
  `target\validate-after-pascal-gr-bringup.log`): `tools\validate_all.ps1` with LLVM on
  `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6128 passed / 164
  ignored incl. 5 `gr_boot` + 3 `gr_plan` tests, miniport 485 tests incl. real-container
  `stage_e_prepare` with staging + page-table leases, Python gate tests, release `.sys`
  832,000 bytes SHA-256
  `51df19a0e7bfd68e618f1a877cb5ba70836aac420e33e04bb609de75ac4e7191`, PE gate `passed: true`,
  largest stack 888 B, 0 SIMD, 0 errors; kernel build has only the pre-existing LNK4216
  linker-info warning). `Trial\PreGspStageERun`, `Trial\PreGspStageE` and
  `Trial\PreGspPublish` remain host-tested only and are not enabled on the dock.
- Validation after GP10x pre-GSP hardware interrupt path (`[V]`,
  `target\validate-after-pascal-intr.log`): `tools\validate_all.ps1` with LLVM on
  `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6138
  passed / 164 ignored incl. 10 `intr_plan` tests, miniport 491 tests incl.
  `pregsp_intr` 4, contracts ISR/DPC integration and `stage_f` interrupt-wake
  tracked-fence completion, Python gate tests, release `.sys` 839,168 bytes
  SHA-256
  `d50c4cd9884e4b8875337322da5d01919c90bb684847899af85a2a99b5ecd3bc`, PE gate
  `passed: true`, largest stack 888 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish` and `Trial\PreGspIntr` remain
  host-tested only and are not enabled on the dock.
- Validation after persistent GR/golden-context ownership (`[V]`,
  `target\validate-after-pascal-gr-own.log`): `tools\validate_all.ps1` with LLVM
  on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6138 passed / 164 ignored, miniport 494 tests incl. `stage_f` retain/unpublish
  MMU restore + invalid-lease release and env-gated real-container
  `gr_own_prepare_reserves_combined_lease_and_uploads_tables`, Python gate tests,
  release `.sys` 845,824 bytes SHA-256
  `7816e4a05250ae1eeb4417b250d7e7b19ade58d608277e99b3618c5b6e4214c5`, PE gate
  `passed: true`, largest stack 888 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after per-channel GR MAIN context creation (`[V]`,
  `target\validate-after-pascal-gr-ctx.log`): `tools\validate_all.ps1` with LLVM
  on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6142 passed / 164 ignored incl. `gr_ctx` 2, `pascal_wddm` private GR window
  test and `gr_plan` golden-MAIN page-table test, miniport 498 tests incl.
  `pascal_mmu` GR root/context/clone/header/binding PRAMIN tests,
  `stage_f::gr_owned_channel_clones_maps_and_releases_its_main_context`,
  `contracts::pre_gsp_set_root_binds_gr_context_when_persistent_gr_ownership_is_held`
  and env-gated real-container `gr_own_prepare`, Python gate tests, release
  `.sys` 856,576 bytes SHA-256
  `0eb0b334f5bb44f774c901033258a781aa4533380ca83abf0e3f0b1948e59df1`, PE gate
  `passed: true`, largest stack 888 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after per-PDB Pascal TLB invalidation for WDDM channels (`[V]`,
  `target\validate-after-pascal-channel-tlb.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace
  lib 6142 passed / 164 ignored, miniport 501 tests incl.
  `pascal_mmu::channel_pdb_invalidation_targets_one_shim_without_all_pdb`,
  `stage_f::flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally`,
  `contracts::pre_gsp_flush_tlb_targets_attached_channel_root_shim_pdb` and the
  updated GR-binding flush assertions, Python gate tests, release `.sys`
  857,600 bytes SHA-256
  `42477062b3e5768417ccafe509e58ad0f009111939fcadbeeb5f18949c236638`, PE gate
  `passed: true`, largest stack 888 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Pascal 2 MiB large-page WDDM encoding (`[V]`,
  `target\validate-after-pascal-2m-pages.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace
  lib 6142 passed / 164 ignored incl. `pascal_wddm` 14 and `rmapi` caps 0xdd,
  miniport 502 tests incl.
  `contracts::pre_gsp_pascal_large_page_update_encodes_a_2m_pte_in_the_low_half`,
  Python gate tests, release `.sys` 858,112 bytes SHA-256
  `74065fcd7538ec631a9bcf0561983b1bf8708379cc3a21ce6866689c81696018`, PE gate
  `passed: true`, largest stack 888 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Stage F VGA/display + WPR/VPR segment exclusions (`[V]`,
  `target\validate-after-pascal-segment-exclusions.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace
  lib 6143 passed / 164 ignored, miniport 503 tests incl.
  `pregsp::stage_f_plan_excludes_discovered_wpr_and_vga_display_ranges`, updated
  Stage F/contracts segment budgets and `fb` active-VPR/protected assertions, Python gate
  tests, release `.sys` 860,672 bytes SHA-256
  `bdaa7574218870da72f001010b092b294a6f18ae5916084c034afcd925d5bf91`, PE gate
  `passed: true`, largest stack 984 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `PreGspRuntime::prepare_owned` is
  `#[inline(never)]` to keep the exclusion scratch out of `pre_gsp_publish`'s stack
  frame. `Trial\PreGspStageERun`, `Trial\PreGspStageE`, `Trial\PreGspPublish`,
  `Trial\PreGspIntr` and `Trial\PreGspGrOwn` remain host-tested only and are not enabled
  on the dock.
- Validation after Stage F POST-display/console reservation discovery (`[V]`,
  `target\validate-after-pascal-display-console.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6146 passed / 164 ignored incl. 3 new `display_plan` tests, miniport 527 tests incl.
  `contracts::post_display_interface_tail_needs_version_and_extent_and_fuse_gates_discovery`
  and `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python gate tests, release `.sys` 872,448 bytes SHA-256
  `048f7604eea7a4935e630e63776109ebf23d4c8b8ebcf7b732531e1df1286994`, PE gate
  `passed: true`, largest stack 1000 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Stage F hardware GPU UUID wiring (`[V]`,
  `target\validate-after-pascal-uuid.log`): `tools\validate_all.ps1` with LLVM on `PATH`
  **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib 6146 passed / 164
  ignored, miniport 528 tests incl.
  `contracts::pre_gsp_uuid_uses_fuse_sha1_and_falls_back_on_unreadable_reads`, Python
  gate tests, release `.sys` 873,984 bytes SHA-256
  `16c970892b7f874c830f9053280d866414da6918e7fd0c1565814b929bfa3c4c`, PE gate
  `passed: true`, largest stack 1000 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Pascal GMMU v2 FlushTlb VA-range handling (`[V]`,
  `target\validate-after-pascal-tlb-range.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace
  lib 6146 passed / 164 ignored, miniport 529 tests incl.
  `pascal_mmu::channel_range_invalidation_falls_back_to_per_pdb_all_va` and
  updated `stage_f::flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally`,
  Python gate tests, release `.sys` 873,984 bytes SHA-256
  `0f76316713504367c3252da34148c9ef80fbed305806cc06aaa22933430cea40`, PE gate
  `passed: true`, largest stack 1000 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Stage F Pascal EVO internal display reservations (`[V]`,
  `target\validate-after-pascal-internal-display.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6147 passed / 164 ignored, miniport 530 tests incl.
  `fb::fb_owner_excludes_extra_display_range_from_free_list` and updated
  `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python stage-Pascal 31 / install-driver 25 cases, release `.sys` 874,496 bytes
  SHA-256 `c4fbb25fd1e749d365191003de61f15b14ad0588f252877bee4ea88b8a700eb3`, PE gate
  `passed: true`, largest stack 1016 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Stage F Pascal EVO VGA-workspace reservation (`[V]`,
  `target\validate-after-pascal-evo-vga.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6148 passed / 164 ignored incl. `display_plan`
  `pascal_evo_vga_workspace_register_derivation_matches_stock`, miniport 530 tests
  incl. updated
  `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python stage-Pascal 31 / install-driver 25 cases, release `.sys` 874,496 bytes
  SHA-256 `aace6b103a0bee91f63510ae7e60fc56a0ee3a28ab12a2639bbf0d763c1f87d4`, PE gate
  `passed: true`, largest stack 1016 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Stage F GP106/Pascal reserved-region derivation (`[V]`,
  `target\validate-after-pascal-reserved-region.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6150 passed / 164 ignored incl. `gp106`
  `reserved_region_matches_stock_chain_for_display_and_vga_extra` and
  `display_plan` `pascal_evo_reserved_display_range_uses_gp106_reserved_chain`,
  miniport 530 tests incl. updated
  `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python stage-Pascal 31 / install-driver 25 cases, release `.sys` 877,056 bytes
  SHA-256 `f9431f2545ea95cc9b48bb5c0aa184bb9d5786b26d0fe898dae983289ae536d2`, PE gate
  `passed: true`, largest stack 1016 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Stage F comptag/internal-heap lower-bound preview (`[V]`,
  `target\validate-after-pascal-heap-lower-bound.log`): `tools\validate_all.ps1`
  with LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`,
  workspace lib 6151 passed / 164 ignored incl. `gp106`
  `internal_heap_lower_bound_matches_stock_comptag_and_heap_chain`, miniport 530
  tests incl. updated
  `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python stage-Pascal 31 / install-driver 25 cases, release `.sys` 878,080 bytes
  SHA-256 `a5ff3456924bf678a3a95fab47ae2c16932c119d6c27c30cb5fe613ecb31917f`, PE gate
  `passed: true`, largest stack 1016 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after Pascal EVO display-instance size correction (`[V]`,
  `target\validate-after-pascal-evo-instance.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6151 passed / 164 ignored incl. updated `display_plan` and `gp106` tests,
  miniport 530 tests incl. updated
  `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python stage-Pascal 31 / install-driver 25 cases, release `.sys` 878,080 bytes
  SHA-256 `e28cdf99fe7a86bbcfc6e3d31fe04d996e09b484131d1f818f4e87aca56bc201`, PE gate
  `passed: true`, largest stack 1016 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after conservative display-console maximum top extra (`[V]`,
  `target\validate-after-pascal-console-max.log`): `tools\validate_all.ps1` with
  LLVM on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6151 passed / 164 ignored incl. updated `display_plan` tests, miniport 530 tests
  incl. updated
  `contracts::pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
  Python stage-Pascal 31 / install-driver 25 cases, release `.sys` 878,080 bytes
  SHA-256 `04aeae89e7a887c6f84c668ed962b08fd3a14b8eb900dffaaed16154285195ee`, PE gate
  `passed: true`, largest stack 1016 B, 0 SIMD, 0 errors; kernel build has only the
  pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.
- Validation after round-3 corrective pass (`[V]`,
  `target\validate-after-round3-final.log`): `tools\validate_all.ps1` with LLVM
  on `PATH` **ALL 6/6 GATES PASSED** (fmt, clippy `-D warnings`, workspace lib
  6153 passed / 164 ignored incl. updated `display_plan`/`gp106` tests, miniport
  564 tests incl. display reservation fail-closed/limit/allocation, execution
  completion, root-transition failure injection, end_removed synchronization and
  POST-display release validation, Python stage-Pascal 31 / install-driver 27
  cases, release `.sys` 911,360 bytes SHA-256
  `3355fc9b99b96c1acc495e91dffba02508dddddbefb0a4d3d4c57a447623d506`, PE gate
  `passed: true`, largest stack 904 B, 0 SIMD, 0 errors; kernel build has only
  the pre-existing LNK4216 linker-info warning). `Trial\PreGspStageERun`,
  `Trial\PreGspStageE`, `Trial\PreGspPublish`, `Trial\PreGspIntr` and
  `Trial\PreGspGrOwn` remain host-tested only and are not enabled on the dock.

## Work plan

- **P0 — admit GP107M in the offline tables.** *(done, see above.)*
- **P1 — kernel firmware loading.** *(preflight done: kernel reads and validates `pascal_gp10x.bin` and logs `PreGspFw`; role-to-stage mapping is designed. Decoding roles into WPR/ACR/PMU images for the real hardware boot remains P2.)*
- **P2 — pre-GSP StartDevice.** *(fail-closed branch done: `StartGate::PreGspBoot`, `attempt_start`, logs, no writes. Hardware stages A-F in `pascal-pregsp-design-2026-12-28.md` remain: MC/WPR/instance allocation, SEC2/ACR, PMU, FECS/GPCCS, GR, then WDDM publication without a GSP session.)*
- **P3 — test-signing environment.** Loading `nvdriver_wddm.sys` needs `bcdedit /set testsigning on`, Secure Boot disabled in UEFI, VBS/HVCI off (per `docs/GPU_BRINGUP_GUIDE.md`). That is a change to this daily-driver laptop and needs an explicit user decision; the dock GPU is external, so a wedged GPU can be recovered by unplugging the dock PSU (no flashing is done by the driver). A disposable VFIO Windows VM with a Pascal card is the upstream-preferred alternative but not available here.
- **P4 — hardware bring-up.** Test-signed install on the dock GPU, klog / WinDbg via KDNET if available, iterate on devinit/ACR/PMU/GR receipts; feed results into issue `#86` as the GP107M data point.

## Open questions

- GP107M devinit uses the GP107/GP108 sequence; verify the GP107 PMU/DPU records from `gp107-pmu` are the right set for the mobile 1050 (4 GiB) and how WPR bounds differ from GP102.
- eGPU specifics: GPU behind a Thunderbolt bridge (no direct root port), BAR1 size / no Resizable BAR, no outputs on the internal panel (dock DP/HDMI only), surprise-removal handling.
- The sporadic Thunderbolt link drops remain a platform/dock issue independent of the GPU driver; a replacement driver must tolerate surprise removal without bugchecking the PnP path.
