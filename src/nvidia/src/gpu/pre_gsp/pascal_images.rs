//! Host-side GP10x pre-GSP image set built from the staged `NVRSFW01` container.
//!
//! This is the Stage B offline groundwork for Pascal bring-up (issue #86): it
//! composes the three images the PCISEC2/ACR path will upload, using the ports
//! already in this tree and the user's own `pascal_gp10x.bin` records:
//!
//! - **ACR HS load image** (`gp106_acr::prepare` + `patch_wpr`): the SEC2 HS
//!   ACR image with the production/debug signature selected by the two
//!   `0x10ac08` fuse reads and the final WPR primary/shadow addresses patched
//!   into the HS descriptor.
//! - **SEC2 HS bootloader** (`gp106_acr::prepare_loader`): the tagged
//!   `0x11401d8` header/code pair (`Gp102Role::AcrBlHeader`/`AcrBlCode`).
//! - **PMU + SEC2 WPR shadow** (`gp106_wpr::request` /
//!   `gp106_wpr::compose_into`): the two signed LSFM clients with their boot
//!   descriptors built for the final primary region address.
//!
//! Nothing here touches hardware: the only register access is the caller's
//! `RegisterIo` for the two fuse reads, and every output lives in caller-owned
//! buffers checked against [`sizes`]. Full FECS/GPCCS/DPU/NVDEC WPR client
//! composition stays in `wpr_blob`/later stages; this module deliberately
//! matches the existing `gp106_wpr` two-client composer.

#![forbid(unsafe_code)]

use crate::gpu::firmware_pack::{Gp102Role, MissingPascalRole, Pack};
use crate::gpu::firmware_unpack::Workspace;
use crate::gpu::gp106_acr::{self, WprRegion};
use crate::gpu::gp106_wpr;
use crate::gpu::lsf_entry::AllocationRequest;
use crate::gpu::nvdec_hs_run as hs;
use crate::gpu::registers::RegisterIo;
use crate::gpu::wpr_blob::{Composed, Error as WprBlobError};
use nv_win_abi::NvStatus;

/// Caller buffer sizes required to compose the image set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizes {
    /// Size of the ACR HS load-image buffer (`gp106_acr::scratch_bytes`).
    pub acr_bytes: usize,
    /// Size of the SEC2 HS bootloader buffer (`gp106_acr::loader_scratch_bytes`).
    pub loader_bytes: usize,
    /// Size of the shared decode/loader scratch (`gp106_wpr::scratch_bytes`).
    pub wpr_scratch_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferKind {
    Acr,
    Loader,
    Wpr,
    Scratch,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A role required by the image set is absent from the container.
    MissingRole(MissingPascalRole),
    /// ACR HS image or loader preparation/validation failed.
    Acr(hs::Error),
    /// WPR placement or composition failed.
    Wpr(WprBlobError),
    /// A prep stage returned a non-OK `NV_STATUS` (e.g. rejected signature or loader header).
    Status(NvStatus),
    /// A caller buffer is smaller than [`Sizes`] or the WPR request.
    Buffer(BufferKind),
}

/// Final placement and configuration inputs for the image set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInputs {
    /// Final primary WPR address (128 KiB aligned); used in boot descriptors and the ACR patch.
    pub primary: u64,
    /// Final shadow WPR address (128 KiB aligned, non-overlapping with primary); used in the ACR patch.
    pub shadow: u64,
    /// Register `0x10ac08`: bit 20 selects debug firmware/signatures.
    pub debug_word: u32,
    /// Register `0x10a108` (PMU Falcon IMEM/DMEM configuration).
    pub pmu_hwcfg: u32,
    /// Register `0x87108` (SEC2 Falcon IMEM/DMEM configuration).
    pub sec2_hwcfg: u32,
    /// Maximum IMEM words accepted for the SEC2 HS bootloader.
    pub max_sec2_imem_words: u32,
}

/// Composed host images and placement metadata. All slices borrow the caller's buffers.
#[derive(Debug, PartialEq, Eq)]
pub struct ComposedImages<'a> {
    /// WPR region request from `gp106_wpr::request` (logical/allocation bytes, alignment, attributes).
    pub request: AllocationRequest,
    /// Patched ACR HS load image (valid bytes inside the `acr` buffer).
    pub acr_image: &'a [u8],
    /// Layout parsed by `gp106_acr::prepare`.
    pub acr_layout: hs::Layout,
    /// SEC2 HS bootloader entry (SMEM/page address from its tagged header).
    pub loader_entry: u32,
    /// SEC2 HS bootloader code (valid bytes inside the `loader` buffer).
    pub loader_code: &'a [u8],
    /// PMU + SEC2 WPR shadow composition result.
    pub wpr: Composed,
}

/// Checks the roles needed by the three images and returns the caller buffer
/// sizes. Requires all 22 GP10x roles plus the two `0x11401d8` SEC2 loader
/// records (`Gp102Role::AcrBlCode` / `AcrBlHeader`, which the staging tool
/// takes from the `gp102-r580-l2` pack).
pub fn sizes(pack: &Pack<'_>) -> Result<Sizes, Error> {
    pack.validate_gp10x()
        .map_err(|role| Error::MissingRole(MissingPascalRole::Gp10x(role)))?;
    for role in [Gp102Role::AcrBlCode, Gp102Role::AcrBlHeader] {
        if pack.gp102(role).is_none() {
            return Err(Error::MissingRole(MissingPascalRole::Gp102(role)));
        }
    }
    Ok(Sizes {
        acr_bytes: gp106_acr::scratch_bytes(pack).map_err(Error::Acr)?,
        loader_bytes: gp106_acr::loader_scratch_bytes(pack).map_err(Error::Acr)?,
        wpr_scratch_bytes: gp106_wpr::scratch_bytes(pack).map_err(Error::Wpr)?,
    })
}

/// Computes the WPR region request (logical/allocation bytes, 128 KiB alignment,
/// attributes) for the PMU + SEC2 clients. `scratch` must be at least
/// `sizes(pack).wpr_scratch_bytes` long.
pub fn request(
    pack: &Pack<'_>,
    workspace: &mut Workspace,
    scratch: &mut [u8],
) -> Result<AllocationRequest, Error> {
    let sizes = sizes(pack)?;
    if scratch.len() < sizes.wpr_scratch_bytes {
        return Err(Error::Buffer(BufferKind::Scratch));
    }
    gp106_wpr::request(pack, workspace, scratch).map_err(Error::Wpr)
}

/// Composes the ACR HS image, SEC2 loader and PMU + SEC2 WPR shadow.
///
/// `io` is read twice at `0x10ac08` by `gp106_acr::prepare` (selection and
/// signature fuse). `inputs.debug_word` supplies the same bit 20 for the WPR
/// signature check; callers read the register once and pass both. No register
/// write is issued. `wpr_output` is sized from [`request`] and must be at least
/// `request.logical_bytes` long.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn compose<'a, R: RegisterIo>(
    io: &mut R,
    pack: &Pack<'_>,
    inputs: &ImageInputs,
    acr_output: &'a mut [u8],
    loader_output: &'a mut [u8],
    wpr_output: &'a mut [u8],
    scratch: &'a mut [u8],
    workspace: &mut Workspace,
) -> Result<ComposedImages<'a>, Error> {
    let sizes = sizes(pack)?;
    if acr_output.len() < sizes.acr_bytes {
        return Err(Error::Buffer(BufferKind::Acr));
    }
    if loader_output.len() < sizes.loader_bytes {
        return Err(Error::Buffer(BufferKind::Loader));
    }
    if scratch.len() < sizes.wpr_scratch_bytes {
        return Err(Error::Buffer(BufferKind::Scratch));
    }
    let request = gp106_wpr::request(pack, workspace, scratch).map_err(Error::Wpr)?;
    let logical = request.logical_bytes as usize;
    if wpr_output.len() < logical {
        return Err(Error::Buffer(BufferKind::Wpr));
    }

    // 1. HS ACR load image, patched with the final WPR primary/shadow placement.
    let region = WprRegion {
        primary: inputs.primary,
        shadow: inputs.shadow,
        bytes: request.allocation_bytes,
        attributes: request.attributes,
    };
    let (acr_layout, acr_len) = {
        let image = gp106_acr::prepare(io, pack, workspace, &mut acr_output[..sizes.acr_bytes])
            .map_err(Error::Acr)?
            .map_err(Error::Status)?;
        gp106_acr::patch_wpr(image.bytes, image.layout, region).map_err(Error::Acr)?;
        (image.layout, image.bytes.len())
    };
    let acr_image = &acr_output[..acr_len];

    // 2. SEC2 HS bootloader (tagged 0x11401d8 header + code).
    let (loader_entry, loader_len) = {
        let loader = gp106_acr::prepare_loader(
            pack,
            workspace,
            &mut loader_output[..sizes.loader_bytes],
            inputs.max_sec2_imem_words,
        )
        .map_err(Error::Acr)?
        .map_err(Error::Status)?;
        (loader.entry, loader.code.len())
    };
    let loader_code = &loader_output[..loader_len];

    // 3. PMU + SEC2 WPR shadow for the final primary region address.
    let mut wpr = Composed::EMPTY;
    gp106_wpr::compose_into(
        pack,
        &gp106_wpr::Inputs {
            region_base: inputs.primary,
            debug_word: inputs.debug_word,
            pmu_hwcfg: inputs.pmu_hwcfg,
            sec2_hwcfg: inputs.sec2_hwcfg,
        },
        workspace,
        scratch,
        &mut wpr_output[..logical],
        &mut wpr,
    )
    .map_err(Error::Wpr)?;

    Ok(ComposedImages {
        request,
        acr_image,
        acr_layout,
        loader_entry,
        loader_code,
        wpr,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::firmware_pack::tests::{synthetic_gp10x, synthetic_pascal};
    use crate::gpu::wpr_blob::{FALCON_PMU, FALCON_SEC2};
    use std::boxed::Box;
    use std::vec;

    struct FuseWord {
        word: u32,
        reads: usize,
    }

    impl RegisterIo for FuseWord {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            assert_eq!(offset, hs::REG_10AC08);
            self.reads += 1;
            Ok(self.word)
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), NvStatus> {
            panic!("image composition must not write registers");
        }
    }

    #[test]
    fn sizes_requires_all_gp10x_roles_and_the_sec2_loader_pair() {
        let bytes = synthetic_gp10x();
        let pack = Pack::parse(&bytes).unwrap();
        assert_eq!(
            sizes(&pack),
            Err(Error::MissingRole(MissingPascalRole::Gp102(
                Gp102Role::AcrBlCode
            )))
        );

        let bytes = synthetic_pascal();
        let pack = Pack::parse(&bytes).unwrap();
        let sizes = sizes(&pack).unwrap();
        assert!(sizes.acr_bytes > 0);
        assert!(sizes.loader_bytes > 0);
        assert!(sizes.wpr_scratch_bytes > 0);
    }

    #[test]
    fn compose_checks_caller_buffers_before_reading_the_fuse() {
        let bytes = synthetic_pascal();
        let pack = Pack::parse(&bytes).unwrap();
        let sizes = sizes(&pack).unwrap();
        let mut workspace = Box::new(Workspace::new());
        let inputs = ImageInputs {
            primary: 0x0001_7fe0_0000,
            shadow: 0x0001_7fe0_0000 - 0xa0000,
            debug_word: 0,
            pmu_hwcfg: 0x20000,
            sec2_hwcfg: 0x20000,
            max_sec2_imem_words: 0x400,
        };
        let mut wpr = vec![0xa5u8; 0x200000];

        let mut io = FuseWord { word: 0, reads: 0 };
        let mut acr = vec![0u8; sizes.acr_bytes.saturating_sub(1)];
        let mut loader = vec![0u8; sizes.loader_bytes];
        let mut scratch = vec![0u8; sizes.wpr_scratch_bytes];
        assert_eq!(
            compose(
                &mut io,
                &pack,
                &inputs,
                &mut acr,
                &mut loader,
                &mut wpr,
                &mut scratch,
                &mut workspace,
            ),
            Err(Error::Buffer(BufferKind::Acr))
        );
        assert_eq!(io.reads, 0);

        let mut acr = vec![0u8; sizes.acr_bytes];
        let mut loader = vec![0u8; sizes.loader_bytes.saturating_sub(1)];
        assert_eq!(
            compose(
                &mut io,
                &pack,
                &inputs,
                &mut acr,
                &mut loader,
                &mut wpr,
                &mut scratch,
                &mut workspace,
            ),
            Err(Error::Buffer(BufferKind::Loader))
        );
        assert_eq!(io.reads, 0);

        let mut loader = vec![0u8; sizes.loader_bytes];
        let mut scratch = vec![0u8; sizes.wpr_scratch_bytes.saturating_sub(1)];
        assert_eq!(
            compose(
                &mut io,
                &pack,
                &inputs,
                &mut acr,
                &mut loader,
                &mut wpr,
                &mut scratch,
                &mut workspace,
            ),
            Err(Error::Buffer(BufferKind::Scratch))
        );
        assert_eq!(io.reads, 0);
    }

    /// Composes from the real 43-role container staged by `stage_pascal_firmware.py`.
    /// Skipped unless `NV_WIN_PASCAL_FIRMWARE` names the file.
    #[test]
    fn staged_container_composes_acr_loader_and_pmu_sec2_wpr() {
        let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
            std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let pack = Pack::parse(&bytes).unwrap();
        let sizes = sizes(&pack).unwrap();
        let mut workspace = Box::new(Workspace::new());

        // HWCFG words from the traced GV100/GP104 WPR validation inputs
        // (wpr_blob_tests::TRACED; GP104 test uses the same pair): the loader
        // layouts require non-zero IMEM/DMEM fields, so GP107 hardware reads
        // 0x10a108 / 0x87108 on the real card.
        let (pmu_hwcfg, sec2_hwcfg) = (0x400e_0100u32, 0x2042_0100u32);
        for debug_word in [0u32, 1 << 20] {
            let mut probe_scratch = vec![0xa5u8; sizes.wpr_scratch_bytes + 64];
            let request = request(&pack, &mut workspace, &mut probe_scratch).unwrap();
            assert_eq!(request.alignment, 0x20000);
            assert_eq!(request.attributes, [12, 12]);
            assert!(request.logical_bytes <= request.allocation_bytes);
            assert!(probe_scratch[sizes.wpr_scratch_bytes..]
                .iter()
                .all(|&b| b == 0xa5));

            let primary = 0x0001_7fe0_0000u64;
            let shadow = primary - u64::from(request.allocation_bytes);
            let inputs = ImageInputs {
                primary,
                shadow,
                debug_word,
                pmu_hwcfg,
                sec2_hwcfg,
                max_sec2_imem_words: 0x400,
            };
            let mut acr = vec![0xa5u8; sizes.acr_bytes + 64];
            let mut loader = vec![0xa5u8; sizes.loader_bytes + 64];
            let mut scratch = vec![0xa5u8; sizes.wpr_scratch_bytes + 64];
            let mut wpr = vec![0xa5u8; request.logical_bytes as usize + 64];
            let mut io = FuseWord {
                word: debug_word,
                reads: 0,
            };
            let (acr_len, acr_layout, loader_entry, loader_len, wpr_total) = {
                let images = compose(
                    &mut io,
                    &pack,
                    &inputs,
                    &mut acr,
                    &mut loader,
                    &mut wpr,
                    &mut scratch,
                    &mut workspace,
                )
                .unwrap();
                assert_eq!(io.reads, 2, "prepare must preserve the two fuse reads");
                assert_eq!(images.request, request);
                assert_eq!(images.wpr.total_bytes, request.logical_bytes);
                assert_eq!(images.wpr.count, 2);
                assert_eq!(images.wpr.clients[0].map(|c| c.falcon_id), Some(FALCON_PMU));
                assert_eq!(
                    images.wpr.clients[1].map(|c| c.falcon_id),
                    Some(FALCON_SEC2)
                );
                assert!(!images.acr_image.is_empty());
                assert_ne!(images.acr_layout.0[2], 0);
                assert!(!images.loader_code.is_empty());
                (
                    images.acr_image.len(),
                    images.acr_layout.0,
                    images.loader_entry,
                    images.loader_code.len(),
                    images.wpr.total_bytes,
                )
            };
            // Only valid bytes were written; trailing sentinels remain untouched.
            assert!(acr[sizes.acr_bytes..].iter().all(|&b| b == 0xa5));
            assert!(loader[sizes.loader_bytes..].iter().all(|&b| b == 0xa5));
            assert!(scratch[sizes.wpr_scratch_bytes..]
                .iter()
                .all(|&b| b == 0xa5));
            assert!(wpr[request.logical_bytes as usize..]
                .iter()
                .all(|&b| b == 0xa5));
            std::eprintln!(
                "gp10x images: debug={:#x} hwcfg=({:#x},{:#x}) acr={} layout={:?} loader={}B entry={:#x} wpr_request={:#x}/{:x}/{:x} wpr_total={:#x}",
                debug_word,
                pmu_hwcfg,
                sec2_hwcfg,
                acr_len,
                acr_layout,
                loader_len,
                loader_entry,
                request.logical_bytes,
                request.allocation_bytes,
                request.alignment,
                wpr_total,
            );
        }
    }

    /// Full Stage C host flow on the real container behind fakes: stage the
    /// five-client WPR regions, prepare/patch the ACR HS image and SEC2 loader,
    /// build the SEC2 address space and PRAMIN-upload every byte into mock
    /// framebuffer memory, then verify visibility and region release.
    /// Skipped unless `NV_WIN_PASCAL_FIRMWARE` names the staged container.
    #[test]
    fn staged_container_images_pass_stage_c_pramin_upload_with_mock_memory() {
        use crate::gpu::gp106_sec2_boot;
        use crate::gpu::gp106_upload;
        use crate::gpu::wpr_blob::{self, Firmware as WprFirmware, Inputs as WprInputs};
        use crate::mmu::gp106_sec2::{Mapping, PAGES, STORAGE_BYTES};
        use crate::mmu::pramin::Window;

        let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
            std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let pack = Pack::parse(&bytes).unwrap();
        let sizes = sizes(&pack).unwrap();
        let mut workspace = Box::new(Workspace::new());
        let (pmu_hwcfg, sec2_hwcfg) = (0x400e_0100u32, 0x2042_0100u32);
        let primary = 0x0001_defe_0000u64;
        let region_bytes = 0xe0000u64;
        let wpr_inputs = WprInputs {
            region_base: 0,
            pmu_debug_word: 0,
            nvdec_select_word: Some(1),
            pmu_hwcfg,
            sec2_hwcfg,
            dpu_hwcfg: 0x400e_0100,
        };
        let scratch_size = WprFirmware::Gp102
            .scratch_bytes(&pack, wpr_inputs.nvdec_select_word)
            .unwrap();
        let mut scratch = vec![0xa5u8; scratch_size + 64];
        let mut wpr_image = vec![0xa5u8; 0x40_0000];
        let mut composed = Composed::EMPTY;
        let mut heap = crate::mmu::placement::InternalHeap::<4>::new(
            primary - region_bytes,
            primary + region_bytes,
        )
        .unwrap();
        let mut regions = wpr_blob::stage_gp102(
            &mut heap,
            &pack,
            &wpr_inputs,
            &mut workspace,
            &mut scratch,
            &mut wpr_image,
            &mut composed,
        )
        .unwrap();
        assert_eq!(regions.primary_address(), primary);
        assert_eq!(regions.shadow_address(), primary - region_bytes);
        assert_eq!(u64::from(regions.allocation_bytes()), region_bytes);
        assert_eq!(regions.attributes(), [12, 12]);
        assert_eq!(composed.count, 5);
        assert_eq!(composed.total_bytes, 0xc6000);

        // ACR HS image patched with the granted WPR placement, and the SEC2 loader.
        let mut acr = vec![0xa5u8; sizes.acr_bytes + 64];
        let mut loader_buf = vec![0xa5u8; sizes.loader_bytes + 64];
        let mut io = FuseWord { word: 0, reads: 0 };
        let region = WprRegion {
            primary: regions.primary_address(),
            shadow: regions.shadow_address(),
            bytes: regions.allocation_bytes(),
            attributes: regions.attributes(),
        };
        let (acr_layout, acr_len) = {
            let image =
                gp106_acr::prepare(&mut io, &pack, &mut workspace, &mut acr[..sizes.acr_bytes])
                    .unwrap()
                    .unwrap();
            gp106_acr::patch_wpr(image.bytes, image.layout, region).unwrap();
            (image.layout, image.bytes.len())
        };
        assert_eq!(io.reads, 2);
        let (loader_entry, loader_len) = {
            let loader = gp106_acr::prepare_loader(
                &pack,
                &mut workspace,
                &mut loader_buf[..sizes.loader_bytes],
                0x400,
            )
            .unwrap()
            .unwrap();
            let entry = loader.entry;
            let len = loader.code.len();
            gp106_sec2_boot::Loader::new(&loader_buf[..len], entry, 0x400).unwrap();
            (entry, len)
        };

        // SEC2 address space: six pages + HS image, disjoint from the WPR regions.
        let page_base = 0x0001_8000_0000u64;
        let mapping = Mapping::new(
            [
                page_base,
                page_base + 0x1000,
                page_base + 0x2000,
                page_base + 0x3000,
                page_base + 0x4000,
                page_base + 0x5000,
            ],
            page_base + 0x10000,
            acr_len as u32,
        )
        .unwrap();
        let mut pages = vec![0u8; STORAGE_BYTES];
        mapping.prepare(&mut pages).unwrap();
        let descriptor = mapping.dma_descriptor(acr_layout).unwrap();
        assert_eq!(crate::le::idx::u32(&descriptor, 0x20), 1);
        assert_eq!(mapping.image(), page_base + 0x10000);

        // PRAMIN-upload the composed images into the shared mock framebuffer service.
        let mut memory = crate::gpu::gp106_upload::tests::mock::Memory::new();
        memory.default = 0;
        let mut window = Window::new();
        let wpr_slice = &mut wpr_image[..region.bytes as usize];
        gp106_upload::upload(
            &mut memory,
            &mut window,
            &mapping,
            region,
            gp106_upload::Images {
                hs: &acr[..acr_len],
                wpr: wpr_slice,
                logical_bytes: composed.total_bytes,
                pages: &pages,
            },
        )
        .unwrap();
        assert_eq!(
            memory.bytes(region.primary, composed.total_bytes as usize),
            wpr_image[..composed.total_bytes as usize]
        );
        assert_eq!(
            memory.bytes(region.shadow, region.bytes as usize),
            memory.bytes(region.primary, region.bytes as usize)
        );
        assert_eq!(memory.bytes(mapping.image(), acr_len), acr[..acr_len]);
        for index in 0..PAGES {
            assert_eq!(
                memory.bytes(mapping.address(index), 4096),
                pages[index * 4096..(index + 1) * 4096]
            );
        }
        assert_eq!(loader_len, 512);
        assert_eq!(loader_entry, 0xfd);
        regions.release().unwrap();
        assert!(heap
            .free_ranges()
            .contains(&(primary - region_bytes, primary + region_bytes)));
    }
}
