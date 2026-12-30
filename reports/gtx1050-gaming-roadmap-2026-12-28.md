# Road to a playable GTX 1050 (dock, GP107M): milestone plan

28 December 2026. Goal: run a real game on the Lenovo Thunderbolt 3 Graphics Dock
GeForce GTX 1050 Mobile (`10de:1c8d`, GP107M, 4 GiB) with the clean-room Rust
`nvdriver-windows` driver instead of stock 582.78.

**Status today:** the driver does **not** start any Pascal GPU. It binds GP10x Pascal,
reads the card state, validates the staged 43-role firmware container, logs the result and
returns `STATUS_NOT_SUPPORTED` (Code 43). Everything below M0 is planned work.

## What exists (branch `feat/gp107-pregsp`)

- `a1c985c` — GP107M `0x1c8d` admitted in `hardware.rs` + INF as Pascal/PreGsp.
- `b27c5d6` — fail-closed StartDevice preflight (`pre_gsp::start::attempt_start`): read-only
  `PreGspProbe`, `NotPosted` check, `pascal_gp10x.bin` load/parse/role validation
  (`PreGspFw`), stop `HardwareBootNotWired` (`PreGspStop`), Code 43, no writes.
- `9360dd8` — host-side image composition (`pre_gsp::pascal_images`): ACR HS load image +
  WPR patch, SEC2 bootloader, PMU+SEC2 WPR shadow, tested on the real 582.78 container.
- `a95faeb` — `wpr_blob::Firmware::Gp102`: full five-client WPR shadow (NVDEC, GPCCS,
  FECS, PMU, SEC2) from the staged container; 4-client compute image without NVDEC.
- `d12bd1c` — `wpr_blob::stage_gp102`: primary/shadow WPR region reservations from
  `mmu::placement::InternalHeap` with rollback on failure.
- `cff6768` — preflight reads `PreGspCfg` inputs (`0x10ac08`/`0x10a108`/`0x87108`/`0x21644`)
  and stops `InputsUnreadable`; real-container Stage C PRAMIN upload verified with the
  shared mock framebuffer; TB link-drop investigation plan added.
- `38dcbed` — real-container ACR loader/descriptor driven through `gp106_sec2_run::run`
  with the mock Bus (success, re-submit refusal, map-failure recovery).
- `02d2236` — kernel Stage C adapters: `MappedBar0: RegisterIo`, `AlignedDma`, read-only
  DMA-backed `stage_c_prepare` behind `Trial\PreGspStageC` logging `PreGspStageC`; still
  Code 43, no register writes/uploads.
- Stage D PMU offline glue (follow-up commit): `pre_gsp::pmu_plan` decodes/validates the
  real container PMU LS layout/image/signature, places the instance/surface framebuffer
  and builds `pmu_ls_start::Inputs`; env-gated test drives `gp104_pmu_init::start` with a
  combined scripted model and receives INIT (image 300,288 B, framebuffer
  `0x100000000`/`0x100007000`/`0x10020f000`).
- Stage E graphics offline glue (follow-up commit): `pre_gsp::gr_plan` validates real
  FECS/GPCCS records and decodes the real 90,504-byte netlist into `NetlistInitLists`;
  env-gated test drives `gp104_gr_boot::init_gr` + `create_golden` with the mock P4 GR
  model (4 GPC/20 TPC/8 ROP, golden OK step 7).
- Stage C upload / Stage D kernel adapter / Stage F scaffold / GP107 six-client PMU ACR
  shadow (follow-up commit, 2026-12-29): `pregsp::stage_c_upload` gated by
  `Trial\PreGspStageCUpload` (PRAMIN window upload, `PreGspUpload` record);
  `pregsp::stage_d_prepare` allocates the real `0x20f000` PMU instance/surface DMA range
  and calls `pmu_plan::plan` (`PreGspPmu` behind `Trial\PreGspStageD` via
  `run_stage_d_entry`); `pre_gsp::wddm_plan::plan` + `pregsp::stage_f_plan` /
  `stage_f_report` log `PreGspMem` (`Trial\PreGspStageF`, read-only: VRAM from `0x100ce0`,
  BAR1, upper bound and GSP-era reference spans); `wpr_blob::Firmware::Gp107` /
  `stage_gp107` compose and stage the six-client GP107 PMU ACR shadow (NVDEC, GPCCS, FECS,
  DPU, PMU, SEC2; `0x100000` logical/allocation, `0x40000` alignment) from the shared
  container, with real-container tests. StartDevice still returns Code 43 and does no
  hardware writes.
- Second follow-up (2026-12-29): `pre_gsp::pmu_instance` GP107 instance page-table image
  (built into the Stage D DMA buffer), `pre_gsp::pmu_acr` six-client PMU ACR input/shadow
  plan (`0x627108` read, `0x40000` region rules; wired into gated Stage D logging
  `PreGspPmuAcr`), `kernel-wddm/src/pmu.rs` `PmuIo` kernel transport adapter
  (`pmu_ls_start::Io`/`pmu_fbq::Io` over `RegisterIo`+PRAMIN, host-tested, not yet wired),
  and Stage F `SegmentPlan` type 2/5/11 descriptor preview (`PreGspSeg` behind
  `Trial\PreGspStageF`) plus `dxgk::write_pre_gsp_segments` (no R620/GSP dependency,
  host-tested, not yet wired). Test plan: `gtx1050-hardware-test-plan-2026-12-29.md`.
- Third follow-up (2026-12-29): `kernel-wddm/src/sec2.rs` `KernelSec2Io` SEC2 HS-runner
  service adapter (register/timer/pause, TLB publish/invalidate, ownership retirement),
  `run_stage_c_runner` receipt verification and `Trial\PreGspStageCRun` /
  `Trial\PreGspStageDRun` gated wiring: Stage D PMU start (`gp104_pmu_init::start` through
  `PmuIo`, pooled `Transport`) runs only after a verified `PreGspSec2` receipt. Host
  tests cover a full simulated-bus runner success/recovery. Still no live writes enabled;
  real VRAM/FB allocation ownership is required before these Trial keys are safe.
- Fourth follow-up (2026-12-29): `kernel-wddm/src/fb.rs` `FbOwner` real VRAM/FB allocation
  owner (reversible `vram::Probe::discover` selector probe + `gp106_bootstrap::Heap<8>`
  excluding VGA and WPR protected ranges, owned allocation tokens/release). Stage C WPR
  primary/shadow, six page-table pages and HS image; Stage D PMU instance/surface; and GP107
  PMU ACR shadow now use real VRAM leases (CPU DMA buffers only for staging); PMU start
  zeroes its VRAM range via PRAMIN. Host tests cover discovery/recovery, aligned non-
  overlapping allocations, release/rollback and low-VRAM failure. Still Trial-gated/Code 43;
  live exclusive FB ownership and hardware verification remain open.
- Later follow-ups (2026-12-29, `feat/gp107-pregsp`): gated Stage F publication
  (`Trial\PreGspPublish`: POST probe, VRAM owner, 3840 MiB local segment minus VGA/display and
  discovered WPR protected ranges, BAR1 host-aperture owner/DDIs, Pascal channel
  VA/PDB/USERD/GPFIFO submission/runlist/completion poller); GP104
  PTOP engine/FIFO discovery into `EngineInventory`; Stage E GR plan + FECS/GPCCS start /
  PGRAPH init / golden context (`Trial\PreGspStageE`, `Trial\PreGspStageERun`); and the
  Pascal hardware interrupt path (`Trial\PreGspIntr`, host-tested): PTOP-derived 11-route
  table (GR0/CE0..CE8/PMU stall bit 24) on message 0, MSI/MSI-X capability selection with
  XVE rearm only for single MSI, GR/CE non-stall + GR stall/PGRAPH/FECS host/Falcon/PMU
  decode and acknowledge, park/rearm storm safety, synchronized enable/mask, DPC wake
  event for the completion thread, and tracked-fence completion after an interrupt wake +
  `GP_GET` advance. Persistent GR/golden-context ownership (`Trial\PreGspGrOwn`, host-mocked):
  `PreGspRuntime::GrOwner` retains a combined `0x473000` VRAM lease (`0x46c000` mapped
  staging + fixed 2 MiB golden MAIN context region + `0x7000` page tables), saved MMU snapshot,
  context sizes, topology and golden step; `pregsp::enable_gr_ownership` uploads
  instance/golden/MAIN page tables and golden header `+0x1c=1`, runs the GR bring-up sequence
  and keeps GPCCS/FECS + golden context live without `restore_gr_state`; failure restores
  GR/PFIFO and refuses publication (`PreGspPub` code 12), while unpublish restores the saved
  MMU snapshot. Per-channel GR MAIN context creation is host-mocked too: `gr_ctx`/`pascal_wddm`
  reserve private `GR_GLOBAL_VA_BASE = 0xFF_E020_0000` and `GR_CTX_VA_BASE = 0xFF_E400_0000`
  windows, per-root `0xA000` aux GR tables and per-channel MAIN leases;
  `SetRootPageTable` clones the golden image, patches `CLONED_HEADER_WORDS`, binds WFI
  `0x210/0x214` and RAMFC `0xac |= 0x1_0000`, flushes/invalidates TLB before CCSR enable and
  logs `PreGspGrCtx`; release clears the channel mapping and returns leases. Per-PDB Pascal
  TLB invalidation is host-mocked too: `pascal_mmu::invalidate_channel_pdb` runs the stock
  all-VA per-PDB sequence (`0x8000_00c1`) for a channel's root-shim PDB; `flush_tlb_root`
  targets every attached channel shim for the requested WDDM root and falls back to global
  `flush_all` only when no slot matches, and the GR binding flush targets just its channel
  shim (`PreGspTlb` still logs failures). All host-mocked only;
  `Trial\PreGspStageERun`/`StageE`/`Publish`/`PreGspIntr`/`PreGspGrOwn` are not approved on
  the dock.
- Ported but not wired to StartDevice: `gp106_acr`, `gp106_wpr`, `wpr_blob`,
  `gp106_sec2_boot/control/run`, `gp106_upload`, `acr_load`, `gp104_pmu_init`,
  `gp104_sec2`, `gp106_gr_init`, `gr_fecs_start`, `gr_golden`, etc. (offline/unit-tested).
- Existing Blackwell2/RTX 5090 path (`dxgk.rs`, `gsp_session.rs`, `hw_exec.rs`): live only
  for `ArchFamily::Blackwell2`, uses GSP-RM RPCs. Pascal has no GSP-RM; pre-GSP native RM
  and WDDM publication must be built separately.

## Milestones to "ready to game"

### M1 — Test environment (blocking every live step)
- Need to load a test-signed `nvdriver_wddm.sys` on real GP107M hardware.
- This laptop: Secure Boot ON, VBS/HVCI ON, no test-signing, daily driver. Enabling it
  requires explicit user approval for this machine (disable Secure Boot in UEFI, turn off
  VBS/HVCI, `bcdedit /set testsigning on`, reboot) or a disposable test system with the
  dock GPU passed through (recommended). Detailed procedure, phased trial keys, expected
  klog records and rollback: [`gtx1050-hardware-test-plan-2026-12-29.md`](gtx1050-hardware-test-plan-2026-12-29.md).
- Exit criterion: driver binds to `PCI\VEN_10DE&DEV_1C8D&SUBSYS_506717AA`, klog shows
  `PreGspProbe` + `PreGspFw` (43 records) + `PreGspStop` code 1 on a POSTed card, and the
  real fuse/hwcfg/WPR register values are captured.

### M2 — Pre-GSP hardware boot (Stages A–E of the design report)
1. **Inputs & MC:** real `0x10ac08`, `0x10a108`, `0x87108` reads, WPR/VPR bounds selector
   reads, MC reset/enable, bus-master on. Validate every write against REA/Linux `nvdriver`
   and fail closed on any unreadable register (`0xffffffff`/`0xbadf....`).
2. **DMA/FB services in kernel-wddm:** non-paged allocation + physical addresses, MDLs,
   40-bit/instance page tables, PRAMIN window uploads (`gp106_upload` analog), BAR2 windows
   (`mmu::bar2_setup`/`acr_load_bar2`). One owner and unwind per allocation.
3. **WPR + SEC2/ACR:** stage primary/shadow WPR regions from FB heap, compose the 5-client
   image (`Firmware::Gp102`), upload shadow, program WPR1 (`0x1fa820`/`0x1fa824`), load HS
   bootloader into SEC2 IMEM, start SEC2, wait up to 4 s for mailbox 0 == 0 using real
   time/pause; ACR unload on every failure path.
4. **PMU LS:** load PMU image/surface/instance pages, start PMU, parse INIT queues.
5. **FECS/GPCCS + GR:** signed bootstrap commands via SEC2 EMEM queue, FECS context sizes,
   PGRAPH init, topology.
- Exit criterion: a receipt proving MC/ACR/PMU/FECS/GPCCS/GR are owned on the real dock
  GPU, with clean rollback. Still returns Code 43 (no WDDM publication yet).
- Blocked by M1; offline glue can be written first.

### M3 — WDDM adapter publication + memory for Pascal
- Publish the adapter so Device Manager reports it started (no Code 43): `query_adapter_info`
  with real VRAM size/usable segments, BAR1/MMU setup, VidMm segments and paging for
  pre-GSP Pascal, interrupts, DxgkDdiStopDevice/RemoveDevice clean unwind.
- No GSP session exists: the Blackwell2 `try_start_live`/GSP RPC machinery cannot be reused
  as-is; the pre-GSP path needs its own native RM/engine layer and WDDM plumbing.
- Exit criterion: StartDevice succeeds on the dock GPU, adapter visible, survives a
  stop/start cycle and the TB link-drop path without bugchecking the PnP worker.
- This is the largest engineering step; the current `kernel-wddm` is heavily tied to
  GSP-RM/Blackwell2 and needs a Pascal native backend.
- Read-only groundwork landed 2026-12-29: `pre_gsp::wddm_plan` derives `fb_bytes`,
  a reserved-byte-aware local upper bound, and GSP-era reference spans from the
  `PreGspStateProbe` VRAM word and BAR1; `pregsp::stage_f_report` logs `PreGspMem` behind
  `Trial\PreGspStageF`.
- Stage F publication wiring landed host-tested behind `Trial\PreGspPublish`
  (`stage_f::PreGspRuntime`, `wddm_plan::PublicationPlan`, `pre_gsp_publish` in `dxgk.rs`):
  POSTed probe + reversible `FbOwner::discover` + 256 MiB GP107 reserve gives a 3840 MiB
  Windows local segment, sets identity/VRAM/system-memory/preemption, routes query types
  2/5/11 and allocation/page-table budgets through the plan, skips the GSP completion poller
  for pre-GSP publication, and unpublishes on stop/remove; default path still returns Code 43.
- Persistent VRAM owner + Pascal MMU/PTE backing landed host-tested behind the same gate:
  `PreGspRuntime` retains the discovered `FbOwner` and reserves a 4 KiB Pascal PDE3 root-shim
  page from the driver VRAM window (plus per-context shims on `SetRootPageTable`); new
  `mmu::pascal_wddm` encodes Pascal GMMU v2 leaf/dual-PDE0/upper-PDE/root-shim entries;
  GpuMmuCaps reports Pascal 4-level 47-bit CPU-virtual flags `0xdd` (including
  2 MiB `LargePageSupported`)/64K leaf `0x100`; `UpdatePageTable` level 1 encodes large
  entries as a v2 PTE in the low half of the dual PDE0 slot (high half zero, placement
  required, 2 MiB alignment/range validated before writes);
  `UpdatePageTable` routes through the Pascal encoder, `SetRootPageTable` uploads the shim via
  PRAMIN, and `FlushTlb` issues the Pascal all-PDB/all-VA MMIO invalidation.
- Pascal channel PDB binding + root-slot release landed host-tested: each context slot owns a
  shim page and a 4 KiB Pascal instance-block page whose PDB/VA-limit words point at the VRAM
  shim; `SetRootPageTable` writes both through PRAMIN, binds CCSR (`ccsr_bind_mmio`) under the
  slot's channel id and logs `PreGspChan`; `DestroyContext` unbinds CCSR, returns both pages to
  the persistent owner and frees the slot for reuse.
- Pascal RAMFC/GPFIFO/USERD setup landed host-tested: each slot has shim, instance, 512-entry
  GPFIFO ring and a 512-byte slice of the shared USERD pool; `fifo::pascal_channel` encodes the
  Pascal RAMFC words, `NVC06F_GP_ENTRY` work entries and ring producer/`GP_PUT` offsets;
  `SetRootPageTable` writes RAMFC/PDB and zeroes GPFIFO/USERD through PRAMIN, binds CCSR,
  enables the channel and polls the enabled bit; `DestroyContext` disables/unbinds and returns
  the slot pages to the owner.
- Pascal channel GPU VA mapping, BAR1 USERD binding and doorbell path landed host-tested:
  each WDDM root gets a shared 3-page Pascal PDE1/PDE0/PTE table set installed at root PDE2
  index 3 (preserved against WDDM level-3 updates); the channel GPFIFO ring and USERD page are
  mapped at `0xFF_E000_0000 + 0x2000*channel` (within the 40-bit RAMFC/GP-entry address limit)
  and RAMFC `0x48`/`0x4c` holds that GPU VA. `submit_gpfifo` writes a GPFIFO entry through
  PRAMIN, flushes posted writes and rings the doorbell by writing `GP_PUT` through the BAR1
  USERD window (now called from `DxgkDdiSubmitCommand`).
- Pascal BAR1 host-aperture table owner landed host-tested: `pascal_wddm::bar1_host_aperture`
  reserves the top 32 MiB of BAR1 (256 MiB BAR1 -> 224 MiB, 0xE00 64 KiB pages published as
  `DXGK_CPUHOSTAPERTURE` in the Modern local-segment descriptor) and `bar1_plan` lays out the
  Pascal v2 table block (PDE3/PD2/PD1/PD0, one 64 KiB big-page table per 512 MiB chunk, a 4 KiB
  small table and instance block), with the driver's 4 KiB USERD page at a 2 MiB-aligned
  boundary inside the reserve (`aperture_bytes`, or 2 MiB fallback without a host aperture).
  Activation reserves the table block from the persistent VRAM owner; `PreGspPublish` fills it
  through PRAMIN, writes the instance PDB + whole-span VA limit, binds `0x1704`, invalidates
  the BAR1 PDB HUB_ONLY, maps the USERD window at `bar1_pa + userd_va` and publishes `0x2254`.
  `DxgkDdiMapCpuHostAperture`/`UnmapCpuHostAperture` pre-GSP branches validate
  aperture/segment/budget ranges, map/clear 64 KiB video PTEs in the big-page tables through
  PRAMIN, invalidate the BAR1 PDB once per map (unmap deferred as on stock), update the
  WDDM host-aperture counters and log `HostApMap`/`HostApUnmap`/failure tags; stop/unpublish
  restores the previous registers and unmaps the BAR1 window.
- Pascal engine/FIFO discovery and Stage E GR plan landed host-tested: `pre_gsp::engine_plan`
  runs the GP104 OBJFIFO/PTOP topology read-only through `EngineCache<16>`, builds the ordered
  engine records and publishes the WDDM public `EngineInventory` (stored in
  `ctx.rm_server.engines` during `PreGspPublish`, with `PreGspEng` logging; publication refuses
  if no valid GR/inventory is found). `gr_plan::plan` validates GP10x roles/FECS/GPCCS/netlist
  and lays out the GP106-family GR staging buffers (bundle 0x3000, pagepool 0x20000, attribute
  0x207c00, 4 KiB instance, two 0x20000 hub MMU debug buffers, staging total 0x26c000) plus the
  fixed 2 MiB golden MAIN context region at offset 0x26c000 (mapped 0x46c000) and a 7-page
  Pascal page-table block (`0x7000`, three PTE pages) with staging/global VAs at
  `0xFF_E020_0000` in the driver-owned PDE2[3] -> PDE1[511] window (golden/MAIN VA
  `0xFF_E046_C000`); kernel `stage_e_prepare` / `Trial\PreGspStageE` (`PreGspGr`) decode the
  real netlist and reserve/release the mapped `0x46c000` staging+golden and `0x7000` table VRAM
  leases without engine register writes.
- GP10x FECS/GPCCS start + PGRAPH init/golden-context path landed host-mocked: `pre_gsp::gr_boot`
  cycles GR+PFIFO, programs the hub MMU debug buffers/copies, runs `gp106_gr_init::init`, starts
  GPCCS then FECS via CPUCTL/alias, waits mailbox-0 readiness, arms the watchdog/host interrupt,
  validates the four context sizes (`0x10/0x16/0x25/0x1a`), rejects a FECS MAIN size over the
  2 MiB golden/MAIN region (`RunError::ContextTooLarge`, detail `0x50`) before golden save, and
  runs `gp104_gr_boot::create_golden` over the instance page mapped by
  `gr_plan::build_golden_page_tables` (7-page table block covering `0x46c000`, WFI/RAMFC words
  and golden header `+0x1c=1` uploaded first).
  Kernel `stage_e_upload`/`stage_e_bringup` build and PRAMIN-upload the instance+golden/MAIN
  tables, run the sequence via `GrIo`, and always reset/restore PMC/hub state;
  `Trial\PreGspStageERun` is reachable only through the chained Stage
  C+CUpload+CRun+DRun+Stage E gates and releases leases only when cleanup succeeded
  (`PreGspGrRun` tags 1-4). Diagnostic Stage E cleanup still discards its golden context; the
  separate host-mocked `Trial\PreGspGrOwn` publication path (`PreGspRuntime::GrOwner`) keeps
  FECS/GPCCS and the golden context live over one persistent combined `0x473000` lease
  (`0x46c000` mapped staging+golden/MAIN + `0x7000` tables) until unpublish, with saved MMU
  restore on teardown/failure. Per-channel GR MAIN context creation over that golden context is
  now host-mocked as well: per-channel leases, per-root `0xA000` aux GR tables, golden clone +
  `CLONED_HEADER_WORDS` patch, WFI/RAMFC bind and per-PDB TLB invalidate of the channel root
  shim before enable, logging `PreGspGrCtx`, with full release on context/root teardown. WDDM
  FlushTlb passes its VA range through and targets every channel root-shim PDB attached to
  the requested root (per-PDB all-VA `0x8000_00c1`, because Pascal GMMU v2 has no per-VA
  range trigger; `mmu_v2_pascal::supports_va_range_invalidate()` is false) and falls back to
  global `flush_all` only when no slot matches. Pascal
  2 MiB large-page support is host-tested too: `CAPS_FLAGS` becomes `0xdd`
  (`LargePageSupported`) and middle-level WDDM large entries encode a Pascal v2 PTE in the
  low half of the dual PDE0 slot with the high half zeroed (placement required, alignment
  and range checked before writes, secondary bank supported). Stage F segment budgeting also
  excludes the reserved 256 KiB VGA/display aperture plus the discovered WPR protected ranges
  (passed from `FbOwner::protected()`; active VPR refuses discovery with `VprScrubRequired`)
  and any caller-supplied display/firmware ranges, merged and clipped before subtracting from
  the 256 MiB-reserved local budget; a fifth disjoint range fails closed. WDDM POST-display
  console discovery is now host-tested too: `DxgkCbAcquirePostDisplayOwnership` (+0xd8)
  reports the firmware/previous-owner framebuffer; a BAR1-mapped framebuffer reserves
  `Pitch * Height` rounded to 64 KiB and logs `PreGspDisp`/`PreGspCons`, gated by the
  Pascal display fuse (`0x21c04`), with malformed geometry/VRAM crossings failing closed
  (`PreGspPub` code 13). Pascal EVO display reservations are now derived too:
  the GP106/Pascal reserved region is built from the 32 KiB EVO display-instance
  prefix (`_nv037476rm`), BAR1/BAR2 instance blocks, BAR2 page levels from the `0x2a78`
  fault-buffer entry count, the `_nv044084rm` VGA-workspace extra from
  register `0x619f04` (`_nv060396rm`; NvDisplay `0x625f04` remains unused for
  Pascal EVO), and the conservative `_nv044084rm` maximum `0x40000` console top
  extra (slot/GPU flags not derived pre-GSP), then combined with the 4-head
  ISO heap (`0x24_0000`) as a top-of-VRAM exclusion
  (`PreGspVga`/`PreGspResv`/`PreGspDispRes`), removed from the driver heap; a
  diagnostic `PreGspHeap` record derives the comptag store and internal-heap
  lower bound from `0x12006c`/`0x17e3f4` when the reserved region derives.
  Unreadable essential register words (`0x619f04` or `0x2a78`) fail publication
  closed with the distinct diagnostic Display 9 instead of guessing a fallback
  range; readable inputs whose derived reserved region reaches 1 MiB fail
  closed with Display 6, and checked arithmetic rejects overflow/wrapped hidden
  BAR2 counts. Reference combined reservations: `0x2a0000` baseline, `0x2e0000`
  with a 256 KiB VGA extra, `0x330000` with a `0x90000` VGA extra (reserved
  `0xf0000`, largest accepted); `0xa0000`/`0xf0000` VGA extra -> Display 6.
  Stage F publication now also reads the nine silicon fuse/PMC words through
  BAR0 and completes GPU init with the 580.178.04 `_nv048788rm` SHA-1 hardware GPU UUID
  (`PreGspUuid` tag 1 `[uuid_lo, uuid_hi, 0]`), falling back to the zero placeholder
  (`PreGspUuid` tag 0, UUID/GID controls `NOT_READY`) when any read is a PRI-error or
  bus-loss sentinel; live fuse values on the dock remain unverified. The hardware
  interrupt path is now host-mocked behind `Trial\PreGspIntr` (PTOP routes, MSI/MSI-X selection,
  GR/CE/PGRAPH/FECS/PMU decode, parked rearm, synchronized enable/mask, DPC wake event for
  the completion worker); it is not silicon-verified yet.
- Pre-GSP `DxgkDdiSubmitCommand` + `DxgkDdiSubmitCommandVirtual` + fence/runlist plumbing
  landed host-tested: published channels are added to runlist 0 as single-channel Pascal
  TSGs (`0x2270`/`0x2274`, `0x2284` pending poll); a non-zero submission writes the DMA
  buffer GPFIFO entry and a second release entry (WFI scope ALL, system membar, 4-byte
  semaphore release to the channel completion page), rings the BAR1 USERD `GP_PUT`
  doorbell and queues the fence. Completion, preemption acknowledgement, node progress and
  resets wait for the completion semaphore; `GP_GET` advancement is never treated as
  execution completion. Zero-length and refused submissions complete as software/faulted
  notifications via `DxgkCbSynchronizeExecution` + `DxgkCbQueueDpc`; paging buffers with
  commands and stock user-mode GPFIFO lists fault closed. Root replacement failures abort
  and retire ownership (`abort_root_replacement`, GPU-visible pages retained) until a later
  successful replacement; removed-adapter reset requires a successful synchronized commit
  (otherwise `RstTmoWhy` 5/UNSUCCESSFUL with pending records retained). POST-display release
  remains conservatively refused behind a false readiness gate pending a verified current
  connectivity/DDC source; the installer resolves exact device class keys and validates all
  intended destinations before writing. PRAMIN/state/runlist spinlocks serialize PASSIVE
  setup with DISPATCH submissions.
  Remaining blockers for a real published Pascal adapter: live silicon verification of
  per-channel GR context binding/execution over the host-mocked persistent golden context and
  of GR/interrupt delivery (PTOP/FIFO engine discovery, Stage E netlist/GR buffer prepare, the
  host-mocked FECS/GPCCS start + golden-context sequence, `Trial\PreGspGrOwn` persistent
  ownership + per-channel cloned MAIN contexts, and the host-mocked `Trial\PreGspIntr` path
  exist; channels sit on runlist 0, and submitted work is not expected to execute on silicon
  yet; the release-semaphore sequence is host-tested only and normal operation remains gated
  by the absent `Trial\PreGspPublish` readiness gate), WDDM
  large-page allocation behaviour on silicon beyond the host-tested 2 MiB PTE encoding,
  live validation of the host-tested Pascal EVO display-instance/ISO + VGA-workspace
  (`0x619f04`) reservations alongside the VGA/display aperture, discovered WPR protected
  ranges and BAR1-mapped POST console range (active VPR fails closed), live validation of the
  host-tested fuse-derived GPU UUID wire-up, and live
  validation of the BAR1 host-aperture table owner / host-aperture DDIs and all other Stage
  F paths
  (host-mocked only so far) under the hardware test plan. `Trial\PreGspStageERun`, `Trial\PreGspStageE`,
  `Trial\PreGspPublish`, `Trial\PreGspGrOwn` and `Trial\PreGspIntr` must not be enabled on the
  dock yet.

### M4 — Compute/graphics engine + user-mode interface
- FIFO channel/runlist, GR context, compute and 3D classes, engine discovery for WDDM.
- User-mode driver: either enough of the `DxgkDdiEscape`/RM control surface for NVIDIA's
  signed UMDs (`nvldumdx`/`nvwgf2umx` + Vulkan `nvoglv64`) or an open UMD path (e.g. NVK
  + WDDM/Vulkan plumbing). This is a separate large project; picking the target UMD is a
  decision to take before M4 starts.
- Exit criterion: a trivial D3D/Vulkan/compute workload runs on the Dock GPU.

### M5 — Presentation + game validation
- Display: dock DP/HDMI outputs via dock MST/DP path on the Pascal GPU, or render-only
  adapter that presents/copies to the Intel-driven internal panel (hybrid path).
- Exit criterion: a real game (e.g. lightweight Vulkan/D3D title) runs for 30+ minutes at
  playable FPS, no TDR, no bugcheck, and survives dock hot-plug.

## Cross-cutting blocker: Thunderbolt link drops under load
Stock 582.78 loses the dock link under FurMark after ~2.5 minutes (Event 14 → GPU Code 43;
see `wbarnha/thinkpad-x13-dock-drivers` stress log). A driver cannot make a physically
dropping TB3 link game-stable, so M5 also needs a root cause/fix or a workaround for the
link drop (driver power-management, TB controller settings, dock firmware/NVM, or a
different TB port/host). The bounded test matrix and data to collect are in
[`tb-link-drop-investigation-plan-2026-12-28.md`](tb-link-drop-investigation-plan-2026-12-28.md).

## Immediate order of work
1. Finish and commit the in-flight `stage_gp102` region staging (`[V]`).
2. User decision: test-signing on this laptop vs other test hardware/VM.
3. M2 kernel glue: read the real inputs (fuse/hwcfg/WPR bounds), allocate FB/instance
   pages and implement Stage C (WPR/ACR/SEC2) behind a fail-closed gate, still Code 43
   until every stage's completion token is verified.
4. In parallel: diagnose the TB link drops with stock driver telemetry.
