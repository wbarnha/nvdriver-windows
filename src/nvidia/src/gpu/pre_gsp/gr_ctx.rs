//! GP10x per-channel GR MAIN context layout and header rules.
//!
//! A FECS context is saved to the VRAM buffer named by the channel instance
//! block's `NV_RAMIN_ENGINE_WFI_PTR` (`0x210`/`0x214`, `MODE_VIRTUAL = 4`)
//! while `RAMFC + 0xac` bit 16 selects the GR target (`_nv019334rm` /
//! `_nv027693rm` / `_nv028292rm` on GM107/GP10x). GP107/Nouveau's
//! `gf100_gr_chan_bind` clones the FECS-saved golden image into a per-channel
//! MAIN buffer and fixes up the small context-header block before binding it
//! as the channel's engine context; the global circular-buffer VAs already
//! embedded in the golden image stay unchanged when the channel maps them at
//! the same VAs.
//!
//! Pure host-side rules: no allocation, register access, or DMA.

#![forbid(unsafe_code)]

/// Largest MAIN context image accepted for the private per-channel WDDM slot
/// (one 2 MiB PDE0 leaf table). The GP107 golden-context verification path
/// bounds the image at 1 MiB; 2 MiB leaves headroom without a second leaf.
pub const MAX_MAIN_BYTES: u32 = 0x20_0000;
/// Smallest valid context image (matches `gr_boot::MIN_CONTEXT_BYTES`).
pub const MIN_MAIN_BYTES: u32 = 0x1000;
/// `MODE_VIRTUAL` in `NV_RAMIN_ENGINE_WFI_PTR_LO`.
pub const WFI_MODE_VIRTUAL: u32 = 4;
pub const WFI_PTR_LO: u32 = 0x210;
pub const WFI_PTR_HI: u32 = 0x214;
/// RAMFC TARGET word and the GR engine-context valid bit.
pub const RAMFC_TARGET: u32 = 0xac;
pub const RAMFC_GR_VALID: u32 = 0x0001_0000;
/// Main context image header words patched after cloning the golden image:
/// `(byte offset, value)`. `+0x1c = 1` is the zcull "no ctxsw" mode written
/// before the golden save; `+0x10..+0x2c` clear the patch entries, and
/// `+0xf4/+0xf8` clear per-context channel header state. `+0x84` is the GP107
/// compute-preemption mode (`Wfi = 0`).
pub const CLONED_HEADER_WORDS: [(u32, u32); 10] = [
    (0x10, 0),
    (0x14, 0),
    (0x18, 0),
    (0x1c, 1),
    (0x20, 0),
    (0x28, 0),
    (0x2c, 0),
    (0x84, 0),
    (0xf4, 0),
    (0xf8, 0),
];

/// FECS WFI pointer words for context VA `va`: low word
/// `(va & !0xfff) | 4`, high word `(va >> 32) & 0xff`. `None` when the address
/// is zero, not 4 KiB aligned, or outside the 40-bit GP-entry segment.
pub const fn wfi_ptr(va: u64) -> Option<(u32, u32)> {
    if va == 0 || va & 0xfff != 0 || va >> 40 != 0 {
        None
    } else {
        Some((
            ((va as u32) & !0xfff) | WFI_MODE_VIRTUAL,
            ((va >> 32) as u32) & 0xff,
        ))
    }
}

/// One per-channel GR MAIN context placed at GPU virtual address `va`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MainContext {
    va: u64,
    main_bytes: u32,
    map_bytes: u32,
}

impl MainContext {
    /// Validates `main_bytes` from the FECS `0x10` size query (4-byte
    /// multiple in `[4 KiB, 2 MiB]`) and `va` as a 4 KiB-aligned 40-bit GPU
    /// address. The mapped span rounds up to whole 4 KiB pages.
    pub const fn new(va: u64, main_bytes: u32) -> Option<Self> {
        if va == 0 || va & 0xfff != 0 || va >> 40 != 0 {
            return None;
        }
        if main_bytes < MIN_MAIN_BYTES || main_bytes > MAX_MAIN_BYTES || main_bytes & 3 != 0 {
            return None;
        }
        let map_bytes = (main_bytes + 0xfff) & !0xfff;
        if map_bytes > MAX_MAIN_BYTES {
            return None;
        }
        Some(Self {
            va,
            main_bytes,
            map_bytes,
        })
    }

    pub const fn va(&self) -> u64 {
        self.va
    }

    pub const fn main_bytes(&self) -> u32 {
        self.main_bytes
    }

    pub const fn map_bytes(&self) -> u32 {
        self.map_bytes
    }

    pub const fn pages(&self) -> u32 {
        self.map_bytes / 0x1000
    }

    pub const fn wfi_ptr(&self) -> (u32, u32) {
        // `new` validated the address.
        match wfi_ptr(self.va) {
            Some(words) => words,
            None => (WFI_MODE_VIRTUAL, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_context_rounds_to_pages_and_encodes_the_fecs_wfi_pointer() {
        let ctx = MainContext::new(0xFF_E400_0000, 0x1a900).unwrap();
        assert_eq!(ctx.main_bytes(), 0x1a900);
        assert_eq!(ctx.map_bytes(), 0x1b000);
        assert_eq!(ctx.pages(), 0x1b);
        assert_eq!(ctx.wfi_ptr(), (0xE400_0004, 0xFF));
        assert_eq!(wfi_ptr(0x12_3456_7000), Some((0x3456_7000 | 4, 0x12)));
        assert_eq!(wfi_ptr(0), None);
        assert_eq!(wfi_ptr(0x1001), None);
        assert_eq!(wfi_ptr(1u64 << 40), None);
        assert_eq!(
            MainContext::new(0xFF_E400_1000, MAX_MAIN_BYTES)
                .unwrap()
                .pages(),
            0x200
        );
        // Smallest valid image rounds / stays one page.
        assert_eq!(MainContext::new(0xFF_E400_0000, 0x1000).unwrap().pages(), 1);
        // Size bounds and alignment.
        assert!(MainContext::new(0xFF_E400_0000, 0x800).is_none());
        assert!(MainContext::new(0xFF_E400_0000, 0x1002).is_none());
        assert!(MainContext::new(0xFF_E400_0000, MAX_MAIN_BYTES + 0x1000).is_none());
        // Address bounds and alignment.
        assert!(MainContext::new(0, 0x1000).is_none());
        assert!(MainContext::new(0xFF_E400_0001, 0x1000).is_none());
        assert!(MainContext::new(1u64 << 40, 0x1000).is_none());
    }

    #[test]
    fn cloned_header_clears_golden_patch_state_and_sets_wfi_compute_mode() {
        let map = |offset: u32| {
            CLONED_HEADER_WORDS
                .iter()
                .find_map(|&(at, value)| (at == offset).then_some(value))
        };
        assert_eq!(CLONED_HEADER_WORDS.len(), 10);
        assert_eq!(map(0x10), Some(0));
        assert_eq!(map(0x14), Some(0));
        assert_eq!(map(0x18), Some(0));
        assert_eq!(map(0x1c), Some(1));
        assert_eq!(map(0x20), Some(0));
        assert_eq!(map(0x28), Some(0));
        assert_eq!(map(0x2c), Some(0));
        assert_eq!(map(0x84), Some(0));
        assert_eq!(map(0xf4), Some(0));
        assert_eq!(map(0xf8), Some(0));
        // Offsets are increasing and inside the 4 KiB page.
        for pair in CLONED_HEADER_WORDS.windows(2) {
            assert!(pair[0].0 < pair[1].0);
        }
        assert!(CLONED_HEADER_WORDS
            .iter()
            .all(|&(offset, _)| offset & 3 == 0 && offset < 0x1000));
        assert_eq!(RAMFC_TARGET, 0xac);
        assert_eq!(RAMFC_GR_VALID, 0x1_0000);
        assert_eq!(WFI_PTR_LO, 0x210);
        assert_eq!(WFI_PTR_HI, 0x214);
    }
}
