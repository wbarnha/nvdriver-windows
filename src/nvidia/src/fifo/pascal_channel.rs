//! Pascal (GP10x) kernel-channel instance/RAMFC, GPFIFO and USERD layout.
//!
//! Encodes the RAMFC words of the 4 KiB instance block (`0x000..0x200`; the
//! Pascal MMU PDB follows at `0x200`), the GPFIFO ring geometry and the USERD
//! pointer (VRAM aperture, 512-byte alignment) using the Maxwell/Pascal FIFO
//! definitions in `legacy_hal::fifo`. Pure host-side encoding: no hardware
//! access and no allocation.

#![forbid(unsafe_code)]

use crate::gpu::legacy_hal::fifo::{build_ramfc_init, encode_ramfc_userd_ptr};

pub const RAMFC_BYTES: u64 = 0x200;
pub const INSTANCE_BYTES: u64 = 0x1000;
pub const USERD_BYTES: u64 = 512;
pub const USERD_PAGE_BYTES: u64 = 4096;
pub const GPFIFO_ENTRIES: u32 = 512;
pub const GPFIFO_BYTES: u64 = GPFIFO_ENTRIES as u64 * 8;
const ADDRESS_LIMIT: u64 = 1u64 << 40;
const USERD_SHIFT: u8 = 9;
const USERD_TARGET_VIDEO: u32 = 0;

/// RAMFC byte offsets in the Pascal instance block.
pub const RAMFC_USERD_LO: u32 = 0x08;
pub const RAMFC_USERD_HI: u32 = 0x0c;
pub const RAMFC_SIGNATURE: u32 = 0x10;
pub const RAMFC_ACQUIRE: u32 = 0x30;
pub const RAMFC_GP_BASE_LO: u32 = 0x48;
pub const RAMFC_GP_BASE_HI: u32 = 0x4c;
pub const RAMFC_PB_HEADER: u32 = 0x84;
pub const RAMFC_SUBDEVICE: u32 = 0x94;
pub const RAMFC_HCE_CTRL: u32 = 0xe4;
pub const RAMFC_CHANNEL_ID: u32 = 0xe8;
pub const RAMFC_CONFIG: u32 = 0xf4;
pub const RAMFC_TIMESLICE: u32 = 0xf8;
pub const RAMFC_PBDMA_TIMESLICE: u32 = 0xfc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub id: u16,
    /// GPU virtual address of the GPFIFO ring (must be 8-byte aligned).
    pub gpfifo_base: u64,
    /// Number of 8-byte GPFIFO entries, a power of two.
    pub gpfifo_entries: u32,
    /// Physical address of the USERD page (VRAM aperture, 512-byte aligned).
    pub userd_phys: u64,
    /// Whether the channel carries the privileged HCE control bit.
    pub privileged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ramfc {
    pub userd_lo: u32,
    pub userd_hi: u32,
    pub signature: u32,
    pub acquire: u32,
    pub gp_base_lo: u32,
    pub gp_base_hi: u32,
    pub pb_header: u32,
    pub subdevice: u32,
    pub hce_ctrl: u32,
    pub channel_id: u32,
    pub config: u32,
    pub timeslice: u32,
    pub pbdma_timeslice: u32,
}

impl Ramfc {
    /// Value of a RAMFC word at byte offset `offset` for a zeroed `[0..0x200)`.
    pub const fn word(&self, offset: u32) -> u32 {
        match offset {
            RAMFC_USERD_LO => self.userd_lo,
            RAMFC_USERD_HI => self.userd_hi,
            RAMFC_SIGNATURE => self.signature,
            RAMFC_ACQUIRE => self.acquire,
            RAMFC_GP_BASE_LO => self.gp_base_lo,
            RAMFC_GP_BASE_HI => self.gp_base_hi,
            RAMFC_PB_HEADER => self.pb_header,
            RAMFC_SUBDEVICE => self.subdevice,
            RAMFC_HCE_CTRL => self.hce_ctrl,
            RAMFC_CHANNEL_ID => self.channel_id,
            RAMFC_CONFIG => self.config,
            RAMFC_TIMESLICE => self.timeslice,
            RAMFC_PBDMA_TIMESLICE => self.pbdma_timeslice,
            _ => 0,
        }
    }
}

/// Encodes the Pascal RAMFC words for `channel`, or `None` when a field does
/// not fit its hardware slot.
pub fn ramfc(channel: &Channel) -> Option<Ramfc> {
    if channel.id >= 4096
        || channel.gpfifo_base & 7 != 0
        || channel.gpfifo_base >= ADDRESS_LIMIT
        || !channel.gpfifo_entries.is_power_of_two()
        || channel.gpfifo_entries > 4096
        || channel.userd_phys & (USERD_BYTES - 1) != 0
        || channel.userd_phys >= ADDRESS_LIMIT
    {
        return None;
    }
    let init = build_ramfc_init(
        channel.gpfifo_base,
        channel.gpfifo_entries.trailing_zeros() as u8,
        channel.userd_phys,
        USERD_TARGET_VIDEO,
    );
    let (userd_lo, userd_hi) =
        encode_ramfc_userd_ptr(channel.userd_phys, USERD_SHIFT, USERD_TARGET_VIDEO);
    Some(Ramfc {
        userd_lo,
        userd_hi,
        signature: 0x0000_face,
        acquire: 0x7fff_f902,
        gp_base_lo: init.gp_base_lo,
        gp_base_hi: init.gp_base_hi,
        pb_header: 0x2040_0000,
        subdevice: 0x3000_0001,
        hce_ctrl: if channel.privileged { init.hce_ctrl } else { 0 },
        channel_id: u32::from(channel.id),
        config: init.formats,
        timeslice: 0x1000_3080,
        pbdma_timeslice: 0x1000_0010,
    })
}

/// Builds the zeroed 512-byte RAMFC image for `channel` into `out`.
pub fn encode_ramfc(out: &mut [u8], channel: &Channel) -> Option<Ramfc> {
    if out.len() < RAMFC_BYTES as usize {
        return None;
    }
    let words = ramfc(channel)?;
    crate::le::idx::zero(&mut out[..RAMFC_BYTES as usize]);
    for offset in [
        RAMFC_USERD_LO,
        RAMFC_USERD_HI,
        RAMFC_SIGNATURE,
        RAMFC_ACQUIRE,
        RAMFC_GP_BASE_LO,
        RAMFC_GP_BASE_HI,
        RAMFC_PB_HEADER,
        RAMFC_SUBDEVICE,
        RAMFC_HCE_CTRL,
        RAMFC_CHANNEL_ID,
        RAMFC_CONFIG,
        RAMFC_TIMESLICE,
        RAMFC_PBDMA_TIMESLICE,
    ] {
        crate::le::idx::put_u32(out, offset as usize, words.word(offset));
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: Channel = Channel {
        id: 3,
        gpfifo_base: 0x0000_0000_f000_0000,
        gpfifo_entries: GPFIFO_ENTRIES,
        userd_phys: 0x0000_0000_e000_0000,
        privileged: false,
    };

    #[test]
    fn ramfc_words_match_pascal_channel_fields() {
        let words = ramfc(&CHANNEL).unwrap();
        // userd pointer: (target << 0) | ((addr >> 9) << 9) = addr; high = addr >> 32.
        assert_eq!(words.userd_lo, 0xe000_0000);
        assert_eq!(words.userd_hi, 0);
        assert_eq!(words.signature, 0xface);
        assert_eq!(words.acquire, 0x7fff_f902);
        assert_eq!(words.gp_base_lo, 0xf000_0000);
        // log2(512)=9 at bits 23:16; high address byte at bits 7:0.
        assert_eq!(words.gp_base_hi, 0x0009_0000);
        assert_eq!(words.pb_header, 0x2040_0000);
        assert_eq!(words.subdevice, 0x3000_0001);
        assert_eq!(words.hce_ctrl, 0);
        assert_eq!(words.channel_id, 3);
        assert_eq!(words.config, 0);
        assert_eq!(words.timeslice, 0x1000_3080);
        assert_eq!(words.pbdma_timeslice, 0x1000_0010);

        let privileged = ramfc(&Channel {
            privileged: true,
            ..CHANNEL
        })
        .unwrap();
        assert_eq!(privileged.hce_ctrl, 0x20);

        let mut image = [0xa5u8; RAMFC_BYTES as usize];
        encode_ramfc(&mut image, &CHANNEL).unwrap();
        let at = |offset: usize| u32::from_le_bytes(image[offset..offset + 4].try_into().unwrap());
        assert_eq!(at(RAMFC_USERD_LO as usize), 0xe000_0000);
        assert_eq!(at(RAMFC_GP_BASE_LO as usize), 0xf000_0000);
        assert_eq!(at(RAMFC_GP_BASE_HI as usize), 0x0009_0000);
        assert_eq!(at(RAMFC_CHANNEL_ID as usize), 3);
        assert_eq!(at(RAMFC_PBDMA_TIMESLICE as usize), 0x1000_0010);
        assert_eq!(at(0x40), 0, "USERD offsets inside the instance stay zero");
        assert_eq!(at(0x1fc), 0);
    }

    #[test]
    fn ramfc_rejects_misaligned_and_oversized_fields() {
        let refused = |change: fn(&mut Channel)| {
            let mut channel = CHANNEL;
            change(&mut channel);
            ramfc(&channel).is_none()
        };
        assert!(!refused(|_| ()));
        assert!(refused(|c| c.id = 4096));
        assert!(refused(|c| c.gpfifo_base += 4));
        assert!(refused(|c| c.gpfifo_base = ADDRESS_LIMIT));
        assert!(refused(|c| c.gpfifo_entries = 0));
        assert!(refused(|c| c.gpfifo_entries = 300));
        assert!(refused(|c| c.gpfifo_entries = 8192));
        assert!(refused(|c| c.userd_phys += 256));
        assert!(refused(|c| c.userd_phys = ADDRESS_LIMIT));
        assert!(encode_ramfc(&mut [0u8; 0x1ff], &CHANNEL).is_none());
    }
}
