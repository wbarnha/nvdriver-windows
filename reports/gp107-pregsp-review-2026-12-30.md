# GP107 pre-GSP review fixes (PR #1 follow-up)

30 December 2026. Branch `fix/gp107-pregsp-review`, based on the merge of
`b70338fbb12aefad24be299082bd6a8f4acca533` and `feat/gp107-pregsp`
`1c1e493` (merge `65886de`). Scope: the five findings from the review of PR #1;
no hardware, VM, driver load, GSP behavior change, or registry gate change.
All statements below are offline `[V]` results unless marked otherwise.

The first part of this report is the first review. The second review of commit
`ab0a70b` found seven more defects, some of them in the corrections below; see
[Second review](#second-review-seven-findings). Where the two differ, the second
review describes the current code, and the affected paragraphs say so. The third
review of `c6893bb` is at [Third review](#third-review-six-findings); it replaces
the limitations list of the second.

## Findings and corrections

### 1. `PreGspRuntime::unpublish()` released possibly live VRAM and ignored stop failures

**Root cause.** `unpublish()` called `stop_channel()` but merely logged any
error, then restored GR/BAR1, unmapped BAR1, dropped the persistent VRAM owner
and cleared every slot. A channel that timed out disabling, failed the runlist
update, or whose CCSR unbind did not clear could still be reading ring/USERD/
instance/table pages; those pages were returned to the free list. `disable_channel`
also accepted the disable write without checking that the channel had actually
left the PBDMA/engine, and `unbind_channel` did not read back.

**Correction.**
- `pascal_mmu::disable_channel` performs a bounded (`TLB_POLL_LIMIT`) poll of the
  CCSR status and requires raw busy bit 28 clear and state bits 24..27 zero.
  `channel_status_idle` deliberately ignores the enable bit because the clear
  request is asynchronous; unreadable status fails closed (`Root(6)`).
- `unbind_channel` reads back the CCSR instance register and refuses a non-zero
  result.
- `unpublish()` returns `Result<(), StageFError>`. It stops every bound channel
  first and keeps GR, BAR1 binding/mapping, runlist, slots, tables and the VRAM
  owner if any channel cannot be stopped. It clears state only after all
  channels stop, GR restores, BAR1 restores and the BAR1 window unmaps. A
  failed retry skips channels already stopped and retries only remaining steps.
- `release_device_info()` propagates the error without releasing resources or
  unmapping BAR0; `stop_runtime_for()` returns `STATUS_UNSUCCESSFUL` on it.
  Surprise removal (`DxgkDdiNotifySurpriseRemoval`) sets `surprise_removed`;
  teardown then calls `abandon_after_surprise_removal()`, which releases only
  software bookkeeping and the BAR1 mapping without any BAR0 access.

**Regression tests.** `stage_f::tests::unpublish_retains_gpu_memory_when_a_channel_cannot_stop_and_retries`,
`stage_f::tests::unpublish_refuses_a_busy_ccsr_channel_and_surprise_removal_abandons`,
`pascal_mmu::tests::enable_and_disable_channel_use_pascal_ccsr_status_sequence`
(busy status refusal), plus the updated existing contract tests that now require
successful `unpublish()` after `DxgkDdiSetRootPageTable`/`DxgkDdiDestroyContext`.

### 2. Old WDDM root physical-page lifetime and ownership

**Root cause.** `attach_root()` mapped the previous WDDM root physical page
after `DxgkDdiSetRootPageTable` returned, and `release_root()` mapped the root
again to clear its PDE2 entry. After the callback, VidMm may free, relocate or
reuse that physical page for another allocation, so the driver could write a
stale/foreign page or clear memory it no longer owns. Frees of the 12 KiB table
set could also leave a WDDM root page pointing at released VRAM. A root moved
back to the same PA, or a spawned context after a failed `DestroyContext`, could
match a retired/orphan-only table set because reuse was keyed only by `root_pa`.

**Correction.**
- Only the root page passed to the current `SetRootPageTable` callback is mapped.
  No old root physical page is ever mapped or written.
- Table sets are retired rather than freed: `RootTable` tracks `users` (all
  references including orphaned quarantine), `live_users` (live WDDM contexts)
  and `retired`. Pages stay with the persistent owner until `unpublish()` drops
  the owner; `MAX_ROOT_TABLES = 32` bounds the retained sets and fails closed.
- `root_entry_for_pa()` and table reuse require a used, non-retired table with
  `live_users > 0`. Quarantine from a failed `DestroyContext` marks the slot
  `orphaned` and decrements `live_users`, so a reused PA never inherits the old
  root's PDE/table.
- `attach_root_locked` prepares the target table/PDE/GR mappings before detaching
  the old table; failures roll back the target (clear the freshly mapped new
  root PDE, then release the new pages; shared target tables only drop this
  channel's GR entry). `release_root()` no longer maps the root and refuses a
  still-bound slot; detach failures leave the slot, counts and pages intact for
  quarantine/retry. Failed clears restore the old slot mappings and GR entry.
- A repeated `SetRootPageTable` for the same H/W handle and PA reinstalls the
  PDE into the newly supplied root instead of early-returning, covering a root
  physical page destroyed and reallocated at the same address.

**Regression tests.** `stage_f::tests::root_moves_never_touch_old_wddm_roots_and_reuse_fresh_tables`,
`stage_f::tests::root_attach_mapping_failure_leaves_the_existing_root_and_table_intact`,
`stage_f::tests::quarantined_channel_root_is_not_reused_for_a_reused_physical_address`,
and the updated contract tests `pre_gsp_root_move_leaves_the_old_root_untouched_and_installs_the_new_one`
and `pre_gsp_root_move_remaps_the_gr_context_and_keeps_it`.

### 3. `reset_from_timeout` used `pre_gsp.has_pending()` as a quiescence proof

**Root cause.** An empty notification queue does not prove the GPU is idle: a
channel can still have un-fetched GPFIFO entries, a busy CCSR state, or GR work
in flight. Conversely, a zero-length or already-faulted software notification
does not represent hardware work. Returning success without establishing
quiescence violates `DxgkDdiResetFromTimeout` (the GPU must not be reading or
writing memory after the reset) and could leave DMA live after the OS assumes
ownership.

**Correction.**
- `PreGspRuntime::hardware_quiescent()` verifies every queued hardware record
  against GP_GET and CCSR idle, every used slot has `GP_GET == slot.put` and
  CCSR idle, and GR is idle via the referenced `_nv033729rm` check already
  ported in `gr_golden::wait_gr_idle` (`PMC_ENABLE.GR` bit 12, `NV_PGRAPH_STATUS`
  `0x400700`, `GR_CUR_CTX` `0x409b00` bit 31, `GR_ACTIVITY_PENDING` `0x40060c`
  bit 0; unreadable/fault words fail closed). Software-only (`NO_WAIT_CHANNEL`/
  `FAULT_CHANNEL`) records do not by themselves block quiescence.
- `quiesce_for_reset()` verifies quiescence, stops every bound channel (bounded
  CCSR disable + unbind readback), publishes an empty runlist if entries remain,
  re-verifies quiescence, and only then drops queued notifications. It never
  fabricates a completed fence or a reset/preemption register sequence.
- `reset_from_timeout()` gates pre-GSP success on `quiesce_for_reset()` and
  refuses with `RstTmoWhy 5` otherwise. *Superseded by second review finding 3:*
  `reset_engine()` used the same adapter-wide gate and moved the submitted
  cursor back, and `QueryEngineStatus` reported Responsive from readable
  registers alone.
- Limitation: no documented Pascal pre-GSP engine reset sequence is available
  in this tree; the conservative behavior is to succeed only if the hardware is
  already verifiably quiescent, otherwise refuse (which can lead to OS bugcheck
  0x116 for a truly hung GPU). This must not be presented as hardware recovery.

**Regression tests.** `pre_gsp_timeout_reset_requires_quiescence_not_an_empty_notification_queue`,
`pre_gsp_timeout_reset_discards_software_only_notifications`,
`pre_gsp_timeout_reset_refuses_busy_ccsr_and_busy_or_unreadable_gr`,
`pre_gsp_query_engine_status_tracks_register_readability`, and the existing
`pre_gsp_timeout_reset_refuses_unfinished_work`.

### 4. `fetch_max` fence progression broke on u32 wraparound

**Root cause.** `AtomicU32::fetch_max` on the pre-GSP completion lane treats
`0` after `0xFFFF_FFFF` as smaller, so `completed` stays at `0xFFFF_FFFF` after
the fence ID space wraps. Preemption acknowledgement compares
`submitted == completed` and then never becomes ready.

**Correction.** `stage_f::advance_fence()` advances a `u32` cursor with a signed
wrapping distance (`(fence.wrapping_sub(old) as i32) > 0`), plus a documented
initial-zero case so the first completion near `u32::MAX` is accepted. Both the
pre-GSP completed cursor (`service_pre_gsp_completions`) and submitted cursor
(`pre_gsp_mark_submitted`) use it.

**Regression tests.** `stage_f::tests::advance_fence_orders_across_u32_wraparound`
and `pre_gsp_fences_and_preemption_wrap_across_u32_max`.

### 5. Submission 257 filled the 256-entry queue and could block preemption forever

**Root cause.** The pre-GSP DDI stored the new fence into `lane.submitted`
before knowing whether the 256-entry completion queue could accept a record.
When full, the submission was rejected and `queue_failed_submission()` returned
false, so no completion record existed for the last fence. `submitted` stayed
ahead of `completed` forever and `preempt_ready()` could never acknowledge a
preemption. Hardware admission was also not tied atomically to queue capacity.

*Superseded by second review finding 5:* the per-node overflow latch described
here kept only the newest overflowed fence and has been removed.

**Correction.**
- `PreGspRuntime::submit_command_atomic()` checks capacity under the state lock
  before any GPFIFO/doorbell write. It reserves and commits a hardware record,
  a zero-length software record, or a faulted record atomically and returns
  `SubmissionOutcome`; failure to admit returns `Submit(6)` with no hardware
  write. `submit_failed_command()` provides the same atomic admission for
  invalid-input faults.
- `pre_gsp_submit_command()` only advances the lane cursor through
  `pre_gsp_mark_submitted()` after a queue record or overflow latch was
  committed. On a full queue it uses a bounded per-node `OverflowFence` latch
  (newest fence coalesces older overflows on that node) instead of issuing
  hardware or overwriting an existing record; `SubmitCommand` still returns
  `STATUS_SUCCESS` as the WDDM contract requires.
- `poll_completions()` merges overflow latches with queued records by
  submission sequence (`seq`), preserving per-node order even when the queue
  drains partially and later submissions are admitted. `ack_completions()` and
  `discard_pending_notifications()` clear delivered/abandoned latches.
  `service_pre_gsp_completions()` drains batches until empty instead of
  stopping on a short batch.

**Regression tests.** `pre_gsp_queue_saturation_faults_new_work_and_unblocks_preemption`
(submits 1..=256 hardware entries, requests preemption, observes 257th not issued
to hardware, faulted notification for 257, preemption ack, and queue reuse) and
`stage_f::tests::overflow_latch_is_reported_in_sequence_order_with_surrounding_records`
(ordering around a latch and coalescing).

## Ownership and synchronization invariants

1. VRAM for a bound channel, its table set and its GR context is released only
   after every channel that can reference it is proved idle and stopped, or
   when the whole persistent owner is dropped after a verified full unpublish
   (or surprise removal, where the device cannot return). Individual table sets
   are never returned to the free owner while a WDDM root might still name
   them.
2. The driver maps/writes only the WDDM root page passed to the current
   `DxgkDdiSetRootPageTable` call. No old root physical page is ever mapped,
   read, cleared or written.
3. A root table set belongs to a live root physical address only while it is
   not retired and has `live_users > 0`; a physical address reused after a
   destroy/move gets a fresh table set. A failed destroy leaves the slot
   orphaned, never proof of root ownership.
4. Every pre-GSP submission that either submit DDI accepts, faulted ones
   included, owns one record in a single FIFO of 512, reserved under the state lock before
   any hardware write. At most 256 submissions reach the hardware at once; the
   other half keeps one faulted fence for each refused submission. No record is
   overwritten or merged. When no record is free, `SubmitCommand` returns an
   error (bugcheck 0x119) rather than losing a fence.
5. An engine reset ends only its own node, and only when that node is verifiably
   idle. An adapter reset needs every node idle, then ends every node. Both
   change the scheduler state inside `DxgkCbSynchronizeExecution`, and a batch
   collected before a reset is not delivered after it. No hardware reset
   sequence is invented.
6. A channel takes work only while its slot is `accepting`. Shutdown clears that
   first, and a channel whose shutdown fails is quarantined: it is left out of
   later runlists and never takes work again.
7. After a surprise removal is flagged, no path starts a new BAR0, BAR1 or
   PRAMIN access. The one access already past the check is not recalled.
8. Every hardware poll is bounded (`TLB_POLL_LIMIT`/`BIND_POLL_LIMIT`); retained
   root tables (`MAX_ROOT_TABLES = 32`) and root slots (`MAX_ROOTS = 8`) are
   fixed, and the state lock is a DPC-level spinlock with no blocking calls.
9. A fence with hardware work completes only when the channel's release
   semaphore reaches its payload (third review).

## Verification status of the first review

Offline only: no driver load, no GPU, no VFIO VM, no physical hardware. Host
mocks provide BAR0/PRAMIN memory and status words, not real hardware state
machines.

Exact local results on the final tree (2026-12-30):

- `cargo fmt --all -- --check`: pass.
- `cargo fmt --manifest-path kernel-wddm/Cargo.toml --all -- --check`: pass.
- `cargo clippy --workspace --all-targets -- -D warnings`: pass (exit 0).
- `cargo test --workspace` (and the rest of validation gate 4:
  `compare_paging` + release `tests/miniport` callbacks): 48 test targets,
  **6,993 passed, 0 failed, 164 ignored**. The workspace library target alone is
  6,142 passed / 164 ignored; the release miniport/kernel-wddm test binary is
  **524 passed, 0 failed** (511 existing + 13 new regression tests).
- `cargo test --manifest-path kernel-wddm/Cargo.toml --release`: 524 passed,
  0 failed, 0 ignored.
- `powershell -NoProfile -ExecutionPolicy Bypass -File tools\validate_all.ps1`
  with `C:\Program Files\LLVM\bin` on PATH (needed for `llvm-objdump` in the PE
  gate): **ALL 6/6 VALIDATION GATES PASSED**. `build_sys.ps1` produced
  `target/wddm/nvdriver_wddm.sys` (871,424 bytes, SHA-256
  `a074b0e473fb0667057815882c6a2fcc61127543cbcc20d85d012f2e454b6fc6`);
  the PE32+ hygiene gate reported `"passed": true`, `"largest_stack": 888`,
  `"simd_instructions": 0`, `"errors": []` (limit 1,024 bytes). Gate 5 also
  checked 104 WDDM callback assignments against WDK offsets/signatures.
  Without LLVM on PATH, gate 6 alone fails with `llvm-objdump not found in
  PATH`; that is an environment-tool path issue, not a driver check failure.
- The `kernel-wddm` crate is excluded from the root workspace lints. Its
  separate `cargo clippy --manifest-path kernel-wddm/Cargo.toml --all-targets
  -- -D warnings` run still reports the crate-wide pre-existing lint backlog on
  the current toolchain (`borrow_deref_ref`, `collapsible_if`,
  `manual_is_multiple_of`, `too_many_arguments`, etc.), including untouched
  files such as `hw_exec.rs`, `pmu.rs`, `pregsp.rs` and `admin.rs`; it is not
  part of `tools/validate_all.ps1` and was not mass-edited here.

## Hardware assumptions not verified offline

- CCSR status bit positions/state decode and bounded disable idle behavior on
  a real GP107; the mock BAR must cover CCSR at `0x0080_0004 + ch*8` (16 MiB
  mapping in tests; a smaller BAR fails closed with `Root(6)`).
- `GP_GET`/USERD offsets and the `GP_GET == GP_PUT` quiescence criterion on real
  hardware.
- GR idle register values (`PMC_ENABLE`, `NV_PGRAPH_STATUS`, `GR_CUR_CTX`,
  `GR_ACTIVITY_PENDING`) and their readability on GP107; the sequence is taken
  from the existing referenced `wait_gr_idle` port, not measured on a GP107.
- VidMm/root-page physical lifetime/reuse behavior, `SetRootPageTable`
  callback reentry patterns, and `DestroyContext` failure quarantine behavior.
- Real WDDM fence wrap timing and acceptance of faulted completion
  notifications for refused submissions by `dxgkrnl`.
- BAR1 restore and GR restore failure behavior on real hardware, and surprise
  removal with a gone device.
- No verified Pascal pre-GSP engine reset/preemption/microcode sequence exists
  here; a hung engine will be refused by timeout reset rather than recovered.

## Blockers before first VFIO VM run

1. Confirm GP107 BAR0/BAR1 resource sizes and read-only CCSR/GR register
   readability from the live device; capture `PreGspProbe`/`PreGspCfg` logs
   before enabling any write path.
2. Obtain/REA a documented GP107 pre-GSP reset/preemption sequence before
   promising TDR recovery for a genuinely hung engine; otherwise treat a
   timeout reset refusal as expected fail-closed behavior.
3. Stress `SetRootPageTable`/root moves and context destroy under Driver
   Verifier + VidMm and count how fast the 32 root tables are used up; see
   "Root-table limit" in the second review.
4. Exercise queue saturation/preemption on the VM with real WDDM submissions
   and confirm that `dxgkrnl` keeps to the reported hardware queue cap and
   accepts the faulted notifications of refused submissions; verify IRQL and `DxgkCbSynchronizeExecution` constraints of the
   completion worker and submit path.
5. Test surprise removal and StopDevice/RemoveDevice retry after a failed
   channel stop; verify no BAR0 access occurs after surprise removal.
6. Use a disposable VFIO Windows VM with KDNET, Driver Verifier, special pool
   and dump collection; no bare-metal run and no driver load until offline
   gates pass and the user authorizes VM testing.

## Integration into `feat/gp107-pregsp` (combined tree)

The review branch (`fix/gp107-pregsp-review`, `0d71069`) was merged into
`feat/gp107-pregsp` at `66efff3` (which adds the Stage F VGA/display + WPR/VPR
local-segment exclusions) with no conflicts. Combined validation on this tree
(`target\validate-after-pascal-review-fixes.log`):

- `tools\validate_all.ps1` with LLVM on `PATH`: **ALL 6/6 VALIDATION GATES PASSED**.
- Workspace library: 6,143 passed / 164 ignored; release miniport tests: **525
  passed, 0 failed**.
- Release `.sys`: 871,424 bytes, SHA-256
  `0ba908c4b64282dd6a01f8d146b14db59f53853ab1e7db499d44efff172f5843`;
  PE gate `passed: true`, largest stack **968 B**, 0 SIMD instructions.

## Second review: seven findings

Branch `fix/gp107-pregsp-review-round-2`, based on `ab0a70b` and merged with
`cc7410f` (Pascal VGA workspace and reserved display region), whose range is
reported and refused like the other excluded ranges. Every result is
offline `[V]`. The WDDM contracts were read in Microsoft's published WDK
documentation. No VM, driver load, registry change or GPU was involved.

### 1. POST display ownership overran the caller's structure (critical)

`DxgkDdiStopDeviceAndReleasePostDisplayOwnership` zeroed 0x28 bytes through a
pointer to the 0x20 byte `DXGK_DISPLAY_INFORMATION`: eight bytes of the caller's
stack were overwritten, and Windows was told of an empty display. The DDI now
takes a typed `DxgkDisplayInformation` pointer. StartDevice keeps what `DxgkCbAcquirePostDisplayOwnership` returned,
and the DDI writes it back only after the device has stopped. It returns
`STATUS_NOT_SUPPORTED`, writing nothing, without valid saved information or on a
removed device.

Tests: three `post_display_release_*`.

### 2. Reserved VRAM was still addressable by Windows (high)

The excluded ranges were only subtracted from the size of the local segment.
Windows saw a shorter segment that still contained the VGA, WPR/VPR and scanout
pages. The segment now keeps its real extent and every excluded page is reported
at its physical position: `NumInvalidMemoryRanges` in the modern descriptor and
the ranges themselves through `DXGKQAITYPE_SEGMENTMEMORYSTATE`. The legacy
descriptors cannot express this and are refused when ranges exist. Page-table
updates and the CPU host aperture refuse a mapping that touches an excluded
page, before any write.

The publication plan grew with these lists, which first took two functions past
the 1,024 byte stack limit. It is now filled in place (`pre_gsp_activate`).

Tests: `segment_keeps_exclusions_at_their_physical_position`,
`overlapping_and_adjacent_exclusions_are_one_invalid_range`,
`pre_gsp_segment_memory_state_reports_the_published_invalid_ranges`,
`pre_gsp_host_aperture_never_maps_an_excluded_page`,
`pre_gsp_page_tables_never_map_an_excluded_page`,
`pre_gsp_driver_vram_never_overlaps_windows_or_an_excluded_range`.

### 3. Engine reset and adapter reset were mixed up (high)

`DxgkDdiResetEngine` checked and discarded the work of every node, and moved the
submitted cursor back. The contract is per node: `LastAbortedFenceId` must be a
fence Windows knows on that node, or bugcheck 0x119 follows. After an adapter
reset, by contrast, the last submitted fence of every node counts as completed.
Each path now does its own job (`reset_node`, `quiesce_for_reset`). A busy engine
makes the engine reset fail with nothing changed, and Windows moves on to the
adapter reset. `QueryEngineStatus` also needs progress: a node with work and no
completion for 2 seconds is not responsive.

Tests: `pre_gsp_engine_reset_of_busy_work_changes_nothing`,
`pre_gsp_engine_reset_ends_only_its_own_node`,
`pre_gsp_adapter_reset_after_a_refused_engine_reset_ends_every_node`,
`pre_gsp_query_engine_status_needs_readable_registers_and_progress`,
`pre_gsp_completion_batch_collected_before_a_reset_is_dropped`,
`pre_gsp_reset_without_synchronization_fails_and_ends_nothing`. Existing tests
that expected the wrong contract were corrected.

### 4. A failed channel shutdown left scheduling enabled (high)

After a failed suspend or stop the slot still took submissions and stayed in the
runlist. `RootSlot.accepting` is now cleared before the shutdown begins; a failed
shutdown quarantines the slot and keeps its memory until a retry succeeds or the
driver unpublishes.

Tests: `pre_gsp_failed_suspend_takes_no_more_work`,
`pre_gsp_failed_shutdown_stays_out_of_later_runlists_and_is_retried_once`,
`pre_gsp_failed_root_replacement_takes_no_work_against_the_old_root`,
`pre_gsp_failed_first_bind_keeps_the_instance_memory_until_unbound`.

### 5. Several overflows lost all but the newest fault (high)

The latch from the first review held one fence for each node. It is replaced by
the FIFO of invariant 4. The driver also reports `HwQueuePacketCap = 14`: with 9
nodes and 2 priorities that is 252 packets, inside the 256 the hardware side
takes, and a compile-time assertion keeps the numbers consistent.

Tests: `completion_records_are_ordered_unique_and_never_overwritten`,
`pre_gsp_caps_bound_the_packets_windows_queues`,
`pre_gsp_overflows_deliver_every_fence_once_and_in_order` (257, 258, 400 and 512
submissions, fence wrap, a refused notification and preemption),
`pre_gsp_overflow_on_two_nodes_after_a_partial_drain_keeps_each_order`,
`pre_gsp_submission_without_a_record_is_an_error_and_never_silent`,
`pre_gsp_malformed_ranges_and_unreadable_channels_still_deliver_faults`.

### 6. Hardware was still accessed after a surprise removal (high)

Only the teardown looked at the removal flag. A `Presence` flag is now part of
the BAR0 and BAR1 accessors themselves and is checked before every access.
`DxgkDdiNotifySurpriseRemoval` sets it first, then withdraws the interrupt path.
DDIs on a removed adapter finish without hardware access.

Tests: `pre_gsp_surprise_removal_ends_every_hardware_access`,
`pre_gsp_removal_at_any_access_stops_the_operation_there` (ten operations, with
the removal placed at each of their accesses),
`pre_gsp_host_aperture_calls_of_a_removed_adapter_succeed_without_access`.

### 7. A pending restart hid an expected Code 43 (medium)

With `-AllowExpectedCode43`, `pnputil` exit 3010 or a second GPU in Code 14
turned the outcome into `RebootRequired`, and the installer then wired user-mode
drivers to an adapter that had not started. `RestartPending` is now reported
beside the outcome. `Set-NvAdapterUmdPaths` is the only registry path and writes
only if every bound GPU started or waits for a restart, and one is known to be on
the package just installed. A healthy GPU whose package cannot be identified is
therefore no longer wired either; the installer warns instead. Failures such as
Code 52 are rejected as before. `switch_driver.ps1` needed no change.

Tests: `tools/test_install_driver.ps1` cases 24, 26 (17 mocked states) and 27.

### Root-table limit

A retired table set is kept until unpublish, because the driver has no proof that
the GPU's translation caches and the old WDDM root no longer refer to it. A set
is retired when the last context claiming its root leaves it, and a later context
gets a fresh set even at the same root address. So each publication supports about
32 root lifetimes (contexts that share a root share a set), and 8 bound channels at
a time, including quarantined ones. The next `SetRootPageTable` then fails and the
context does not run. Nothing is reclaimed early: that needs a lifetime guarantee
for the old WDDM root page that this tree does not have. Neither limit was
measured against a Windows session; both are small enough that one should be
expected to reach them.

### Known limitations

As of the second review. The third review fixed several of these; see
[Known limitations after the third review](#known-limitations-after-the-third-review).

- No verified Pascal pre-GSP engine reset exists. A hung engine is not recovered:
  engine reset and adapter reset both fail, which ends in bugcheck 0x116.
- `GP_GET` reaching `GP_PUT` shows that the entries were fetched, not that their
  work finished. Resets also check CCSR and GR; ordinary completions rely on
  `GP_GET`, so a fence can be reported before its work is done.
- `DxgkDdiSubmitCommandVirtual` is not implemented pre-GSP and returns
  `STATUS_NOT_SUPPORTED`, which that DDI's contract does not list.
- The paging operations MapAperture and UpdateContextAllocation call the GB202
  TLB flush also on a pre-GSP adapter. Not changed here.
- `DXGKQAITYPE_SEGMENTMEMORYSTATE` is read and written through the output buffer.
  That follows static analysis `[D]`; the documentation does not say it plainly.
  It fails closed and must be checked in the VM.
- After an adapter reset, the paging context works again only after Windows calls
  `SetRootPageTable` for it.
- The driver cannot verify that the returned POST display target is still
  connected.
- The display reservation from `cc7410f`, updated by `8c9d528` and `1e1538d`,
  falls back to 0x290000 bytes when only the fault-buffer register is
  unreadable. The derived region is at least 0x2a0000, so the fallback can leave
  64 KiB or more of it in the driver heap. Windows is not affected on GP107: the
  256 MiB driver reserve covers it. Not changed here.
- The INF of a machine-local package can itself carry user-mode driver values that
  PnP writes at install time. The installer's guard does not cover those.

### Validation of the second review

Run on Linux with Rust 1.100.1. Miniport, clippy, format and `.sys` results are for the
merged code.

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and `kernel-wddm` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass |
| `cargo test --workspace` | 6,468 passed, 0 failed, 164 ignored (46 targets) |
| `cargo test -p nv-win-core --example compare_paging` | 11 passed |
| `cargo test --release`, `tests/miniport` | 553 passed, 0 failed (530 before) |
| Python suites of `validate_all.ps1` (10) | 114 run, 0 failed, 3 skipped |
| `tools/check_wddm_callbacks.py` | 104 callbacks checked, pass |
| `tools/test_install_driver.ps1`, PowerShell 7.4.6 | 27 cases, pass |
| Release `.sys`, cross-built with `lld-link` | 908,288 bytes, SHA-256 `0162dfbf66436f9df08d8345336fb8bc47225390c934ec4e4e33ea7e5cf1838b` |
| `tools/check_kernel_module.py` on that `.sys` | pass, largest stack 904 bytes (1,016 before), 0 SIMD instructions |

After merging `feat/gp107-pregsp` up to `1e1538d`, the same checks pass with the
same counts; the `.sys` is 910,336 bytes, largest stack 904 bytes.

Not run: `tools/validate_all.ps1` as one command on Windows, Windows PowerShell
5.1, a link against the real WDK libraries and version resource (this build uses
the repository's `.def` import libraries), `inf2cat`, `signtool`, Driver Verifier,
any VM and any GPU.

### Readiness for an isolated VM

The offline blockers of this review are closed. Only the staged, read-only probes
of a disposable VFIO VM with KDNET are a reasonable next step, after the Windows
gate has passed. Publication (`Trial\PreGspPublish`) still needs its own review:
the items under "Blockers before first VFIO VM run" and the limitations
above are open, and TDR recovery of a hung engine must be expected to fail.

## Third review: six findings

30 December 2026. Branch `fix/gp107-pregsp-review-round-3`, on the round-2 head
merged with `feat/gp107-pregsp` `1e1538d`. The review examined `c6893bb`; the
only later changes are the GP106 heap preview (`3c8cc61`) and the display
reservation changes `8c9d528` and `1e1538d`, all kept. Offline `[V]` results
unless marked otherwise. No driver load, VM, GPU or registry change.

| # | Finding | Status | Commit |
| --- | --- | --- | --- |
| P1 | `GP_GET` (fetch) used as completion | Implemented but unverified on hardware | `81ea344` |
| P2 | Stale root ownership after a failed replacement | Fixed and tested | `f6cba56` |
| P3 | Undersized display reservation fallback | Fixed and tested | `b78c8a4` |
| P4 | Surprise-removal reset lost submitted fences | Fixed and tested | `2ed32a8` |
| P5 | Installer wrote unrelated adapter keys | Fixed and tested (mocked registry) | `6743c7b` |
| P6 | POST display released without a connectivity check | Partially fixed; detection blocked by missing hardware evidence | `5d059e4` |

### P1. Completion is a semaphore release, not `GP_GET`

Root cause: `GP_GET` passing an entry shows only that the PBDMA fetched it.
Fences, preemption acknowledgements, engine status and both resets treated
fetched work as finished.

Change: every submission appends a second GPFIFO entry whose segment waits for
idle (WFI), issues a system membar and writes the next payload to the channel's
completion semaphore. Completion, node progress and preemption wait for that
payload; engine and adapter reset also require it; stopping a channel completes
released fences and faults the rest. Payloads skip all-ones and compare across
the wrap. Each channel has one completion page with 64 release segments.
`pascal_channel.rs` (`release_segment`, `next_payload`, `observed_payload`,
`released`, `release_slot_free`), `pascal_wddm.rs` (completion page PTE),
`pascal_mmu.rs` (`write_slot_mappings`), `stage_f.rs` (`submit_command_atomic`,
`observed_release`, `poll_completions`, `channel_idle`, `channels_idle_locked`,
`quiesce_for_reset`, `stop_slot`).

Evidence `[D]`: the class `C06F` methods from NVIDIA open-gpu-doc `clc06f.h`,
and the Pascal host release of the UVM driver 535.183.01
(`uvm_hal_maxwell_host_semaphore_release` with
`uvm_hal_pascal_host_membar_sys`). One deviation: the WFI scope is ALL, not
UVM's 0, because a DMA buffer can mix graphics and compute work.

Tests: `release_segment_waits_for_idle_and_membar_before_the_release`,
`release_payloads_skip_all_ones_and_compare_across_the_wrap`,
`release_payloads_wrap_through_zero_without_using_all_ones`,
`pre_gsp_fetched_work_completes_only_when_its_release_executes`,
`pre_gsp_stalled_graphics_work_does_not_hold_back_the_copy_node`,
`pre_gsp_unreadable_or_impossible_semaphore_completes_nothing`,
`pre_gsp_destroy_completes_executed_fences_and_faults_the_rest`,
`pre_gsp_rebound_channel_ignores_the_old_generation_semaphore`,
`gpfifo_ring_wraparound_preserves_entries_and_rejects_full_ring`,
`unpublish_retains_outstanding_hardware_fence_until_channel_stops`.

Consolidation review: `GP_GET` advancement is never an input to
`poll_completions`, `node_progress`, `channels_idle_locked`,
`hardware_quiescent` or reset settlement; only the channel semaphore does.
GPFIFO free-space accounting requires two entries (DMA buffer plus release),
the release payload is latched with `GP_PUT`, and ring wrap/full-ring refusal
is covered with the release-segment slots. Normal operation remains behind the
explicit `Trial\PreGspPublish` readiness gate, absent on installed systems.

Unverified: execution of the release on silicon. Known limits: a pushbuffer can
write its own completion page (the same exposure as its GPFIFO and USERD, and
the USERD mapping already covers the whole 4 KiB pool page); a truncated user
pushbuffer could swallow the release, which hangs rather than completes; an
adapter reset with an unexecuted release fails, which ends in bugcheck 0x116.

### P2. A failed root replacement kept the old claim

Root cause: a `SetRootPageTable` that failed before the attach left the context
claiming its old root page. Windows treats the new root as current when the call
returns, so VidMm may reuse the old page, and an update of its new owner would
have received the old channel mapping.

Change: a slot records its claim separately from its table attachment. The call
drops the claim first and only a completed attach claims again; destroy,
quarantine and release drop it once. Every failing `SetRootPageTable` path now
calls `abort_root_replacement`, which stops the channel when bound (a failed
stop leaves it bound and quarantined), retires the slot's claim and table
reference, clears its current root pointers, and leaves it disabled and not
accepting until a later complete replacement recovers it. Shared tables stay
live for their other claiming contexts; GPU-visible pages remain retained
until unpublish. `stage_f.rs` (`RootSlot::claims_root`,
`begin_root_replacement`, `abort_root_replacement`, `claim_root`,
`drop_root_claim`, `open_submissions`, `attach_root_locked`,
`detach_root_of_slot`, test-only `ROOT_FAIL_*` injection points), `dxgk.rs`
(`dxgk_ddi_set_root_page_table`), `pascal_mmu.rs` (`RootPage` map/PDE write
injection). Evidence `[D]`: the DDI has no return status.

Tests: `pre_gsp_failed_root_replacement_drops_the_old_root_claim`,
`pre_gsp_failed_root_replacement_takes_no_work_against_the_old_root`,
`pre_gsp_failed_runlist_publication_retires_both_roots`,
`pre_gsp_old_root_address_reused_by_another_context_gets_its_own_tables`,
`pre_gsp_shared_root_stays_claimed_by_the_context_that_kept_it`,
`pre_gsp_set_root_same_root_reuses_table_and_failed_replacement_gets_fresh_one`,
`pre_gsp_failed_replacement_leaves_later_updates_of_the_old_root_alone`,
`pre_gsp_root_injection_points_retire_ownership_and_recover`,
`pre_gsp_root_gr_prepare_failure_retires_ownership_and_recovers`,
`pre_gsp_failed_root_replacement_preserves_shared_roots_and_fresh_reuse`.

### P3. The display reservation is derived or publication fails

Root cause: an unreadable `0x2a78` selected a fixed range smaller than the
smallest derived reservation, so a driver allocation could land inside the
display region. `1e1538d` raised both numbers (fallback 0x290000, derived
minimum 0x2a0000); the gap remained.

Change: an unreadable `0x619f04` or `0x2a78` fails publication with the distinct
diagnostic `Display(9)` (`display_plan::Error::UnreadableRegister`); readable
inputs whose derived reserved region reaches `_nv043823rm`'s 1 MiB refusal fail
with `Display(6)` (`Error::ReservedRegion`), and checked arithmetic rejects
overflow or wrapped hidden-BAR2 byte counts. The fallback functions are gone.
`stage_f.rs` (`pascal_evo_display_reservation`), `display_plan.rs`, `gp106.rs`,
`placement.rs`. Evidence `[D]`: the repository's GP106 reserved-region chain.
Reference cases (2 GiB and 4 GiB): zero VGA extra -> `0x2a0000` combined;
`0x40000` VGA extra -> `0x2e0000` (reserved `0xa0000`); `0x90000` VGA extra ->
`0x330000` (reserved `0xf0000`, the largest accepted and proof the 1 MiB limit
is on the reserved region only); `0xa0000` or `0xf0000` VGA extra -> reserved
`0x100000`/`0x150000` -> `Display(6)`; 0x40000 fault entries -> `0x800000`
hidden bytes / 20 tables / combined `0x2b0000`; 0x1000000 entries ->
`Display(6)`.

Tests: `pre_gsp_driver_allocations_never_intersect_a_reservation`,
`pre_gsp_display_reservation_allocations_never_overlap_display_memory`,
`pre_gsp_display_reservations_merge_overlapping_and_adjacent_without_double_count`,
`fb_owner_excludes_overlapping_ranges_together`,
`pre_gsp_stage_f_excludes_post_display_console_range_and_fails_closed`,
`pascal_evo_display_instance_and_iso_heap_sizes`,
`pascal_evo_vga_workspace_register_derivation_matches_stock`,
`pascal_evo_reserved_display_range_uses_gp106_reserved_chain`.

Unverified: whether GP107 answers both registers at POST. If it does not,
publication is refused with `Display(9)`.

### P4. A reset of a removed adapter rewound submitted fences

Root cause: a failed `DxgkCbSynchronizeExecution` was ignored for a removed
adapter. The records were dropped and the reset cleanup then wrote the old
completed fence over each lane's submitted fence: success, with node 3 moved
from 13 back to 0 in the reproduction.

Change: the synchronized commit must succeed before pending records are
dropped. `end_removed` returns the commit result; a failed or missing
`DxgkCbSynchronizeExecution` (including on a removed adapter) leaves pending
records, lanes and the reset epoch intact and makes `reset_from_timeout` return
`STATUS_UNSUCCESSFUL` (`RstTmoWhy` 5) for retry. On success the cleanup never
writes tracking cursors over pre-GSP submitted fences, and BAR1 reads stop at a
removed device like writes. `dxgk.rs` (`reset_from_timeout`), `stage_f.rs`
(`end_removed`, `quiesce_for_reset`), `pascal_mmu.rs` (`Bar1Window::read32`).
Evidence `[D]`: the WDK callback contracts.

Tests: `pre_gsp_removed_adapter_reset_propagates_sync_failure_and_recovers`,
`pre_gsp_removal_inside_reset_or_delivery_keeps_pending_until_sync_succeeds`,
`pre_gsp_end_removed_propagates_sync_failure_and_retries`,
`pre_gsp_reset_without_synchronization_fails_and_ends_nothing`.

Unverified: which removal DDIs Windows calls for this driver; a removed adapter
whose synchronized commit cannot run now refuses the reset rather than reporting
success. Not covered: the raw BAR1 probe on the GSP path (`bar1.rs` `qword`) is
not presence-gated.

### P5. UMD values go only to adapters verified on the installed package

Root cause: once one GPU was on the new package, the installer wrote the values
to every display class key with an nvdriver provider, including a GPU on an
older package and the key of a disconnected GPU (mocked reproduction).

Change: each bound device names its class key (`DEVPKEY_Device_Driver`) or,
when the probe has no such property (CIM path), its exact mapping is read from
`Enum\<InstanceId>\Driver`. Only adapters whose device reports the published
INF and driver version just installed are intended; every intended destination
is validated (key format, uniqueness among bound adapters, class `InfPath` and
`DriverVersion`, and an nvdriver provider/description) before any key is
written. A missing, foreign, stale or shared destination blocks all intended
writes; adapters on another package are skipped and reported. The failure,
Code 43 and restart gates are unchanged. `tools/umd_registry.ps1`
(`Get-NvDisplayClassKeyName`, `Get-NvEnumClassKeyName`,
`Set-NvAdapterUmdPaths`), `tools/install_driver.ps1`.

Tests: `tools/test_install_driver.ps1`, now 37 cases (all mocked, the real
registry is never touched), covering multi-GPU/package isolation, exact
`Enum\<InstanceId>\Driver` fallback, missing/wrong-class/stale mappings, foreign
provider, ambiguity, Code 43, failed start and restart-pending states.

The mocked tests ran under Windows PowerShell 5.1 and PowerShell 7. Unverified:
a real registry. An INF of a machine-local package can still carry UMD values
that PnP writes.

### P6. POST display release is refused

Root cause: the DDI returned success with the mode acquired at start. It must
check that the target still has a display, and this driver has no hot-plug or
DDC read; its only connectivity state starts as connected and only becomes true.

Change: the DDI keeps an explicit readiness gate (`post_display_handoff_ready`,
permanently false until a verified current-connectivity source exists) and
returns `STATUS_NOT_SUPPORTED` before any device access or stop, leaving
`display_info` untouched; Dxgkrnl then calls `StopDevice`. The cached child
state and acquired mode are never treated as proof of current connectivity.
The consolidated preflight helper `post_display_current` (target/mode
recognition via `establishes_display`/`released`, tracked child, readable
display fuse, BAR1 physical/published binding, POSTed state, current
VRAM/BAR1 range and published-plan exclusion coverage) is compiled and tested
but is unreachable while the gate is false, ready for a future real HPD/DDC
path. `dxgk.rs` (`dxgk_ddi_stop_device_and_release_post_display_ownership`,
`post_display_current`, `pre_gsp_post_display`). Evidence `[D]`: the DDI
documentation, which also states that on a UEFI-only system a failed call
leaves a black screen, the driver is not installed, and the user has to reboot.

Tests: `post_display_release_refuses_without_a_connectivity_source`,
`post_display_release_refuses_removed_adapters_and_null_output`,
`post_display_release_leaves_a_failing_stop_to_stop_device`,
`post_display_release_validation_requires_target_and_current_evidence`.

Still missing: the handoff itself. It needs a verified hot-plug or DDC read for
the scanning output; cached software connectivity is not sufficient.

### Audit of the documented limitations

- **Virtual submissions (fixed, `b04d0cd`, unverified on hardware).** Every node
  reports GpuMmu support, so Windows submits user and paging work through
  `DxgkDdiSubmitCommandVirtual`, which had no pre-GSP branch: the work went to
  the GSP queue that nothing drains, or bugchecked with `STATUS_NOT_SUPPORTED`.
  Both DDIs now share the pre-GSP path. Pre-GSP still has no paging engine, so a
  paging buffer with commands completes as a fault, and a stock user-mode GPFIFO
  list in private data faults too. Tests:
  `pre_gsp_virtual_submission_runs_the_dma_buffer_and_completes_on_its_release`,
  `pre_gsp_virtual_submissions_complete_in_order_and_fault_what_cannot_run`.
- **Paging TLB invalidate (fixed, `e90a96d`).** MapAperture, UnmapAperture and
  UpdateContextAllocation ran the GB202 invalidate (`0x00b830b0`, in the
  Turing-and-later virtual-function window) on Pascal. Pre-GSP now issues the
  Pascal all-PDB invalidate. Test:
  `pre_gsp_aperture_paging_invalidates_with_the_pascal_registers`.
- **Paging context after an adapter reset (no change).** The round-2 limitation
  was moot: pre-GSP paging never runs on a channel (page tables are CPU writes,
  invalidates are MMIO, copy commands fault).
- **`DXGKQAITYPE_SEGMENTMEMORYSTATE` (no change).** Read from the output buffer
  per static analysis `[D]`; the documentation does not say which buffer. A wrong
  choice fails adapter start and writes nothing.
- **Completion FIFO (no change).** 512 records; hardware issue stops at 256 and
  later submissions complete as faults; a full FIFO returns
  `STATUS_UNSUCCESSFUL`, which bugchecks rather than lose a fence. The bound
  relies on Windows honouring `HwQueuePacketCap = 14` under packet-based
  scheduling, which the documentation does not state plainly. Not verified.
- **Root tables and channel slots (no change).** See the corrected
  [Root-table limit](#root-table-limit).

### Known limitations after the third review

- Pre-GSP has no paging engine. Any paging buffer with copy or fill commands
  (`FillVirtual`, `TransferVirtual`, `SignalMonitoredFence`) faults, which
  Windows is expected to treat as fatal.
- 8 channels at a time and about 32 root lifetimes per publication.
- No verified Pascal engine reset: a hung engine ends in bugcheck 0x116.
- Stock user-mode drivers submit GPFIFO lists that this path does not execute.
- No POST display handoff (P6).
- The release sequence, the display discovery words and the packet cap are not
  verified on a GP107 or under Windows.
- `SEGMENTMEMORYSTATE` buffer choice `[D]`; machine-local INF UMD values (P5).

### Validation of the third review

Run on Linux with Rust 1.100.1. "Before" is the round-2 branch after its merge of
`1e1538d`.

| Check | Before | After |
| --- | --- | --- |
| `cargo fmt --check`, workspace and `kernel-wddm` | pass | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass | pass |
| Clippy, `tests/miniport` and `kernel-wddm` (not in the gate) | pre-existing findings | no new findings |
| `cargo test --workspace` | 6,469 passed, 164 ignored | 6,471 passed, 164 ignored, 0 failed |
| `compare_paging` | 11 passed | 11 passed |
| `cargo test --release`, `tests/miniport` | 553 passed | 572 passed |
| Python suites of `validate_all.ps1` (10) | 114 run, 3 skipped | 114 run, 3 skipped, 0 failed |
| `tools/check_wddm_callbacks.py` | 104 callbacks | 104 callbacks |
| `tools/test_install_driver.ps1`, PowerShell 7.4.6 | 27 cases | 30 cases |
| Release `.sys`, cross-built with `lld-link`, PE gate | 910,336 bytes, stack 904 | 912,384 bytes, stack 904, 0 SIMD |

**Windows CI, `58c06f6`** (GitHub Actions run `52818613080`, `windows-latest`,
dispatched by hand): `tools\validate_all.ps1` passed all 6 gates. 7,054 tests
passed, 0 failed, 164 ignored (miniport 572); installer 30 cases under
`powershell.exe` 5.1; 104 callbacks checked; `.sys` 914,432 bytes, SHA-256
`196b62089ee20153c1d8b728982ac13dea6cb2b44850c685543fdcdb5ace2132`, largest
stack 904 bytes, 0 SIMD instructions. Commits after `58c06f6` change only
Markdown.

The CI log does not say whether the link used WDK kernel libraries or the
repository's `.def` import libraries. Not run: `inf2cat`, `signtool`, Driver
Verifier, any VM and any GPU.

### Readiness for an isolated VM

Not ready for publication (`Trial\PreGspPublish`). The next reasonable step is
still the staged, read-only probes in a disposable VFIO VM with KDNET. Before
publication: a paging engine or proof that VidMm
never needs copy or fill on this configuration, measured slot and root-table use,
and a silicon check of the release sequence. Expect TDR recovery of a hung engine
to fail.

## Round 3 consolidation (2026-12-30)

The authoritative branch is `fix/gp107-pregsp-review-round-3` (`c05035b`, with
the consolidated commits listed in `HANDOFF.md`). The independent OpenCode
alternative `fix/gp107-pregsp-review-round-3-opencode` (`c95b18e`) was preserved
unchanged for comparison; it was not merged wholesale and no commit was
cherry-picked without inspection.

### Reconciliation matrix

| Subsystem | Authoritative round 3 (kept) | OpenCode alternative (reconciled) | Consolidated decision |
| --- | --- | --- | --- |
| GPU execution completion | Release-semaphore completion (`81ea344`), `GP_GET` is fetch only | Fault-closed hardware submissions (`Submit(7)`) | Keep the release-semaphore implementation as primary; port ring-wrap/full-ring and unpublish-retains-pending tests; harden negative coverage for unreadable/impossible semaphore. Normal operation stays behind the absent `Trial\PreGspPublish` gate. |
| Root ownership | Root claim model (`f6cba56`) with rollback of newly installed root PDEs | `RootTransition` enum plus `abort_root_transition` on every failure | Keep one state machine (the claim model); add `abort_root_replacement` on every failed `DxgkDdiSetRootPageTable` path, failure-injection hooks in `stage_f`/`pascal_mmu`, and ported shared-root/GR/fresh-table/injection tests. No parallel transition enum. |
| Display reservations | Derived GP106 chain + console max, fallback removed (`b78c8a4`) | Distinct `UnreadableRegister`, checked arithmetic, expanded 2/4 GiB and limit tests | Keep the derived chain, 32 KiB EVO instance, `0x40000` console max and 4-head ISO heap; port `Display(9)` for unreadable essential registers (`Display(6)` for invalid/1 MiB geometry), checked VGA/hidden/top arithmetic, and the expanded tests. No legacy fallback helper restored. |
| POST-display ownership | Conservative refusal (`5d059e4`) | Target/mode helpers and `post_display_current` validation | Keep conservative refusal with an explicit false readiness gate and no device access before refusal; port pure `establishes_display`/`released` helpers, read-only `post_display_current` preflight/tests, and child-state tracking. Cached connectivity is never accepted as proof. |
| Removed-adapter reset | No fence rewind and no device access after removal (`2ed32a8`) | `end_removed` returns commit result; failed sync keeps pending and refuses reset | Keep the no-rewind/no-access guarantees; adopt synchronized-commit failure propagation, pending retention for retry, and ported retry/missing-callback tests. Removed direct-settle fallback is gone. |
| Installer UMD wiring | `DEVPKEY_Device_Driver` per-device verification (`6743c7b`) | Exact `Enum\<InstanceId>\Driver` mapping and validate-all-before-write | Merge: use device `DriverKey` or exact `Enum` fallback, validate every intended destination (key, uniqueness, INF/version, nvdriver provider/description) before writing, keep per-adapter reporting and all start/Code 43/restart gates; 37 mocked cases. |
| Virtual submissions / paging TLB | Pre-GSP virtual submit path (`b04d0cd`) and Pascal all-PDB paging invalidate (`e90a96d`) | Not present | Kept both authoritative improvements. |
| Reports/runbooks | Third-review report and validation | Alternative report wording and values | Updated the active report/plan/design/test-plan/runbook/roadmap statements to the consolidated behavior and receipts. |

### Independent completion verification

The retained semaphore implementation was checked against its encoding and
state-machine boundaries rather than accepted on test counts alone:

- **Release command:** `release_segment` emits `A16F WFI` with scope `1` (ALL,
  deliberately wider than UVM's copy-channel scope 0 because a DMA buffer may
  mix graphics/compute), then `A06F MEM_OP_A..D` with `SYS_MEMBAR` and MEMBAR,
  then the 4-byte `SEMAPHORE A..D` release. `pascal_channel` and
  `pascal_mmu::write_release_segment` place the 48-byte segment at
  `payload % 64` in the channel's cached-off completion page (`PTE index 16 +
  channel`, `VOL` set) and write the payload to its final word.
- **Payload ordering:** payloads skip `0xffff_ffff` (bus-loss value), compare
  across the u32 wrap with a signed distance, reject all-ones or values more
  than 64 releases behind/ahead, and only allow a new release when its segment
  slot is free; `release_payloads_*` and `release_segment_*` tests pin these
  rules.
- **GPFIFO accounting:** every hardware submission consumes two entries (DMA
  buffer plus release), requires at least two free slots and a free release
  slot, writes the release segment and both GPFIFO entries before the posted
  flush and doorbell, and advances `GP_PUT`/`issued` only after the doorbell
  write. Ring end wrap and full-ring refusal are covered by
  `gpfifo_ring_wraparound_preserves_entries_and_rejects_full_ring`.
- **Completion and preemption:** `poll_completions` tests only the channel
  completion semaphore (`observed_release`), never `GP_GET`; unreadable or
  impossible semaphore values complete nothing and keep the node blocked.
  Preemption waits for the node's newest record and is acknowledged once.
- **Channel lifetime and reset:** a newly bound channel zeroes the semaphore
  with its channel image; `pre_gsp_rebound_channel_ignores_the_old_generation_semaphore`
  proves an old-generation value cannot complete new work. `channel_idle` /
  `channels_idle_locked` / `hardware_quiescent` require `GP_GET == GP_PUT`,
  executed newest release, idle CCSR and idle GR. `quiesce_for_reset` stops
  channels only after that proof, rechecks quiescence, then commits.
  `stop_slot` keeps fences whose release executed and faults the rest.
- **Readiness:** publication and live hardware submissions remain gated by
  `Trial\PreGspPublish`, which is absent on an installed system; this task did
  not create or enable it. The release sequence is host-tested only, not
  silicon-verified.

### Additional consolidated fixes

- Root failure paths now call `abort_root_replacement` after validation,
  allocation, PDE, GR, shim, flush, PDB-invalidate, bind/enable, record,
  runlist and `open_submissions` failures; the slot drops its claim/table
  reference, clears its current root, stops or quarantines the bound channel,
  and recovers on a later complete replacement. `open_submissions` requires a
  claimed, bound, enabled slot with a root table; `record_root` checks
  consistency with an attached root. Tests cover shared-root preservation,
  physical-address reuse, GR-prepare failure and all `ROOT_FAIL_*` points.
- `PreGspResv` distinguishes unreadable registers (`Display(9)`, tag 0
  `[raw_2a78, vga_unreadable, 9]`) from readable derivation failures
  (`Display(6)` for the 1 MiB reserved-region limit, `Display(2)`/`Display(4)`
  for overflow/VRAM insufficiency). Checked arithmetic covers VGA megabyte
  rounding, hidden BAR2 bytes and `init_reserved` top calculation.
- Removed-adapter reset now propagates a failed or missing synchronized commit
  (`RstTmoWhy` 5, `STATUS_UNSUCCESSFUL`) and leaves pending records, lanes and
  reset epoch intact for retry; the tracking cursor no longer overwrites
  pre-GSP submitted fences. Tests cover every synchronization outcome, removal
  during reset/delivery, retry and duplicate-notification prevention.
- Installer UMD wiring resolves each verified adapter's exact display class key
  from its own `DEVPKEY_Device_Driver` or, when absent, `Enum\<InstanceId>\Driver`;
  validates all intended destinations before any write (including provider
  identity and uniqueness) and leaves unrelated/stale/other-package keys
  untouched.
- POST-display release keeps the conservative `STATUS_NOT_SUPPORTED` refusal
  behind a permanently false readiness gate (no device access, output
  unchanged); the ported pure target/mode checks and `post_display_current`
  preflight are compiled and tested for a future verified connectivity source.

### Validation of the consolidation

Host run on Windows with Rust 1.100.1, LLVM on `PATH`, and
`NV_WIN_PASCAL_FIRMWARE=target\pascal-fw\pascal_gp10x.bin`; log
`target\validate-after-consolidation.log`:

- `tools\validate_all.ps1`: **ALL 6/6 VALIDATION GATES PASSED**
- Workspace lib: **6155 passed**, 164 ignored, 0 failed
- Release miniport: **581 passed**, 0 failed
- Python: stage-Pascal 31 tests (1 skipped); install-driver 37 cases under
  Windows PowerShell 5.1
- Release `.sys`: **915,968 bytes**, SHA-256
  `032bea0d8d4b0bad3471cd153794b49ae7195ee30dc248261de353bdc251c9c8`
- PE gate: `passed: true`, largest stack **904 B**, **0 SIMD**, `errors: []`;
  kernel build has only the pre-existing `LNK4216` linker-info warning

Consolidated commits on the authoritative branch: `8b45be3` (kernel/core/tests),
`36ec8cb` (tools), followed by the documentation commit. The alternative
`fix/gp107-pregsp-review-round-3-opencode` remains at `c95b18e` unchanged. No
hardware, VM, driver load, registry, Secure Boot, BitLocker, HVCI or testsigning
change was made; Option B remains paused and `Trial\PreGspPublish` is absent.
