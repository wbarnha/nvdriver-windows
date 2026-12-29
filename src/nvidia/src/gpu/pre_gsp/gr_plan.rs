//! Offline GP10x Stage E graphics plan validation from the staged container.
//!
//! Validates the FECS/GPCCS bootloader/metadata/signature records and decodes
//! the GP102/GP10x GR netlist into the `gp104_gr_boot::NetlistInitLists`
//! consumed by `gp104_gr_boot::init_gr` / `create_golden`. Pure host-side:
//! no register access, DMA or firmware upload.

#![forbid(unsafe_code)]

use crate::gpu::firmware_pack::{Gp102Role, MissingPascalRole, Pack, Record};
use crate::gpu::firmware_unpack::{self, Limits, Workspace};
use crate::gpu::gp104_gr_boot::{NetlistError, NetlistInitLists};
use crate::gpu::lsf_image::Signature;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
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
}
