//! Host-mock tests for the kernel Stage C adapters: BAR0 RegisterIo, aligned
//! non-paged DMA buffers, and read-only Stage C preparation from the staged
//! container. No device or real BAR is touched.
use super::*;
use crate::host;
use nv_win_abi::wddm::PciResourceBar;
use nv_win_abi::{NtStatus, NvStatus};
use nv_win_core::gpu::pre_gsp::start::{
    REG_FUSE_10AC08, REG_NVDEC_SELECT_21644, REG_PMU_HWCFG_10A108, REG_SEC2_HWCFG_87108,
};
use nv_win_core::gpu::registers::RegisterIo;
use nv_win_core::mmu::gp106_sec2::PAGES;

fn test_bar() -> PciResourceBar {
    PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0011_0000,
    }
}

const MOCK_WPR_RANGES: [(u64, u64); 2] = [(0x0010_0000, 0x0014_0000), (0x0030_0000, 0x0034_0000)];

struct MockVramIo {
    wpr: u32,
    vpr: u32,
    vram_word: u32,
}

impl RegisterIo for MockVramIo {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(match offset {
            0x100ce0 => self.vram_word,
            0x12006c => 2,
            0x100cd0 => self.vpr,
            0x100cd4 => {
                self.wpr
                    | match self.wpr {
                        2 => 0x1000,
                        3 => 0x1200,
                        4 => 0x3000,
                        5 => 0x3200,
                        _ => 0,
                    }
            }
            other => panic!("unexpected VRAM discovery read {other:#x}"),
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        match offset {
            0x100cd0 => self.vpr = value,
            0x100cd4 => self.wpr = value,
            other => panic!("unexpected VRAM discovery write {other:#x}"),
        }
        Ok(())
    }
}

fn mock_fb_token() -> FbOwner {
    let mut io = MockVramIo {
        wpr: 5,
        vpr: 7,
        vram_word: 0x2b, // 4 GiB usable VRAM
    };
    let owner = FbOwner::discover(&mut io).expect("mock 4 GiB VRAM discovery");
    assert_eq!((io.wpr, io.vpr), (5, 7));
    owner
}

fn mock_fb() -> FbOwner {
    mock_fb_token()
}

fn mock_fb_with_vram(vram_word: u32) -> FbOwner {
    let mut io = MockVramIo {
        wpr: 5,
        vpr: 7,
        vram_word,
    };
    FbOwner::discover(&mut io).expect("mock VRAM discovery")
}

fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

#[test]
fn bar0_register_io_roundtrips_and_rejects_out_of_range() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x0010_ac08, 0x1234_5678).unwrap();
    assert_eq!(mapped.read32(0x0010_ac08), Ok(0x1234_5678));
    assert_eq!(mapped.read32(0x0000_0000), Ok(0));
    assert_eq!(mapped.read32(0x0000_0002), Ok(0));
    assert_eq!(mapped.read32(0x0011_0000), Err(NvStatus::INVALID_ARGUMENT));
    assert_eq!(
        mapped.write32(0x0011_0000, 1),
        Err(NvStatus::INVALID_ARGUMENT)
    );
    assert_eq!(mapped.read32(0xffff_fffc), Err(NvStatus::INVALID_ARGUMENT));
    unsafe { mapped.unmap() };
}

#[test]
fn align_within_handles_alignment_and_bounds() {
    assert_eq!(
        align_within(0x1000, 0x21000, 0x1000, 0x20000),
        Some(0x1f000)
    );
    assert_eq!(align_within(0x1000_0000, 0x21000, 0x1000, 0x20000), Some(0));
    assert_eq!(
        align_within(0x1f000, 0x20000, 0x1000, 0x20000),
        Some(0x1000)
    );
    assert_eq!(
        align_within(0x1000, 0x20000, 0x1000, 0x20000),
        Some(0x1f000)
    );
    assert_eq!(align_within(0x1000, 0x1f000, 0x1000, 0x20000), None);
    assert_eq!(align_within(0, 0x1000, 0, 0x1000), None);
    assert_eq!(align_within(0, 0x1000, 0x1000, 3), None);
    assert_eq!(align_within(0, usize::MAX, 0x1000, 0x1000), Some(0));
    assert_eq!(align_within(u64::MAX, 0x2000, 0x1000, 0x1000), None);
}

#[test]
fn aligned_dma_allocates_distinct_aligned_buffers_and_returns_pool() {
    let before = host::pool_balance();
    host::use_distinct_phys(true);
    let mut first = unsafe { AlignedDma::alloc(0x4000, 0x20000, FB_MAX_PHYS) }.unwrap();
    let second = unsafe { AlignedDma::alloc(0x1000, 4096, FB_MAX_PHYS) }.unwrap();
    assert_eq!(first.as_slice().len(), 0x4000);
    assert_eq!(second.as_slice().len(), 0x1000);
    assert_eq!(first.phys_addr() % 0x20000, 0);
    assert_eq!(second.phys_addr() % 4096, 0);
    assert_ne!(first.phys_addr(), second.phys_addr());
    first.as_mut_slice().fill(0x5a);
    assert!(first.as_slice().iter().all(|&byte| byte == 0x5a));
    assert!(second.as_slice().iter().all(|&byte| byte == 0));
    drop(first);
    drop(second);
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), before);
}

/// Composes the Stage C image set from the real staged container using the
/// host DMA/BAR mocks: distinct aligned physical addresses, 128 KiB-aligned WPR
/// regions, five clients, the patched ACR image, loader, page tables and
/// descriptor, with every allocation released before return.
#[test]
fn stage_c_prepare_composes_with_kernel_adapters_and_host_mocks() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let before = host::pool_balance();
    host::use_distinct_phys(true);
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(REG_FUSE_10AC08, 0).unwrap();
    mapped.write32(REG_PMU_HWCFG_10A108, 0x400e_0100).unwrap();
    mapped.write32(REG_SEC2_HWCFG_87108, 0x2042_0100).unwrap();
    mapped.write32(REG_NVDEC_SELECT_21644, 1).unwrap();
    let config = PreGspConfig::read(&mapped);
    assert_eq!(
        config,
        PreGspConfig {
            debug_word: 0,
            pmu_hwcfg: 0x400e_0100,
            sec2_hwcfg: 0x2042_0100,
            nvdec_select: 1,
        }
    );

    let mut fb = mock_fb();
    let vr_before = std::vec::Vec::from(fb.free_ranges());
    let mut prepared = stage_c_prepare(&mut mapped, &pack, 0x137, &config, &mut fb)
        .expect("Stage C preparation must pass on the real container");
    assert_eq!(prepared.wpr_region.bytes, 0xe0000);
    assert_eq!(prepared.wpr_region.attributes, [12, 12]);
    assert_eq!(prepared.wpr_region.primary % 0x20000, 0);
    assert_eq!(prepared.wpr_region.shadow % 0x20000, 0);
    assert_ne!(prepared.wpr_region.primary, prepared.wpr_region.shadow);
    assert_eq!(
        prepared.wpr_region.primary,
        prepared.wpr_primary_lease.address()
    );
    assert_eq!(
        prepared.wpr_region.shadow,
        prepared.wpr_shadow_lease.address()
    );
    assert_eq!(prepared.wpr_total_bytes, 0xc6000);
    assert_eq!(prepared.wpr_clients, 5);
    assert_eq!(prepared.acr_image_bytes, 17152);
    assert_eq!(prepared.loader_bytes, 512);
    assert_eq!(prepared.loader_entry, 0xfd);
    assert_eq!(prepared.mapping.image_bytes(), 17152);
    assert_eq!(prepared.mapping.image(), prepared.hs_image_lease.address());
    assert_eq!(prepared.descriptor[0x20..0x24], 1u32.to_le_bytes());
    for index in 0..PAGES {
        assert_eq!(
            prepared.mapping.address(index),
            prepared.pages_lease.address() + (index as u64) * 4096
        );
    }
    // WPR primary/shadow, page table and HS image VRAM spans do not overlap
    // each other, the VGA range or the discovered WPR-protected ranges.
    let spans = [
        (prepared.wpr_region.primary, 0xe0000u64),
        (prepared.wpr_region.shadow, 0xe0000u64),
        (prepared.pages_lease.address(), STORAGE_BYTES as u64),
        (prepared.hs_image_lease.address(), 0x5000),
    ];
    for (i, &(a, alen)) in spans.iter().enumerate() {
        assert!(a >= 0x40000 && a + alen <= 4 << 30);
        for &protected in &MOCK_WPR_RANGES {
            assert!(!overlaps((a, a + alen), protected), "{a:#x} overlaps WPR");
        }
        for &(b, blen) in &spans[i + 1..] {
            assert!(
                a + alen <= b || b + blen <= a,
                "{a:#x}+{alen:#x} overlaps {b:#x}+{blen:#x}"
            );
        }
    }
    assert_eq!(prepared.wpr_image.as_slice().len(), 0xe0000);
    assert_eq!(prepared.pages.as_slice().len(), STORAGE_BYTES);
    assert_eq!(prepared.hs_image.as_slice().len(), 0x5000);
    prepared.release_vram(&mut fb);
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    assert!(!prepared.wpr_primary_lease.is_held());
    assert!(!prepared.wpr_shadow_lease.is_held());
    assert!(!prepared.pages_lease.is_held());
    assert!(!prepared.hs_image_lease.is_held());

    drop(prepared);
    unsafe { mapped.unmap() };
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), before);
}

/// A VRAM owner too small for the WPR request fails with ERR_FB without
/// changing the owner's free ranges or leaking CPU allocations.
#[test]
fn stage_c_prepare_reports_vram_owner_failure_without_leaking() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let before = host::pool_balance();
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(REG_FUSE_10AC08, 0).unwrap();
    mapped.write32(REG_PMU_HWCFG_10A108, 0x400e_0100).unwrap();
    mapped.write32(REG_SEC2_HWCFG_87108, 0x2042_0100).unwrap();
    mapped.write32(REG_NVDEC_SELECT_21644, 1).unwrap();
    let config = PreGspConfig::read(&mapped);
    // 2 MiB usable: the free ranges are too small for a 0xe0000-aligned
    // 0x20000 WPR allocation (the WPR-protected range splits them).
    let mut fb = mock_fb_with_vram(0x20);
    let vr_before = std::vec::Vec::from(fb.free_ranges());
    let error = match stage_c_prepare(&mut mapped, &pack, 0x137, &config, &mut fb) {
        Err(error) => error,
        Ok(_) => panic!("2 MiB VRAM cannot hold the Stage C WPR"),
    };
    assert_eq!((error.code, error.detail), (14, 0x100));
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    unsafe { mapped.unmap() };
    assert_eq!(host::pool_balance(), before);
}

/// Allocates the Stage D PMU instance/surface DMA range from the real container
/// plan and checks its placement and inputs.
#[test]
fn stage_d_prepare_places_pmu_layout_with_kernel_dma() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let before = host::pool_balance();
    host::use_distinct_phys(true);
    let mut fb = mock_fb();
    let vr_before = std::vec::Vec::from(fb.free_ranges());
    let mut prepared = stage_d_prepare(&pack, 0x137, &mut fb).expect("Stage D PMU preparation");
    assert_eq!(prepared.tables.as_slice().len(), 0x7000);
    assert_eq!(prepared.vram.bytes(), 0x20_f000);
    assert_eq!(prepared.vram.address() % 4096, 0);
    assert_eq!(prepared.plan.framebuffer.instance, prepared.vram.address());
    assert_eq!(
        prepared.plan.framebuffer.surface,
        prepared.plan.framebuffer.instance + 0x7000
    );
    assert_eq!(
        prepared.plan.framebuffer.end,
        prepared.plan.framebuffer.instance + 0x20_f000
    );
    assert_eq!(prepared.plan.framebuffer.instance % 4096, 0);
    assert_eq!(
        prepared.plan.inputs.instance_address,
        prepared.plan.framebuffer.instance
    );
    assert_eq!(
        prepared.plan.inputs.surface_address,
        prepared.plan.framebuffer.surface
    );
    assert_eq!(
        prepared.plan.inputs.surface_bytes,
        gp104_pmu_init::SURFACE_BYTES
    );
    assert_eq!(
        prepared.plan.inputs.boot_vector,
        pmu_plan::GP107_BOOT_VECTOR
    );
    assert_eq!(prepared.plan.inputs.os_version, pmu_plan::GP107_OS_VERSION);
    assert_eq!(prepared.plan.image_bytes, 300288);
    assert_eq!(prepared.plan.loader.bootloader_size, 255);
    assert_eq!(prepared.plan.loader.app_size, 300032);
    assert_eq!(prepared.plan.signature_version, 2);
    let bytes = prepared.tables.as_slice();
    let mut tables = std::vec![0u8; gp104_pmu_init::INSTANCE_BYTES as usize];
    pmu_instance::build_gp107(&prepared.plan.framebuffer, &mut tables).unwrap();
    assert_eq!(bytes, &tables[..]);
    let root = prepared.plan.framebuffer.instance + 0x1000;
    assert_eq!(
        u64::from_le_bytes(bytes[0x200..0x208].try_into().unwrap()),
        root | (1 << 10) | (1 << 11)
    );
    assert_eq!(
        u64::from_le_bytes(bytes[0x208..0x210].try_into().unwrap()),
        nv_win_core::gpu::pmu_bar2::VA_LIMIT
    );
    prepared.release_vram(&mut fb);
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    assert!(!prepared.vram.is_held());
    drop(prepared);
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), before);
}

/// Reads the GP107 DPU config word, composes the six-client PMU ACR shadow at
/// the primary DMA address, and checks alignment, headers and release.
#[test]
fn stage_d_pmu_acr_prepare_composes_six_client_shadow_in_dma() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let before = host::pool_balance();
    host::use_distinct_phys(true);
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(REG_FUSE_10AC08, 0).unwrap();
    mapped.write32(REG_PMU_HWCFG_10A108, 0x400e_0100).unwrap();
    mapped.write32(REG_SEC2_HWCFG_87108, 0x2042_0100).unwrap();
    mapped.write32(REG_NVDEC_SELECT_21644, 1).unwrap();
    mapped
        .write32(pmu_acr::REG_DPU_HWCFG_627108, 0x400e_0100)
        .unwrap();
    let config = PreGspConfig::read(&mapped);
    let mut fb = mock_fb();
    let vr_before = std::vec::Vec::from(fb.free_ranges());
    let mut prepared = stage_d_pmu_acr_prepare(&mut mapped, &pack, 0x137, &config, &mut fb)
        .expect("GP107 six-client PMU ACR shadow preparation");
    assert_eq!(prepared.dpu_hwcfg, 0x400e_0100);
    assert_eq!(prepared.total_bytes, 0x10_0000);
    assert_eq!(prepared.clients, 6);
    assert_eq!(prepared.request.logical_bytes, 0x10_0000);
    assert_eq!(prepared.request.allocation_bytes, 0x10_0000);
    assert_eq!(prepared.request.alignment, 0x4_0000);
    assert_eq!(prepared.request.attributes, [12, 12]);
    assert_eq!(prepared.primary.address() % 0x4_0000, 0);
    assert_eq!(prepared.shadow.address() % 0x4_0000, 0);
    assert_ne!(prepared.primary.address(), prepared.shadow.address());
    assert!(prepared.primary.address() >= 0x40000);
    assert!(prepared.primary.address() + 0x10_0000 <= 4 << 30);
    assert!(!overlaps(
        (
            prepared.primary.address(),
            prepared.primary.address() + 0x10_0000
        ),
        (
            prepared.shadow.address(),
            prepared.shadow.address() + 0x10_0000
        )
    ));
    assert_eq!(prepared.image.as_slice().len(), 0x10_0000);
    let image = prepared.image.as_slice();
    let word = |offset: usize| u32::from_le_bytes(image[offset..offset + 4].try_into().unwrap());
    for (index, expected) in [
        nv_win_core::gpu::wpr_blob::FALCON_NVDEC,
        nv_win_core::gpu::wpr_blob::FALCON_GPCCS,
        nv_win_core::gpu::wpr_blob::FALCON_FECS,
        nv_win_core::gpu::wpr_blob::FALCON_DPU,
        nv_win_core::gpu::wpr_blob::FALCON_PMU,
        nv_win_core::gpu::wpr_blob::FALCON_SEC2,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(word(index * 24), expected, "client {index}");
    }
    assert_eq!(word(6 * 24), u32::MAX);
    prepared.release_vram(&mut fb);
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    assert!(!prepared.primary.is_held());
    assert!(!prepared.shadow.is_held());
    drop(prepared);

    // Unreadable DPU word and non-GP107 die id fail closed.
    mapped
        .write32(pmu_acr::REG_DPU_HWCFG_627108, u32::MAX)
        .unwrap();
    let err = match stage_d_pmu_acr_prepare(&mut mapped, &pack, 0x137, &config, &mut fb) {
        Err(error) => error,
        Ok(_) => panic!("unreadable DPU word must fail"),
    };
    assert_eq!((err.code, err.detail), (2, pmu_acr::REG_DPU_HWCFG_627108));
    let err = match stage_d_pmu_acr_prepare(&mut mapped, &pack, 0x136, &config, &mut fb) {
        Err(error) => error,
        Ok(_) => panic!("non-GP107 die id must fail"),
    };
    assert_eq!((err.code, err.detail), (2, 0x136));
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    unsafe { mapped.unmap() };
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), before);
}

/// Stage F read-only memory accounting uses the probe VRAM word and BAR1 size.
#[test]
fn stage_f_plan_uses_probe_vram_and_bar1() {
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x0010_0ce0, 0x2b).unwrap(); // 4 GiB usable VRAM
    let plan = stage_f_plan(&mapped, 256 << 20, 64 << 20).expect("4 GiB plan");
    assert_eq!(plan.fb_bytes, 4 << 30);
    assert_eq!(
        plan.excluded_bytes,
        nv_win_core::gpu::pre_gsp::wddm_plan::VGA_DISPLAY_BYTES
    );
    assert_eq!(
        plan.windows_local_upper_bound,
        (4 << 30) - (64 << 20) - nv_win_core::gpu::pre_gsp::wddm_plan::VGA_DISPLAY_BYTES
    );
    assert_eq!(plan.bar1_bytes, 256 << 20);
    assert_eq!(
        plan.reference_local_span,
        nv_win_core::segments::local_span(256 << 20, 4 << 30)
    );
    assert_eq!(
        plan.reference_division_own,
        nv_win_core::segments::division(4 << 30).own
    );
    // Provisional segment preview uses the upper bound and host aperture diff.
    let host = nv_win_core::segments::HostAperture {
        physical: 0x1000_0000,
        pages: 0x400,
    };
    let seg = stage_f_segments(&mapped, 256 << 20, Some(host)).expect("segment preview");
    assert_eq!(seg.local_bytes, 4 << 30);
    assert_eq!(seg.aperture_bytes, 8 << 30);
    assert_eq!(seg.host_aperture, Some(host));
    assert_eq!(
        seg.local_flags,
        nv_win_core::gpu::pre_gsp::wddm_plan::SEGMENT_LOCAL_FLAGS
    );
    let mut descriptor = [0u8; 0x58];
    seg.write_segment(
        1,
        nv_win_core::gpu::pre_gsp::wddm_plan::SegmentFormat::Modern,
        &mut descriptor,
    )
    .unwrap();
    assert_eq!(
        u64::from_le_bytes(descriptor[0x10..0x18].try_into().unwrap()),
        4 << 30
    );
    assert_eq!(
        u64::from_le_bytes(descriptor[0x28..0x30].try_into().unwrap()),
        0x1000_0000
    );
    assert_eq!(
        u32::from_le_bytes(descriptor[0..4].try_into().unwrap()) & 0x2000,
        0x2000
    );
    // Types 2 and 5 cannot carry the invalid VGA range.
    for (q_type, stride) in [(2u32, 0x38usize), (5, 0x48)] {
        let mut output = std::vec![0u8; stride * 2];
        let status = unsafe {
            crate::dxgk::write_pre_gsp_segments(&seg, q_type, output.as_mut_ptr(), stride, 2)
        };
        assert_eq!(status, NtStatus::NOT_SUPPORTED.raw(), "type {q_type}");
    }
    // The dxgk pre-GSP writer publishes the same descriptor bytes for types
    // 2, 5 and 11 without the R620 coherent-aperture path.
    let seg = nv_win_core::gpu::pre_gsp::wddm_plan::SegmentPlan {
        invalid: nv_win_core::gpu::pre_gsp::wddm_plan::ExcludedRanges::new(),
        ..seg
    };
    for (q_type, stride) in [(2u32, 0x38usize), (5, 0x48), (11, 0x58)] {
        let mut output = std::vec![0u8; stride * 2];
        let status = unsafe {
            crate::dxgk::write_pre_gsp_segments(&seg, q_type, output.as_mut_ptr(), stride, 2)
        };
        assert_eq!(status, NtStatus::SUCCESS.raw(), "type {q_type}");
        let format = match q_type {
            2 => nv_win_core::gpu::pre_gsp::wddm_plan::SegmentFormat::LegacyV2,
            5 => nv_win_core::gpu::pre_gsp::wddm_plan::SegmentFormat::LegacyV3,
            _ => nv_win_core::gpu::pre_gsp::wddm_plan::SegmentFormat::Modern,
        };
        for (index, expected) in [0u32, 1].into_iter().enumerate() {
            let mut want = std::vec![0u8; stride];
            seg.write_segment(expected, format, &mut want).unwrap();
            assert_eq!(
                &output[index * stride..(index + 1) * stride],
                &want[..],
                "type {q_type} segment {expected}"
            );
        }
    }
    let mut output = std::vec![0u8; 0x58 * 2];
    assert_eq!(
        unsafe { crate::dxgk::write_pre_gsp_segments(&seg, 3, output.as_mut_ptr(), 0x58, 2) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(
        unsafe { crate::dxgk::write_pre_gsp_segments(&seg, 11, core::ptr::null_mut(), 0x58, 2) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(
        unsafe { crate::dxgk::write_pre_gsp_segments(&seg, 11, output.as_mut_ptr(), 0x58, 1) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(
        unsafe { crate::dxgk::write_pre_gsp_segments(&seg, 2, output.as_mut_ptr(), 0x37, 2) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    // Unreadable VRAM word stops at PreGspMem error detail 1.
    mapped.write32(0x0010_0ce0, u32::MAX).unwrap();
    let error = stage_f_plan(&mapped, 256 << 20, 0).unwrap_err();
    assert_eq!((error.code, error.detail), (11, 1));
    // Missing BAR1 stops at detail 2.
    mapped.write32(0x0010_0ce0, 0x2b).unwrap();
    let error = stage_f_plan(&mapped, 0, 0).unwrap_err();
    assert_eq!((error.code, error.detail), (11, 2));
    unsafe { mapped.unmap() };
}

/// Stage F publication subtracts discovered WPR protected ranges and the
/// reserved VGA/display aperture from the Windows local segment budget.
#[test]
fn stage_f_plan_excludes_discovered_wpr_and_vga_display_ranges() {
    use nv_win_core::gpu::pre_gsp::state_probe::PreGspStateProbe;
    use nv_win_core::gpu::pre_gsp::wddm_plan;
    use nv_win_core::mmu::vram::Range;

    let mut io = MockVramIo {
        wpr: 5,
        vpr: 7,
        vram_word: 0x2b, // 4 GiB usable VRAM
    };
    let owner = FbOwner::discover(&mut io).expect("mock VRAM discovery");
    assert_eq!(
        owner.protected(),
        [
            Some(Range {
                start: 0x10_0000,
                end: 0x14_0000,
            }),
            Some(Range {
                start: 0x30_0000,
                end: 0x34_0000,
            }),
        ]
    );
    let protected = owner.protected();
    let mut excluded = [Range { start: 0, end: 0 }; 3];
    let mut count = 0;
    for range in protected.into_iter().flatten() {
        excluded[count] = range;
        count += 1;
    }
    // A caller-supplied display/firmware reservation is merged in as well.
    excluded[count] = Range {
        start: 0x40_0000,
        end: 0x50_0000,
    };
    count += 1;
    let probe = PreGspStateProbe {
        boot0: 0x1370_00a1,
        devinit_status: 2,
        pmc_enable: 0,
        local_memory_range: 0x2b,
        wpr_info: 0,
        vpr_info: 0,
        strap: 0,
        fb_10ebb0: 0,
        pmu_cpuctl: 0,
        sec2_cpuctl: 0,
    };
    let plan = crate::stage_f::PreGspRuntime::plan_from_probe(
        &probe,
        256 << 20,
        16 << 30,
        None,
        wddm_plan::GP107_RESERVED_BYTES,
        &excluded[..count],
    )
    .expect("4 GiB plan with exclusions");
    assert_eq!(
        plan.memory.excluded_bytes,
        wddm_plan::VGA_DISPLAY_BYTES + 0x4_0000 + 0x4_0000 + 0x10_0000
    );
    assert_eq!(plan.segments.local_bytes, 3840 << 20);
    assert_eq!(
        plan.segments.invalid.ranges(),
        &[
            wddm_plan::VGA_DISPLAY_RANGE,
            excluded[0],
            excluded[1],
            excluded[2],
        ]
    );
    assert_eq!(
        plan.memory.windows_local_upper_bound,
        (3840 << 20) - plan.memory.excluded_bytes
    );
}

/// Exercises the gated PRAMIN upload against the flat synthetic BAR0 mapping:
/// `stage_c_upload` must succeed, leave the DMA buffers owned by the prepared
/// set, and release everything on drop.
#[test]
fn stage_c_upload_runs_through_pramin_window_on_host_mock() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let before = host::pool_balance();
    host::use_distinct_phys(true);
    let bar = PciResourceBar {
        bar_index: 0,
        flags: 0,
        physical_address: 0x2000_0000,
        size: 0x0080_0000,
    };
    let mut mapped = unsafe { MappedBar0::map(bar) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(REG_FUSE_10AC08, 0).unwrap();
    mapped.write32(REG_PMU_HWCFG_10A108, 0x400e_0100).unwrap();
    mapped.write32(REG_SEC2_HWCFG_87108, 0x2042_0100).unwrap();
    mapped.write32(REG_NVDEC_SELECT_21644, 1).unwrap();
    let config = PreGspConfig::read(&mapped);
    let mut fb = mock_fb();
    let vr_before = std::vec::Vec::from(fb.free_ranges());
    let mut prepared = stage_c_prepare(&mut mapped, &pack, 0x137, &config, &mut fb)
        .expect("Stage C preparation must pass on the real container");
    stage_c_upload(&mut prepared, &mut mapped).expect("PRAMIN upload must succeed");
    assert_eq!(prepared.wpr_total_bytes, 0xc6000);
    assert_eq!(prepared.wpr_region.primary % 0x20000, 0);
    prepared.release_vram(&mut fb);
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    drop(prepared);
    unsafe { mapped.unmap() };
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), before);
}

#[test]
fn pre_gsp_engine_discovery_reads_gp104_topology_into_inventory() {
    let before = host::pool_balance();
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    mapped.write32(0x2004, 1).unwrap();
    mapped.write32(0x2390, 1).unwrap();
    for (index, device_type, tag, interrupt) in [
        (0u32, 0u32, 0u32, 12u32), // GR0, runlist 0
        (1, 19, 1, 14),            // CE0
        (2, 13, 2, 16),            // SEC2
        (3, 16, 3, 17),            // NVDEC
    ] {
        let at = 0x22700 + index * 12;
        mapped
            .write32(at, 0x8000_0000 | (device_type << 2) | 3)
            .unwrap();
        mapped
            .write32(at + 4, 0x8000_0000 | (tag << 26) | (interrupt << 15) | 0x3e)
            .unwrap();
        mapped.write32(at + 8, (tag << 3) | 5).unwrap();
    }
    let plan = pre_gsp_engine_discovery(&mut mapped, 0x137).expect("engine discovery");
    assert_eq!(plan.hardware_count, 4);
    assert_eq!(plan.copy_engines, 1);
    assert!(plan.gr.present);
    assert_eq!(plan.gr.descriptor, 0xd334_df00);
    assert_eq!(plan.gr.fifo_tag, 0);
    assert_eq!(plan.gr.runlist, 0);
    assert_eq!(plan.gr.interrupt_bit, 12);
    assert_eq!(plan.gr.mc_index, 0x54);
    assert_eq!(plan.gr.pbdma_count, 1);
    assert_eq!(plan.gr.pbdmas[0], 0);
    assert_eq!(plan.mask, [(1 << 1) | (1 << 9) | (1 << 19) | (1 << 38), 0]);
    assert_eq!(plan.inventory.mask(), plan.mask);
    unsafe { mapped.unmap() };
    assert_eq!(host::pool_balance(), before);

    // Zeroed registers have no PBDMA/engine rows: discovery fails closed and
    // still returns both pool allocations.
    let mut mapped = unsafe { MappedBar0::map(test_bar()) }.expect("mock MmMapIoSpace allocates");
    let error = pre_gsp_engine_discovery(&mut mapped, 0x137).unwrap_err();
    assert_eq!(error.code, ERR_ENGINE);
    assert_ne!(error.detail, 0);
    let mut unmapped = MappedBar0::unmapped();
    let error = pre_gsp_engine_discovery(&mut unmapped, 0x137).unwrap_err();
    assert_eq!(error.code, ERR_ENGINE);
    unsafe { mapped.unmap() };
    assert_eq!(host::pool_balance(), before);
}

#[test]
fn stage_e_prepare_decodes_netlist_and_reserves_gr_vram() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let before = host::pool_balance();
    host::use_distinct_phys(true);
    let mut fb = mock_fb();
    let vr_before = std::vec::Vec::from(fb.free_ranges());
    let mut prepared = stage_e_prepare(&pack, 0x137, &mut fb).expect("Stage E GR preparation");
    assert_eq!(prepared.plan.bundle_bytes, 0x3000);
    assert_eq!(prepared.plan.pagepool_bytes, 0x2_0000);
    assert_eq!(prepared.plan.attrib_bytes, 0x20_7c00);
    assert_eq!(prepared.plan.total_bytes, 0x26_c000);
    assert_eq!(prepared.plan.golden_ctx_bytes, 0x20_0000);
    assert_eq!(prepared.plan.mapped_bytes(), 0x46c000);
    assert_eq!(prepared.plan.page_table_bytes(), Some(0x7000));
    assert_eq!(prepared.plan.netlist_bytes, 90_504);
    assert_eq!(prepared.lengths, [2472, 7680, 6216, 12288]);
    assert_eq!(prepared.vram.address() % 0x1000, 0);
    assert!(prepared.vram.bytes() >= prepared.plan.mapped_bytes());
    assert_eq!(prepared.table_vram.address() % 0x1000, 0);
    assert!(prepared.table_vram.bytes() >= 0x7000);
    assert!(prepared.vram.address() >= 0x40000);
    assert!(!overlaps(
        (
            prepared.vram.address(),
            prepared.vram.address() + prepared.vram.bytes()
        ),
        (
            prepared.table_vram.address(),
            prepared.table_vram.address() + prepared.table_vram.bytes()
        )
    ));
    prepared.release_vram(&mut fb);
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    drop(prepared);
    // A non-GP10x chip is refused before any VRAM lease is taken.
    let error = match stage_e_prepare(&pack, 0x140, &mut fb) {
        Err(error) => error,
        Ok(mut prepared) => {
            prepared.release_vram(&mut fb);
            panic!("non-GP10x chip must be refused");
        }
    };
    assert_eq!((error.code, error.detail), (ERR_GR, 0x1_0140));
    assert_eq!(fb.free_ranges(), &vr_before[..]);
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), before);
}

#[test]
fn gr_own_prepare_reserves_combined_lease_and_uploads_tables() {
    let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
        std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let pack = Pack::parse(&bytes).unwrap();
    let pool_before = host::pool_balance();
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
    let (plan, owner) = crate::stage_f::PreGspRuntime::prepare_owned(
        &mut mapped,
        256 << 20,
        16 << 30,
        None,
        nv_win_core::gpu::pre_gsp::wddm_plan::GP107_RESERVED_BYTES,
    )
    .unwrap();
    let mut runtime = crate::stage_f::PreGspRuntime::default();
    runtime.activate(&plan, owner).unwrap();
    let free_before = std::vec::Vec::from(runtime.owner_free_ranges());
    host::use_distinct_phys(true);
    let mut prepared = gr_own_prepare(&pack, 0x137, &mut runtime).expect("persistent GR prepare");
    assert_eq!(prepared.plan.total_bytes, 0x26c000);
    assert_eq!(prepared.plan.golden_ctx_bytes, 0x20_0000);
    assert_eq!(prepared.plan.mapped_bytes(), 0x46c000);
    assert_eq!(prepared.plan.page_table_bytes(), Some(0x7000));
    assert_eq!(prepared.lengths, [2472, 7680, 6216, 12288]);
    assert_eq!(prepared.vram.bytes(), 0x473000);
    assert_eq!(prepared.vram.address() & 0xfff, 0);
    assert_ne!(runtime.owner_free_ranges(), &free_before[..]);
    gr_own_upload(&prepared, &mut mapped).expect("persistent GR PRAMIN upload");
    runtime
        .release_vram(&mut prepared.vram)
        .expect("release combined GR lease");
    assert_eq!(runtime.owner_free_ranges(), &free_before[..]);
    drop(prepared);
    runtime.unpublish(&mut mapped).unwrap();
    unsafe { mapped.unmap() };
    host::use_distinct_phys(false);
    assert_eq!(host::pool_balance(), pool_before);
}
