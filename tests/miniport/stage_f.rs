//! Host-mock tests for Stage F publication planning: probe/posted gates,
//! reserved-aware memory/segment budgets, reversible VRAM owner discovery and
//! failure mapping. No device or real BAR is touched.
use super::*;
use nv_win_abi::wddm::PciResourceBar;
use nv_win_core::gpu::pre_gsp::wddm_plan::{self, PublicationPlan};
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::segments::HostAperture;

fn probe(local_memory_range: u32, devinit_status: u32) -> PreGspStateProbe {
    PreGspStateProbe {
        boot0: 0x1370_00a1,
        devinit_status,
        pmc_enable: 0,
        local_memory_range,
        wpr_info: 0,
        vpr_info: 0,
        strap: 0,
        fb_10ebb0: 0,
        pmu_cpuctl: 0,
        sec2_cpuctl: 0,
    }
}

#[test]
fn plan_from_probe_builds_gp107_publication_and_rejects_bad_inputs() {
    let host = Some(HostAperture {
        physical: 0x2000_0000,
        pages: 0x0200,
    });
    let p = probe(0x2b, 2); // 4 GiB, posted
    let plan = PreGspRuntime::plan_from_probe(
        &p,
        256 << 20,
        16 << 30,
        host,
        wddm_plan::GP107_RESERVED_BYTES,
        &[],
    )
    .unwrap();
    assert_eq!(plan.memory.fb_bytes, 4 << 30);
    assert_eq!(plan.memory.reserved_bytes, 256 << 20);
    assert_eq!(plan.memory.excluded_bytes, wddm_plan::VGA_DISPLAY_BYTES);
    assert_eq!(
        plan.memory.windows_local_upper_bound,
        (3840 << 20) - wddm_plan::VGA_DISPLAY_BYTES
    );
    assert_eq!(plan.segments.local_bytes, 3840 << 20);
    assert_eq!(plan.segments.aperture_bytes, 8 << 30);
    assert_eq!(plan.segments.host_aperture, host);
    assert_eq!(plan.system_memory_bytes, 16 << 30);

    // Discovered WPR/VPR and display ranges become invalid ranges of the local
    // segment; overlapping ranges are merged.
    use nv_win_core::mmu::vram::Range;
    let excluded = [
        Range {
            start: 0x10_0000,
            end: 0x14_0000,
        },
        Range {
            start: 0x12_0000,
            end: 0x16_0000,
        },
    ];
    let with_wpr = PreGspRuntime::plan_from_probe(
        &p,
        256 << 20,
        16 << 30,
        host,
        wddm_plan::GP107_RESERVED_BYTES,
        &excluded,
    )
    .unwrap();
    assert_eq!(
        with_wpr.memory.excluded_bytes,
        wddm_plan::VGA_DISPLAY_BYTES + 0x6_0000
    );
    assert_eq!(with_wpr.segments.local_bytes, 3840 << 20);
    assert_eq!(
        with_wpr.segments.invalid.ranges()[1],
        Range {
            start: 0x10_0000,
            end: 0x16_0000,
        }
    );

    assert_eq!(
        PreGspRuntime::plan_from_probe(&probe(0x2b, 0), 256 << 20, 0, None, 0, &[]),
        Err(StageFError::NotPosted)
    );
    assert_eq!(
        PreGspRuntime::plan_from_probe(&probe(u32::MAX, 2), 256 << 20, 0, None, 0, &[]),
        Err(StageFError::Plan(wddm_plan::Error::VramUnknown))
    );
    assert_eq!(
        PreGspRuntime::plan_from_probe(&p, 0, 0, None, 0, &[]),
        Err(StageFError::Plan(wddm_plan::Error::Bar1Missing))
    );
    assert_eq!(
        PreGspRuntime::plan_from_probe(&p, 256 << 20, 0, None, 8 << 30, &[]),
        Err(StageFError::Plan(wddm_plan::Error::VramTooSmall))
    );

    let mut runtime = PreGspRuntime::default();
    assert!(runtime.is_empty());
    assert!(!runtime.published);
    assert_eq!(
        runtime.ensure_root_shim(true, 0),
        Err(StageFError::NotPublished)
    );
    assert!(matches!(
        runtime.allocate_vram(4096, 4096),
        Err(StageFError::NotPublished)
    ));
    assert_eq!(
        runtime.activate(&plan, FbOwner::empty()),
        Err(StageFError::NotPublished)
    );
    assert!(runtime.is_empty());
    let mut unmapped = MappedBar0::unmapped();
    runtime.unpublish(&mut unmapped).unwrap();
    assert!(runtime.is_empty());
}

#[test]
fn activate_retains_owner_and_reserves_only_the_driver_vram_window() {
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0100_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x0002_240c, 2).unwrap();
    mapped.write32(0x0010_0ce0, 0x2b).unwrap();
    mapped.write32(0x0012_006c, 2).unwrap();
    mapped.write32(0x0010_0cd0, 7).unwrap();
    mapped.write32(0x0010_0cd4, 5).unwrap();
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .expect("posted 4 GiB card owns a VRAM heap");
    let local = plan.segments.local_bytes;
    assert_eq!(local, 3840 << 20);
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    assert!(runtime.published);
    assert_eq!(runtime.owner_bytes(), 4 << 30);
    let system = runtime.roots()[0];
    assert!(system.used && system.system && !system.bound);
    assert_eq!(system.channel, 0);
    let shim = system.shim_fb;
    let instance = system.instance_fb;
    assert_eq!(runtime.root_shim(true, 0), Some(shim));
    assert!(shim >= local && shim + 4096 <= 4 << 30);
    assert!(instance >= local && instance + 4096 <= 4 << 30);
    assert_eq!((shim & 0xfff, instance & 0xfff), (0, 0));
    assert_ne!(shim, instance);
    assert_ne!(system.gpfifo_fb, 0);
    assert_ne!(system.userd_fb, 0);
    assert_ne!(system.gpfifo_fb, system.userd_fb);
    assert_eq!(system.gpfifo_entries, 512);
    assert_eq!(system.userd_fb, runtime.userd_pool_fb());
    assert_ne!(runtime.bar1_fb(), 0);
    assert_eq!(system.put, 0);
    for page in [system.gpfifo_fb, system.userd_fb, runtime.bar1_fb()] {
        assert!(page >= local && page < 4 << 30);
        assert_eq!(page & 0xfff, 0);
    }
    assert!(system.userd_fb + 4096 <= 4 << 30);
    let bar1_plan = runtime.bar1_plan();
    assert_eq!(bar1_plan.span, 256 << 20);
    assert_eq!(bar1_plan.aperture_bytes, 0);
    assert_eq!(
        bar1_plan.userd_va,
        nv_win_core::mmu::pascal_wddm::BAR1_USERD_FALLBACK_VA
    );
    assert_eq!(bar1_plan.chunks, 1);
    assert_eq!(bar1_plan.table_bytes, 0x20000);
    assert_eq!(bar1_plan.allocation_bytes(), 0x22000);
    assert_eq!(runtime.bar1_userd_va(), bar1_plan.userd_va);
    assert_eq!(runtime.bar1_fb() & 0xffff, 0);
    assert!(runtime.bar1_fb() + bar1_plan.allocation_bytes() <= 4 << 30);
    assert!(!runtime.bar1_bound());
    let after_pages = runtime.owner_free_ranges().to_vec();

    // A second lease persists in the owner and returns cleanly on release.
    let mut lease = runtime.allocate_vram(4096, 4096).unwrap();
    assert!(lease.address() >= local && lease.address() + 4096 <= 4 << 30);
    assert_ne!(lease.address(), shim);
    assert_ne!(lease.address(), instance);
    let after_lease = runtime.owner_free_ranges().to_vec();
    assert_ne!(after_lease, after_pages);
    runtime.release_vram(&mut lease).unwrap();
    assert_eq!(runtime.owner_free_ranges(), &after_pages[..]);

    // A process context gets its own shim/instance pages and channel id.
    let process = runtime.ensure_channel(false, 7).unwrap();
    assert_eq!(process.channel, 1);
    assert_eq!(runtime.ensure_channel(false, 7).unwrap(), process);
    assert_ne!(process.shim_fb, shim);
    assert_ne!(process.instance_fb, instance);
    assert_ne!(process.shim_fb, process.instance_fb);
    assert_ne!(process.gpfifo_fb, process.userd_fb);
    assert_eq!(process.gpfifo_entries, 512);
    assert_eq!(process.userd_fb, system.userd_fb + 512);
    assert_eq!(process.tables_fb, 0);
    assert_eq!(runtime.root_shim(false, 7), Some(process.shim_fb));
    runtime.record_root(false, 7, 0x1234_5000, 512).unwrap();
    assert!(runtime.roots().iter().any(|slot| {
        slot.handle == 7
            && slot.channel == 1
            && slot.bound
            && slot.enabled
            && slot.root_pa == 0x1234_5000
            && slot.entries == 512
            && slot.instance_fb == process.instance_fb
            && slot.gpfifo_fb == process.gpfifo_fb
            && slot.userd_fb == process.userd_fb
    }));
    assert_eq!(
        runtime.record_root(false, 9, 0x2000_0000, 512),
        Err(StageFError::Root(2))
    );
    runtime.stop_channel(&mut mapped, 7).unwrap();
    let released = runtime.release_root(&mut mapped, 7).unwrap().unwrap();
    assert_eq!(released.channel, 1);
    assert_eq!(released.instance_fb, process.instance_fb);
    assert_eq!(runtime.owner_free_ranges(), &after_pages[..]);
    assert!(runtime.root_shim(false, 7).is_none());
    assert_eq!(runtime.release_root(&mut mapped, 7).unwrap(), None);
    // The freed channel slot is reused without growing the table.
    let reused = runtime.ensure_channel(false, 8).unwrap();
    assert_eq!(reused.channel, 1);
    assert!(runtime.owner_free_ranges().len() <= 2);
    runtime.release_root(&mut mapped, 8).unwrap();
    assert_eq!(runtime.owner_free_ranges(), &after_pages[..]);

    // A lease larger than the 256 MiB driver window would start below
    // local_bytes; it must be
    // refused and returned to the heap.
    let before_fail = runtime.owner_free_ranges().to_vec();
    assert!(matches!(
        runtime.allocate_vram((256 << 20) + (1 << 20), 0x1000),
        Err(StageFError::Reserve)
    ));
    assert_eq!(runtime.owner_free_ranges(), &before_fail[..]);

    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    assert!(runtime.root_shim(true, 0).is_none());
    assert_eq!(runtime.owner_bytes(), 0);

    // Without a caller reserve there is no driver window, so activation fails
    // closed and leaves the runtime empty.
    let (no_reserve, owner) =
        PreGspRuntime::prepare_owned(&mut mapped, 2 << 30, 16 << 30, None, 0).unwrap();
    assert_eq!(no_reserve.segments.local_bytes, 4 << 30);
    assert_eq!(no_reserve.segments.host_aperture, None);
    let mut rejected = PreGspRuntime::default();
    assert_eq!(
        rejected.activate(&no_reserve, owner),
        Err(StageFError::Reserve)
    );
    assert!(rejected.is_empty());
    unsafe { mapped.unmap() };
}

#[test]
fn prepare_runs_posted_probe_and_reversible_owner_on_bar0_mock() {
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x0002_240c, 2).unwrap();
    mapped.write32(0x0010_0ce0, 0x2b).unwrap();
    mapped.write32(0x0012_006c, 2).unwrap();
    mapped.write32(0x0010_0cd0, 7).unwrap();
    mapped.write32(0x0010_0cd4, 5).unwrap();
    let host = Some(HostAperture {
        physical: 0x1000_0000,
        pages: 0x400,
    });
    let plan = PreGspRuntime::prepare(
        &mut mapped,
        256 << 20,
        16 << 30,
        host,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .expect("posted 4 GiB card plans publication");
    assert_eq!(
        plan,
        PreGspRuntime::plan_from_probe(
            &probe(0x2b, 2),
            256 << 20,
            16 << 30,
            host,
            wddm_plan::GP107_RESERVED_BYTES,
            &[],
        )
        .unwrap()
    );
    // The reversible selector probe restored both original selectors.
    assert_eq!(mapped.read32(0x0010_0cd0), Ok(7));
    assert_eq!(mapped.read32(0x0010_0cd4), Ok(5));

    // Not POSTed fails before the VRAM selector probe and keeps selectors.
    mapped.write32(0x0002_240c, 0).unwrap();
    assert_eq!(
        PreGspRuntime::prepare(
            &mut mapped,
            256 << 20,
            16 << 30,
            host,
            wddm_plan::GP107_RESERVED_BYTES,
        ),
        Err(StageFError::NotPosted)
    );
    assert_eq!(mapped.read32(0x0010_0cd0), Ok(7));
    assert_eq!(mapped.read32(0x0010_0cd4), Ok(5));

    // Missing BAR1 / too small VRAM fail through the plan after discovery.
    mapped.write32(0x0002_240c, 2).unwrap();
    assert_eq!(
        PreGspRuntime::prepare(&mut mapped, 0, 16 << 30, host, 0),
        Err(StageFError::Plan(wddm_plan::Error::Bar1Missing))
    );
    assert_eq!(
        PreGspRuntime::prepare(&mut mapped, 256 << 20, 16 << 30, host, 8 << 30),
        Err(StageFError::Plan(wddm_plan::Error::VramTooSmall))
    );
    let _ = PublicationPlan::EMPTY;
    unsafe { mapped.unmap() };
}

#[test]
fn channel_root_tables_share_per_root_and_bar1_userd_drives_submission() {
    use nv_win_core::fifo::pascal_channel;
    use nv_win_core::mmu::pascal_wddm;

    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0100_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x0002_240c, 2).unwrap();
    mapped.write32(0x0010_0ce0, 0x2b).unwrap();
    mapped.write32(0x0012_006c, 2).unwrap();
    mapped.write32(0x0010_0cd0, 7).unwrap();
    mapped.write32(0x0010_0cd4, 5).unwrap();
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let local = plan.segments.local_bytes;
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    mapped.write32(0x0010_0c80, 0x0020_8001).unwrap();
    assert_ne!(runtime.runlist_fb(), 0);
    let pr = |address: u64| 0x0070_0000u32 + (address & 0xffff) as u32;

    // System slot: install its per-root table set and channel image.
    let tables0 = runtime
        .attach_root(&mut mapped, 0, 0x1234_5000, 512)
        .unwrap();
    assert!(tables0 >= local && tables0 + pascal_wddm::CHANNEL_TABLE_BYTES <= 4 << 30);
    assert_eq!(tables0 & 0xfff, 0);
    let pde0 = pascal_wddm::channel_root_entry(tables0).unwrap();
    assert_eq!(runtime.root_entry_for_pa(0x1234_5000), Some(pde0));
    assert_eq!(
        runtime
            .attach_root(&mut mapped, 0, 0x1234_5000, 512)
            .unwrap(),
        tables0
    );
    let table0 = runtime
        .root_tables()
        .iter()
        .find(|table| table.used && table.root_pa == 0x1234_5000)
        .copied()
        .unwrap();
    assert_eq!(
        (table0.tables_fb, table0.pde, table0.users),
        (tables0, pde0, 1)
    );
    let system = runtime.root_for_handle(0).unwrap();
    assert_eq!(system.tables_fb, tables0);
    let pages0 = PreGspRuntime::channel_pages(&system, tables0);
    crate::pascal_mmu::write_root_shim(&mut mapped, system.shim_fb, 0x1234_5000).unwrap();
    crate::pascal_mmu::write_channel(&mut mapped, &pages0).unwrap();
    runtime.record_root(true, 0, 0x1234_5000, 512).unwrap();
    runtime.open_submissions(0).unwrap();

    // The bound channel joins runlist 0 as a single-channel TSG.
    runtime.publish_runlist(&mut mapped).unwrap();
    assert_eq!(runtime.runlist_entries(), 2);
    let runlist_fb = runtime.runlist_fb();
    let descriptor =
        pascal_channel::runlist_descriptor(0, system.instance_fb, system.userd_fb).unwrap();
    for (index, &word) in descriptor.iter().enumerate() {
        assert_eq!(
            nv_win_core::gpu::MmioAccess::read32(&mapped, pr(runlist_fb) + 4 * index as u32),
            word
        );
    }
    assert_eq!(mapped.read32(0x2270).unwrap(), (runlist_fb >> 12) as u32);
    assert_eq!(mapped.read32(0x2274).unwrap() & 0xfffff, 2);

    // The channel's PTEs map GPFIFO then USERD at entries 0/1 of the PTE page.
    let pte0 = |mapped: &MappedBar0, tables: u64, offset: u64| {
        nv_win_core::gpu::MmioAccess::read32(
            mapped,
            0x0070_0000
                + ((tables + pascal_wddm::CHANNEL_PTE_PAGE_OFFSET + offset) & 0xffff) as u32,
        )
    };
    assert_eq!(
        pte0(&mapped, tables0, 0),
        0x81 | (((system.gpfifo_fb >> 12) as u32 & 0x01ff_ffff) << 8)
    );
    assert_ne!(pte0(&mapped, tables0, 8), 0);

    // Submission needs the BAR1 USERD binding first.
    assert_eq!(
        runtime.submit_gpfifo(&mut mapped, 0, 0x1000, 16, false),
        Err(StageFError::Submit(1))
    );
    runtime
        .bind_bar1(&mut mapped, 0x5000_0000, 256 << 20)
        .unwrap();
    assert!(runtime.bar1_bound());
    let plan = runtime.bar1_plan();
    let instance_fb = plan.instance_fb(runtime.bar1_fb());
    let block = (1u32 << 31) | (((instance_fb >> 12) as u32) & 0x0fff_ffff);
    assert_eq!(mapped.read32(0x1704).unwrap(), block);
    assert_eq!(
        mapped.read32(0x2254).unwrap(),
        (1 << 28) | ((plan.userd_va >> 12) as u32 & 0x0fff_ffff)
    );
    assert_eq!(runtime.bar1_window_word(0x8c), Some(0));
    // No host aperture was published for this plan: map/unmap fail closed.
    assert_eq!(
        runtime.map_cpu_host_aperture(&mut mapped, 0, 0, 1, local),
        Err(StageFError::Bar1(2))
    );
    assert_eq!(
        runtime.unmap_cpu_host_aperture(&mut mapped, 0, 1),
        Err(StageFError::Bar1(2))
    );

    // First submission: system slot is privileged (PRIV bit 8), entry 0.
    let first = runtime
        .submit_gpfifo(&mut mapped, 0, 0x1000, 16, false)
        .unwrap();
    // The DMA buffer's entry, then the entry of its release.
    assert_eq!(first.gpfifo_offset, 0);
    assert_eq!(first.put, 2);
    assert_eq!(first.entry, [0x1000, 0x1100]);
    // Payload 1 uses release segment 1 of the channel's completion page.
    let release_va = pascal_wddm::channel_completion_va(0).unwrap() + 48;
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(
            &mapped,
            0x0070_0000 + (system.gpfifo_fb & 0xffff) as u32 + 8
        ),
        release_va as u32
    );
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(
            &mapped,
            0x0070_0000 + (system.gpfifo_fb & 0xffff) as u32 + 12
        ),
        (release_va >> 32) as u32 | (12 << 10)
    );
    let segment =
        pascal_channel::release_segment(pascal_wddm::channel_completion_va(0).unwrap() + 0xc00, 1)
            .unwrap();
    for (word, &expected) in segment.iter().enumerate() {
        assert_eq!(
            nv_win_core::gpu::MmioAccess::read32(
                &mapped,
                pr(system.completion_fb + 48 + 4 * word as u64)
            ),
            expected
        );
    }
    let gpfifo_pramin = 0x0070_0000 + (system.gpfifo_fb & 0xffff) as u32;
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(&mapped, gpfifo_pramin),
        0x1000
    );
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(&mapped, gpfifo_pramin + 4),
        0x1100
    );
    assert_eq!(
        runtime.bar1_window_word(pascal_channel::userd_put_offset(0).unwrap()),
        Some(2)
    );
    // Second DMA buffer at entry 2; GP_PUT doorbell advances to 4.
    let second = runtime
        .submit_gpfifo(&mut mapped, 0, 0x2000, 8, true)
        .unwrap();
    assert_eq!(second.gpfifo_offset, 16);
    assert_eq!(second.put, 4);
    assert_eq!(second.entry, [0x2000, 0x8000_0900]);
    assert_eq!(
        runtime.bar1_window_word(pascal_channel::userd_put_offset(0).unwrap()),
        Some(4)
    );
    assert_eq!(
        runtime.submit_gpfifo(&mut mapped, 0x77, 0x3000, 4, false),
        Err(StageFError::Submit(1))
    );
    assert_eq!(
        runtime.submit_gpfifo(&mut mapped, 0, 0x1002, 4, false),
        Err(StageFError::Submit(3))
    );

    // Fence tracking: finish the two raw submissions, then a tracked one at
    // entry 4 stays pending until its release has executed.
    let semaphore = pr(system.completion_fb + pascal_channel::COMPLETION_SEMAPHORE_OFFSET);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, pr(system.userd_fb + 0x88), 4);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, semaphore, 2);
    let SubmissionOutcome::Submitted(tracked) = runtime
        .submit_command_atomic(&mut mapped, 0, 0x4000, 16, 21, 1, 0)
        .unwrap()
    else {
        panic!("not issued");
    };
    assert_eq!(tracked.gpfifo_offset, 32);
    assert_eq!(tracked.put, 6);
    assert_eq!(tracked.entry, [0x4000, 0x1100]);
    assert_eq!(runtime.pending_count(), 1);
    let mut batch = [CompletedFence::EMPTY; 4];
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        0
    );
    // Fetched is not executed.
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, pr(system.userd_fb + 0x88), 6);
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        0
    );
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, semaphore, 3);
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        1
    );
    assert_eq!(batch[0].fence, 21);
    assert_eq!((batch[0].node, batch[0].engine), (1, 0));
    assert!(!batch[0].faulted && batch[0].channel == 0);
    let seq = [batch[0].seq];
    runtime.ack_completions(&seq);
    assert_eq!(runtime.pending_count(), 0);
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        0
    );

    // Zero-length submission completes immediately without a GPFIFO entry.
    assert!(matches!(
        runtime.submit_command_atomic(&mut mapped, 0, 0, 0, 22, 2, 0),
        Ok(SubmissionOutcome::CompleteImmediately)
    ));
    assert_eq!(runtime.pending_count(), 1);
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        1
    );
    assert_eq!(batch[0].fence, 22);
    assert_eq!((batch[0].node, batch[0].engine), (2, 0));
    assert!(!batch[0].faulted);
    let seq = [batch[0].seq];
    runtime.ack_completions(&seq);
    assert_eq!(runtime.pending_count(), 0);

    // Failed submissions complete as faulted fences.
    runtime.submit_failed_command(23, 3, 0).unwrap();
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        1
    );
    assert_eq!(batch[0].fence, 23);
    assert!(batch[0].faulted);
    let seq = [batch[0].seq];
    runtime.ack_completions(&seq);
    assert!(matches!(
        runtime.submit_command_atomic(&mut mapped, 0x99, 0x5000, 16, 24, 0, 0),
        Ok(SubmissionOutcome::Faulted(StageFError::Submit(1)))
    ));
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        1
    );
    assert!(batch[0].faulted && batch[0].fence == 24);
    runtime.ack_completions(&[batch[0].seq]);

    // A second context on the same WDDM root shares the table set; a third
    // context on another root gets its own table set.
    let after_system = runtime.owner_free_ranges().to_vec();
    let slot1 = runtime.ensure_channel(false, 0x55).unwrap();
    assert_eq!(slot1.channel, 1);
    let tables_p = runtime
        .attach_root(&mut mapped, 0x55, 0x2222_2000, 512)
        .unwrap();
    assert_ne!(tables_p, tables0);
    let slot1 = runtime.root_for_handle(0x55).unwrap();
    let pages1 = PreGspRuntime::channel_pages(&slot1, tables_p);
    crate::pascal_mmu::write_root_shim(&mut mapped, slot1.shim_fb, 0x2222_2000).unwrap();
    crate::pascal_mmu::write_channel(&mut mapped, &pages1).unwrap();
    runtime.record_root(false, 0x55, 0x2222_2000, 512).unwrap();
    runtime.open_submissions(0x55).unwrap();
    runtime.publish_runlist(&mut mapped).unwrap();
    assert_eq!(runtime.runlist_entries(), 4);
    let slot2 = runtime.ensure_channel(false, 0x66).unwrap();
    assert_eq!(slot2.channel, 2);
    assert_eq!(
        runtime
            .attach_root(&mut mapped, 0x66, 0x2222_2000, 512)
            .unwrap(),
        tables_p
    );
    let slot2 = runtime.root_for_handle(0x66).unwrap();
    assert_eq!(slot2.tables_fb, tables_p);
    assert_ne!(slot2.gpfifo_fb, slot1.gpfifo_fb);
    let pages2 = PreGspRuntime::channel_pages(&slot2, tables_p);
    crate::pascal_mmu::write_root_shim(&mut mapped, slot2.shim_fb, 0x2222_2000).unwrap();
    crate::pascal_mmu::write_channel(&mut mapped, &pages2).unwrap();
    runtime.record_root(false, 0x66, 0x2222_2000, 512).unwrap();
    runtime.publish_runlist(&mut mapped).unwrap();
    assert_eq!(runtime.runlist_entries(), 6);
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(&mapped, pr(runlist_fb) + 4 * 10),
        pascal_channel::runlist_descriptor(2, slot2.instance_fb, slot2.userd_fb).unwrap()[2]
    );
    let table_p = runtime
        .root_tables()
        .iter()
        .find(|table| table.used && table.root_pa == 0x2222_2000)
        .copied()
        .unwrap();
    assert_eq!(table_p.users, 2);
    assert_eq!(
        runtime.root_entry_for_pa(0x2222_2000),
        Some(pascal_wddm::channel_root_entry(tables_p).unwrap())
    );
    assert_ne!(pte0(&mapped, tables_p, 16), 0);
    assert_ne!(pte0(&mapped, tables_p, 24), 0);
    assert_ne!(pte0(&mapped, tables_p, 32), 0);
    assert_ne!(pte0(&mapped, tables_p, 40), 0);

    // Destroying the first context removes it from the runlist and clears only
    // its PTEs; the shared root table set stays for the second context.
    runtime.stop_channel(&mut mapped, 0x66).unwrap();
    assert_eq!(runtime.runlist_entries(), 4);
    let released2 = runtime.release_root(&mut mapped, 0x66).unwrap().unwrap();
    assert_eq!(released2.channel, 2);
    let table_p = runtime
        .root_tables()
        .iter()
        .find(|table| table.used && table.root_pa == 0x2222_2000)
        .copied()
        .unwrap();
    assert_eq!(table_p.tables_fb, tables_p);
    assert_eq!(table_p.users, 1);
    assert_eq!(pte0(&mapped, tables_p, 32), 0);
    assert_eq!(pte0(&mapped, tables_p, 40), 0);
    assert_ne!(pte0(&mapped, tables_p, 16), 0);
    assert_ne!(pte0(&mapped, tables_p, 24), 0);

    // Destroying the last context clears the root PDE2 entry and releases the
    // table set and all per-slot pages back to the persistent owner.
    runtime.stop_channel(&mut mapped, 0x55).unwrap();
    assert_eq!(runtime.runlist_entries(), 2);
    let released1 = runtime.release_root(&mut mapped, 0x55).unwrap().unwrap();
    assert_eq!(released1.channel, 1);
    assert!(runtime.root_entry_for_pa(0x2222_2000).is_none());
    assert!(runtime
        .root_tables()
        .iter()
        .filter(|table| table.used && table.root_pa == 0x2222_2000)
        .all(|table| table.retired && table.users == 0));
    // A retired table set's pages stay owned: the old WDDM root page may
    // still contain its PDE and is never written through a cached physical
    // address. Channel pages and table pages are all released by unpublish.
    assert_ne!(runtime.owner_free_ranges(), &after_system[..]);

    // Releasing the system slot clears the runlist and retires the last table.
    runtime.stop_channel(&mut mapped, 0).unwrap();
    assert_eq!(runtime.runlist_entries(), 0);
    assert_eq!(mapped.read32(0x2274).unwrap() & 0xfffff, 0);
    let released0 = runtime.release_root(&mut mapped, 0).unwrap().unwrap();
    assert_eq!(released0.channel, 0);
    assert!(runtime.root_entry_for_pa(0x1234_5000).is_none());
    assert!(runtime
        .root_tables()
        .iter()
        .all(|table| !table.used || table.retired));
    assert!(runtime.roots().is_empty());

    // Unpublish restores the BAR1 block and USERD base registers and drops
    // every retired table allocation with the persistent owner.
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    assert!(!runtime.bar1_bound());
    assert_eq!(mapped.read32(0x1704).unwrap(), 0);
    assert_eq!(mapped.read32(0x2254).unwrap(), 0);
    unsafe { mapped.unmap() };
}

#[test]
fn bar1_host_aperture_owner_maps_unmaps_and_invalidates_big_pages() {
    use nv_win_core::gpu::legacy_hal::mmu_v2_pascal;
    use nv_win_core::mmu::pascal_wddm;
    const BAR1_PA: u64 = 0x5000_0000;
    const BAR1_SIZE: u64 = 256 << 20;
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x0002_240c, 2).unwrap();
    mapped.write32(0x0010_0ce0, 0x2b).unwrap();
    mapped.write32(0x0012_006c, 2).unwrap();
    mapped.write32(0x0010_0cd0, 7).unwrap();
    mapped.write32(0x0010_0cd4, 5).unwrap();
    let host = pascal_wddm::bar1_host_aperture(BAR1_PA, BAR1_SIZE).unwrap();
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        BAR1_SIZE,
        16 << 30,
        Some(host),
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let local = plan.segments.local_bytes;
    assert_eq!(plan.segments.host_aperture, Some(host));
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    let bar1 = runtime.bar1_plan();
    assert_eq!(bar1.span, BAR1_SIZE);
    assert_eq!(bar1.aperture_bytes, 224 << 20);
    assert_eq!(bar1.userd_va, 224 << 20);
    assert_eq!(bar1.userd_pde0_index(), 112);
    assert_eq!(runtime.bar1_userd_va(), 224 << 20);
    assert_eq!(bar1.allocation_bytes(), 0x22000);
    assert_eq!(runtime.bar1_fb() & 0xffff, 0);

    // Mapping needs the bound BAR1 owner; a mismatched BAR1 size is refused.
    assert_eq!(
        runtime.map_cpu_host_aperture(&mut mapped, 0, 0, 1, local),
        Err(StageFError::Bar1(1))
    );
    assert_eq!(
        runtime.bind_bar1(&mut mapped, BAR1_PA, 64 << 20),
        Err(StageFError::Bar1(2))
    );
    assert_eq!(
        runtime.bind_bar1(&mut mapped, 0, BAR1_SIZE),
        Err(StageFError::Bar1(2))
    );
    mapped.write32(0x0010_0c80, 0x0020_8001).unwrap();
    runtime.bind_bar1(&mut mapped, BAR1_PA, BAR1_SIZE).unwrap();
    assert_eq!(
        mapped.read32(0x2254).unwrap(),
        (1 << 28) | ((bar1.userd_va >> 12) as u32)
    );
    assert_eq!(runtime.bar1_window_word(0x8c), Some(0));
    assert!(runtime.bar1_window_word(0x1000).is_none());

    let pramin = |address: u64| 0x0070_0000u32 + (address & 0xffff) as u32;
    let read_pte = |mapped: &MappedBar0, address: u64| {
        u64::from(nv_win_core::gpu::MmioAccess::read32(
            mapped,
            pramin(address),
        )) | (u64::from(nv_win_core::gpu::MmioAccess::read32(
            mapped,
            pramin(address) + 4,
        )) << 32)
    };
    let tables_fb = runtime.bar1_fb();
    let pte_address = |va: u64| {
        pascal_wddm::bar1_pte64k_address(tables_fb, bar1.chunks, va).expect("PTE address")
    };

    // Two contiguous aperture pages map consecutive segment pages.
    assert_eq!(
        runtime.map_cpu_host_aperture(&mut mapped, 2, 10, 2, local),
        Ok(())
    );
    assert_eq!(
        read_pte(&mapped, pte_address(2 << 16)),
        pascal_wddm::bar1_pte_64k(10 << 16).unwrap()
    );
    assert_eq!(
        read_pte(&mapped, pte_address(3 << 16)),
        pascal_wddm::bar1_pte_64k(11 << 16).unwrap()
    );
    // A second, non-adjacent page maps independently.
    assert_eq!(
        runtime.map_cpu_host_aperture(&mut mapped, 7, 20, 1, local),
        Ok(())
    );
    assert_eq!(
        read_pte(&mapped, pte_address(7 << 16)),
        pascal_wddm::bar1_pte_64k(20 << 16).unwrap()
    );
    // Out-of-aperture and out-of-segment requests fail before any write.
    for (aperture_page, segment_page, pages, limit) in [
        (3584u32, 0u64, 1u32, local), // first page past 224 MiB
        (3583, 0, 2, local),          // run crosses aperture end
        (4, local >> 16, 1, local),   // segment past local budget
        (4, 0, 1, 0),                 // caller limit too small
        (4, 0, 0, local),             // zero pages
        (u32::MAX, 0, 1, local),      // overflow
    ] {
        assert_eq!(
            runtime.map_cpu_host_aperture(&mut mapped, aperture_page, segment_page, pages, limit),
            Err(StageFError::Bar1(2)),
            "aperture {aperture_page} segment {segment_page} pages {pages} limit {limit}"
        );
    }
    assert_eq!(
        read_pte(&mapped, pte_address(2 << 16)),
        pascal_wddm::bar1_pte_64k(10 << 16).unwrap(),
        "a rejected map must not disturb an existing PTE"
    );

    // Map callers invalidate the BAR1 PDB (HUB_ONLY, all VA).
    mapped
        .write32(mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB, 0x55)
        .unwrap();
    mapped
        .write32(mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE, 0)
        .unwrap();
    assert_eq!(runtime.invalidate_bar1(&mut mapped), Ok(()));
    assert_eq!(
        mapped
            .read32(mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_PDB)
            .unwrap(),
        ((tables_fb >> 12) as u32) << 4
    );
    assert_eq!(
        mapped
            .read32(mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE_UPPER_PDB)
            .unwrap(),
        0
    );
    assert_eq!(
        mapped
            .read32(mmu_v2_pascal::NV_PFB_PRI_MMU_INVALIDATE)
            .unwrap(),
        0x8000_00c5
    );

    // Unmap clears the PTEs and rejects ranges past the aperture.
    assert_eq!(runtime.unmap_cpu_host_aperture(&mut mapped, 2, 2), Ok(()));
    assert_eq!(read_pte(&mapped, pte_address(2 << 16)), 0);
    assert_eq!(read_pte(&mapped, pte_address(3 << 16)), 0);
    assert_eq!(
        read_pte(&mapped, pte_address(7 << 16)),
        pascal_wddm::bar1_pte_64k(20 << 16).unwrap()
    );
    assert_eq!(
        runtime.unmap_cpu_host_aperture(&mut mapped, 3584, 1),
        Err(StageFError::Bar1(2))
    );
    assert_eq!(
        runtime.unmap_cpu_host_aperture(&mut mapped, 0, 0),
        Err(StageFError::Bar1(2))
    );

    // Unpublish restores the registers and drops the BAR1 plan/owner.
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    assert!(runtime.bar1_plan().is_empty());
    assert_eq!(mapped.read32(0x1704).unwrap(), 0);
    assert_eq!(mapped.read32(0x2254).unwrap(), 0);
    unsafe { mapped.unmap() };
}

#[test]
fn pre_gsp_interrupt_wake_completes_tracked_fence_after_its_release() {
    use nv_win_abi::wddm::PciResourceBar;
    use nv_win_core::gpu::gp102_nonstall::{IrqResult, Routing, MAX_LCE};
    use nv_win_core::gpu::pre_gsp::intr_plan::Rearm;

    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0100_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock register BAR");
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0002_240c, 2);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0ce0, 0x2b);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0012_006c, 2);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0cd0, 7);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0cd4, 5);
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0c80, 0x0020_8001);
    let tables = runtime
        .attach_root(&mut mapped, 0, 0x1234_5000, 512)
        .unwrap();
    let system = runtime.root_for_handle(0).unwrap();
    let pages = PreGspRuntime::channel_pages(&system, tables);
    crate::pascal_mmu::write_root_shim(&mut mapped, system.shim_fb, 0x1234_5000).unwrap();
    crate::pascal_mmu::write_channel(&mut mapped, &pages).unwrap();
    runtime.record_root(true, 0, 0x1234_5000, 512).unwrap();
    runtime.open_submissions(0).unwrap();
    runtime
        .bind_bar1(&mut mapped, 0x5000_0000, 256 << 20)
        .unwrap();

    // Submit one tracked fence; its release has not executed, so it is pending.
    let SubmissionOutcome::Submitted(tracked) = runtime
        .submit_command_atomic(&mut mapped, 0, 0x4000, 16, 21, 1, 0)
        .unwrap()
    else {
        panic!("not issued");
    };
    assert_eq!((tracked.gpfifo_offset, tracked.put), (0, 2));
    assert_eq!(runtime.pending_count(), 1);
    let mut batch = [CompletedFence::EMPTY; 4];
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        0
    );

    // Hardware non-stall interrupt for the graphics engine: the synchronized
    // enable plus top-half decode records a wake and the DPC signals the
    // completion thread event.
    let state = crate::pregsp_intr::State::new();
    unsafe { state.open() };
    let mut ce_bit = [u32::MAX; MAX_LCE];
    ce_bit[0] = 5;
    ce_bit[2] = 7;
    state
        .configure(Routing { gr_bit: 12, ce_bit }, Rearm::Msi)
        .unwrap();
    for offset in [0x40_0124u32, 0x10_440c, 0x10_450c, 0x40_9c24] {
        nv_win_core::gpu::MmioAccess::write32(&mut mapped, offset, 0);
    }
    let mut io = crate::pregsp_intr::RawBar0Io::new(unsafe { crate::pci::RawBar0::of(&mapped) });
    state.arm();
    assert!(state.enable_hw(&mut io));
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x104, 1 << 12);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x40_0120, 2);
    assert_eq!(state.service(&mut io, 0), IrqResult::WakeThread);
    assert_eq!(
        state.counter(crate::pregsp_intr::C_SLOTS),
        1,
        "hardware GR non-stall must decode to the GR slot"
    );
    state.deferred();
    assert_ne!(
        unsafe { crate::nt::KeReadStateEvent(state.wake_event()) },
        0,
        "DPC wake event must be signaled"
    );

    // Woken worker reads the semaphore through PRAMIN; the release executed.
    let pr = |address: u64| 0x0070_0000u32 + (address & 0xffff) as u32;
    nv_win_core::gpu::MmioAccess::write32(
        &mut mapped,
        pr(system.completion_fb + nv_win_core::fifo::pascal_channel::COMPLETION_SEMAPHORE_OFFSET),
        1,
    );
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        1,
        "fence completes after the interrupt wake and the release"
    );
    assert_eq!(batch[0].fence, 21);
    assert_eq!((batch[0].node, batch[0].engine), (1, 0));
    assert!(!batch[0].faulted && batch[0].channel == 0);
    let seq = [batch[0].seq];
    runtime.ack_completions(&seq);
    assert_eq!(runtime.pending_count(), 0);
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        0
    );

    assert!(state.close());
    state.mask_hw(&mut io);
    state.disarm();
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(&mapped, 0x184),
        (1 << 12) | (1 << 5) | (1 << 7)
    );
    assert_eq!(
        nv_win_core::gpu::MmioAccess::read32(&mapped, 0x180),
        (1 << 12) | (1 << 24)
    );
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
}

#[test]
fn gr_owner_retain_and_unpublish_restore_mmu_state_and_release_lease() {
    use nv_win_abi::wddm::PciResourceBar;
    use nv_win_core::gpu::MmioAccess;

    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock BAR");
    MmioAccess::write32(&mut mapped, 0x0002_240c, 2);
    MmioAccess::write32(&mut mapped, 0x0010_0ce0, 0x2b);
    MmioAccess::write32(&mut mapped, 0x0012_006c, 2);
    MmioAccess::write32(&mut mapped, 0x0010_0cd0, 7);
    MmioAccess::write32(&mut mapped, 0x0010_0cd4, 5);

    // Pre-bring-up PMC/hub snapshot for teardown restore.
    MmioAccess::write32(&mut mapped, 0x200, 0x0000_1001);
    let hub = [0x0100_9063u32, 0x0002_0011, 0x0123_4500, 0x0123_6500];
    let copies = [0x0000_0001u32, 0x0002_0011, 0x0123_4500, 0x0123_6500];
    for (index, &reg) in [0x10_0c80u32, 0x10_0cc4, 0x10_0cc8, 0x10_0ccc]
        .iter()
        .enumerate()
    {
        MmioAccess::write32(&mut mapped, reg, hub[index]);
        MmioAccess::write32(&mut mapped, reg + 0x000f_a000, copies[index]);
    }
    let mmu_state = {
        let mut io = crate::gr::GrIo::new(&mut mapped);
        gr_boot::save_mmu_state(&mut io).expect("MMU snapshot")
    };

    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    let gr_plan = GrPlan {
        instance_bytes: 0x1000,
        bundle_offset: 0x1000,
        bundle_bytes: 0x3000,
        pagepool_offset: 0x4000,
        pagepool_bytes: 0x2_0000,
        attrib_offset: 0x2_4000,
        attrib_bytes: 0x20_7c00,
        mmu_write_offset: 0x22c000,
        mmu_read_offset: 0x24c000,
        total_bytes: 0x26c000,
        golden_ctx_bytes: 0x20_0000,
        netlist_bytes: 0,
    };
    let context = gr_boot::GrContextSizes {
        main: 0x11_1800,
        zcull: 0xf_0c00,
        pm: 0xb300,
        preempt: 0x14_0e00,
    };
    let free_before = runtime.owner_free_ranges().to_vec();
    let vram = runtime.allocate_vram(0x473000, 0x1000).unwrap();
    let instance_fb = vram.address();
    assert_eq!(vram.bytes(), 0x473000);
    assert_ne!(runtime.owner_free_ranges(), &free_before[..]);
    runtime
        .retain_gr(gr_plan, vram, mmu_state, context, Topology::EMPTY, 7)
        .unwrap();
    assert!(runtime.gr_owned());
    assert_eq!(runtime.gr_instance_fb(), instance_fb);
    assert_eq!(runtime.gr_main_ctx_fb(), instance_fb + 0x26c000);
    assert_eq!(runtime.gr_table_fb(), instance_fb + 0x46c000);
    assert_eq!(runtime.gr_context(), context);
    assert_eq!(runtime.gr_golden_step(), 7);
    assert_eq!(runtime.gr_table_bytes(), 0x7000);

    // Bring-up mutated GR/FIFO and the hub words; unpublish must quiesce and
    // restore the saved snapshot before dropping the owner.
    MmioAccess::write32(&mut mapped, 0x200, 0x0000_1101);
    for &reg in &[0x10_0c80u32, 0x10_0cc4, 0x10_0cc8, 0x10_0ccc] {
        MmioAccess::write32(&mut mapped, reg, 0xdead_beef);
        MmioAccess::write32(&mut mapped, reg + 0x000f_a000, 0xdead_beef);
    }
    let mutated = 0xdead_beefu32;
    runtime.unpublish(&mut mapped).unwrap();
    assert!(!runtime.gr_owned());
    assert!(runtime.is_empty());
    assert_eq!(MmioAccess::read32(&mapped, 0x200), 0x0000_1001);
    assert_eq!(
        MmioAccess::read32(&mapped, 0x10_0c80),
        (mutated & !0x1800) | (hub[0] & 0x1800)
    );
    assert_eq!(
        MmioAccess::read32(&mapped, 0x10_0cc4),
        (mutated & !0x0006_0000) | (hub[1] & 0x0006_0000)
    );
    assert_eq!(MmioAccess::read32(&mapped, 0x10_0cc8), hub[2]);
    assert_eq!(MmioAccess::read32(&mapped, 0x10_0ccc), hub[3]);
    for (index, &reg) in [0x10_0c80u32, 0x10_0cc4, 0x10_0cc8, 0x10_0ccc]
        .iter()
        .enumerate()
    {
        assert_eq!(
            MmioAccess::read32(&mapped, reg + 0x000f_a000),
            copies[index]
        );
    }
    unsafe { mapped.unmap() };
}

#[test]
fn gr_owner_retain_rejects_bad_lease_without_changing_ownership() {
    use nv_win_abi::wddm::PciResourceBar;
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock BAR");
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0002_240c, 2);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0ce0, 0x2b);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0012_006c, 2);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0cd0, 7);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0cd4, 5);
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    let free_before = runtime.owner_free_ranges().to_vec();
    let vram = runtime.allocate_vram(0x1000, 0x1000).unwrap();
    let gr_plan = GrPlan {
        total_bytes: 0x26c000,
        ..GrPlan::EMPTY
    };
    assert_eq!(
        runtime.retain_gr(
            gr_plan,
            vram,
            gr_boot::MmuState::EMPTY,
            gr_boot::GrContextSizes::EMPTY,
            Topology::EMPTY,
            0
        ),
        Err(StageFError::Reserve)
    );
    assert!(!runtime.gr_owned());
    assert_eq!(runtime.owner_free_ranges(), &free_before[..]);
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
}

#[test]
fn gr_owned_channel_clones_maps_and_releases_its_main_context() {
    use nv_win_abi::wddm::PciResourceBar;
    use nv_win_core::gpu::MmioAccess;
    use nv_win_core::mmu::pascal_wddm;

    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock BAR");
    MmioAccess::write32(&mut mapped, 0x0002_240c, 2);
    MmioAccess::write32(&mut mapped, 0x0010_0ce0, 0x2b);
    MmioAccess::write32(&mut mapped, 0x0012_006c, 2);
    MmioAccess::write32(&mut mapped, 0x0010_0cd0, 7);
    MmioAccess::write32(&mut mapped, 0x0010_0cd4, 5);
    MmioAccess::write32(&mut mapped, 0x200, 0x0000_1001);
    let hub = [0x0100_9063u32, 0x0002_0011, 0x0123_4500, 0x0123_6500];
    let copies = [0x0000_0001u32, 0x0002_0011, 0x0123_4500, 0x0123_6500];
    for (index, &reg) in [0x10_0c80u32, 0x10_0cc4, 0x10_0cc8, 0x10_0ccc]
        .iter()
        .enumerate()
    {
        MmioAccess::write32(&mut mapped, reg, hub[index]);
        MmioAccess::write32(&mut mapped, reg + 0x000f_a000, copies[index]);
    }
    let mmu_state = {
        let mut io = crate::gr::GrIo::new(&mut mapped);
        gr_boot::save_mmu_state(&mut io).expect("MMU snapshot")
    };
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    let gr_plan = GrPlan {
        instance_bytes: 0x1000,
        bundle_offset: 0x1000,
        bundle_bytes: 0x3000,
        pagepool_offset: 0x4000,
        pagepool_bytes: 0x2_0000,
        attrib_offset: 0x2_4000,
        attrib_bytes: 0x20_7c00,
        mmu_write_offset: 0x22c000,
        mmu_read_offset: 0x24c000,
        total_bytes: 0x26c000,
        golden_ctx_bytes: 0x20_0000,
        netlist_bytes: 0,
    };
    let context = gr_boot::GrContextSizes {
        main: 0x2000,
        zcull: 0x1000,
        pm: 0x1000,
        preempt: 0x1000,
    };
    let vram = runtime.allocate_vram(0x473000, 0x1000).unwrap();
    runtime
        .retain_gr(gr_plan, vram, mmu_state, context, Topology::EMPTY, 7)
        .unwrap();
    let after_gr = runtime.owner_free_ranges().to_vec();
    let golden_fb = runtime.gr_main_ctx_fb();
    assert_eq!(golden_fb, runtime.gr_instance_fb() + 0x26c000);

    // First context allocates a per-channel MAIN context lease and installs
    // its private GR mapping through the shared root table set.
    let slot0 = runtime.ensure_channel(false, 0x42).unwrap();
    assert_eq!(slot0.channel, 1);
    assert_eq!(slot0.gr_ctx_bytes, 0x2000);
    assert_eq!(slot0.gr_ctx_va, pascal_wddm::gr_ctx_va(1).unwrap());
    let tables0 = runtime
        .attach_root(&mut mapped, 0x42, 0x1234_5000, 512)
        .unwrap();
    let slot0 = runtime.root_for_handle(0x42).unwrap();
    assert!(slot0.gr_ctx_ready);
    let table0 = runtime
        .root_tables()
        .iter()
        .find(|table| table.used && table.root_pa == 0x1234_5000)
        .copied()
        .unwrap();
    assert_ne!(table0.gr_tables_fb, 0);
    let aux0 = table0.gr_tables_fb;
    let pr = |address: u64| 0x0070_0000u32 + (address & 0xffff) as u32;
    // Instance binding writes WFI pointer and RAMFC GR target.
    crate::pascal_mmu::write_channel(&mut mapped, &PreGspRuntime::channel_pages(&slot0, tables0))
        .unwrap();
    crate::pascal_mmu::write_gr_channel_binding(&mut mapped, slot0.instance_fb, slot0.gr_ctx_va)
        .unwrap();
    let (lo, hi) = gr_ctx::wfi_ptr(slot0.gr_ctx_va).unwrap();
    assert_eq!(
        MmioAccess::read32(&mapped, pr(slot0.instance_fb + 0x210)),
        lo
    );
    assert_eq!(
        MmioAccess::read32(&mapped, pr(slot0.instance_fb + 0x214)),
        hi
    );
    assert_eq!(
        MmioAccess::read32(&mapped, pr(slot0.instance_fb + 0xac)),
        gr_ctx::RAMFC_GR_VALID
    );

    // A second context on the same WDDM root shares the root/aux table block
    // and gets its own context lease.
    let slot1 = runtime.ensure_channel(false, 0x43).unwrap();
    assert_eq!(slot1.channel, 2);
    assert_eq!(slot1.gr_ctx_bytes, 0x2000);
    assert_eq!(
        runtime
            .attach_root(&mut mapped, 0x43, 0x1234_5000, 512)
            .unwrap(),
        tables0
    );
    let slot1 = runtime.root_for_handle(0x43).unwrap();
    assert!(slot1.gr_ctx_ready);
    assert_ne!(slot1.gr_ctx_fb, slot0.gr_ctx_fb);
    let table0 = runtime
        .root_tables()
        .iter()
        .find(|table| table.used && table.root_pa == 0x1234_5000)
        .copied()
        .unwrap();
    assert_eq!(table0.users, 2);
    assert_eq!(table0.gr_tables_fb, aux0);

    // Releasing the second context returns its MAIN context lease; the shared
    // root/aux table block stays for the first context.
    runtime.release_root(&mut mapped, 0x43).unwrap();
    assert!(runtime.root_for_handle(0x43).is_none());
    let table0 = runtime
        .root_tables()
        .iter()
        .find(|table| table.used && table.root_pa == 0x1234_5000)
        .copied()
        .unwrap();
    assert_eq!(table0.users, 1);

    // Releasing the last context retires the table set and returns the first
    // context lease; the retired table pages stay held until unpublish.
    runtime.release_root(&mut mapped, 0x42).unwrap();
    assert!(runtime
        .root_tables()
        .iter()
        .all(|table| !table.used || table.retired));
    // The retired table/aux pages remain held; the channel MAIN lease returned.
    assert_ne!(runtime.owner_free_ranges(), &after_gr[..]);
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    unsafe { mapped.unmap() };
}

#[test]
fn flush_tlb_root_prefers_attached_channel_pdbs_and_falls_back_globally() {
    use nv_win_abi::wddm::PciResourceBar;
    use nv_win_abi::NvStatus;

    struct TlbTrace {
        ctrl: u32,
        pdb: u32,
        upper: u32,
        pdbs: [u32; 8],
        triggers: [u32; 8],
        count: usize,
    }
    impl TlbTrace {
        fn ready() -> Self {
            Self {
                ctrl: 0x0020_8001,
                pdb: 0,
                upper: 0,
                pdbs: [0; 8],
                triggers: [0; 8],
                count: 0,
            }
        }
        fn reset(&mut self) {
            self.ctrl = 0x0020_8001;
            self.pdb = 0;
            self.upper = 0;
            self.count = 0;
        }
    }
    impl nv_win_core::gpu::MmioAccess for TlbTrace {
        fn read32(&self, offset: u32) -> u32 {
            match offset {
                0x0010_0c80 => self.ctrl,
                // Bus-flush poll completes immediately on the host mock.
                0x0007_0000 => 0,
                _ => 0,
            }
        }
        fn write32(&mut self, offset: u32, value: u32) {
            match offset {
                0x0010_0cb8 => self.pdb = value,
                0x0010_0cec => self.upper = value,
                0x0010_0cbc => {
                    if self.count < self.pdbs.len() {
                        self.pdbs[self.count] = self.pdb;
                        self.triggers[self.count] = value;
                        self.count += 1;
                    }
                }
                _ => {}
            }
        }
    }

    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock BAR");
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0002_240c, 2);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0ce0, 0x2b);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0012_006c, 2);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0cd0, 7);
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, 0x0010_0cd4, 5);
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();

    let a = runtime.ensure_channel(false, 0x42).unwrap();
    let b = runtime.ensure_channel(false, 0x43).unwrap();
    let c = runtime.ensure_channel(false, 0x44).unwrap();
    assert_eq!((a.channel, b.channel, c.channel), (1, 2, 3));
    runtime
        .attach_root(&mut mapped, 0x42, 0x1234_5000, 512)
        .unwrap();
    runtime
        .attach_root(&mut mapped, 0x43, 0x1234_5000, 512)
        .unwrap();
    runtime
        .attach_root(&mut mapped, 0x44, 0x2222_2000, 512)
        .unwrap();
    let shim_a = runtime.root_for_handle(0x42).unwrap().shim_fb;
    let shim_b = runtime.root_for_handle(0x43).unwrap().shim_fb;
    let shim_c = runtime.root_for_handle(0x44).unwrap().shim_fb;

    // Two channels sharing a WDDM root have distinct PDE3 shims and both are
    // selected; another root selects only its own channel shim.
    let (pdbs, count) = runtime.root_flush_pdbs(0x1234_5000);
    assert_eq!(count, 2);
    assert_eq!(pdbs[..2], [shim_a, shim_b]);
    let (pdbs, count) = runtime.root_flush_pdbs(0x2222_2000);
    assert_eq!(count, 1);
    assert_eq!(pdbs[0], shim_c);
    assert_eq!(runtime.root_flush_pdbs(0).1, 0);
    assert_eq!(runtime.root_flush_pdbs(0x1234_5001).1, 0);
    assert_eq!(runtime.root_flush_pdbs(0x9999_0000).1, 0);

    let mut trace = TlbTrace::ready();
    runtime
        .flush_tlb_root(&mut trace, 0x1234_5000, 0x10000, 0x1ffff)
        .unwrap();
    assert_eq!(trace.count, 2);
    assert_eq!(trace.triggers[..2], [0x8000_00c1, 0x8000_00c1]);
    assert_eq!(
        trace.pdbs[..2],
        [((shim_a >> 12) as u32) << 4, ((shim_b >> 12) as u32) << 4]
    );
    assert_eq!(trace.upper, 0);

    // Pascal GMMU v2 has no per-VA range trigger: any range (including the
    // zero/global form) is served by the same per-PDB all-VA invalidate.
    trace.reset();
    runtime
        .flush_tlb_root(&mut trace, 0x2222_2000, 0, 0)
        .unwrap();
    assert_eq!(trace.count, 1);
    assert_eq!(trace.pdbs[0], ((shim_c >> 12) as u32) << 4);
    assert_eq!(trace.triggers[0], 0x8000_00c1);

    // A root with no attached channel falls back to the global invalidate.
    trace.reset();
    runtime
        .flush_tlb_root(&mut trace, 0x9999_0000, 0x1_0000_0000, 0x1_00ff_ffff)
        .unwrap();
    assert_eq!(trace.count, 1);
    assert_eq!(trace.pdbs[0], 0);
    assert_eq!(trace.upper, 0);
    assert_eq!(trace.triggers[0], 0x8000_0003);

    // No PRI FIFO space propagates NV_ERR_INVALID_STATE before any trigger.
    trace.reset();
    trace.ctrl = 0;
    assert_eq!(
        runtime.flush_tlb_root(&mut trace, 0x1234_5000, 0x10000, 0x1ffff),
        Err(NvStatus(0x40))
    );
    assert_eq!(trace.count, 0);

    runtime.unpublish(&mut mapped).unwrap();
    trace.reset();
    assert_eq!(
        runtime.flush_tlb_root(&mut trace, 0x1234_5000, 0x10000, 0x1ffff),
        Err(NvStatus(0x40))
    );
    assert_eq!(trace.count, 0);
    unsafe { mapped.unmap() };
}

fn published_runtime(bar_size: u64) -> (PreGspRuntime, MappedBar0) {
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: bar_size,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock register BAR");
    mapped.write32(0x0002_240c, 2).unwrap();
    mapped.write32(0x0010_0ce0, 0x2b).unwrap();
    mapped.write32(0x0012_006c, 2).unwrap();
    mapped.write32(0x0010_0cd0, 7).unwrap();
    mapped.write32(0x0010_0cd4, 5).unwrap();
    let (plan, owner) = PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
    )
    .expect("posted 4 GiB card plans publication");
    let mut runtime = PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    mapped.write32(0x0010_0c80, 0x0020_8001).unwrap();
    (runtime, mapped)
}

fn runtime_with_bound_system_channel(root_pa: u64) -> (PreGspRuntime, MappedBar0) {
    let (mut runtime, mut mapped) = published_runtime(0x0100_0000);
    let tables = runtime.attach_root(&mut mapped, 0, root_pa, 512).unwrap();
    let system = runtime.root_for_handle(0).unwrap();
    let pages = PreGspRuntime::channel_pages(&system, tables);
    crate::pascal_mmu::write_root_shim(&mut mapped, system.shim_fb, root_pa).unwrap();
    crate::pascal_mmu::write_channel(&mut mapped, &pages).unwrap();
    runtime.record_root(true, 0, root_pa, 512).unwrap();
    runtime
        .bind_bar1(&mut mapped, 0x5000_0000, 256 << 20)
        .unwrap();
    (runtime, mapped)
}

#[test]
fn release_payloads_wrap_through_zero_without_using_all_ones() {
    use nv_win_core::fifo::pascal_channel::{self, COMPLETION_SEMAPHORE_OFFSET};
    let (mut runtime, mut mapped) = runtime_with_bound_system_channel(0x1234_5000);
    runtime.open_submissions(0).unwrap();
    let pr = |address: u64| 0x0070_0000u32 + (address & 0xffff) as u32;
    let page = runtime.root_for_handle(0).unwrap().completion_fb;
    let semaphore = pr(page + COMPLETION_SEMAPHORE_OFFSET);
    // The channel is two releases before the payload wraps.
    runtime.roots[0].issued = u32::MAX - 2;
    nv_win_core::gpu::MmioAccess::write32(&mut mapped, semaphore, u32::MAX - 2);
    let payloads = [u32::MAX - 1, 0, 1];
    for (fence, payload) in (31..).zip(payloads) {
        assert!(matches!(
            runtime.submit_command_atomic(&mut mapped, 0, 0x4000, 16, fence, 1, 0),
            Ok(SubmissionOutcome::Submitted(_))
        ));
        // Word 10 of the release segment is its payload.
        let segment = page + u64::from(payload % pascal_channel::RELEASE_SLOTS) * 48;
        assert_eq!(
            nv_win_core::gpu::MmioAccess::read32(&mapped, pr(segment + 40)),
            payload
        );
    }
    let mut batch = [CompletedFence::EMPTY; 4];
    assert_eq!(
        runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
        0
    );
    for (fence, payload) in (31..).zip(payloads) {
        nv_win_core::gpu::MmioAccess::write32(&mut mapped, semaphore, payload);
        assert_eq!(
            runtime.poll_completions(&mut mapped, &mut batch).unwrap(),
            1
        );
        assert_eq!(batch[0].fence, fence);
        runtime.ack_completions(&[batch[0].seq]);
    }
    assert_eq!(runtime.pending_count(), 0);
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
}

#[test]
fn unpublish_retains_gpu_memory_when_a_channel_cannot_stop_and_retries() {
    use nv_win_core::gpu::MmioAccess;
    let (mut runtime, mut mapped) = runtime_with_bound_system_channel(0x1234_5000);
    let owner_bytes = runtime.owner_bytes();
    let owner_ranges = runtime.owner_free_ranges().to_vec();
    let slot = runtime.root_for_handle(0).unwrap();
    let shim = slot.shim_fb;

    // The runlist update never leaves the pending state, so the bound
    // channel cannot be proved off and teardown must hold every resource.
    MmioAccess::write32(&mut mapped, 0x2284, 0x0010_0000);
    assert_eq!(runtime.unpublish(&mut mapped), Err(StageFError::Runlist(3)));
    assert!(runtime.published);
    assert_eq!(runtime.owner_bytes(), owner_bytes);
    assert_eq!(runtime.owner_free_ranges(), &owner_ranges[..]);
    assert_eq!(runtime.owner_bytes(), owner_bytes);
    assert!(runtime.bar1_bound());
    assert!(runtime.bar1_window_word(0).is_some());
    assert_eq!(runtime.root_shim(true, 0), Some(shim));
    let held = runtime.root_for_handle(0).unwrap();
    assert!(held.used && held.bound);

    // Clearing the condition allows the retry to complete and release.
    MmioAccess::write32(&mut mapped, 0x2284, 0);
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    assert_eq!(runtime.owner_bytes(), 0);
    assert!(!runtime.bar1_bound());
    assert_eq!(MmioAccess::read32(&mapped, 0x0080_0008), 0);
    assert_eq!(MmioAccess::read32(&mapped, 0x1704), 0);
    assert_eq!(MmioAccess::read32(&mapped, 0x2254), 0);
    unsafe { mapped.unmap() };
}

#[test]
fn unpublish_refuses_a_busy_ccsr_channel_and_surprise_removal_abandons() {
    use nv_win_core::gpu::MmioAccess;
    let (mut runtime, mut mapped) = runtime_with_bound_system_channel(0x1234_5000);
    let owner_ranges = runtime.owner_free_ranges().to_vec();
    // System channel 0 CCSR status: busy/loaded in state 1.
    MmioAccess::write32(&mut mapped, 0x0080_0004, 0x1100_0001);
    assert_eq!(runtime.unpublish(&mut mapped), Err(StageFError::Root(6)));
    assert!(runtime.published);
    assert_eq!(runtime.owner_free_ranges(), &owner_ranges[..]);
    assert!(runtime.bar1_bound());
    let slot = runtime.root_for_handle(0).unwrap();
    assert!(slot.used && slot.bound && !slot.enabled && !slot.accepting);

    // Surprise removal has no hardware to stop: abandon software state without
    // consulting the busy CCSR status.
    runtime.abandon_after_surprise_removal();
    assert!(runtime.is_empty());
    assert_eq!(runtime.owner_bytes(), 0);
    assert!(!runtime.bar1_bound());
    unsafe { mapped.unmap() };
}

#[test]
fn root_moves_never_touch_old_wddm_roots_and_reuse_fresh_tables() {
    crate::host::keep_io_pages();
    let (mut runtime, mut mapped) = published_runtime(0x0100_0000);
    runtime.ensure_channel(false, 0x42).unwrap();
    let first_table = runtime
        .attach_root(&mut mapped, 0x42, 0x1111_1000, 512)
        .unwrap();
    let first_pde = crate::host::io_page_word(0x1111_1000, 3);
    assert_ne!(first_pde, 0);

    // Simulate VidMm freeing/reusing the old root page after the callback.
    let old_root =
        unsafe { crate::nt::MmMapIoSpaceEx(0x1111_1000, 0x1000, crate::nt::PAGE_READWRITE) };
    assert!(!old_root.is_null());
    unsafe {
        old_root
            .cast::<u64>()
            .add(3)
            .write_volatile(0xdead_beef_dead_beef);
        old_root
            .cast::<u64>()
            .add(5)
            .write_volatile(0xfeed_face_feed_face);
    }
    unsafe { crate::nt::MmUnmapIoSpace(old_root, 0x1000) };

    // Move to a different root. The old physical page is neither mapped nor
    // written, and the old table set is retired instead of freed/reused.
    let second_table = runtime
        .attach_root(&mut mapped, 0x42, 0x2222_2000, 512)
        .unwrap();
    assert_ne!(second_table, first_table);
    assert_eq!(
        crate::host::io_page_word(0x1111_1000, 3),
        0xdead_beef_dead_beef
    );
    assert_eq!(
        crate::host::io_page_word(0x1111_1000, 5),
        0xfeed_face_feed_face
    );
    assert_ne!(crate::host::io_page_word(0x2222_2000, 3), 0);
    assert_eq!(runtime.root_entry_for_pa(0x1111_1000), None);
    assert_eq!(
        runtime.root_entry_for_pa(0x2222_2000),
        Some(crate::host::io_page_word(0x2222_2000, 3))
    );
    let first = runtime
        .root_tables()
        .iter()
        .find(|table| table.tables_fb == first_table)
        .copied()
        .unwrap();
    assert!(first.used && first.retired && first.users == 0 && first.live_users == 0);

    // Reuse of that physical root address for a new allocation must allocate a
    // fresh table set, never match or rewrite the retired one.
    let third_table = runtime
        .attach_root(&mut mapped, 0x42, 0x1111_1000, 512)
        .unwrap();
    assert_ne!(third_table, first_table);
    let third_pde = crate::host::io_page_word(0x1111_1000, 3);
    assert_ne!(third_pde, 0);
    assert_ne!(third_pde, first_pde);
    assert_eq!(runtime.root_entry_for_pa(0x1111_1000), Some(third_pde));

    // Releasing the context never maps/clears the WDDM root either; its
    // retired table pages remain owned until unpublish drops the owner.
    runtime.release_root(&mut mapped, 0x42).unwrap().unwrap();
    assert_eq!(crate::host::io_page_word(0x1111_1000, 3), third_pde);
    assert_eq!(runtime.root_entry_for_pa(0x1111_1000), None);
    assert!(runtime
        .root_tables()
        .iter()
        .all(|table| !table.used || table.retired));
    assert!(runtime
        .root_tables()
        .iter()
        .any(|table| { table.used && table.retired && table.tables_fb == first_table }));
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    unsafe { mapped.unmap() };
}

#[test]
fn root_attach_mapping_failure_leaves_the_existing_root_and_table_intact() {
    let (mut runtime, mut mapped) = published_runtime(0x0100_0000);
    runtime.ensure_channel(false, 0x42).unwrap();
    let first = runtime
        .attach_root(&mut mapped, 0x42, 0x1111_1000, 512)
        .unwrap();
    let before = runtime.root_for_handle(0x42).unwrap();
    let ranges = runtime.owner_free_ranges().to_vec();
    let entries_before = runtime
        .root_tables()
        .iter()
        .filter(|table| table.used)
        .count();

    // RootPage::map fails: the old root/table and slot remain untouched.
    crate::host::fail_next_allocation();
    assert_eq!(
        runtime.attach_root(&mut mapped, 0x42, 0x2222_2000, 512),
        Err(StageFError::Root(5))
    );
    let after = runtime.root_for_handle(0x42).unwrap();
    assert_eq!(after.root_pa, 0x1111_1000);
    assert_eq!(after.tables_fb, first);
    assert_eq!(before, after);
    assert_eq!(runtime.owner_free_ranges(), &ranges[..]);
    assert_eq!(
        runtime
            .root_tables()
            .iter()
            .filter(|table| table.used)
            .count(),
        entries_before
    );
    assert!(runtime.root_entry_for_pa(0x1111_1000).is_some());
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
}

/// The retained slot of a destroyed context; no handle lookup reaches it.
fn quarantined(runtime: &PreGspRuntime, handle: u32) -> RootSlot {
    *runtime
        .roots()
        .iter()
        .find(|slot| slot.orphaned && slot.handle == handle)
        .unwrap()
}

#[test]
fn quarantined_channel_root_is_not_reused_for_a_reused_physical_address() {
    crate::host::keep_io_pages();
    let (mut runtime, mut mapped) = published_runtime(0x0100_0000);
    runtime.ensure_channel(false, 0x42).unwrap();
    let old_table = runtime
        .attach_root(&mut mapped, 0x42, 0x1111_1000, 512)
        .unwrap();
    runtime.record_root(false, 0x42, 0x1111_1000, 512).unwrap();
    let old_pde = crate::host::io_page_word(0x1111_1000, 3);

    // DestroyContext could not stop the channel: keep the slot but retire its
    // root ownership so a new allocation at the same PA installs a new table.
    runtime.quarantine_channel(0x42);
    assert_eq!(runtime.root_for_handle(0x42), None);
    let orphaned = quarantined(&runtime, 0x42);
    assert!(orphaned.used && orphaned.bound && !orphaned.enabled);
    assert_eq!(runtime.root_entry_for_pa(0x1111_1000), None);
    let table = runtime
        .root_tables()
        .iter()
        .find(|table| table.tables_fb == old_table)
        .copied()
        .unwrap();
    assert!(table.used && table.retired && table.users == 1 && table.live_users == 0);

    runtime.ensure_channel(false, 0x43).unwrap();
    let new_table = runtime
        .attach_root(&mut mapped, 0x43, 0x1111_1000, 512)
        .unwrap();
    assert_ne!(new_table, old_table);
    let new_pde = crate::host::io_page_word(0x1111_1000, 3);
    assert_ne!(new_pde, 0);
    assert_ne!(new_pde, old_pde);
    assert_eq!(runtime.root_entry_for_pa(0x1111_1000), Some(new_pde));
    // The orphaned slot's pages and table are still held.
    assert_eq!(quarantined(&runtime, 0x42), orphaned);
    // A context that is given the same handle value gets its own slot.
    let reused = runtime.ensure_channel(false, 0x42).unwrap();
    assert_ne!(reused.channel, orphaned.channel);
    assert_ne!(reused.shim_fb, orphaned.shim_fb);
    assert_eq!(quarantined(&runtime, 0x42), orphaned);
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    unsafe { mapped.unmap() };
}

#[test]
fn gpfifo_ring_wraparound_preserves_entries_and_rejects_full_ring() {
    use nv_win_core::fifo::pascal_channel;
    use nv_win_core::gpu::MmioAccess;
    let (mut runtime, mut mapped) = runtime_with_bound_system_channel(0x1234_5000);
    runtime.open_submissions(0).unwrap();
    let pr = |address: u64| 0x0070_0000u32 + (address & 0xffff) as u32;
    let system = runtime.root_for_handle(0).unwrap();
    // Two GPFIFO entries per submission (DMA buffer and its release). With
    // put=510 and GP_GET=1 exactly two slots are free, so one submission fits
    // across the ring end and the next is refused as a full ring.
    runtime.roots[0].put = 510;
    MmioAccess::write32(&mut mapped, pr(system.userd_fb + 0x88), 1);
    let wrapped = runtime
        .submit_gpfifo(&mut mapped, 0, 0x1000, 16, false)
        .unwrap();
    assert_eq!(
        wrapped.gpfifo_offset,
        510 * pascal_channel::GPFIFO_ENTRY_BYTES
    );
    assert_eq!(wrapped.put, 0);
    assert_eq!(
        runtime.submit_gpfifo(&mut mapped, 0, 0x2000, 16, false),
        Err(StageFError::Submit(2))
    );
    // After GP_GET wraps to 0, slots 0 and 1 are usable again.
    MmioAccess::write32(&mut mapped, pr(system.userd_fb + 0x88), 0);
    let next = runtime
        .submit_gpfifo(&mut mapped, 0, 0x2000, 16, false)
        .unwrap();
    assert_eq!(next.gpfifo_offset, 0);
    assert_eq!(next.put, 2);
    let gpfifo_pramin = 0x0070_0000 + (system.gpfifo_fb & 0xffff) as u32;
    assert_eq!(MmioAccess::read32(&mapped, gpfifo_pramin + 510 * 8), 0x1000);
    assert_eq!(MmioAccess::read32(&mapped, gpfifo_pramin), 0x2000);
    let completion_va =
        nv_win_core::mmu::pascal_wddm::channel_completion_va(system.channel).unwrap();
    assert_eq!(
        MmioAccess::read32(&mapped, gpfifo_pramin + 511 * 8),
        (completion_va + u64::from(pascal_channel::RELEASE_BYTES)) as u32
    );
    assert_eq!(
        MmioAccess::read32(&mapped, gpfifo_pramin + 8),
        (completion_va + 2 * u64::from(pascal_channel::RELEASE_BYTES)) as u32
    );
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
}

#[test]
fn unpublish_retains_outstanding_hardware_fence_until_channel_stops() {
    use nv_win_core::gpu::MmioAccess;
    let (mut runtime, mut mapped) = runtime_with_bound_system_channel(0x1234_5000);
    runtime.open_submissions(0).unwrap();
    assert!(matches!(
        runtime.submit_command_atomic(&mut mapped, 0, 0x4000, 16, 11, 3, 0),
        Ok(SubmissionOutcome::Submitted(_))
    ));
    let free = runtime.owner_free_ranges().to_vec();
    // The channel is busy, so teardown cannot prove hardware references are
    // gone: memory, binding and the pending hardware fence are retained.
    MmioAccess::write32(&mut mapped, 0x0080_0004, 0x1100_0001);
    assert_eq!(runtime.unpublish(&mut mapped), Err(StageFError::Root(6)));
    assert!(runtime.published);
    assert_eq!(runtime.pending_count(), 1);
    assert_eq!(runtime.owner_free_ranges(), &free[..]);
    assert!(runtime.root_for_handle(0).unwrap().bound);
    // Once the channel stops, teardown completes and drops the record.
    MmioAccess::write32(&mut mapped, 0x0080_0004, 0);
    runtime.unpublish(&mut mapped).unwrap();
    assert!(runtime.is_empty());
    assert_eq!(runtime.pending_count(), 0);
    unsafe { mapped.unmap() };
}

#[test]
fn completion_records_are_ordered_unique_and_never_overwritten() {
    let (mut runtime, mut mapped) = published_runtime(0x0100_0000);
    // Sequence numbers wrap inside this run.
    runtime.next_seq = u32::MAX - 100;
    let node_of = |fence: u32| if fence.is_multiple_of(3) { 1 } else { 3 };
    for fence in 0..PRE_GSP_RECORDS as u32 {
        runtime
            .submit_failed_command(fence, node_of(fence), 0)
            .unwrap();
    }
    // Full: refused with no trace, and no existing record is replaced.
    assert_eq!(
        runtime.submit_failed_command(9999, 3, 0),
        Err(StageFError::Submit(6))
    );
    assert!(matches!(
        runtime.submit_command_atomic(&mut mapped, 0, 0, 0, 9999, 3, 0),
        Err(StageFError::Submit(6))
    ));
    // A node or engine that does not exist has no fence order to join.
    assert_eq!(
        runtime.submit_failed_command(1, SCHEDULER_NODES, 0),
        Err(StageFError::Submit(3))
    );

    let mut out = [CompletedFence::EMPTY; 7];
    let mut fences = std::vec::Vec::new();
    loop {
        let found = runtime.poll_completions(&mut mapped, &mut out).unwrap();
        if found == 0 {
            break;
        }
        // Unacknowledged records are reported again, unchanged.
        let mut again = [CompletedFence::EMPTY; 7];
        assert_eq!(
            runtime.poll_completions(&mut mapped, &mut again).unwrap(),
            found
        );
        assert_eq!(out[..found], again[..found]);
        let seqs: std::vec::Vec<u32> = out[..found].iter().map(|done| done.seq).collect();
        for done in &out[..found] {
            assert!(done.faulted && done.node == node_of(done.fence));
            fences.push(done.fence);
        }
        runtime.ack_completions(&seqs);
    }
    assert_eq!(
        fences,
        (0..PRE_GSP_RECORDS as u32).collect::<std::vec::Vec<_>>()
    );
    assert_eq!(runtime.pending_count(), 0);
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
}

#[test]
fn advance_fence_orders_across_u32_wraparound() {
    use core::sync::atomic::{AtomicU32, Ordering};
    // A first completion near u32::MAX is accepted from the initial zero.
    let fresh = AtomicU32::new(0);
    crate::stage_f::advance_fence(&fresh, 0xffff_fffe);
    assert_eq!(fresh.load(Ordering::Acquire), 0xffff_fffe);
    let cell = AtomicU32::new(0xffff_fffe);
    crate::stage_f::advance_fence(&cell, 0xffff_ffff);
    assert_eq!(cell.load(Ordering::Acquire), 0xffff_ffff);
    crate::stage_f::advance_fence(&cell, 0);
    assert_eq!(cell.load(Ordering::Acquire), 0);
    crate::stage_f::advance_fence(&cell, 1);
    assert_eq!(cell.load(Ordering::Acquire), 1);
    // Older fence values, including ones just below the wrap point, never
    // move the cursor backwards.
    crate::stage_f::advance_fence(&cell, 0xffff_ffff);
    assert_eq!(cell.load(Ordering::Acquire), 1);
    crate::stage_f::advance_fence(&cell, 1);
    assert_eq!(cell.load(Ordering::Acquire), 1);
    crate::stage_f::advance_fence(&cell, 2);
    assert_eq!(cell.load(Ordering::Acquire), 2);
}
