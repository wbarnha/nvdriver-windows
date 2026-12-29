//! Offline GP10x Stage E graphics plan validation from the staged container.
//!
//! Validates the FECS/GPCCS bootloader/metadata/signature records and decodes
//! the GP102/GP10x GR netlist into the `gp104_gr_boot::NetlistInitLists`
//! consumed by `gp104_gr_boot::init_gr` / `create_golden`. Pure host-side:
//! no register access, DMA or firmware upload.

#![forbid(unsafe_code)]

use crate::gpu::firmware_pack::{is_gp10x_chip, Gp102Role, MissingPascalRole, Pack, Record};
use crate::gpu::firmware_unpack::{self, Limits, Workspace};
use crate::gpu::gp104_gr_boot::{NetlistError, NetlistInitLists};
use crate::gpu::gr_global_buffers::{self, GP106_FAMILY};
use crate::gpu::gr_golden::GlobalCtxBuffers;
use crate::gpu::lsf_image::Signature;

/// Pascal GR instance-block page (FECS bind operand).
pub const GR_INSTANCE_BYTES: u64 = 0x1000;
/// Private GPU virtual base for the pre-GSP GR staging buffers (top 64 GiB of
/// the 40-bit GP-entry segment, disjoint from the channel window at
/// `0xFF_E000_0000..0x1_0000_0000`).
pub const GR_STAGING_VA_BASE: u64 = 0x0000_00f0_0000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    UnsupportedChip(u32),
    MissingRole(MissingPascalRole),
    Signature(Gp102Role),
    Unpack(firmware_unpack::Kind),
    Netlist(NetlistError),
    Buffer,
}

fn record<'a>(pack: &Pack<'a>, role: Gp102Role) -> Result<Record<'a>, Error> {
    pack.gp102(role)
        .ok_or(Error::MissingRole(MissingPascalRole::Gp102(role)))
}

/// Decoded size of the GR netlist record (caller scratch requirement).
pub fn netlist_scratch_bytes(pack: &Pack<'_>) -> Result<usize, Error> {
    Ok(record(pack, Gp102Role::GrNetlist)?.header.decoded_size as usize)
}

/// Geometry of the pre-GSP GP10x GR staging buffers: a 4 KiB instance block
/// followed by the three global context buffers in one contiguous VRAM range,
/// with each buffer's GPU virtual address inside [`GR_STAGING_VA_BASE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrPlan {
    pub instance_bytes: u64,
    pub bundle_offset: u64,
    pub bundle_bytes: u32,
    pub pagepool_offset: u64,
    pub pagepool_bytes: u32,
    pub attrib_offset: u64,
    pub attrib_bytes: u32,
    pub total_bytes: u64,
    pub netlist_bytes: usize,
}

impl GrPlan {
    pub const EMPTY: Self = Self {
        instance_bytes: 0,
        bundle_offset: 0,
        bundle_bytes: 0,
        pagepool_offset: 0,
        pagepool_bytes: 0,
        attrib_offset: 0,
        attrib_bytes: 0,
        total_bytes: 0,
        netlist_bytes: 0,
    };

    pub const fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    /// GPU virtual addresses and sizes for `gr_golden::create_golden_diag_gp10x`.
    pub const fn global_ctx_buffers(&self) -> GlobalCtxBuffers {
        GlobalCtxBuffers {
            bundle_cb_va: GR_STAGING_VA_BASE + self.bundle_offset,
            bundle_cb_size: self.bundle_bytes,
            pagepool_va: GR_STAGING_VA_BASE + self.pagepool_offset,
            attrib_cb_va: GR_STAGING_VA_BASE + self.attrib_offset,
            attrib_cb_size: self.attrib_bytes,
        }
    }
}

const fn align_up(value: u64, alignment: u64) -> Option<u64> {
    let mask = alignment - 1;
    match value.checked_add(mask) {
        Some(sum) => Some(sum & !mask),
        None => None,
    }
}

/// Builds the GP10x (GP107/GP108 included) GR staging plan from the staged
/// container. Validates the 22 GP10x roles for `chip_id`, the FECS/GPCCS
/// bootloader/metadata/signature records and the GR netlist size, and derives
/// the global context buffer sizes from the stock GP106/GP10x family rules
/// (`GP106_FAMILY`: bundle 0x3000, pagepool 0x20000, attribute 0x207c00).
pub fn plan(pack: &Pack<'_>, chip_id: u32) -> Result<GrPlan, Error> {
    if !is_gp10x_chip(chip_id) {
        return Err(Error::UnsupportedChip(chip_id));
    }
    pack.validate_for_chip(chip_id)
        .map_err(Error::MissingRole)?;
    validate_fecs_and_gpccs(pack)?;
    let netlist_bytes = netlist_scratch_bytes(pack)?;
    let family = &GP106_FAMILY;
    let tpcs = gr_global_buffers::tpcs_before_init(&family.chip).ok_or(Error::Buffer)?;
    let bundle_bytes = gr_global_buffers::bundle_cb(family)
        .ok_or(Error::Buffer)?
        .bytes;
    let pagepool_bytes = gr_global_buffers::pagepool(family, false)
        .ok_or(Error::Buffer)?
        .bytes;
    let attrib_bytes = gr_global_buffers::attribute_cb(family, tpcs, family.chip.id_14)
        .ok_or(Error::Buffer)?
        .bytes;
    if netlist_bytes == 0 || bundle_bytes == 0 || pagepool_bytes == 0 || attrib_bytes == 0 {
        return Err(Error::Buffer);
    }
    let bundle_offset = GR_INSTANCE_BYTES;
    let pagepool_offset = align_up(
        bundle_offset
            .checked_add(u64::from(bundle_bytes))
            .ok_or(Error::Buffer)?,
        0x100,
    )
    .ok_or(Error::Buffer)?;
    let attrib_offset = align_up(
        pagepool_offset
            .checked_add(u64::from(pagepool_bytes))
            .ok_or(Error::Buffer)?,
        0x1000,
    )
    .ok_or(Error::Buffer)?;
    let total_bytes = attrib_offset
        .checked_add(u64::from(attrib_bytes))
        .ok_or(Error::Buffer)?;
    if total_bytes > 1u64 << 37
        || GR_STAGING_VA_BASE
            .checked_add(total_bytes)
            .is_none_or(|end| end > 1u64 << 40)
    {
        return Err(Error::Buffer);
    }
    Ok(GrPlan {
        instance_bytes: GR_INSTANCE_BYTES,
        bundle_offset,
        bundle_bytes,
        pagepool_offset,
        pagepool_bytes,
        attrib_offset,
        attrib_bytes,
        total_bytes,
        netlist_bytes,
    })
}

/// Checks the FECS (`falcon_id 2`) and GPCCS (`falcon_id 3`) bootloader,
/// metadata and signature records carried by the container.
pub fn validate_fecs_and_gpccs(pack: &Pack<'_>) -> Result<(), Error> {
    for (bl, desc, sig, falcon_id) in [
        (
            Gp102Role::FecsBl,
            Gp102Role::FecsBlDesc,
            Gp102Role::FecsSig,
            2,
        ),
        (
            Gp102Role::GpccsBl,
            Gp102Role::GpccsBlDesc,
            Gp102Role::GpccsSig,
            3,
        ),
    ] {
        let bootloader = record(pack, bl)?;
        let metadata = record(pack, desc)?;
        let signature = record(pack, sig)?;
        if bootloader.header.decoded_size == 0
            || metadata.header.decoded_size != 24
            || signature.header.flags & 1 != 0
            || signature.stored.len() != 192
        {
            return Err(Error::Signature(sig));
        }
        let parsed = Signature::parse(signature.stored).map_err(|_| Error::Signature(sig))?;
        if parsed.falcon_id() != falcon_id {
            return Err(Error::Signature(sig));
        }
    }
    Ok(())
}

/// Validates the graphics records and decodes the GR netlist into the four
/// init lists (plus optional VEID bundle) for `gp104_gr_boot`.
pub fn parse_netlist<'a>(
    pack: &Pack<'_>,
    scratch: &'a mut [u8],
    workspace: &mut Workspace,
) -> Result<NetlistInitLists<'a>, Error> {
    let netlist = record(pack, Gp102Role::GrNetlist)?;
    validate_fecs_and_gpccs(pack)?;
    let bytes = netlist.header.decoded_size as usize;
    let target = scratch.get_mut(..bytes).ok_or(Error::Buffer)?;
    firmware_unpack::unpack(
        netlist.header,
        netlist.stored,
        target,
        workspace,
        Limits {
            max_output: bytes,
            max_blocks: 4096,
            max_symbols: 1 << 24,
        },
    )
    .map_err(|failure| Error::Unpack(failure.kind))?;
    NetlistInitLists::parse(target).map_err(Error::Netlist)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::firmware_pack::tests::{build, synthetic_pascal, Row};
    use std::boxed::Box;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn missing_graphics_records_are_reported() {
        // The synthetic container's signature bytes are 0x3c-pattern, so the
        // Falcon-id check rejects FecsSig before the netlist is unpacked.
        let bytes = synthetic_pascal();
        let pack = Pack::parse(&bytes).unwrap();
        assert_eq!(netlist_scratch_bytes(&pack), Ok(90504));
        assert_eq!(
            validate_fecs_and_gpccs(&pack),
            Err(Error::Signature(Gp102Role::FecsSig))
        );

        let specs: Vec<_> = Gp102Role::ALL
            .iter()
            .filter(|role| **role != Gp102Role::GrNetlist)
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
        let mut workspace = Box::new(Workspace::new());
        let mut scratch = vec![0u8; 64];
        assert_eq!(
            parse_netlist(&pack, &mut scratch, &mut workspace),
            Err(Error::MissingRole(MissingPascalRole::Gp102(
                Gp102Role::GrNetlist
            )))
        );
    }

    #[test]
    fn gr_plan_rejects_non_gp10x_and_builds_gp10x_layout_from_container() {
        let synthetic = synthetic_pascal();
        let synthetic_pack = Pack::parse(&synthetic).unwrap();
        assert_eq!(
            plan(&synthetic_pack, 0x140),
            Err(Error::UnsupportedChip(0x140))
        );
        assert_eq!(
            plan(&synthetic_pack, 0x137),
            Err(Error::Signature(Gp102Role::FecsSig))
        );

        let Some(path) = std::env::var_os("NV_WIN_PASCAL_FIRMWARE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let pack = Pack::parse(&bytes).unwrap();
        let plan = plan(&pack, 0x137).expect("GP107 GR plan");
        assert_eq!(plan.instance_bytes, 0x1000);
        assert_eq!(plan.bundle_bytes, 0x3000);
        assert_eq!(plan.pagepool_bytes, 0x2_0000);
        assert_eq!(plan.attrib_bytes, 0x20_7c00);
        assert_eq!(plan.bundle_offset, 0x1000);
        assert_eq!(plan.pagepool_offset, 0x4000);
        assert_eq!(plan.attrib_offset, 0x2_4000);
        assert_eq!(plan.total_bytes, 0x22_bc00);
        assert_eq!(plan.netlist_bytes, 90_504);
        let cb = plan.global_ctx_buffers();
        assert_eq!(cb.bundle_cb_va, GR_STAGING_VA_BASE + 0x1000);
        assert_eq!(cb.pagepool_va, GR_STAGING_VA_BASE + 0x4000);
        assert_eq!(cb.attrib_cb_va, GR_STAGING_VA_BASE + 0x2_4000);
        assert_eq!(cb.bundle_cb_size, 0x3000);
        assert_eq!(cb.attrib_cb_size, 0x20_7c00);
        assert_eq!(cb.bundle_cb_va & 0xff, 0);
        assert_eq!(cb.pagepool_va & 0xff, 0);
        assert_eq!(cb.attrib_cb_va & 0xfff, 0);
        assert!(GR_STAGING_VA_BASE + plan.total_bytes <= 1u64 << 40);
    }
}
