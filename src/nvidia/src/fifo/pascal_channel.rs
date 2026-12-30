//! Pascal (GP10x) kernel-channel instance/RAMFC, GPFIFO and USERD layout.
//!
//! Encodes the RAMFC words of the 4 KiB instance block (`0x000..0x200`; the
//! Pascal MMU PDB follows at `0x200`), the GPFIFO ring geometry and the USERD
//! pointer (VRAM aperture, 512-byte alignment) using the Maxwell/Pascal FIFO
//! definitions in `legacy_hal::fifo`. Pure host-side encoding: no hardware
//! access and no allocation.

#![forbid(unsafe_code)]

use crate::channels::{GpEntry, HostFormat};
use crate::fifo::{single_channel_runlist, RunlistChannel};
use crate::gpu::legacy_hal::fifo::{
    build_ramfc_init, encode_pascal_runlist_channel, encode_pascal_runlist_tsg,
    encode_ramfc_userd_ptr, USERD_GP_PUT_OFFSET,
};
use crate::mmu::Aperture;
use crate::uvm::kepler_host::{semaphore_release, A06F_MEM_OP_A, A16F_WFI};
use crate::uvm::pushbuffer::{method_inc, SUBCH_HOST};

pub const RAMFC_BYTES: u64 = 0x200;
pub const INSTANCE_BYTES: u64 = 0x1000;
pub const USERD_BYTES: u64 = 512;
pub const USERD_PAGE_BYTES: u64 = 4096;
/// Pascal USERD slots in one contiguous 4 KiB BAR1 USERD pool page.
pub const USERD_SLOTS: u32 = (USERD_PAGE_BYTES / USERD_BYTES) as u32;
pub const GPFIFO_ENTRIES: u32 = 512;
pub const GPFIFO_ENTRY_BYTES: u32 = 8;
pub const GPFIFO_BYTES: u64 = GPFIFO_ENTRIES as u64 * GPFIFO_ENTRY_BYTES as u64;
const ADDRESS_LIMIT: u64 = 1u64 << 40;
const USERD_SHIFT: u8 = 9;
const USERD_TARGET_VIDEO: u32 = 0;

/// Completion page of one channel, in video memory: [`RELEASE_SLOTS`] release
/// segments of [`RELEASE_BYTES`] each, then the semaphore word they write.
pub const COMPLETION_PAGE_BYTES: u64 = 4096;
/// Releases that may be issued and not yet executed on one channel. A power of
/// two, so that `payload % RELEASE_SLOTS` stays consistent across the u32 wrap.
pub const RELEASE_SLOTS: u32 = 64;
pub const RELEASE_BYTES: u32 = 48;
pub const RELEASE_WORDS: usize = RELEASE_BYTES as usize / 4;
/// Byte offset of the semaphore word in the completion page.
pub const COMPLETION_SEMAPHORE_OFFSET: u64 = RELEASE_SLOTS as u64 * RELEASE_BYTES as u64;
const _: () = assert!(COMPLETION_SEMAPHORE_OFFSET + 4 <= COMPLETION_PAGE_BYTES);
/// `NVC06F_WFI_SCOPE_ALL` (`clc06f.h`).
const WFI_SCOPE_ALL: u32 = 1;
/// `NVC06F_MEM_OP_C_MEMBAR_TYPE_SYS_MEMBAR` (`clc06f.h`).
const MEM_OP_C_SYS_MEMBAR: u32 = 0;
/// `NVC06F_MEM_OP_D_OPERATION_MEMBAR` in bits 31:27 (`clc06f.h`).
const MEM_OP_D_MEMBAR: u32 = 5 << 27;

/// Host methods that write `payload` to the semaphore once everything the
/// channel did before them has finished: wait for idle, system memory barrier,
/// 4-byte semaphore release. This is the sequence NVIDIA's UVM driver pushes
/// for a Pascal semaphore release (535.183.01
/// `uvm_hal_maxwell_host_semaphore_release`, which waits for idle and issues
/// `uvm_hal_pascal_host_membar_sys` first). UVM runs it on copy channels with
/// WFI scope 0; a DMA buffer here may issue graphics and compute work, so the
/// wait covers every SCG type. `None` if the address does not fit the method.
pub fn release_segment(semaphore_va: u64, payload: u32) -> Option<[u32; RELEASE_WORDS]> {
    let mut words = [0u32; RELEASE_WORDS];
    words[..7].copy_from_slice(&[
        method_inc(SUBCH_HOST, A16F_WFI, 1),
        WFI_SCOPE_ALL,
        method_inc(SUBCH_HOST, A06F_MEM_OP_A, 4),
        0,
        0,
        MEM_OP_C_SYS_MEMBAR,
        MEM_OP_D_MEMBAR,
    ]);
    semaphore_release(&mut words[7..], semaphore_va, payload).ok()?;
    Some(words)
}

/// The payload of the release after `issued`. `0xffff_ffff` is never issued:
/// a lost device reads as all ones, which must not look like progress.
pub const fn next_payload(issued: u32) -> u32 {
    match issued.wrapping_add(1) {
        u32::MAX => 0,
        next => next,
    }
}

/// The semaphore word of a channel whose newest release is `issued`, or
/// `None` if the word cannot be that channel's progress: it is all ones, or
/// more than [`RELEASE_SLOTS`] releases behind or ahead of `issued`.
pub const fn observed_payload(word: u32, issued: u32) -> Option<u32> {
    if word == u32::MAX || issued.wrapping_sub(word) > RELEASE_SLOTS {
        None
    } else {
        Some(word)
    }
}

/// Whether the release of `payload` has executed, given the observed word.
pub const fn released(observed: u32, payload: u32) -> bool {
    observed.wrapping_sub(payload) as i32 >= 0
}

/// Whether one more release may be issued: its segment slot is free only once
/// the release [`RELEASE_SLOTS`] before it has executed.
pub const fn release_slot_free(observed: u32, issued: u32) -> bool {
    next_payload(issued).wrapping_sub(observed) <= RELEASE_SLOTS
}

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

/// One Pascal `NVC06F_GP_ENTRY` (`0x4c`-word layout: GET/GET_HI, LENGTH in
/// dwords, PRIV bit 8, LEVEL bit 9, SYNC bit 31). Kernel/privileged entries
/// use `PRIV_KERNEL = 1`; user entries leave bit 8 clear.
pub fn encode_gp_entry(
    pushbuffer_va: u64,
    length_bytes: u32,
    privileged: bool,
    wait_sync: bool,
) -> Option<[u32; 2]> {
    let format = if privileged {
        HostFormat::MaxwellKernel
    } else {
        HostFormat::Turing
    };
    let entry = GpEntry::encode(format, pushbuffer_va, length_bytes, wait_sync)
        .ok()?
        .0;
    Some([entry as u32, (entry >> 32) as u32])
}

/// Result of placing one work entry in a channel's GPFIFO ring of `entries`
/// 8-byte entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submission {
    pub entry: [u32; 2],
    /// Byte offset of the entry inside the GPFIFO ring page.
    pub gpfifo_offset: u32,
    /// New `GP_PUT`, i.e. `(put + 1) % entries`.
    pub put: u32,
}

/// Places one work entry at the ring's producer index. Refuses a full ring
/// (`(put + 1) % entries == gp_get`), out-of-range cursors and entries whose
/// pushbuffer address or length do not fit the Pascal 40-bit/21-bit fields.
pub fn prepare_submission(
    put: u32,
    gp_get: u32,
    entries: u32,
    pushbuffer_va: u64,
    length_bytes: u32,
    privileged: bool,
    wait_sync: bool,
) -> Option<Submission> {
    if entries == 0
        || entries > 4096
        || !entries.is_power_of_two()
        || put >= entries
        || gp_get >= entries
        || put.wrapping_add(1) % entries == gp_get
    {
        return None;
    }
    let entry = encode_gp_entry(pushbuffer_va, length_bytes, privileged, wait_sync)?;
    Some(Submission {
        entry,
        gpfifo_offset: put * GPFIFO_ENTRY_BYTES,
        put: (put + 1) % entries,
    })
}

/// Byte offset of channel `channel`'s `GP_PUT` inside the 4 KiB BAR1 USERD
/// pool window, or `None` outside the pool's eight 512-byte slots.
pub const fn userd_put_offset(channel: u16) -> Option<u32> {
    if channel as u32 >= USERD_SLOTS {
        None
    } else {
        Some(channel as u32 * USERD_BYTES as u32 + USERD_GP_PUT_OFFSET)
    }
}

/// One single-channel Pascal runlist TSG: the 8-byte TSG header followed by
/// the 8-byte Pascal channel descriptor (`[tsg_w0, tsg_w1, ch_w0, ch_w1]`).
/// The channel's VRAM instance and USERD slot both use the video aperture and
/// TSG id = channel id, runqueue 0, default timeslice scale 3 / timeout 0x80.
pub fn runlist_descriptor(channel: u16, instance_fb: u64, userd_fb: u64) -> Option<[u32; 4]> {
    if channel >= 4096 {
        return None;
    }
    let words = single_channel_runlist(RunlistChannel {
        tsg: channel,
        channel,
        runqueue: 0,
        instance_address: instance_fb,
        instance_aperture: Aperture::Video,
        userd_address: userd_fb,
        userd_aperture: Aperture::Video,
        timeslice_scale: 3,
        timeslice_timeout: 0x80,
    })
    .ok()?;
    let tsg = encode_pascal_runlist_tsg(
        words[2] & 0xfff,
        (words[1] & 0xff) as u8,
        ((words[0] >> 16) & 0xf) as u8,
        ((words[0] >> 24) & 0xff) as u8,
    )?;
    let entry = encode_pascal_runlist_channel([words[4], words[5], words[6], words[7]])?;
    Some([tsg[0], tsg[1], entry[0], entry[1]])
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
    fn release_segment_waits_for_idle_and_membar_before_the_release() {
        assert_eq!(
            release_segment(0x0000_00ff_e001_0c00, 7).unwrap(),
            [
                0x2001_001e, // WFI
                1,           // SCOPE_ALL
                0x2004_000a, // MEM_OP_A..D
                0,
                0,
                0,           // MEM_OP_C: SYS_MEMBAR
                5 << 27,     // MEM_OP_D: MEMBAR
                0x2004_0004, // SEMAPHOREA..D
                0x0000_00ff,
                0xe001_0c00,
                7,
                0x0110_0002, // RELEASE, 4 bytes, no further WFI
            ]
        );
        assert_eq!(release_segment(1 << 40, 7), None);
        assert_eq!(release_segment(0x1002, 7), None);
    }

    #[test]
    fn release_payloads_skip_all_ones_and_compare_across_the_wrap() {
        assert_eq!(next_payload(0), 1);
        assert_eq!(next_payload(u32::MAX - 1), 0);
        assert_eq!(observed_payload(u32::MAX, u32::MAX - 1), None);
        assert_eq!(observed_payload(0xffff_ffc0, 0), Some(0xffff_ffc0));
        assert_eq!(observed_payload(0xffff_ffbf, 0), None);
        assert_eq!(observed_payload(2, 1), None);
        assert!(released(0, u32::MAX - 1));
        assert!(!released(u32::MAX - 1, 0));
        assert!(release_slot_free(0, 63));
        assert!(!release_slot_free(0, 64));
        assert!(release_slot_free(0xffff_ffc0, u32::MAX - 1));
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

    #[test]
    fn gp_entry_encodes_pascal_c06f_fields_and_limits() {
        // GET low(word0 31:2), GET_HI high byte, PRIV bit 8, LENGTH dwords 30:10.
        let kernel = encode_gp_entry(0x0012_3456_7000, 0x100, true, false).unwrap();
        assert_eq!(kernel[0], 0x3456_7000);
        assert_eq!(kernel[1], 0x12 | (0x40 << 10) | (1 << 8));
        let user = encode_gp_entry(0x0000_00ff_e000_1000, 0x80, false, true).unwrap();
        assert_eq!(user[0], 0xe000_1000);
        assert_eq!(user[1], 0xff | (0x20 << 10) | (1 << 31));
        assert!(encode_gp_entry(0x1000, 0, true, false).is_none());
        assert!(encode_gp_entry(0x1002, 4, true, false).is_none());
        assert!(encode_gp_entry(0x1000, 6, true, false).is_none());
        assert!(encode_gp_entry(1u64 << 40, 4, true, false).is_none());
        assert!(encode_gp_entry(0x1000, 0x80_0000, true, false).is_none());
    }

    #[test]
    fn submission_ring_tracks_put_get_full_and_wrap() {
        let first = prepare_submission(0, 0, 512, 0x1000, 16, false, false).unwrap();
        assert_eq!(first.gpfifo_offset, 0);
        assert_eq!(first.put, 1);
        assert_eq!(first.entry, [0x1000, 4 << 10]);
        // Empty at wrap-around: put = 511 is allowed while gp_get = 510.
        let wrap = prepare_submission(511, 510, 512, 0x2000, 8, true, true).unwrap();
        assert_eq!(wrap.gpfifo_offset, 511 * 8);
        assert_eq!(wrap.put, 0);
        // A full ring refuses: put = 511 and gp_get = 0.
        assert!(prepare_submission(511, 0, 512, 0x1000, 16, true, false).is_none());
        assert!(prepare_submission(0, 0, 1, 0x1000, 16, true, false).is_none());
        assert!(prepare_submission(512, 0, 512, 0x1000, 16, true, false).is_none());
        assert!(prepare_submission(0, 512, 512, 0x1000, 16, true, false).is_none());
        assert!(prepare_submission(0, 0, 300, 0x1000, 16, true, false).is_none());
        assert!(prepare_submission(0, 0, 8192, 0x1000, 16, true, false).is_none());
        assert!(prepare_submission(0, 0, 512, 1u64 << 40, 16, true, false).is_none());
        assert_eq!(userd_put_offset(0), Some(0x8c));
        assert_eq!(userd_put_offset(7), Some(7 * 512 + 0x8c));
        assert_eq!(userd_put_offset(8), None);
    }

    #[test]
    fn runlist_descriptor_encodes_pascal_tsg_header_and_channel_entry() {
        let entry = runlist_descriptor(1, 0xE000_2000, 0xE000_0400).unwrap();
        assert_eq!(entry, [0x0600_e001, 0, 1, 0x000e_0002]);
        let entry0 = runlist_descriptor(0, 0xE000_2000, 0xE000_0000).unwrap();
        assert_eq!(entry0, [0x0600_e000, 0, 0, 0x000e_0002]);
        assert!(runlist_descriptor(4096, 0xE000_2000, 0xE000_0400).is_none());
        assert!(runlist_descriptor(1, 0xE000_2001, 0xE000_0400).is_none());
        assert!(runlist_descriptor(1, 0xE000_2000, 0xE000_0401).is_none());
        assert!(runlist_descriptor(1, 1u64 << 40, 0xE000_0400).is_none());
    }
}
