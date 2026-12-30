# GP107 pre-GSP review fixes (PR #1 follow-up)

30 December 2026. Branch `fix/gp107-pregsp-review`, based on the merge of
`b70338fbb12aefad24be299082bd6a8f4acca533` and `feat/gp107-pregsp`
`1c1e493` (merge `65886de`). Scope: the five findings from the review of PR #1;
no hardware, VM, driver load, GSP behavior change, or registry gate change.
All statements below are offline `[V]` results unless marked otherwise.

The first part of this report is the first review. The second review of commit
`ab0a70b` found seven more defects, some of them in the corrections below; see
[Second review](#second-review-seven-findings). Where the two differ, the second
review describes the current code, and the affected paragraphs say so.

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
4. Every pre-GSP submission that `SubmitCommand` accepts, faulted ones included,
   owns one record in a single FIFO of 512, reserved under the state lock before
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
the GPU's translation caches and the old WDDM root no longer refer to it. Each
new root physical address of a live context uses one of the 32 sets, so a long
session that creates contexts with ever different roots **can** use them up; the
8 root slots are shared with quarantined channels in the same way. The next
`SetRootPageTable` then fails and the context does not run. Nothing is reclaimed
early: that needs a verified TLB invalidate and a lifetime guarantee this tree
does not have. This limits session length, and the VM run must measure it.

### Known limitations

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
- The display reservation merged from `cc7410f` falls back to 0x250000 bytes when
  only the fault-buffer register is unreadable. The derived region is at least
  0x270000, so the fallback can leave 128 KiB or more of it in the driver heap.
  Windows is not affected on GP107: the 256 MiB driver reserve covers it. Not
  changed here.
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

## Third review: corrective round 3

Branch `fix/gp107-pregsp-review-round-3`, based on `fix/gp107-pregsp-review-round-2`
(`0f0d4ac`) with `feat/gp107-pregsp` (`1e1538d`) integrated (merge `cc5b72c`).
Every result is offline `[V]`; no hardware, driver load, registry change or GPU was
involved. The round-3 changes supersede the earlier fallback/completion limitations
where noted below.

1. **Display reservation fallback (P1).** The `0x290000`/`0x390000` fallback omitted
   the BAR1/BAR2 instance blocks and page tables and could overlap USERD. The fallback
   helpers (`PASCAL_EVO_VGA_WORKSPACE_MAX_EXTRA_BYTES`,
   `pascal_evo_conservative_display_range`) are removed. An unreadable `0x619f04`
   VGA or `0x2a78` fault-entry register now fails Stage F publication closed with
   `StageFError::Display(9)` / `PreGspPub` code 13 and publishes no fallback range.
   Readable geometry keeps the derived GP106 reserved region + 4-head ISO heap:
   baseline `0x2a0000`, `0x2e0000` with a 256 KiB VGA workspace, `0x330000` with a
   `0x90000` VGA extra (reserved `0xf0000`), and `Display(6)` at/above the 1 MiB
   reserved-region refusal. Hidden-byte, megabyte-rounding and `init_reserved` top
   calculations are checked; the 1 MiB limit remains on the reserved region only.
   Tests cover 2 GiB/4 GiB, zero/nonzero fault entries, hidden BAR2 windows needing
   more page tables, VGA extras `0x40000`/`0x90000`/`0xa0000`/`0xf0000`, unreadable
   bus-loss/PRI words, fused-off display, overflow/capacity, overlap/adjacent merging,
   WPR/VPR exclusions, and actual driver allocations (USERD/BAR1/runlist/channel/root
   shim/later leases) never overlapping display memory.

2. **GPU execution completion (P1).** `GP_GET` advancement proves GPFIFO consumption,
   not GPU execution completion, and no verified Pascal pre-GSP completion signal
   exists. Non-zero-length `DxgkDdiSubmitCommand` work now fails closed as a faulted
   fence (`Submit(7)`, `PreGspSub` tag 0) without GPFIFO/doorbell writes; zero-length
   software fences still complete immediately. `poll_completions` never retires a
   hardware-backed record from `GP_GET`, keeps its node blocked in order, and ignores
   unreadable hardware state for completion; `node_progress` does not report a node
   responsive while a hardware-backed record is pending. Tests cover GP_GET advancing
   while execution remains outstanding, ring wrap/full ring, multiple pending records,
   other-node progress, unreadable GP_GET, reset/teardown with outstanding execution,
   and duplicate prevention.

3. **Root ownership after failed replacement (P1).** `RootSlot` now carries an
   explicit `RootTransition` (`None`/`Replacing`/`Stable`/`Failed`). Any failure in
   `DxgkDdiSetRootPageTable` after closing submissions calls
   `abort_root_transition`: it stops the channel when possible (otherwise leaves it
   bound/quarantined), retires the slot's table reference (`users`, `live_users`,
   `retired`), clears `root_pa`/`tables_fb`, and never touches a former WDDM root
   page. Shared tables stay owned by other live contexts; rollback clears the new
   root PDE for shared targets too; a subsequent successful SetRootPageTable recovers
   the slot with a fresh table. Failure-injection tests cover mapping, validation,
   suspension, allocation, PDE write/readback, GR mapping preparation, root-shim,
   posted flush, PDB invalidate, channel rebind, shared roots and physical-address
   reuse.

4. **Removal reset synchronization (P1).** `PreGspRuntime::end_removed()` now returns
   the synchronized commit result and clears pending fences only after success;
   `reset_from_timeout()` refuses (`RstTmoWhy 5`) on callback failure or missing
   `DxgkCbSynchronizeExecution` while preserving pending records, lanes and reset
   epoch for retry. Tests cover successful synchronization, callback failure, missing
   synchronization support, retry, duplicate prevention and surprise removal with
   pending fences.

5. **Multi-GPU installer targeting (P2).** `Set-NvAdapterUmdPaths` resolves each
   matched device instance through `Enum\<InstanceId>\Driver` to its exact display
   class key, verifies `InfPath` against the installed package and nvdriver identity
   for every intended destination before making any change, and never enumerates or
   modifies unrelated/stale nvdriver class keys. `Test-NvUmdWiringAllowed` requires
   non-empty instance/INF identity and preserves Code 43, failed-start and
   restart-pending safeguards. Mocked PowerShell tests cover two GPUs on different
   nvdriver versions, one matching/one mismatched, unknown identity, stale class
   keys, missing device/class mappings, foreign provider, Expected Code 43,
   restart-pending states and multiple matching GPUs.

6. **POST-display connectivity before release (P2).**
   `DxgkDdiStopDeviceAndReleasePostDisplayOwnership` now refuses with
   `STATUS_NOT_SUPPORTED` (leaving output untouched) unless the acquired mode is
   valid, the release target is initialized and matches the acquired target (when
   initialized), the tracked child remains connected, the display fuse is readable
   and enabled, BAR1 is readable and consistent with the published binding (a
   translated BAR1 block without our published binding is refused, even when the
   block register reports translation disabled), the device is still POSTed, the
   current VRAM size and BAR1/VRAM range contain the framebuffer, and the published
   plan still excludes that exact range. Surprise removal clears child connectivity
   and refuses. Tests cover valid/matching release, uninitialized target, mismatched
   target, disconnected child, fused-off/unreadable fuse, unreadable BAR1 block,
   translated BAR1 without published binding, stale VRAM/address/POST state, stale
   published-plan range, unsupported format/geometry, surprise removal and failed
   stop. Limitation:
   pre-GSP has no verified HPD/DDC path, so a physical disconnect after acquisition
   is only observable through the tracked child state; the release still requires all
   current hardware/framebuffer/plan evidence above.

Validation after round 3 (`target\validate-after-round3-final.log`,
`tools\validate_all.ps1` with LLVM on `PATH`): **ALL 6/6 gates passed**;
workspace lib 6153 passed / 164 ignored, miniport 564 passed, Python
stage-Pascal 31 / install-driver 27 cases, release `.sys` 911,360 bytes SHA-256
`3355fc9b99b96c1acc495e91dffba02508dddddbefb0a4d3d4c57a447623d506`, PE gate
`passed: true`, largest stack 904 B, 0 SIMD, 0 errors; kernel build has only
the pre-existing LNK4216 linker-info warning. No hardware, VM, driver load,
registry change or live GPU test was performed.
