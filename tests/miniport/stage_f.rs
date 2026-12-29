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
    )
    .unwrap();
    assert_eq!(plan.memory.fb_bytes, 4 << 30);
    assert_eq!(plan.memory.reserved_bytes, 256 << 20);
    assert_eq!(plan.memory.windows_local_upper_bound, 3840 << 20);
    assert_eq!(plan.segments.local_bytes, 3840 << 20);
    assert_eq!(plan.segments.aperture_bytes, 8 << 30);
    assert_eq!(plan.segments.host_aperture, host);
    assert_eq!(plan.system_memory_bytes, 16 << 30);

    assert_eq!(
        PreGspRuntime::plan_from_probe(&probe(0x2b, 0), 256 << 20, 0, None, 0),
        Err(StageFError::NotPosted)
    );
    assert_eq!(
        PreGspRuntime::plan_from_probe(&probe(u32::MAX, 2), 256 << 20, 0, None, 0),
        Err(StageFError::Plan(wddm_plan::Error::VramUnknown))
    );
    assert_eq!(
        PreGspRuntime::plan_from_probe(&p, 0, 0, None, 0),
        Err(StageFError::Plan(wddm_plan::Error::Bar1Missing))
    );
    assert_eq!(
        PreGspRuntime::plan_from_probe(&p, 256 << 20, 0, None, 8 << 30),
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
        runtime.activate(plan, FbOwner::empty()),
        Err(StageFError::NotPublished)
    );
    assert!(runtime.is_empty());
    runtime.unpublish();
    assert!(runtime.is_empty());
}

#[test]
fn activate_retains_owner_and_reserves_only_the_driver_vram_window() {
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
    runtime.activate(plan, owner).unwrap();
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
    for page in [system.gpfifo_fb, system.userd_fb] {
        assert!(page >= local && page + 4096 <= 4 << 30);
        assert_eq!(page & 0xfff, 0);
    }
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
    let released = runtime.release_root(7).unwrap().unwrap();
    assert_eq!(released.channel, 1);
    assert_eq!(released.instance_fb, process.instance_fb);
    assert_eq!(runtime.owner_free_ranges(), &after_pages[..]);
    assert!(runtime.root_shim(false, 7).is_none());
    assert_eq!(runtime.release_root(7).unwrap(), None);
    // The freed channel slot is reused without growing the table.
    let reused = runtime.ensure_channel(false, 8).unwrap();
    assert_eq!(reused.channel, 1);
    assert!(runtime.owner_free_ranges().len() <= 2);
    runtime.release_root(8).unwrap();
    assert_eq!(runtime.owner_free_ranges(), &after_pages[..]);

    // A lease larger than the 256 MiB driver window would start below
    // local_bytes; it must be refused and returned to the heap.
    let before_fail = runtime.owner_free_ranges().to_vec();
    assert!(matches!(
        runtime.allocate_vram(256 << 20, 0x1000),
        Err(StageFError::Reserve)
    ));
    assert_eq!(runtime.owner_free_ranges(), &before_fail[..]);

    runtime.unpublish();
    assert!(runtime.is_empty());
    assert!(runtime.root_shim(true, 0).is_none());
    assert_eq!(runtime.owner_bytes(), 0);

    // Without a reserved window every driver lease is outside the driver
    // region, so activation fails closed and leaves the runtime empty.
    let (no_reserve, owner) =
        PreGspRuntime::prepare_owned(&mut mapped, 256 << 20, 16 << 30, None, 0).unwrap();
    assert_eq!(no_reserve.segments.local_bytes, 4 << 30);
    let mut rejected = PreGspRuntime::default();
    assert_eq!(
        rejected.activate(no_reserve, owner),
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
