# GTX 1050 Mobile (Lenovo TB3 Graphics Dock) hardware test plan

29 December 2026. Branch `feat/gp107-pregsp`; the authoritative consolidated
round-3 branch is `fix/gp107-pregsp-review-round-3` (see the review report's
"Round 3 consolidation" section). This plan prepares the first real-hardware
test of `nvdriver_wddm.sys` on the dock GPU
(`PCI\VEN_10DE&DEV_1C8D&SUBSYS_506717AA`, GP107M, 4 GiB). **Nothing in this
plan changes this laptop's boot/security configuration or installs a driver
yet.** Test-signing on the daily-driver laptop needs explicit user approval;
the recommended path is an isolated test environment.

Consolidated validation (`target\validate-after-consolidation.log`, Windows
host with LLVM on `PATH`): `tools\validate_all.ps1` passed **ALL 6/6 gates**;
workspace lib 6155 passed / 164 ignored, release miniport 581 passed, Python
stage-Pascal 31 tests (1 skipped), install-driver 37 cases, release `.sys`
915,968 bytes SHA-256
`032bea0d8d4b0bad3471cd153794b49ae7195ee30dc248261de353bdc251c9c8`, PE gate
`passed: true`, largest stack 904 B, 0 SIMD, 0 errors (only the pre-existing
`LNK4216` linker-info warning). Commits `8b45be3` (kernel/core/tests),
`36ec8cb` (tools), documentation on top; alternative branch `c95b18e`
unchanged. Offline only: no VM, hardware, driver install, registry or security
change.


## 1. Current state and safety envelope

- Build at the time of writing: current `feat/gp107-pregsp` (Pascal engine/FIFO
  discovery, Stage E GR plan, host-mocked FECS/GPCCS start + golden-context
  path, host-mocked `Trial\PreGspIntr` hardware interrupt path, host-mocked
  `Trial\PreGspGrOwn` persistent GR/golden-context ownership, host-mocked
  per-channel GR MAIN context creation over that golden context, host-mocked
  per-PDB Pascal TLB invalidation for WDDM channels, host-mocked Pascal 2 MiB
  large-page PTE encoding with `LargePageSupported` advertised, host-mocked
  Stage F exclusion of the 256 KiB VGA/display aperture plus discovered WPR
  protected ranges (active VPR refuses discovery), host-mocked WDDM
  POST-display console framebuffer discovery via
  `DxgkCbAcquirePostDisplayOwnership` + display-fuse gating, host-mocked Pascal
  EVO display-instance/ISO internal reservations plus the derived Pascal EVO
  VGA-workspace register (`0x619f04`; NvDisplay `0x625f04` remains unused for
  EVO), the GP106/Pascal reserved-region chain (`0x2a78` fault entries + BAR2
  page levels) and the diagnostic comptag/internal-heap lower bound
  (`0x12006c`/`0x17e3f4`), and host-mocked hardware fuse-derived GPU UUID
  completion (`PreGspUuid`) from the Windows local budget);
  `tools\validate_all.ps1` 6/6 gates pass with LLVM on `PATH`.
  StartDevice on Pascal is still fail-closed: read-only preflight, logs
  `PreGspProbe`, `PreGspCfg`, `PreGspFw` (43-role container), `PreGspStop` code
  1 and returns `STATUS_NOT_SUPPORTED` (Device Manager Code 43). Only trial
  registry values enable extra work:
  - `Trial\PreGspStageC` — Stage C DMA preparation, read-only (two ACR fuse
    reads through `bar0`, no writes); logs `PreGspStageC`.
  - `Trial\PreGspStageCUpload` (with Stage C) — PRAMIN framebuffer upload of
    the prepared WPR/ACR/loader/page tables; no Falcon start and no WPR1/engine
    register writes; logs `PreGspUpload`.
  - `Trial\PreGspStageD` — Stage D PMU plan + DMA instance/surface image;
    read-only; logs `PreGspPmu`.
  - `Trial\PreGspStageF` — read-only VRAM/BAR1 WDDM memory-plan preview; logs
    `PreGspMem`.
  - `Trial\PreGspIntr` (with `Trial\PreGspPublish`) - arms the Pascal PMC/GR/CE/
    FECS/PMU interrupt path through `DxgkCbSynchronizeExecution`, routes message 0
    through `dxgk_ddi_interrupt_routine`/DPC, and wakes the pre-GSP completion
    worker; logs `PreGspIntrCfg`, `PreGspIntrEn`, `PreGspIntrTop`/`PreGspIntrSrc`.
    Host-mocked only; not approved on the dock.
  - `Trial\PreGspGrOwn` (with `Trial\PreGspPublish`) - persistent GR/golden-context
    ownership + per-channel GR MAIN context creation: loads the staged container,
    reserves one combined `0x473000` VRAM lease (`0x46c000` mapped staging + fixed
    2 MiB golden MAIN region + `0x7000` three-page table block), uploads
    instance/golden/MAIN page tables (WFI `0x210/0x214`, RAMFC `0xac=0x10000`,
    golden header `+0x1c=1`) and keeps GPCCS/FECS + golden context live until
    unpublish (restores saved PMC/hub state on teardown); logs `PreGspGrOwn` (incl.
    tag 5 golden MAIN fb/va/capacity). Per-channel contexts allocate their own MAIN
    lease, clone/patch the golden image into it (`CLONED_HEADER_WORDS`), map it at
    `0xFF_E400_0000 + 2 MiB*channel` through a per-root `0xA000` aux GR table block,
    bind WFI/RAMFC + global TLB flush before CCSR enable and log `PreGspGrCtx`.
    Host-mocked only; not approved on the dock.
- Firmware container: `\SystemRoot\System32\drivers\pascal_gp10x.bin`
  (43 roles, SHA-256 `B87793F4AB0E0A142838C6098731A6508CB748DEEF5E1CCC097B142EACC7A5B4`),
  staged from the user's own 582.78 `nvlddmkm.sys`; it is not in the repo or
  DriverStore. Never copy NVIDIA binaries/firmware into the repository.
- Machine: ThinkPad X13 Yoga Gen 1, Windows 11 Pro 26H2 26300.10251, Secure
  Boot ON, VBS/HVCI ON, testsigning OFF, non-admin shell (`willi`; UAC
  elevation works with approval). Stock NVIDIA 582.78 drives the dock GPU.
- Dock link: Thunderbolt 3 link drops under load are an ongoing platform
  issue. Never run `restart-tb-up` / `restart-tb-host` under load (previous
  BSOD `0x3B`). With PM-off/ASPM-off settings the latest 3-minute stock soak
  passed once (not conclusive). If the dock GPU wedges, power-cycle the dock
  PSU (unplug, wait 30 s) and/or re-plug the TB cable; no flashing is done.
- No test writes persistently to the GPU or dock NVM; PRAMIN writes touch only
  framebuffer memory inside allocations the driver owns. A wedged Falcon/failed
  ACR start is cleared by a dock PSU power-cycle.
- Klog: `C:\Windows\Temp\nvwin_klog.txt` (or `\SystemRoot\Temp\nvwin_klog.txt`
  in-kernel), TDR log `nvwin_klog_tdr.txt`. The start of the next boot rewrites
  `nvwin_klog.txt`.
- Reference runbooks: `docs/GPU_BRINGUP_GUIDE.md`, `docs/INSTALL.md`,
  `docs/BARE_METAL_CHECKLIST.md`, `tools/install_driver.ps1`,
  `tools/switch_driver.ps1`, `tools/test_sign.ps1`.

## 2. Test environments

### Option A (recommended): isolated test Windows installation

Use a clean Windows 11 test install that does not carry this laptop's daily
Secure Boot/VBS/HVCI/test-signing state:

1. Spare SSD (internal/second drive) or dedicated test laptop with a TB3 port
   that can host the dock; or a dual-boot test partition if a spare drive is
   not available. Keep the daily OS and its EFI/VBS settings untouched.
2. In the test OS only: disable Secure Boot in UEFI, turn off VBS/HVCI, run
   `bcdedit /set testsigning on`, reboot once; verify
   `Confirm-SecureBootUEFI` is `False`, `bcdedit /enum {current}` shows
   `testsigning Yes`, and `msinfo32` shows VBS/HVCI off.
3. Windows 11 clean install cannot be activated from this laptop's OEM key in
   a VM; for a dual-boot/second-disk install use the standard install flow.
   Thunderbolt PCIe passthrough into Hyper-V is not practical on this hardware;
   prefer a native second Windows install/lab machine for DMA/Thunderbolt.
4. Install the upstream WDK requirements (`docs/INSTALL.md`) or copy the
   packaged test-signed driver + `pascal_gp10x.bin` from this repo's build
   output, then use `tools/install_driver.ps1` (or `switch_driver.ps1`) as
   documented for disposable systems.

### Option B (requires explicit user approval): this laptop

Only with the user's explicit go-ahead; do not start it while the user is
asleep or needs the laptop:

1. Confirm whether BitLocker is enabled (`manage-bde -status C:`). The user
   reports it is not used on this laptop; skip the recovery-key step if
   confirmed off, otherwise back up the recovery key first.
2. Note originals: Secure Boot ON, VBS/HVCI ON, testsigning off. Record
   `Confirm-SecureBootUEFI`, `msinfo32` VBS/HVCI lines, `bcdedit /enum {current}`.
3. Change only from an elevated shell with approval:
   - UEFI setup: disable Secure Boot.
   - Disable VBS/HVCI (`HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard`
     settings) per `docs/GPU_BRINGUP_GUIDE.md`; reboot.
   - `bcdedit /set testsigning on`; reboot.
4. Run the test-signed driver through `tools/install_driver.ps1` or
   `switch_driver.ps1`; keep stock 582.78 package names/versions so rollback
   can restore it. Stage/verify `pascal_gp10x.bin` with
   `tools/stage_pascal_firmware.py` + `--verify PATH --expected-sha256 ...`,
   and use `install_driver.ps1 -AllowExpectedCode43` for the Phase 1 expected
   fail-closed Code 43 install (UMD registry wiring is skipped).
5. Rollback after testing (same elevated shell):
   `tools/install_driver.ps1 -Uninstall` (or `switch_driver.ps1` back to stock),
   verify Device Manager binds 582.78 with no Code 43,
   `bcdedit /set testsigning off`, re-enable VBS/HVCI and Secure Boot, reboot,
   verify `Confirm-SecureBootUEFI` is `True` and Device Guard/HVCI are on.
   Remove any test certificate installed by `tools/test_sign.ps1`.

### Option C: never enable test-signing on this laptop

If neither isolated test hardware nor approval for Option B is available,
continue only offline validation (unit tests, mocks, real-container tests,
PC-gate). This is the default while the user has not approved Option B.

## 3. Phased hardware test procedure

Each phase is a separate boot; stop at the first failing receipt, collect the
klog, and leave the host in the previous verified state.

### Phase 0 — offline precondition (no hardware)

- `$env:Path = "C:\Program Files\LLVM\bin;$env:Path";
  powershell -NoProfile -ExecutionPolicy Bypass -File tools\validate_all.ps1`
  must end `ALL 6/6 VALIDATION GATES PASSED`; PE gate reports `passed: true`.
- Real-container tests with
  `NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`: `pascal_images`,
  `wpr_blob::tests::gp107_six_client...`, `pmu_plan`, `pmu_acr`, `pmu_instance`,
  `gr_plan`/`gr_boot`/`gp104_gr_boot`, and kernel `pregsp`/`pmu` host tests
  (including the GR page-table builder and mock-GP107 FECS/GPCCS/golden run).
- Confirm the staged container hash above and that the source driver is
  `582.78` (latest Pascal Security Update driver).

### Phase 1 — bind + read-only preflight (Code 43 expected)

- Install the test-signed driver on the test OS; verify Device Manager binds
  `PCI\VEN_10DE&DEV_1C8D&SUBSYS_506717AA` to `nvdriver_wddm` (or equivalent test
  service name from the installer) and reports Code 43.
- Remove/disable competing stock binding for the dock GPU only if the test
  package requires it; keep 582.78 installed in the DriverStore for rollback.
- Expected klog records:
  - `PreGspProbe` card/protection lines; `posted` true, `devinit_status` as
    expected for a POSTed dock GPU.
  - `PreGspCfg`: `debug_word`, `pmu_hwcfg`, `sec2_hwcfg`, `nvdec_select` read
    successfully (no `InputsUnreadable`).
  - `PreGspFw`: `loaded | parsed<<8 = 0x0303`, 43 records, source SHA prefix
    `0xae938460` (`ae938460...` from the 582.78 `nvlddmkm.sys`).
  - `PreGspStop` code 1 `HardwareBootNotWired`; StartDevice returns
    `0x80000002` (`STATUS_NOT_SUPPORTED`) / Code 43.
- Also verify no `PreGspUpload`/`PreGspPmu`/`PreGspMem` records exist when the
  Trial values are absent, and that no BAR0 writes happen in Phase 1.

### Phase 2 — read-only diagnostic trial values (one per boot)

Create under the driver's service key
`HKLM\SYSTEM\CurrentControlSet\Services\nvdriver_wddm\Trial` (preferably as a
volatile key; exact path read by `driver_settings::trial_dword`); use
`REG_DWORD 1`. Read the klog after each boot and delete the value. See also
[`gtx1050-option-b-runbook-2026-12-30.md`](gtx1050-option-b-runbook-2026-12-30.md)
for the Option B host dry-run findings and the fixed discovery/rollback tooling.

1. `Trial\PreGspStageF` -> `PreGspMem` tag 1 with
   `[fb_bytes, reference_local_span, reference_division_own]`. Check `fb_bytes`
   is 4 GiB (`0x1_0000_0000`) or the board's reported size and BAR1 size is
   nonzero. Read-only.
2. `Trial\PreGspStageD` -> `PreGspPmu` tag 2 with
   `[instance_address, surface_address, image_bytes | 0x5e00<<32]`; expect
   image bytes `300288`, distinct 4 KiB-aligned VRAM instance from the
   discovered heap, surface at `instance + 0x7000`; all VRAM leases and CPU
   allocations released before return. This now runs `FbOwner::discover`
   (reversible writes of the VPR/WPR selector registers `0x100cd0`/`0x100cd4`,
   restored to original values) and logs `PreGspPmuAcr`; no engine register
   writes or uploads occur.
3. `Trial\PreGspStageC` alone -> `PreGspStageC` tag 2 with
   `[primary, shadow, logical_bytes | clients<<32]`; expect WPR `0xe0000`
   aligned distinct VRAM addresses from the discovered heap, logical `0xc6000`,
   5 clients. This runs the same reversible VPR/WPR selector discovery
   (`FbOwner`) and releases all VRAM leases before return; the ACR fuse reads
   remain read-only. No engine register write or upload occurs.
4. `Trial\PreGspStageC` + `Trial\PreGspStageCUpload` -> `PreGspStageC` tag 2
   plus `PreGspUpload` tag 1 `[primary, shadow, 0xc6000]`. This writes the
   prepared images to the real VRAM allocations through PRAMIN only (no Falcon
   start, no WPR1/engine register). If the dock misbehaves, power-cycle the dock
   PSU.
5. `Trial\PreGspStageE` -> `PreGspGr` tag 2 `[vram_address, total_bytes,
   bundle_bytes | attrib_bytes << 32]`; expect `total_bytes = 0x26c000` (the
   staging-range field in the log), bundle `0x3000`, attribute `0x207c00`, a
   4 KiB-aligned `0x46c000` staging+golden MAIN VRAM lease (instance + global CBs +
   two 0x20000 hub MMU debug buffers + fixed 2 MiB golden MAIN context region at
   offset `0x26c000`) plus a separate 4 KiB-aligned `0x7000` page-table lease from
   the discovered heap, and both leases released before return. This runs the same
   reversible VPR/WPR selector discovery as Stage C/D, validates the GP10x GR
   roles/FECS/GPCCS records and decodes the 90,504-byte netlist; no engine register
   writes, uploads, Falcon start or GR init occur.

Do not add `Trial\PreGspStageCRun`, `Trial\PreGspStageDRun`,
`Trial\PreGspStageERun`, `Trial\PreGspPublish`, `Trial\PreGspGrOwn` or
`Trial\PreGspIntr` in Phase 2:
`PreGspStageCRun` (requires Stage C + Stage CUpload) actually runs the SEC2 HS
runner (register writes, reset/bind/load/start/halt) and logs `PreGspSec2`;
`PreGspStageDRun` additionally starts the Stage D PMU (zeroes the PMU VRAM range
through PRAMIN, writes the instance image/surface address and starts the Falcon)
only after `PreGspSec2` reports a verified receipt
(`[1, 0, 0, saved_irq | word_582<<32 | verified bit 63]`) and logs
`PreGspPmuStart`. `Trial\PreGspStageERun` is reachable only when Stage C +
CUpload + CRun + DRun + Stage E + ERun are all present: after verified SEC2 and
successful PMU start, it builds and PRAMIN-uploads the GR instance page and
7-page staging+golden page tables (mapped `0x46c000`, WFI `0x210/0x214`, RAMFC
`0xac=0x10000`, golden header `+0x1c=1`), cycles GR+PFIFO, programs the hub MMU
debug buffers, runs PGRAPH init, starts GPCCS then FECS, queries context sizes
(capacity-checked at 2 MiB) and runs the golden-context sequence, then
resets/restores PMC/hub state (`PreGspGrRun` tags 1-4). These paths are implemented and host-mocked offline with real VRAM leases,
but the VRAM heap reserves only VGA `0x40000` and discovered WPR ranges (not
display-engine/console/BAR pages beyond that; the Stage F local-segment budget
also excludes the fixed 256 KiB VGA/display aperture and the discovered WPR
ranges, and active VPR refuses discovery), the stock driver must be unbound to own
the framebuffer, and the GP107 PTOP/SEC2/PMU/FECS/GPCCS/GR sequences are not
hardware-verified; do not enable any run key on real hardware until those
ownership assumptions and a reviewed live test are in place.

### Phase 3 — future live stages (not yet ready; do not attempt yet)

Only after the exclusive framebuffer ownership assumptions and each stage are
reviewed: `Trial\PreGspStageCRun` (SEC2 HS runner: reset, bind, PDB publish,
loader, start, halt; logs `PreGspSec2`), `Trial\PreGspStageDRun` (PMU start only
after `PreGspSec2` verified receipts; logs `PreGspPmuStart`), MC/devinit writes,
`Trial\PreGspStageERun` (FECS/GPCCS start + PGRAPH init + golden context over
the mapped GR staging page tables; logs `PreGspGrRun` and requires the complete
Stage C -> D -> E chain), then Stage F publication and, only in a separately
reviewed live run, `Trial\PreGspGrOwn` (persistent GPCCS/FECS + golden context
ownership with saved-MMU restore on unpublish) and `Trial\PreGspIntr` (hardware
interrupt delivery, MSI/INTx capability mode, wake-event completion and
parked-stall recovery). Each stage requires a fresh boot
with one new receipt, clean unwinding, and dock PSU power-cycle on hang. No live
hardware writes have been validated yet, and enabling any `PreGspStage*` key now
performs the reversible VPR/WPR selector probe.

The Stage F publication gate `Trial\PreGspPublish` is present in the driver but
must not be enabled in Phase 2 or Phase 3 yet. With it, StartDevice builds
`PublicationPlan` from the POSTed probe, reversible VRAM discovery (4 GiB
board -> 3840 MiB local after the 256 MiB GP107 reserve, minus the 256 KiB
VGA/display aperture and the discovered WPR ranges, e.g. 3839.25 MiB with two
256 KiB WPRs) and the Pascal BAR1
host aperture (`pascal_wddm::bar1_host_aperture`: top 32 MiB of BAR1 reserved,
so a 256 MiB BAR1 publishes a 224 MiB / 0xE00-page CPU host aperture in the
Modern local-segment descriptor and sets the 0x2000 local flag), retains the
`FbOwner` and reserves a 4 KiB PDE3 root-shim page plus the Pascal BAR1
host-aperture/USERD table block in the driver VRAM window, sets identity/VRAM/
system-memory/preemption, routes segment/paging budgets through the plan,
starts a pre-GSP fence-completion poller instead of the GSP poller, and
programs Pascal page-table encodings on CPU UpdatePageTable, per-root Pascal
PDE1/PDE0/PTE table sets installed at WDDM root PDE2 index 3
(`CHANNEL_VA_BASE = 0xFF_E000_0000`), per-context PRAMIN
root-shim/instance/RAMFC, GPFIFO ring, PTE and USERD-slot uploads on
SetRootPageTable, CCSR channel bind + enable (polling enabled), disable +
unbind on DestroyContext (with shared-root PTE clearing or root PDE2/PDE
release), and global MMIO TLB invalidates on FlushTlb. Publication fills the
Pascal v2 BAR1 table block (PD3/PD2/PD1/PD0, one 64 KiB big-page table per
512 MiB chunk, a 4 KiB small table and a 4 KiB instance block; the USERD 4 KiB
page maps at the 2 MiB-aligned aperture end, 224 MiB for a 256 MiB BAR1, or at
2 MiB without a host aperture), writes the instance PDB and whole-span VA
limit, binds `BAR1_BLOCK` (0x1704), invalidates the BAR1 PDB HUB_ONLY, maps the
USERD window at `bar1_pa + userd_va` and publishes `BAR1_USERD_BASE` (0x2254);
stop/unpublish restores the previous registers and unmaps the window.
`DxgkDdiMapCpuHostAperture`/`DxgkDdiUnmapCpuHostAperture` on a published
pre-GSP adapter validate each run against the host aperture and local-segment
budget, map/clear 64 KiB video PTEs in the big-page tables through PRAMIN,
invalidate the BAR1 PDB once per map (unmap deferred to the next map as on
stock), update `wddm_state` CPU-aperture counters, and log `HostApMap`/
`HostApUnmap` (first 24 calls) plus `HostApMapErr`/`HostApUnmapErr`.
SetRootPageTable publishes bound channels on runlist 0 as single-channel
Pascal TSGs (`0x2270`/`0x2274`, `0x2284` pending poll) and DestroyContext
removes them before unbinding. Both `DxgkDdiSubmitCommand` and
`DxgkDdiSubmitCommandVirtual` share the pre-GSP path: for a published adapter
a non-zero DMA buffer appends the work GPFIFO entry and a second release entry
(WFI scope ALL, system membar, 4-byte semaphore release to the channel's
completion page), rings the BAR1 USERD `GP_PUT` doorbell, and queues the fence.
Completion, preemption acknowledgement, node progress and resets wait for the
completion semaphore to reach the record's payload; `GP_GET` advancement is
never treated as execution completion. Zero-length and refused submissions
complete as software/faulted notifications through
`DxgkCbSynchronizeExecution` + `DxgkCbQueueDpc`, advancing
`QueryCurrentFence`; stopping a channel completes fences whose release executed
and faults the rest. Pre-GSP has no paging engine, so paging buffers with
commands and stock user-mode GPFIFO lists complete faulted. Paging aperture
operations use the Pascal all-PDB TLB invalidate (`0x8000_00c1`), and FlushTlb
issues per-PDB all-VA invalidates for attached channel root shims (global
fallback when none matches). Normal operation is still gated by
`Trial\PreGspPublish`, absent on an installed system. `PreGspPublish` now also runs
the read-only PTOP/FIFO engine discovery (`0x2004`, `0x2390..`, `0x22700..`)
and fails closed (`PreGspPub` code 10) if no valid engine inventory/GR engine
is found; the discovered `EngineInventory` is stored in `ctx.rm_server.engines`.
FECS/GPCCS start, PGRAPH init and golden-context creation over the GR staging
page tables are host-mocked via the chained `Trial\PreGspStageERun` path.
Persistent GR/golden ownership (`Trial\PreGspGrOwn`, requires
`Trial\PreGspPublish`) is host-mocked too: `PreGspRuntime::GrOwner` retains one
combined `0x473000` VRAM lease (`0x46c000` mapped staging+golden/MAIN + `0x7000`
page tables), builds/PRAMIN-uploads the instance and golden/MAIN page tables
(WFI/RAMFC words and header `+0x1c=1`), runs the GR bring-up and keeps
GPCCS/FECS and the golden context live without restoring PMC/hub state on
success; any failure restores the saved MMU snapshot and refuses publication
(`PreGspPub` code 12), while unpublish restores the saved MMU state before
dropping the owner. Per-channel GR MAIN context creation over that golden owner
is host-mocked: each context gets a per-channel MAIN lease (`MainContext`
4 KiB..=2 MiB), the golden image is cloned into it and patched with
`CLONED_HEADER_WORDS`, its leaf table lives in a per-root `0xA000` aux GR block
(globals at `0xFF_E020_0000`, contexts at `0xFF_E400_0000 + 2 MiB*channel`), and
SetRootPageTable binds WFI `0x210/0x214` + RAMFC `0xac |= 0x1_0000`, flushes
posted writes and runs global TLB invalidation before CCSR bind/enable; release
clears the mapping and returns the base/aux table blocks and context lease.
The hardware interrupt path (`Trial\PreGspIntr`, requires `Trial\PreGspPublish`)
is likewise host-mocked: PTOP-derived message-0 route table, MSI/MSI-X
capability selection (XVE rearm only for single MSI), GR/CE non-stall + GR
stall/PGRAPH/FECS host/Falcon/PMU decode, parked-stall recovery, synchronized
enable/mask and DPC wake-event delivery to the completion worker. Live silicon
interrupt delivery, persistent golden-context ownership and per-channel GR
MAIN context binding/execution over it remain unverified on silicon (creation,
cloning, mapping and release are host-mocked), so submitted work is not expected
to execute on silicon yet; WDDM FlushTlb passes its VA range through but Pascal
GMMU v2 has no per-VA range trigger, so it is host-mocked to issue a per-PDB
all-VA invalidate (`0x8000_00c1`) for each channel root shim attached to the
requested root, falling back to global `flush_all` when no slot matches, and
SetRootPageTable's GR binding flush targets only its channel shim; pushbuffer
VAs must be below 1 TiB (higher VAs
fail closed as faulted fences); all PRAMIN/CCSR/MMIO/runlist/root-page/BAR1
writes, the BAR1 table owner, engine discovery, the Stage E GR path, persistent
GR ownership, per-channel GR context mapping, per-PDB TLB invalidation, 2 MiB
large-page PTE encoding, Stage F VGA/display + WPR segment exclusions,
POST-display console discovery, Pascal EVO display-instance/ISO reservations,
the EVO VGA-workspace register (`0x619f04`), GP106/Pascal reserved-region
derivation (`0x2a78` fault entries + BAR2 page levels) and the LTC/comptag/
internal-heap lower-bound preview (`0x12006c`/`0x17e3f4`), the fuse-derived GPU
UUID wire-up, the interrupt path and the host-aperture DDIs are host-mocked
only.
Expected records: `PreGspIntr`, `PreGspIntrCfg` (with `Trial\PreGspIntr`:
`[1, gr_bit, ce_mask | nonstall<<32, stall | rearm<<32 | vector_mask<<40]` or
`[0, detail, 0, 0]` and `PreGspPub` code 11 fail-closed), `PreGspIntrEn`
(`[1, nonstall, stall, rearm]` or `[0, code, 0, 0]`), `PreGspIntrTop` (capped
64/start: `[flags, slots|stuck<<32, pgraph|pgraph_after<<32, parked|foreign<<32]`)
and `PreGspIntrSrc` (`[fecs_host, fecs_falcon|gpccs<<32, pmu_status,
pmu_pending]`), `PreGspGrOwn` (with `Trial\PreGspGrOwn`: tag 1 `[1, instance_fb,
staging_bytes | table_bytes<<32, golden_step | gpc<<8 | tpc<<16 | rop<<24]`
with staging `0x26c000` and table block `0x7000` for the `0x473000` lease, tag 2
`[2, main|zcull<<32, pm|preempt<<32, 0]`, tag 5 `[golden_fb, golden_va,
capacity]` with capacity `0x200000`, tag 3 golden failure `[status|step<<32,
fecs_mailbox0|gr_status<<32, unload_failed]`, tag 4 cleanup detail, tag 0
`[18, detail, 0, 0]` where detail `0x50` means the FECS MAIN context exceeds the
2 MiB region, and `PreGspPub` code 12 fail-closed),
`PreGspVram`, `PreGspEng` (`[1,
hardware_count, mask_lo, mask_hi]` or failure `[0, 15, detail, 0]`),
`PreGspDisp` (state 0 unreadable fuse failure, 1 callback absent, 2 display
fused off, 3 callback result `[status|width<<32, height|pitch<<32, physical]`),
`PreGspCons` (`[1, start, end, bytes]` for a BAR1-mapped POST console range or
tag 0 `[detail, 0, 0, 0]` for no range/failure), `PreGspVga` (when display is
fused on: tag 1 `[raw_0x619f04, extra_bytes, 0]` for a readable Pascal EVO
VGA-workspace base register, tag 0 `[raw, 0, 0]` when unreadable, or tag 0
`[raw, 0, detail]` on checked overflow; `extra_bytes` is 0 for an invalid bit 3
or PRI word, otherwise `fb_bytes - base` clamped to 64 KiB), `PreGspResv` (tag 1
`[reserved_base, reserved_size, hidden_bytes]` for the derived GP106/Pascal
reserved region: `_nv044065rm` display instance + `_nv044075rm` BAR1/BAR2
instance blocks and BAR2 page levels from fault-buffer entries `0x2a78` +
`_nv043997rm` VGA extra; tag 0 `[raw_2a78, vga_unreadable, 9]` when either
essential register is unreadable, which fails publication with `Display(9)`;
tag 0 `[raw_2a78, detail, 0]` on derivation failure, detail 6 for the 1 MiB
reserved-region limit), `PreGspHeap` (diagnostic after
a derived reserved region: tag 1 `[ltc_count, comptag_bytes, heap_lower_bound]`
from `0x12006c`/`0x17e3f4` using `_nv045238rm`/`_nv044284rm` comptag sizing
and `_nv043815rm` with the known runlist/USERD/context lower-bound terms; tag 0
`[raw_ltc, raw_geometry, 0]` when either register is unreadable or
`[raw_ltc, raw_geometry, 1]` on derivation failure; never fails publication),
`PreGspDispRes` (`[1, start,
end, bytes, 0]` for the combined Pascal EVO top-of-VRAM reservation: derived
reserved region + 4-head ISO heap `0x240000` when the registers are readable
(the derived reserved region includes the conservative `_nv044084rm` maximum
`0x40000` console top extra because the `OBJDISP+0x1068` slot binding and GPU
console flags are not derived pre-GSP; EVO display prefix `0x8000` -> baseline
`0x60000 + 0x240000 = 0x2a0000` with no hidden window; `0x2e0000` with a
256 KiB VGA extra; `0x330000` with a `0x90000` VGA extra where the reserved
region is `0xf0000`). An unreadable `0x619f04` or `0x2a78` fails publication
with `Display(9)`; tag 0 `[detail, 0, 0, 0]` on failure, with detail 9 for an
unreadable register and detail 6 for a reserved region reaching 1 MiB
(e.g. `0xa0000` or `0xf0000` VGA extra)),
`PreGspPub` tag 1 `[fb_bytes, local_bytes, aperture_bytes]` (on a flat mock
4 GiB board with the 256 MiB GP107 reserve, `local_bytes = 3840 MiB - 256 KiB`
for the VGA/display aperture; real discovery also subtracts both WPR ranges and
any BAR1-mapped POST-display console range; invalid display geometry or
reserved-region failure fails with `PreGspPub` code 13), `PreGspUuid` (`[1, uuid_lo, uuid_hi, 0]` for the 16-byte
hardware fuse SHA-1 UUID as two little-endian `u64` halves, or `[0, 0, 0, 0]`
when any fuse/PMC read is a PRI-error or bus-loss sentinel and the zero
placeholder is kept so UUID/GID controls answer `NOT_READY`), `PreGspBar1`
(`[1, userd_pool_fb, userd_va, table_fb]`, with `userd_va` = 224 MiB for a 256
MiB host-aperture BAR1 or 0x200000 without a host aperture, or failure),
`HostApMap`/`HostApUnmap` on the first host-aperture DDI calls (with
`Trial\PreGspStageE` also present: `PreGspGr` tag 2 `[vram_address,
total_bytes, bundle_bytes | attrib_bytes << 32]` or tag 3 failure; with the
chained `Trial\PreGspStageERun` path also `PreGspGrRun` tag 1
`[main|zcull<<32, pm|preempt<<32, step|gpc<<8|tpc<<16|rop<<24]`, tag 2 golden
failure `[status|step<<32, fecs_mailbox0|gr_status<<32, unload_failed]`, tag 3
`[17, detail, 0]` with detail `0x50` for a MAIN context over the 2 MiB region,
tag 4 cleanup failure `[detail, 0, 0]`), `PreGspRoot` (with GR ownership, GR
context copy/header/map failures log code 6 detail 7/8 and a TLB flush failure
logs code 6 detail `0x1000 | low12(NvStatus)`), `PreGspGrCtx` (with
`Trial\PreGspGrOwn`: tag 1 `[channel, gr_ctx_fb, gr_ctx_va]`), `PreGspRunlist` (tag 1
`[entries, runlist_fb, 0, 0]` or failure), `PreGspSub` (tag 1
`[fence<<32|channel, put, va]`, tag 2 zero-length, tag 0 failure), and
`PreGspChan` on SetRootPageTable/DestroyContext, `PreGspTlb` on a per-PDB or
global-fallback invalidate failure, and `PreGspUnpub` on stop; a failed
precondition logs `PreGspPub` tag 0 and still returns Code 43.

**Superseded 2026-12-30** (submission and completion above): the virtual submit
DDI takes the same pre-GSP path, and a fence completes when the channel's
release semaphore reaches its payload, not when `GP_GET` advances. See
`reports/gp107-pregsp-review-2026-12-30.md`, "Third review".

**Consolidated 2026-12-30** (see "Round 3 consolidation" in the review report):
failed `SetRootPageTable` transitions abort and retire root ownership (retaining
GPU-visible pages for quarantine until unpublish) and recover on a later
successful set; removed-adapter reset requires a successful synchronized commit
(`RstTmoWhy` 5/UNSUCCESSFUL, pending records and epoch retained for retry) and
never rewinds submitted fences; `PreGspResv` tag 0 distinguishes unreadable
essential registers (detail 9, publication `Display(9)`) from readable
derivation failures including the 1 MiB limit (`Display(6)`); POST-display
release remains refused with `STATUS_NOT_SUPPORTED` behind a false readiness
gate (`PostRelNo` detail 0 for an unrecognised/refused mode, 2 when the mode
would be recognised but no verified current connectivity source exists); and the
installer resolves each verified adapter's exact class key (`DEVPKEY_Device_Driver`
or `Enum\<InstanceId>\Driver`) and validates all intended destinations before
writing any UMD registry value.

## 4. Data to record per run

- Timestamp, build commit, OS build, Secure Boot/VBS/HVCI/testsigning state,
  driver package name/version, GPU PCI ID and subsystem.
- Dock: battery/AC state, TB controller driver version, dock NVM, cable/port,
  TB PM/ASPM settings (current: PM-off/ASPM-off for 15BF/15D4/15C1; restore
  originals all three `True`, ASPM DC `2`, AC `0` if needed).
- Full copies of `nvwin_klog.txt` (and `nvwin_klog_tdr.txt` if present),
  Device Manager status/Problem code, `pnputil /enum-drivers` relevant lines,
  WHEA/System event log entries, and whether a dock PSU power-cycle was needed.
- Outcome table: phase, trial values, klog tags/values, PASS/FAIL, notes.

## 5. Stop conditions and rollback

Stop immediately and roll back if: bugcheck, GPU Code 43 persists after
removing trial values, dock link does not recover after cable/PSU power-cycle,
klog shows `PreGspStop` with `FirmwareRole`/`FirmwareFormat`/`InputsUnreadable`
or an unexpected `PreGspUpload` failure, any unexpected `PreGspPub` success
record, unexpected `PreGspRoot`/`PreGspChan`/`PreGspTlb`/`PreGspEng`/`PreGspGr`/
`HostApMapErr`/`HostApUnmapErr` failure records, or any unexpected register/FB write
occurs. Rollback order: delete trial values -> `install_driver.ps1 -Uninstall`
or switch back to stock 582.78 -> verify stock binding -> disable testsigning
-> restore VBS/HVCI and Secure Boot -> reboot -> verify security state. If
Option B was used, never leave testsigning/Secure Boot disabled on the daily
OS.

## 6. Decision required before any live test

1. **Recommended:** prepare an isolated test environment (second disk/lab
   machine) per Option A; nothing changes on the daily laptop.
2. **Option B:** explicit user approval to disable Secure Boot/VBS/HVCI and
   enable testsigning on this laptop for a bounded test window, with the
   rollback above.
3. **Option C:** stay offline-only; no hardware binding/test-signing yet.
