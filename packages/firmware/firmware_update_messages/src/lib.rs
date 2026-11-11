#![no_std]
//! Wire protocol + shared flash state for MCU firmware OTA updates.
//!
//! Consumed by three binaries: the application (serves `Hash`/`EnterUpdateMode` on
//! [`UPDATE_PORT`]), the bootloader (serves `Hash`/`Upload`/`Switch` in DFU mode, same
//! port), and the host-side updater (a std Rust service). Everything here is
//! transport-agnostic: framing is `[len: u8][postcard payload]` with
//! `len <= [`MAX_FRAME_SIZE`]`.

extern crate alloc;

use core::fmt::{Display, Formatter};

use serde::{Deserialize, Serialize};

/// Port the update protocol is served on — by the application AND by the bootloader in DFU mode.
pub const UPDATE_PORT: u16 = 5000;

/// Maximum loadable image size (the ACTIVE slot, pages 60-127 of the F303's 256 KB).
pub const MAX_IMAGE_SIZE: u32 = 136 * 1024; // 0x22000

/// Maximum framed message size (one length-prefix byte => <= 255 payload bytes).
pub const MAX_FRAME_SIZE: usize = 255;

// ---------------------------------------------------------------------------
// Protocol messages
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// "Which firmware hash are you running / holding?"
    Hash,
    /// App: stage an update (set UPDATE_PENDING and reset into DFU mode).
    /// The bootloader answers this with `Failure(Unsupported)` — it is already in DFU mode.
    EnterUpdateMode { expected_hash: [u8; 32] },
    /// Bootloader: the host now streams exactly `total_size` raw (unframed) bytes.
    Upload { total_size: u32 },
    /// Bootloader: verify the streamed image's hash matches and commit it (BootState
    /// write + reset). The image is already in ACTIVE — uploads write there directly.
    Switch { expected_hash: [u8; 32] },
    /// "Reset now." Served by both app and bootloader (`SYSRESETREQ`). This is the
    /// host's hang-recovery path: the board sat in DFU mode after the watchdog fired,
    /// but the image is still valid (its hash matches what the host expects), so the
    /// host resets it back into the app without uploading anything.
    Reboot,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Hash {
        hash: [u8; 32],
        image_len: u32,
        /// True when served by the bootloader in DFU mode (not by a running app).
        /// A `true` + hash-match means the board fell into DFU with a *valid* image —
        /// typically a hung app tripping the watchdog — and the host should answer with
        /// [`Request::Reboot`] rather than an upload.
        dfu_active: bool,
    },
    Ok,
    Failure(Reason),
}

#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    /// No valid image in the requested slot (e.g. `Switch` before any upload).
    NoValidImage,
    /// Request not handled by the current mode
    /// (e.g. `EnterUpdateMode` sent to a bootloader already in DFU mode).
    Unsupported,
    /// Computed hash did not match `expected_hash`.
    HashMismatch,
    /// Image larger than [`MAX_IMAGE_SIZE`].
    SizeExceeded,
    /// A flash operation failed (e.g. the BootState commit after a verified upload).
    FlashError,
}

impl Display for Reason {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            Reason::NoValidImage => write!(f, "no valid image"),
            Reason::Unsupported => write!(f, "request not supported in current mode"),
            Reason::HashMismatch => write!(f, "hash mismatch"),
            Reason::SizeExceeded => write!(f, "image too large"),
            Reason::FlashError => write!(f, "flash operation failed"),
        }
    }
}

// ---------------------------------------------------------------------------
// Framing: [len: u8][postcard payload]
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum Error {
    FrameTooLarge,
    Serialize(postcard::Error),
    Deserialize(postcard::Error),
}

// Manual impl: `postcard::Error`'s `Format` impl comes from defmt 0.3 (postcard 1.1
// pins defmt ^0.3), invisible to this crate's optional defmt 1.x.
#[cfg(feature = "defmt")]
impl defmt::Format for Error {
    fn format(&self, f: defmt::Formatter<'_>) {
        match self {
            Error::FrameTooLarge => defmt::write!(f, "frame too large"),
            Error::Serialize(_) => defmt::write!(f, "serialize failed"),
            Error::Deserialize(_) => defmt::write!(f, "deserialize failed"),
        }
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::FrameTooLarge => write!(f, "message larger than {MAX_FRAME_SIZE} bytes"),
            Error::Serialize(e) => write!(f, "serialize: {e}"),
            Error::Deserialize(e) => write!(f, "deserialize: {e}"),
        }
    }
}

/// Encode `msg` into `buf` (must have at least [`MAX_FRAME_SIZE`] + 1 bytes).
/// Returns the total length including the prefix byte.
pub fn encode<T: Serialize>(msg: &T, buf: &mut [u8]) -> Result<usize, Error> {
    let len = postcard::to_slice(msg, &mut buf[1..])
        .map_err(Error::Serialize)?
        .len();
    if len > MAX_FRAME_SIZE {
        return Err(Error::FrameTooLarge);
    }
    buf[0] = len as u8;
    Ok(len + 1)
}

/// Decode a payload previously produced by [`encode`].
pub fn decode<'a, T>(payload: &'a [u8]) -> Result<T, Error>
where
    T: for<'de> Deserialize<'de>,
{
    postcard::from_bytes(payload).map_err(Error::Deserialize)
}

// ---------------------------------------------------------------------------
// BootState — 44-byte block at the start of the STATE flash page
// ---------------------------------------------------------------------------

/// Magic "WFM2" (little-endian byte order W F M 2).
pub const BOOT_STATE_MAGIC: u32 = 0x324D_4657;
/// Readback value of erased flash bytes.
pub const ERASED: u32 = 0xFFFF_FFFF;

pub const FLAG_UPDATE_PENDING: u32 = 1 << 0;
pub const FLAG_ACTIVE_VALID: u32 = 1 << 1;

/// Persisted across resets. Written by the bootloader after a successful switch and by
/// the application on first boot (self-registration). Serialized to flash in fixed-width
/// little-endian form — exactly its `#[repr(C)]` memory layout ([`SIZE`] bytes, no
/// padding) — so it can be read back with a plain volatile pointer read. Deliberately NOT
/// postcard: varint widths are data-dependent and would break the fixed layout. (The
/// struct is never sent over the network; only its hash/len appear in responses.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct BootState {
    pub magic: u32,
    pub flags: u32,
    /// Length in bytes of the image in ACTIVE.
    pub image_len: u32,
    /// sha256 of `ACTIVE[0..image_len]`.
    pub active_hash: [u8; 32],
}

impl BootState {
    pub const SIZE: usize = core::mem::size_of::<Self>(); // 44

    /// Valid magic and the ACTIVE_VALID flag set.
    pub fn is_active_valid(&self) -> bool {
        self.magic == BOOT_STATE_MAGIC && (self.flags & FLAG_ACTIVE_VALID) != 0
    }

    /// The app staged an update and reset; the bootloader must go to DFU mode.
    pub fn update_pending(&self) -> bool {
        self.magic == BOOT_STATE_MAGIC && (self.flags & FLAG_UPDATE_PENDING) != 0
    }

    /// Erased (or garbage) — no magic.
    pub fn is_blank(&self) -> bool {
        self.magic == ERASED
    }

    /// Read the state block at absolute flash address `addr`.
    pub fn read_from(addr: u32) -> Self {
        unsafe { core::ptr::read_volatile(addr as *const Self) }
    }

    /// Fixed-width little-endian encoding — exactly [`SIZE`] bytes:
    /// magic @0, flags @4, image_len @8, active_hash @12.
    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.magic.to_le_bytes());
        b[4..8].copy_from_slice(&self.flags.to_le_bytes());
        b[8..12].copy_from_slice(&self.image_len.to_le_bytes());
        b[12..Self::SIZE].copy_from_slice(&self.active_hash);
        b
    }

    /// Decode the fixed-width little-endian encoding.
    pub fn from_le_bytes(b: &[u8; Self::SIZE]) -> Self {
        let mut f = [0u8; 4];
        Self {
            magic: {
                f.copy_from_slice(&b[0..4]);
                u32::from_le_bytes(f)
            },
            flags: {
                f.copy_from_slice(&b[4..8]);
                u32::from_le_bytes(f)
            },
            image_len: {
                f.copy_from_slice(&b[8..12]);
                u32::from_le_bytes(f)
            },
            active_hash: b[12..Self::SIZE].try_into().unwrap(),
        }
    }

    /// Serialize into a double-word-aligned, 0xFF-padded buffer ready for one flash write.
    /// `buf` must be at least 48 bytes (next multiple of 8 above [`SIZE`]).
    pub fn to_flash_bytes(&self, buf: &mut [u8]) {
        buf[..Self::SIZE].copy_from_slice(&self.to_le_bytes());
        for b in buf[Self::SIZE..].iter_mut() {
            *b = 0xFF;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec, vec::Vec};

    #[test]
    fn framing_roundtrip_all_requests() {
        let msgs: Vec<Request> = vec![
            Request::Hash,
            Request::EnterUpdateMode { expected_hash: [0xAB; 32] },
            Request::Upload { total_size: MAX_IMAGE_SIZE },
            Request::Switch { expected_hash: [7; 32] },
            Request::Reboot,
        ];
        let mut buf = [0u8; MAX_FRAME_SIZE + 1];
        for m in msgs {
            let n = encode(&m, &mut buf).unwrap();
            assert!(n <= MAX_FRAME_SIZE + 1);
            assert_eq!(buf[0] as usize, n - 1);
            let back: Request = decode(&buf[1..n]).unwrap();
            assert_eq!(format!("{back:?}"), format!("{m:?}"));
        }
    }

    #[test]
    fn framing_roundtrip_all_responses() {
        let msgs: Vec<Response> = vec![
            Response::Hash { hash: [3; 32], image_len: 1000, dfu_active: false },
            Response::Hash { hash: [4; 32], image_len: 500, dfu_active: true },
            Response::Ok,
            Response::Failure(Reason::NoValidImage),
            Response::Failure(Reason::Unsupported),
            Response::Failure(Reason::HashMismatch),
            Response::Failure(Reason::SizeExceeded),
            Response::Failure(Reason::FlashError),
        ];
        let mut buf = [0u8; MAX_FRAME_SIZE + 1];
        for m in msgs {
            let n = encode(&m, &mut buf).unwrap();
            let back: Response = decode(&buf[1..n]).unwrap();
            assert_eq!(format!("{back:?}"), format!("{m:?}"));
        }
    }

    #[test]
    fn bootstate_layout_and_roundtrip() {
        // The fixed-width LE encoding must be exactly the repr(C) size: 4 + 4 + 4 + 32.
        assert_eq!(BootState::SIZE, 44);

        let s = BootState {
            magic: BOOT_STATE_MAGIC,
            flags: FLAG_ACTIVE_VALID,
            image_len: 12345,
            active_hash: [9u8; 32],
        };

        // Fixed offsets: magic @0, flags @4, image_len @8, hash @12.
        let enc = s.to_le_bytes();
        assert_eq!(&enc[0..4], &BOOT_STATE_MAGIC.to_le_bytes());
        assert_eq!(&enc[4..8], &FLAG_ACTIVE_VALID.to_le_bytes());
        assert_eq!(&enc[8..12], &12345u32.to_le_bytes());
        assert_eq!(&enc[12..44], &[9u8; 32]);

        // Round-trips through the fixed-width encoding...
        assert_eq!(BootState::from_le_bytes(&enc), s);
        // ...and through a flash-shaped buffer (0xFF padded to a double word).
        let mut bytes = [0x5Au8; 64];
        s.to_flash_bytes(&mut bytes);
        assert_eq!(&bytes[44..48], &[0xFF; 4]);
        assert_eq!(BootState::from_le_bytes(&bytes[..44].try_into().unwrap()), s);

        assert!(s.is_active_valid());
        assert!(!s.update_pending());
        assert!(!s.is_blank());

        let blank = BootState {
            magic: ERASED,
            flags: ERASED,
            image_len: ERASED,
            active_hash: [0xFF; 32],
        };
        assert!(blank.is_blank());
        assert!(!blank.is_active_valid());
    }
}
