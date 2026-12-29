//! Offline GP10x Stage D PMU layout planning from the staged container.
//!
//! Decodes the PMU LS loader layout (`Gp10xRole::PmuLsLayout`), validates the
//! PMU image (`PmuLsImage`) and signature (`PmuLsSig`, Falcon 0), places the
//! PMU instance/surface framebuffer range with `gp104_pmu_init::Framebuffer::place`
//! and builds the `pmu_ls_start::Inputs` for the authenticated PMU start.
//! Pure host-side: no register access, DMA or firmware upload.

#![forbid(unsafe_code)]

use crate::gpu::firmware_pack::{Gp10xRole, MissingPascalRole, Pack, Record};
use crate::gpu::firmware_unpack::{self, Limits, Workspace};
use crate::gpu::gp104_pmu_init::{self, Framebuffer};
use crate::gpu::lsf_entry::{self, Loader};
use crate::gpu::lsf_image::Signature;
use crate::gpu::pmu_ls_start;
use nv_win_abi::NvStatus;

/// GP107 PMU boot vector (`BOOT_VECTOR` in the Linux GP107 PMU path).
pub const GP107_BOOT_VECTOR: u32 = 0x5e00;
/// GP107 PMU OS word (`OS_WORD` in the Linux GP107 PMU path).
pub const GP107_OS_VERSION: u32 = 0x0249_8436;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    MissingRole(MissingPascalRole),
    Unpack(firmware_unpack::Kind),
    Signature,
    Loader(lsf_entry::Error),
    Layout,
    Buffer,
    Placement(NvStatus),
}

/// Board-dependent PMU Load inputs that are not in the firmware container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoardFlags {
    pub buffer: bool,
    pub gpu_90c: bool,
    pub gpu_916: bool,
    pub gpu_6d59: bool,
    pub argument_cb0: u32,
    pub gcx: bool,
    pub lpwr_gating: bool,
    pub second_surface: bool,
}

/// Validated PMU firmware metadata, framebuffer placement and `load` inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmuPlan {
    pub loader: Loader,
    pub image_bytes: u32,
    pub signature_version: u32,
    pub framebuffer: Framebuffer,
    pub inputs: pmu_ls_start::Inputs,
}

/// Decoded size of the PMU LS layout record (caller scratch requirement).
pub fn scratch_bytes(pack: &Pack<'_>) -> Result<usize, Error> {
    let layout = pack
        .gp10x(Gp10xRole::PmuLsLayout)
        .ok_or(Error::MissingRole(MissingPascalRole::Gp10x(
            Gp10xRole::PmuLsLayout,
        )))?;
    Ok(layout.header.decoded_size as usize)
}

fn decode_layout(
    record: &Record<'_>,
    scratch: &mut [u8],
    workspace: &mut Workspace,
) -> Result<(), Error> {
    let bytes = record.header.decoded_size as usize;
    let target = scratch.get_mut(..bytes).ok_or(Error::Buffer)?;
    firmware_unpack::unpack(
        record.header,
        record.stored,
        target,
        workspace,
        Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .map(|_| ())
    .map_err(|failure| Error::Unpack(failure.kind))
}

/// Builds the Stage D PMU plan at `[start, limit)` framebuffer range.
pub fn plan(
    pack: &Pack<'_>,
    start: u64,
    limit: u64,
    scratch: &mut [u8],
    workspace: &mut Workspace,
    board: BoardFlags,
) -> Result<PmuPlan, Error> {
    let layout_record = pack
        .gp10x(Gp10xRole::PmuLsLayout)
        .ok_or(Error::MissingRole(MissingPascalRole::Gp10x(
            Gp10xRole::PmuLsLayout,
        )))?;
    let image_record =
        pack.gp10x(Gp10xRole::PmuLsImage)
            .ok_or(Error::MissingRole(MissingPascalRole::Gp10x(
                Gp10xRole::PmuLsImage,
            )))?;
    let signature_record =
        pack.gp10x(Gp10xRole::PmuLsSig)
            .ok_or(Error::MissingRole(MissingPascalRole::Gp10x(
                Gp10xRole::PmuLsSig,
            )))?;
    if signature_record.header.flags & 1 != 0 || signature_record.stored.len() != 192 {
        return Err(Error::Signature);
    }
    let signature = Signature::parse(signature_record.stored).map_err(|_| Error::Signature)?;
    if signature.falcon_id() != 0 {
        return Err(Error::Signature);
    }
    decode_layout(&layout_record, scratch, workspace)?;
    let layout = &scratch[..layout_record.header.decoded_size as usize];
    let loader = Loader::parse(layout).map_err(Error::Loader)?;
    let image_bytes = image_record.header.decoded_size;
    let app_end = loader
        .app_start
        .checked_add(loader.app_size)
        .ok_or(Error::Layout)?;
    let code_end = loader
        .code_offset
        .checked_add(loader.code_size)
        .ok_or(Error::Layout)?;
    let data_end = loader
        .data_offset
        .checked_add(loader.data_size)
        .ok_or(Error::Layout)?;
    if loader.bootloader_size == 0
        || loader.bootloader_size > image_bytes
        || loader.app_size == 0
        || app_end > image_bytes
        || code_end > loader.app_size
        || data_end > loader.app_size
    {
        return Err(Error::Layout);
    }
    let framebuffer = Framebuffer::place(start, limit).map_err(Error::Placement)?;
    let inputs = pmu_ls_start::Inputs {
        instance_address: framebuffer.instance,
        surface_address: framebuffer.surface,
        surface_bytes: gp104_pmu_init::SURFACE_BYTES,
        buffer: board.buffer,
        boot_vector: GP107_BOOT_VECTOR,
        os_version: GP107_OS_VERSION,
        gpu_90c: board.gpu_90c,
        gpu_916: board.gpu_916,
        gpu_6d59: board.gpu_6d59,
        argument_cb0: board.argument_cb0,
        gcx: board.gcx,
        lpwr_gating: board.lpwr_gating,
        second_surface: board.second_surface,
    };
    Ok(PmuPlan {
        loader,
        image_bytes,
        signature_version: signature.version(),
        framebuffer,
        inputs,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::firmware_pack::tests::{build, synthetic_gp10x, Row};
    use std::boxed::Box;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn plan_checks_roles_then_signature() {
        let bytes = synthetic_gp10x();
        let pack = Pack::parse(&bytes).unwrap();
        let mut workspace = Box::new(Workspace::new());
        let mut scratch = vec![0u8; scratch_bytes(&pack).unwrap()];
        assert_eq!(scratch_bytes(&pack), Ok(940));
        // Synthetic signatures carry 0x3c3c3c3c as Falcon id, not PMU 0.
        assert_eq!(
            plan(
                &pack,
                0x1000_0000,
                0x1020_f000,
                &mut scratch,
                &mut workspace,
                BoardFlags::default(),
            ),
            Err(Error::Signature)
        );

        let specs: Vec<_> = Gp10xRole::ALL
            .iter()
            .filter(|role| **role != Gp10xRole::PmuLsImage)
            .map(|role| role.spec())
            .collect();
        let payloads: Vec<Vec<u8>> = specs
            .iter()
            .map(|spec| vec![0x3c; spec.stored_size as usize])
            .collect();
        let rows: Vec<Row<'_>> = specs
            .iter()
            .zip(&payloads)
            .map(|(spec, payload)| {
                (
                    spec.descriptor,
                    spec.bundle,
                    spec.tag,
                    spec.decoded_size,
                    spec.flags,
                    payload.as_slice(),
                )
            })
            .collect();
        let bytes = build(&rows);
        let pack = Pack::parse(&bytes).unwrap();
        assert_eq!(
            plan(
                &pack,
                0x1000_0000,
                0x1020_f000,
                &mut scratch,
                &mut workspace,
                BoardFlags::default(),
            ),
            Err(Error::MissingRole(MissingPascalRole::Gp10x(
                Gp10xRole::PmuLsImage
            )))
        );
    }
}
