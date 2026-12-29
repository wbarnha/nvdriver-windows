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
    assert_eq!(runtime, PreGspRuntime::EMPTY);
    assert!(!runtime.published);
    runtime.activate(plan);
    assert!(runtime.published);
    assert_eq!(runtime.plan, plan);
    runtime.unpublish();
    assert_eq!(runtime, PreGspRuntime::EMPTY);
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
