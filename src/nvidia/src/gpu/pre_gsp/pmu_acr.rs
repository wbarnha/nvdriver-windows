//! GP107 PMU ACR six-client shadow plan (offline).
//!
//! Ties the GP107 PMU register inputs (`0x10ac08`, `0x10a108`, `0x87108`,
//! `0x21644`, `0x627108`) to `wpr_blob::Firmware::Gp107` and the 256 KiB
//! shadow/protected-region relationship of the GP107 ACR load descriptor
//! (`gp107_acr::AcrFirmware::prepare_load` in the Linux reference): shadow,
//! protected and size are all `0x40000`-aligned, `protected = shadow + size`,
//! and `protected + size` fits the 40-bit page-number field. Pure host-side:
//! no register access, DMA or upload.

#![forbid(unsafe_code)]

use super::start::PreGspConfig;
use crate::gpu::firmware_pack::Pack;
use crate::gpu::firmware_unpack::Workspace;
use crate::gpu::wpr_blob::{self, Composed, Firmware, Inputs};

/// GP107 die chip id (`boot0` chip id, GTX 1050 Mobile dock is `0x137`).
pub const GP107_CHIP_ID: u32 = 0x137;
/// Display-processor Falcon IMEM/DMEM configuration register (`0x627108`).
pub const REG_DPU_HWCFG_627108: u32 = 0x0062_7108;
/// Full six-client GP107 PMU ACR region: 256 KiB.
pub const FULL_REGION_BYTES: u32 = 0x10_0000;
/// Four-client compute-only region: 192 KiB.
pub const COMPUTE_REGION_BYTES: u32 = 0xc_0000;
/// Alignment of the GP107 ACR shadow/protected/size triple and WPR region.
pub const REGION_ALIGNMENT: u32 = 0x4_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Wpr(wpr_blob::Error),
    /// Shadow/protected/size is not 0x40000-aligned or does not fit.
    Region,
    /// The composed request is not the expected GP107 256 KiB region.
    Size,
}

/// Whether a read of `0x627108` returned a usable value (not all-ones or the
/// PRI-fault pattern).
pub const fn is_readable_dpu_hwcfg(word: u32) -> bool {
    word != u32::MAX && word & 0xfff0_0000 != 0xbad0_0000
}

/// Builds the GP107 WPR composer inputs from the preflight configuration and
/// the DPU configuration word read from `0x627108`.
pub const fn inputs(config: &PreGspConfig, dpu_hwcfg: u32, region_base: u64) -> Inputs {
    Inputs {
        region_base,
        pmu_debug_word: config.debug_word,
        nvdec_select_word: if config.nvdec_select & 1 != 0 {
            Some(1)
        } else {
            None
        },
        pmu_hwcfg: config.pmu_hwcfg,
        sec2_hwcfg: config.sec2_hwcfg,
        dpu_hwcfg,
    }
}

/// Validates the GP107 ACR shadow/protected/size layout.
pub fn check_region(shadow: u64, protected: u64, size: u32) -> Result<(), Error> {
    let end = protected
        .checked_add(u64::from(size))
        .ok_or(Error::Region)?;
    if size == 0
        || u64::from(size) & u64::from(REGION_ALIGNMENT - 1) != 0
        || (shadow | protected) & u64::from(REGION_ALIGNMENT - 1) != 0
        || shadow.checked_add(u64::from(size)) != Some(protected)
        || end >> 8 > u64::from(u32::MAX)
    {
        return Err(Error::Region);
    }
    Ok(())
}

/// Scratch bytes needed by [`compose`] for the selected NVDec mode.
pub fn scratch_bytes(pack: &Pack<'_>, inputs: &Inputs) -> Result<usize, Error> {
    Firmware::Gp107
        .scratch_bytes(pack, inputs.nvdec_select_word)
        .map_err(Error::Wpr)
}

/// Expected region size: `0x100000` with NVDEC registered, `0xc0000` without.
pub const fn expected_region_bytes(inputs: &Inputs) -> u32 {
    if inputs.nvdec_select_word.is_some() {
        FULL_REGION_BYTES
    } else {
        COMPUTE_REGION_BYTES
    }
}

/// Composes the GP107 PMU ACR shadow at `inputs.region_base` (which must be
/// `0x40000`-aligned) and checks that the request matches the GP107 region.
#[allow(clippy::too_many_arguments)]
pub fn compose(
    pack: &Pack<'_>,
    inputs: &Inputs,
    workspace: &mut Workspace,
    scratch: &mut [u8],
    output: &mut [u8],
    composed: &mut Composed,
) -> Result<(), Error> {
    if inputs.region_base & u64::from(REGION_ALIGNMENT - 1) != 0 {
        return Err(Error::Region);
    }
    let expected = expected_region_bytes(inputs);
    if output.len() < expected as usize {
        return Err(Error::Size);
    }
    Firmware::Gp107
        .compose_into(pack, inputs, workspace, scratch, output, composed)
        .map_err(Error::Wpr)?;
    if composed.total_bytes != expected
        || composed.request.logical_bytes != expected
        || composed.request.allocation_bytes != expected
        || composed.request.alignment != REGION_ALIGNMENT
        || composed.request.attributes != [12, 12]
        || composed.count
            != if inputs.nvdec_select_word.is_some() {
                6
            } else {
                4
            }
    {
        return Err(Error::Size);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::boxed::Box;

    fn config() -> PreGspConfig {
        PreGspConfig {
            debug_word: 0,
            pmu_hwcfg: 0x400e_0100,
            sec2_hwcfg: 0x2042_0100,
            nvdec_select: 1,
        }
    }

    #[test]
    fn region_rules_and_readable_dpu_word() {
        assert!(is_readable_dpu_hwcfg(0x400e_0100));
        assert!(!is_readable_dpu_hwcfg(u32::MAX));
        assert!(!is_readable_dpu_hwcfg(0xbadf_1234));
        assert_eq!(
            check_region(0x1000_0000, 0x1010_0000, FULL_REGION_BYTES),
            Ok(())
        );
        assert_eq!(
            check_region(0x1002_0000, 0x1012_0000, FULL_REGION_BYTES),
            Err(Error::Region)
        );
        assert_eq!(
            check_region(0x1000_0000, 0x1008_0000, FULL_REGION_BYTES),
            Err(Error::Region)
        );
        assert_eq!(
            check_region(0x1000_0000, 0x1010_0000, 0),
            Err(Error::Region)
        );
        assert_eq!(
            check_region(0x1000_0000, 0x1010_0000, 0x4_0001),
            Err(Error::Region)
        );
        // end >> 8 must fit u32: protected + size <= (u32::MAX + 1) << 8.
        let high = 0x100_0000_0000u64;
        assert_eq!(
            check_region(high, high + 0x10_0000, FULL_REGION_BYTES),
            Err(Error::Region)
        );
    }

    #[test]
    fn inputs_map_nvdec_select_and_dpu_word() {
        let mut cfg = config();
        let out = inputs(&cfg, 0x400e_0100, 0x1000_0000);
        assert_eq!(out.pmu_debug_word, 0);
        assert_eq!(out.pmu_hwcfg, 0x400e_0100);
        assert_eq!(out.sec2_hwcfg, 0x2042_0100);
        assert_eq!(out.nvdec_select_word, Some(1));
        assert_eq!(out.dpu_hwcfg, 0x400e_0100);
        assert_eq!(out.region_base, 0x1000_0000);
        cfg.nvdec_select = 0;
        let no_video = inputs(&cfg, 0x400e_0100, 0);
        assert_eq!(no_video.nvdec_select_word, None);
        assert_eq!(expected_region_bytes(&no_video), COMPUTE_REGION_BYTES);
        assert_eq!(expected_region_bytes(&out), FULL_REGION_BYTES);
    }

    #[test]
    fn composes_six_and_four_client_gp107_pmu_acr_shadow_from_container() {
        let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
            std::eprintln!("NV_WIN_PASCAL_FIRMWARE unset; skipping");
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let pack = Pack::parse(&bytes).unwrap();
        let mut workspace = Box::new(Workspace::new());
        let cfg = config();
        let full = inputs(&cfg, 0x400e_0100, 0x0001_7fe0_0000);
        let scratch_len = scratch_bytes(&pack, &full).unwrap();
        let mut scratch = std::vec![0xa5u8; scratch_len + 64];
        let mut output = std::vec![0xa5u8; 0x10_0000];
        let mut composed = Composed::EMPTY;
        compose(
            &pack,
            &full,
            &mut workspace,
            &mut scratch,
            &mut output,
            &mut composed,
        )
        .unwrap();
        assert_eq!(composed.count, 6);
        assert_eq!(composed.total_bytes, FULL_REGION_BYTES);
        assert_eq!(composed.request.alignment, REGION_ALIGNMENT);
        assert_eq!(composed.request.attributes, [12, 12]);
        assert!(output[FULL_REGION_BYTES as usize..]
            .iter()
            .all(|&byte| byte == 0xa5));
        assert!(scratch[scratch_len..].iter().all(|&byte| byte == 0xa5));
        assert_eq!(
            check_region(0x0001_7fe0_0000, 0x0001_7ff0_0000, FULL_REGION_BYTES),
            Ok(())
        );

        // Compute-only: four clients, 0xc0000 region, no DPU.
        let mut no_video = full;
        no_video.nvdec_select_word = None;
        let scratch_len = scratch_bytes(&pack, &no_video).unwrap();
        let mut scratch = std::vec![0xa5u8; scratch_len + 64];
        let mut output = std::vec![0xa5u8; 0x10_0000];
        let mut composed = Composed::EMPTY;
        compose(
            &pack,
            &no_video,
            &mut workspace,
            &mut scratch,
            &mut output,
            &mut composed,
        )
        .unwrap();
        assert_eq!(composed.count, 4);
        assert_eq!(composed.total_bytes, COMPUTE_REGION_BYTES);
        assert!(output[COMPUTE_REGION_BYTES as usize..]
            .iter()
            .all(|&byte| byte == 0xa5));

        // Misaligned base and short output are rejected before composition.
        let mut bad = full;
        bad.region_base = 0x0001_7fe2_0000;
        assert_eq!(
            compose(
                &pack,
                &bad,
                &mut workspace,
                &mut scratch,
                &mut output,
                &mut composed,
            ),
            Err(Error::Region)
        );
        let mut short = std::vec![0u8; 0x80000];
        assert_eq!(
            compose(
                &pack,
                &full,
                &mut workspace,
                &mut scratch,
                &mut short,
                &mut composed,
            ),
            Err(Error::Size)
        );
    }
}
