//! Read-only Pascal GP10x engine/FIFO topology discovery.
//!
//! Uses the stock GP104 OBJFIFO/PTOP profile (`engine_discovery::Profile::Gp104`)
//! through `EngineCache` to snapshot the PBDMA runlist masks and the 64 PTOP
//! device-info words, build the ordered 100-byte engine records (including the
//! trailing `SOFTWARE` row) and project the hardware rows onto the WDDM public
//! engine inventory. Only register reads are issued; no channel, FIFO or engine
//! state is changed.

#![forbid(unsafe_code)]

use crate::gpu::gp102_nonstall::{PtopError, Routing};
use crate::gpu::registers::RegisterIo;
use crate::gpu::timeout::GpuId;
use crate::gpu::RuntimeVariant;
use crate::mmu::engine_cache::{self, EngineCache};
use crate::mmu::engine_discovery::{self, Profile, Topology};
use crate::rmapi::engines::EngineInventory;
use nv_win_abi::NvStatus;

/// Maximum hardware engine records kept by the pre-GSP discovery cache (the
/// trailing `SOFTWARE` row fits in the same cache).
pub const MAX_RECORDS: usize = 16;
/// RM engine type of the graphics engine (`GRAPHICS`, descriptor `0xd334df00`).
pub const RM_TYPE_GRAPHICS: u32 = 1;
/// RM engine type range of the copy engines (`CE0..CE9`).
pub const RM_TYPE_COPY_FIRST: u32 = 9;
pub const RM_TYPE_COPY_LAST: u32 = 18;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Cache(engine_cache::Error),
    Discovery(engine_discovery::Error),
    Inventory(NvStatus),
    NoGraphics,
    DuplicateGraphics,
}

/// Hardware graphics-engine row fields needed by FIFO/channel bring-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrEngine {
    pub present: bool,
    pub descriptor: u32,
    pub fifo_tag: u8,
    pub runlist: u8,
    pub reset_bit: u8,
    pub interrupt_bit: u8,
    pub mc_index: u32,
    pub mmu_fault_id: u8,
    pub pbdmas: [u32; 2],
    pub pbdma_count: u8,
}

impl GrEngine {
    pub const EMPTY: Self = Self {
        present: false,
        descriptor: 0,
        fifo_tag: 0,
        runlist: 0,
        reset_bit: 0,
        interrupt_bit: 0,
        mc_index: 0,
        mmu_fault_id: 0,
        pbdmas: [0; 2],
        pbdma_count: 0,
    };
}

/// Discovered Pascal engine/FIFO inventory and graphics-engine summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnginePlan {
    pub inventory: EngineInventory,
    pub hardware_count: u8,
    pub copy_engines: u8,
    pub mask: [u64; 2],
    pub gr: GrEngine,
    /// PMC interrupt routing decoded from the same PTOP snapshot for the
    /// discovered graphics and present LCE rows.
    pub routing: Routing,
}

/// Reads the GP104-profile FIFO/PTOP topology from `io` into `scratch` (which
/// may be zeroed storage), builds the `cache` records and returns the WDDM
/// inventory plus the GR engine row. `cache` must be empty and have capacity
/// for every hardware row plus the trailing `SOFTWARE` row.
#[inline(never)]
pub fn discover_pascal<const N: usize>(
    io: &mut impl RegisterIo,
    gpu: GpuId,
    cache: &mut EngineCache<N>,
    scratch: &mut Topology,
) -> Result<EnginePlan, Error> {
    let owner = cache.adopt(gpu).map_err(Error::Cache)?;
    cache
        .discover_for(
            owner,
            io,
            RuntimeVariant::PfMonolithic,
            Profile::Gp104,
            scratch,
        )
        .map_err(|failure| match failure.error {
            engine_cache::Error::Discovery(error) => Error::Discovery(error),
            error => Error::Cache(error),
        })?;
    let published = cache.published(owner).map_err(Error::Cache)?;
    let hardware = published.hardware_count();
    let hardware_count =
        u8::try_from(hardware).map_err(|_| Error::Cache(engine_cache::Error::Capacity))?;
    let rows = &published.records()[..hardware];
    let inventory = EngineInventory::from_hardware_records(rows).map_err(Error::Inventory)?;
    let mut gr = GrEngine::EMPTY;
    let mut copy_engines = 0u8;
    let mut ce_present = 0u32;
    for row in rows {
        if row.device_type() == 0x13 && row.instance() < 32 {
            let inst = row.instance();
            if (inst as usize) < crate::gpu::gp102_nonstall::MAX_LCE {
                ce_present |= 1 << inst;
            }
        }
        let rm_type = row.rm_type();
        if rm_type == RM_TYPE_GRAPHICS {
            if gr.present {
                return Err(Error::DuplicateGraphics);
            }
            let pbdmas = row.pbdmas();
            gr = GrEngine {
                present: true,
                descriptor: row.descriptor(),
                fifo_tag: row.fifo_tag() as u8,
                runlist: row.runlist() as u8,
                reset_bit: row.reset_bit() as u8,
                interrupt_bit: row.interrupt_bit() as u8,
                mc_index: row.mc_index(),
                mmu_fault_id: row.mmu_fault_id() as u8,
                pbdmas: [
                    pbdmas.first().copied().unwrap_or(0),
                    pbdmas.get(1).copied().unwrap_or(0),
                ],
                pbdma_count: pbdmas.len() as u8,
            };
        } else if (RM_TYPE_COPY_FIRST..=RM_TYPE_COPY_LAST).contains(&rm_type) {
            copy_engines = copy_engines.saturating_add(1);
        }
    }
    if !gr.present {
        return Err(Error::NoGraphics);
    }
    let routing = match Routing::from_words(&scratch.device_words, ce_present) {
        Ok(routing) => routing,
        Err(PtopError::IncompleteChain) => {
            return Err(Error::Discovery(engine_discovery::Error::IncompleteChain));
        }
        Err(PtopError::Bar0Failed) => {
            return Err(Error::Discovery(engine_discovery::Error::MalformedChain));
        }
    };
    Ok(EnginePlan {
        inventory,
        hardware_count,
        copy_engines,
        mask: inventory.mask(),
        gr,
        routing,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::mmu::engine_cache::EngineCache;
    use crate::mmu::engine_discovery::Topology;
    use std::collections::BTreeMap;

    struct Regs(BTreeMap<u32, u32>);

    impl RegisterIo for Regs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(self.0.get(&offset).copied().unwrap_or(0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.0.insert(offset, value);
            Ok(())
        }
    }

    fn chain(
        regs: &mut BTreeMap<u32, u32>,
        index: usize,
        device_type: u32,
        tag: u32,
        interrupt_bit: u32,
    ) {
        let at = 0x22700 + index as u32 * 12;
        regs.insert(at, 0x8000_0000 | (device_type << 2) | 3);
        regs.insert(
            at + 4,
            0x8000_0000 | (tag << 26) | (interrupt_bit << 15) | 0x3e,
        );
        regs.insert(at + 8, (tag << 3) | 5);
    }

    #[test]
    fn gp104_topology_builds_inventory_and_graphics_row() {
        let mut regs = BTreeMap::new();
        regs.insert(0x2004, 1);
        regs.insert(0x2390, 1);
        chain(&mut regs, 0, 0, 0, 12); // GR0, runlist 0, tag 0
        chain(&mut regs, 1, 19, 1, 14); // CE0
        chain(&mut regs, 2, 13, 2, 16); // SEC2
        chain(&mut regs, 3, 16, 3, 17); // NVDEC
        let mut io = Regs(regs);
        let mut cache = EngineCache::<MAX_RECORDS>::new(GpuId(0x137)).unwrap();
        let mut scratch = Topology::EMPTY;
        let plan = discover_pascal(&mut io, GpuId(0x137), &mut cache, &mut scratch).unwrap();
        assert_eq!(plan.hardware_count, 4);
        assert_eq!(plan.copy_engines, 1);
        assert!(plan.gr.present);
        assert_eq!(plan.gr.descriptor, 0xd334_df00);
        assert_eq!(plan.gr.fifo_tag, 0);
        assert_eq!(plan.gr.runlist, 0);
        assert_eq!(plan.gr.interrupt_bit, 12);
        assert_eq!(plan.gr.mc_index, 0x54);
        assert_eq!(plan.gr.pbdmas[0], 0);
        assert_eq!(plan.gr.pbdma_count, 1);
        assert_eq!(plan.routing.gr_bit, 12);
        assert_eq!(plan.routing.ce_bit[0], 14);
        assert_eq!(plan.routing.ce_bit[1], u32::MAX);
        // Public bits: GR 1, CE0 9, NVDEC 19, SEC2 38.
        assert_eq!(plan.mask, [(1 << 1) | (1 << 9) | (1 << 19) | (1 << 38), 0]);
        assert_eq!(plan.inventory.mask(), plan.mask);
    }

    #[test]
    fn missing_or_zero_registers_fail_closed() {
        let mut io = Regs(BTreeMap::new());
        let mut cache = EngineCache::<MAX_RECORDS>::new(GpuId(0x137)).unwrap();
        let mut scratch = Topology::EMPTY;
        assert!(discover_pascal(&mut io, GpuId(0x137), &mut cache, &mut scratch).is_err());

        let mut regs = BTreeMap::new();
        regs.insert(0x2004, 1);
        regs.insert(0x2390, 1);
        chain(&mut regs, 0, 19, 0, 14); // CE0 only: no graphics engine
        let mut io = Regs(regs);
        let mut cache = EngineCache::<MAX_RECORDS>::new(GpuId(0x137)).unwrap();
        let mut scratch = Topology::EMPTY;
        assert_eq!(
            discover_pascal(&mut io, GpuId(0x137), &mut cache, &mut scratch),
            Err(Error::NoGraphics)
        );
    }
}
