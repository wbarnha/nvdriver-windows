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
use crate::gpu::legacy_hal::mmu_v2_pascal::{
    self, Aperture as PdeAperture, PdeMultiParams, PdeSingleParams,
};
use crate::gpu::lsf_image::Signature;
use crate::le::idx;
use crate::mmu::ramin::{self, Aperture as RaminAperture, BaseFeatures, RootDescriptor, Target};
use crate::mmu::v2_map::VA_LIMIT;
use crate::mmu::{self, Aperture as PteAperture, Architecture, Protection, Pte};

/// Pascal GR instance-block page (FECS bind operand).
pub const GR_INSTANCE_BYTES: u64 = 0x1000;
/// One Pascal small-page leaf table entry / 4 KiB mapping page.
pub const GR_PAGE_BYTES: u64 = 0x1000;
/// One dual PDE0 slot / small-page table spans 2 MiB.
pub const GR_PTE_SPAN: u64 = 0x20_0000;
/// Size of each hub MMU debug buffer (`gp100_secure_boot::memory::MMU_BUFFER_BYTES`).
pub const GR_MMU_BUFFER_BYTES: u32 = 0x2_0000;
/// Root, PDE2, PDE1 and dual PDE0 pages that precede the small PTE pages.
pub const GR_PAGE_TABLE_HEADER_PAGES: u64 = 4;
/// Private GPU virtual base for the pre-GSP GR staging buffers. It lives in
/// the driver's own PDE2[3] -> PDE1[511] window (the same subtree as the
/// channel slots) at `0xFF_E020_0000`, so the saved golden image's global
/// buffer VAs can be mapped identically into every live channel's WDDM root.
pub const GR_STAGING_VA_BASE: u64 = crate::mmu::pascal_wddm::GR_GLOBAL_VA_BASE;
/// Fixed golden/MAIN MAIN-context region appended to the staging range and
/// mapped as the FECS WFI target. Two MiB covers every GP107 FECS context
/// image and one private 2 MiB per-channel PDE0 slot.
pub const GR_MAIN_CONTEXT_BYTES: u64 = 0x20_0000;
/// Pascal physical video-memory address ceiling (`1 << 37`).
const VRAM_LIMIT: u64 = 1 << 37;
const VA_LIMIT_40: u64 = 1 << 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    UnsupportedChip(u32),
    MissingRole(MissingPascalRole),
    Signature(Gp102Role),
    Unpack(firmware_unpack::Kind),
    Netlist(NetlistError),
    Buffer,
    PageTable,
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
/// followed by the three global context buffers and the two hub MMU debug
/// buffers in one contiguous VRAM range, with each buffer's GPU virtual
/// address inside [`GR_STAGING_VA_BASE`]. The separate [`Self::page_table_bytes`]
/// block holds the Pascal PDE3/PDE2/PDE1/PDE0 and small PTE pages mapping the
/// range at [`GR_STAGING_VA_BASE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrPlan {
    pub instance_bytes: u64,
    pub bundle_offset: u64,
    pub bundle_bytes: u32,
    pub pagepool_offset: u64,
    pub pagepool_bytes: u32,
    pub attrib_offset: u64,
    pub attrib_bytes: u32,
    pub mmu_write_offset: u64,
    pub mmu_read_offset: u64,
    /// Staging range holding the instance page, global CBs and hub MMU debug
    /// buffers (`0x26c000` on GP107).
    pub total_bytes: u64,
    /// Golden/MAIN GR context region appended at [`Self::golden_ctx_offset`]
    /// (`0x20_0000` on a real GP10x plan; zero only on partial test plans).
    pub golden_ctx_bytes: u64,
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
        mmu_write_offset: 0,
        mmu_read_offset: 0,
        total_bytes: 0,
        golden_ctx_bytes: 0,
        netlist_bytes: 0,
    };

    pub const fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    /// Byte offset of the golden/MAIN context region from the start of the
    /// staging lease.
    pub const fn golden_ctx_offset(&self) -> u64 {
        self.total_bytes
    }

    /// Total staging+MAIN bytes mapped by the golden scratch page tables.
    pub const fn mapped_bytes(&self) -> u64 {
        self.total_bytes.saturating_add(self.golden_ctx_bytes)
    }

    /// GPU virtual address of the golden/MAIN context region.
    pub const fn golden_ctx_va(&self) -> u64 {
        GR_STAGING_VA_BASE.saturating_add(self.golden_ctx_offset())
    }

    /// Number of 2 MiB small-page leaf tables needed for [`Self::mapped_bytes`].
    pub fn page_table_pages(&self) -> Option<u64> {
        page_table_pages(self.mapped_bytes())
    }

    /// Bytes of the VRAM page-table block (root/PDE2/PDE1/dual PDE0 plus one
    /// small PTE page per 2 MiB span). `None` when the range cannot be mapped.
    pub fn page_table_bytes(&self) -> Option<u64> {
        self.page_table_pages()?
            .checked_add(GR_PAGE_TABLE_HEADER_PAGES)?
            .checked_mul(GR_PAGE_BYTES)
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

fn page_table_pages(total_bytes: u64) -> Option<u64> {
    if total_bytes == 0 || total_bytes > VRAM_LIMIT {
        return None;
    }
    let span = total_bytes.checked_add(GR_PTE_SPAN - 1)? / GR_PTE_SPAN;
    (span != 0 && span <= 256).then_some(span)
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
    let mmu_write_offset = align_up(
        attrib_offset
            .checked_add(u64::from(attrib_bytes))
            .ok_or(Error::Buffer)?,
        GR_PAGE_BYTES,
    )
    .ok_or(Error::Buffer)?;
    let mmu_read_offset = mmu_write_offset
        .checked_add(u64::from(GR_MMU_BUFFER_BYTES))
        .ok_or(Error::Buffer)?;
    let total_bytes = mmu_read_offset
        .checked_add(u64::from(GR_MMU_BUFFER_BYTES))
        .ok_or(Error::Buffer)?;
    let mapped_bytes = total_bytes
        .checked_add(GR_MAIN_CONTEXT_BYTES)
        .ok_or(Error::Buffer)?;
    if mapped_bytes > 1u64 << 37
        || total_bytes & (GR_PAGE_BYTES - 1) != 0
        || GR_STAGING_VA_BASE
            .checked_add(mapped_bytes)
            .is_none_or(|end| end > VA_LIMIT_40)
        || GR_STAGING_VA_BASE
            .checked_add(total_bytes)
            .is_none_or(|end| end > VA_LIMIT_40)
    {
        return Err(Error::Buffer);
    }
    let plan = GrPlan {
        instance_bytes: GR_INSTANCE_BYTES,
        bundle_offset,
        bundle_bytes,
        pagepool_offset,
        pagepool_bytes,
        attrib_offset,
        attrib_bytes,
        mmu_write_offset,
        mmu_read_offset,
        total_bytes,
        golden_ctx_bytes: GR_MAIN_CONTEXT_BYTES,
        netlist_bytes,
    };
    plan.page_table_bytes().ok_or(Error::Buffer)?;
    Ok(plan)
}

/// Builds the 4 KiB GR instance block page (`instance_page`, PDB at `+0x200`
/// and the 49-bit VA limit at `+0x208`) and the Pascal page-table block
/// (`tables`) that maps `staging_fb..staging_fb+total_bytes` at
/// [`GR_STAGING_VA_BASE`]. Both output buffers are written only after every
/// geometry check passes. The table block contains, in order: root PDE3, PDE2,
/// PDE1, dual PDE0 (small-table halves only), then one 4 KiB small PTE page per
/// 2 MiB span.
#[allow(clippy::too_many_arguments)]
pub fn build_page_tables(
    instance_fb: u64,
    staging_fb: u64,
    tables_fb: u64,
    total_bytes: u64,
    instance_page: &mut [u8],
    tables: &mut [u8],
) -> Result<(), Error> {
    if instance_page.len() != GR_PAGE_BYTES as usize {
        return Err(Error::Buffer);
    }
    let pte_pages = page_table_pages(total_bytes).ok_or(Error::PageTable)?;
    let table_bytes = (GR_PAGE_TABLE_HEADER_PAGES + pte_pages)
        .checked_mul(GR_PAGE_BYTES)
        .ok_or(Error::PageTable)?;
    if tables.len() as u64 != table_bytes {
        return Err(Error::Buffer);
    }
    let instance_end = instance_fb
        .checked_add(GR_INSTANCE_BYTES)
        .ok_or(Error::PageTable)?;
    let staging_end = staging_fb
        .checked_add(total_bytes)
        .ok_or(Error::PageTable)?;
    let tables_end = tables_fb.checked_add(table_bytes).ok_or(Error::PageTable)?;
    if instance_fb == 0
        || staging_fb == 0
        || tables_fb == 0
        || (instance_fb | staging_fb | tables_fb) & (GR_PAGE_BYTES - 1) != 0
        || instance_end > VRAM_LIMIT
        || staging_end > VRAM_LIMIT
        || tables_end > VRAM_LIMIT
        || GR_STAGING_VA_BASE
            .checked_add(total_bytes)
            .is_none_or(|end| end > VA_LIMIT_40)
    {
        return Err(Error::PageTable);
    }
    // The instance page may coincide with the start of the staging lease (as
    // the pre-GSP plan lays it out), but the page-table pages must not overlap
    // either the instance or the staging buffers.
    if (tables_fb < instance_end && instance_fb < tables_end)
        || (tables_fb < staging_end && staging_fb < tables_end)
    {
        return Err(Error::PageTable);
    }
    let walk = mmu_v2_pascal::walk_va(GR_STAGING_VA_BASE).map_err(|_| Error::PageTable)?;
    if walk.pte_4k != 0 || walk.pde0 as u64 + pte_pages > 256 {
        return Err(Error::PageTable);
    }
    let root_fb = tables_fb;
    let pd2_fb = root_fb + GR_PAGE_BYTES;
    let pd1_fb = pd2_fb + GR_PAGE_BYTES;
    let pd0_fb = pd1_fb + GR_PAGE_BYTES;
    let pte_base_fb = pd0_fb + GR_PAGE_BYTES;
    let pdb = ramin::encode_pdb(
        Some(RootDescriptor {
            dma_address: root_fb,
            aperture: RaminAperture::Video,
            volatile: false,
        }),
        Target::Base,
        false,
        BaseFeatures {
            version2: true,
            big_page_64k: true,
        },
    )
    .map_err(|_| Error::PageTable)?;
    if pdb.low.offset != 0x200 || pdb.high.offset != 0x204 {
        return Err(Error::PageTable);
    }

    idx::zero(instance_page);
    idx::zero(tables);
    idx::put_u32(instance_page, pdb.low.offset as usize, pdb.low.value);
    idx::put_u32(instance_page, pdb.high.offset as usize, pdb.high.value);
    idx::put_u64(instance_page, 0x208, VA_LIMIT - 1);

    let single = |addr: u64| -> u64 {
        mmu_v2_pascal::encode_pde_single(PdeSingleParams {
            aperture: PdeAperture::VideoMemory,
            volatile: false,
            addr,
        })
    };
    idx::put_u64(tables, (walk.pde3 as usize) * 8, single(pd2_fb));
    idx::put_u64(
        tables,
        GR_PAGE_BYTES as usize + (walk.pde2 as usize) * 8,
        single(pd1_fb),
    );
    idx::put_u64(
        tables,
        2 * GR_PAGE_BYTES as usize + (walk.pde1 as usize) * 8,
        single(pd0_fb),
    );
    let pages = total_bytes.div_ceil(GR_PAGE_BYTES);
    for index in 0..pte_pages {
        let pte_fb = pte_base_fb + index * GR_PAGE_BYTES;
        let pair = mmu_v2_pascal::encode_pde_multi(PdeMultiParams {
            aperture_big: PdeAperture::Invalid,
            vol_big: false,
            addr_big: 0,
            aperture_small: PdeAperture::VideoMemory,
            vol_small: false,
            addr_small: pte_fb,
        });
        let slot = walk.pde0 as u64 + index;
        let at = 3 * GR_PAGE_BYTES as usize + (slot as usize) * 16;
        idx::put_u64(tables, at, pair[0]);
        idx::put_u64(tables, at + 8, pair[1]);
        let first_page = index * 512;
        let last_page = ((index + 1) * 512).min(pages);
        for page in first_page..last_page {
            let phys = staging_fb
                .checked_add(page * GR_PAGE_BYTES)
                .ok_or(Error::PageTable)?;
            let pte = mmu::encode_pte(
                Architecture::Pascal,
                Pte {
                    address: phys,
                    aperture: PteAperture::Video,
                    protection: Protection::ReadWriteAtomic,
                    cached: true,
                    access_counters_disabled: false,
                },
                GR_PAGE_BYTES,
            )
            .map_err(|_| Error::PageTable)?;
            let pte_page = 4 + index;
            let entry = (page - first_page) * 8;
            idx::put_u64(
                tables,
                (pte_page * GR_PAGE_BYTES) as usize + entry as usize,
                pte,
            );
        }
    }
    Ok(())
}

/// Builds the full scratch GR instance/table images from `plan`: maps the
/// staging range plus the appended golden/MAIN context region, then writes the
/// FECS WFI pointer (`0x210`/`0x214`) and RAMFC GR target bit (`0xac` bit 16)
/// into the instance page. The caller must zero the mapped VRAM range, write
/// the golden header byte `+0x1c = 1` at `instance_fb + golden_ctx_offset()`
/// and upload both pages before starting FECS.
pub fn build_golden_page_tables(
    plan: &GrPlan,
    instance_fb: u64,
    tables_fb: u64,
    instance_page: &mut [u8],
    tables: &mut [u8],
) -> Result<(), Error> {
    if plan.golden_ctx_bytes == 0 {
        return Err(Error::Buffer);
    }
    build_page_tables(
        instance_fb,
        instance_fb,
        tables_fb,
        plan.mapped_bytes(),
        instance_page,
        tables,
    )?;
    let (lo, hi) =
        crate::gpu::pre_gsp::gr_ctx::wfi_ptr(plan.golden_ctx_va()).ok_or(Error::PageTable)?;
    idx::put_u32(
        instance_page,
        crate::gpu::pre_gsp::gr_ctx::WFI_PTR_LO as usize,
        lo,
    );
    idx::put_u32(
        instance_page,
        crate::gpu::pre_gsp::gr_ctx::WFI_PTR_HI as usize,
        hi,
    );
    idx::put_u32(
        instance_page,
        crate::gpu::pre_gsp::gr_ctx::RAMFC_TARGET as usize,
        crate::gpu::pre_gsp::gr_ctx::RAMFC_GR_VALID,
    );
    Ok(())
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
        assert_eq!(plan.mmu_write_offset, 0x22c000);
        assert_eq!(plan.mmu_read_offset, 0x24c000);
        assert_eq!(plan.total_bytes, 0x26c000);
        assert_eq!(plan.golden_ctx_offset(), 0x26c000);
        assert_eq!(plan.golden_ctx_bytes, GR_MAIN_CONTEXT_BYTES);
        assert_eq!(plan.mapped_bytes(), 0x46c000);
        assert_eq!(plan.golden_ctx_va(), GR_STAGING_VA_BASE + 0x26c000);
        assert_eq!(plan.page_table_bytes(), Some(0x7000));
        assert_eq!(plan.page_table_pages(), Some(3));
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
        assert_eq!(
            GR_STAGING_VA_BASE,
            crate::mmu::pascal_wddm::GR_GLOBAL_VA_BASE
        );
        assert!(GR_STAGING_VA_BASE + plan.mapped_bytes() <= 1u64 << 40);
        assert_eq!(GR_STAGING_VA_BASE >> 38 & 0x1ff, 3);
        assert_eq!((GR_STAGING_VA_BASE >> 29) & 0x1ff, 511);
    }

    #[test]
    fn page_tables_map_the_gr_staging_range_and_write_the_instance_pdb() {
        const INSTANCE: u64 = 0x1_0000;
        const STAGING: u64 = 0x20_0000;
        const TABLES: u64 = 0x80_0000;
        let mut instance = [0xa5u8; GR_PAGE_BYTES as usize];
        let mut tables = vec![0xa5u8; 0x6000];
        build_page_tables(
            INSTANCE,
            STAGING,
            TABLES,
            0x26c000,
            &mut instance,
            &mut tables,
        )
        .unwrap();
        let word =
            |bytes: &[u8], at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        // PDB low: root page in the video aperture with VER2 + 64K, no 0x30.
        assert_eq!(word(&instance, 0x200), 0x0000_0000_0080_0c00);
        assert_eq!(
            u32::from_le_bytes(instance[0x204..0x208].try_into().unwrap()),
            0
        );
        assert_eq!(word(&instance, 0x208), VA_LIMIT - 1);
        assert!(instance[..0x200].iter().all(|&byte| byte == 0));
        assert!(instance[0x210..].iter().all(|&byte| byte == 0));

        // PDE3[0] -> PDE2, PDE2[3] -> PDE1, PDE1[511] -> PDE0; the
        // private GR global window's PDE0 base is index 1.
        let walk = mmu_v2_pascal::walk_va(GR_STAGING_VA_BASE).unwrap();
        assert_eq!((walk.pde3, walk.pde2, walk.pde1, walk.pde0), (0, 3, 511, 1));
        assert_eq!(word(&tables, walk.pde3 as usize * 8), 0x8_0102);
        assert_eq!(word(&tables, 0x1000 + walk.pde2 as usize * 8), 0x8_0202);
        assert_eq!(word(&tables, 0x2000 + walk.pde1 as usize * 8), 0x8_0302);
        // PDE0 slots 1 and 2 use only the small-table half.
        let slot_at = |slot: usize| 0x3000 + slot * 16;
        assert_eq!(word(&tables, slot_at(0)), 0);
        assert_eq!(word(&tables, slot_at(0) + 8), 0);
        assert_eq!(word(&tables, slot_at(walk.pde0 as usize)), 0);
        assert_eq!(word(&tables, slot_at(walk.pde0 as usize) + 8), 0x8_0402);
        assert_eq!(word(&tables, slot_at(walk.pde0 as usize + 1)), 0);
        assert_eq!(word(&tables, slot_at(walk.pde0 as usize + 1) + 8), 0x8_0502);
        for slot in 0..256usize {
            if slot == walk.pde0 as usize || slot == walk.pde0 as usize + 1 {
                continue;
            }
            let at = slot_at(slot);
            assert_eq!(word(&tables, at), 0);
            assert_eq!(word(&tables, at + 8), 0);
        }

        let pages = 0x26c000usize.div_ceil(0x1000);
        for page in 0..pages {
            let table = page / 512;
            let entry = page % 512;
            let pte = word(&tables, (4 + table) * 0x1000 + entry * 8);
            let decoded = mmu::decode_pte(Architecture::Pascal, pte, GR_PAGE_BYTES).unwrap();
            assert_eq!(decoded.address, STAGING + page as u64 * GR_PAGE_BYTES);
            assert_eq!(decoded.aperture, PteAperture::Video);
            assert_eq!(decoded.protection, Protection::ReadWriteAtomic);
            assert!(decoded.cached);
        }
        // Entries past the mapped range stay invalid.
        for page in pages..2 * 512 {
            let table = page / 512;
            let entry = page % 512;
            assert_eq!(word(&tables, (4 + table) * 0x1000 + entry * 8), 0);
        }

        // Reject bad geometry without touching either output buffer.
        let mut untouched_instance = [0x5au8; GR_PAGE_BYTES as usize];
        let mut untouched_tables = vec![0x5au8; 0x6000];
        assert_eq!(
            build_page_tables(
                INSTANCE + 0x800,
                STAGING,
                TABLES,
                0x26c000,
                &mut untouched_instance,
                &mut untouched_tables
            ),
            Err(Error::PageTable)
        );
        assert_eq!(
            build_page_tables(
                INSTANCE,
                STAGING,
                TABLES,
                0x26c000,
                &mut untouched_instance,
                &mut untouched_tables[..0x5000]
            ),
            Err(Error::Buffer)
        );
        assert_eq!(
            build_page_tables(
                INSTANCE,
                STAGING,
                STAGING + 0x1000,
                0x26c000,
                &mut untouched_instance,
                &mut untouched_tables
            ),
            Err(Error::PageTable)
        );
        assert!(untouched_instance.iter().all(|&byte| byte == 0x5a));
        assert!(untouched_tables.iter().all(|&byte| byte == 0x5a));
    }

    #[test]
    fn golden_page_tables_map_the_main_context_and_program_the_fecs_wfi_pointer() {
        const INSTANCE: u64 = 0x1_0000;
        const TABLES: u64 = 0x80_0000;
        let plan = GrPlan {
            total_bytes: 0x26c000,
            golden_ctx_bytes: GR_MAIN_CONTEXT_BYTES,
            ..GrPlan::EMPTY
        };
        assert_eq!(plan.mapped_bytes(), 0x46c000);
        assert_eq!(plan.page_table_bytes(), Some(0x7000));
        let mut instance = [0xa5u8; GR_PAGE_BYTES as usize];
        let mut tables = vec![0xa5u8; 0x7000];
        build_golden_page_tables(&plan, INSTANCE, TABLES, &mut instance, &mut tables).unwrap();
        let u32_at =
            |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let word =
            |bytes: &[u8], at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        // Golden/MAIN VA is the staging base plus the fixed context offset.
        let (lo, hi) =
            crate::gpu::pre_gsp::gr_ctx::wfi_ptr(plan.golden_ctx_va()).expect("WFI pointer");
        assert_eq!(u32_at(&instance, 0x210), lo);
        assert_eq!(u32_at(&instance, 0x214), hi);
        assert_eq!(lo, ((GR_STAGING_VA_BASE as u32) + 0x26c000) | 4);
        assert_eq!(u32_at(&instance, 0xac), 0x1_0000);
        // The PDB and VA limit still point at the table block and cover 40-bit VAs.
        assert_eq!(word(&instance, 0x200), 0x0000_0000_0080_0c00);
        assert_eq!(word(&instance, 0x208), VA_LIMIT - 1);
        // Third leaf table covers the appended golden/MAIN range.
        let pages = plan.mapped_bytes().div_ceil(GR_PAGE_BYTES) as usize;
        let walk = mmu_v2_pascal::walk_va(GR_STAGING_VA_BASE).unwrap();
        assert_eq!(walk.pde0, 1);
        // Slots 1, 2 and 3 have small-table pointers at +8; all mapped pages
        // decode to staging_fb + page * 4 KiB (the golden region starts at
        // 0x26c000).
        for index in 0..3usize {
            let slot = walk.pde0 as usize + index;
            let pte_page = TABLES + (4 + index) as u64 * 0x1000;
            assert_eq!(
                word(&tables, 0x3000 + slot * 16 + 8),
                ((pte_page >> 12) << 8) | 2,
                "slot {slot}"
            );
        }
        for page in 0..pages {
            let table = page / 512;
            let entry = page % 512;
            let pte = word(&tables, (4 + table) * 0x1000 + entry * 8);
            let decoded = mmu::decode_pte(Architecture::Pascal, pte, GR_PAGE_BYTES).unwrap();
            assert_eq!(decoded.address, INSTANCE + page as u64 * GR_PAGE_BYTES);
            assert_eq!(decoded.protection, Protection::ReadWriteAtomic);
            assert!(decoded.cached);
        }
        // The golden header word +0x1c=1 lives in the appended region, so the
        // golden context region starts at INSTANCE + 0x26c000.
        assert_eq!(plan.golden_ctx_offset(), 0x26c000);
        assert_eq!(plan.golden_ctx_va(), GR_STAGING_VA_BASE + 0x26c000);
        // A plan without the MAIN region is refused before touching output.
        let mut untouched = [0x5au8; GR_PAGE_BYTES as usize];
        let mut untouched_tables = vec![0x5au8; 0x7000];
        assert_eq!(
            build_golden_page_tables(
                &GrPlan {
                    total_bytes: 0x26c000,
                    ..GrPlan::EMPTY
                },
                INSTANCE,
                TABLES,
                &mut untouched,
                &mut untouched_tables
            ),
            Err(Error::Buffer)
        );
        assert!(untouched.iter().all(|&byte| byte == 0x5a));
        assert!(untouched_tables.iter().all(|&byte| byte == 0x5a));
    }
}
