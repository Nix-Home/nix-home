//! Minimal ELF parsing to extract the loadable flash image from a firmware ELF.
//!
//! The image is the union of all `PT_LOAD` segments with non-zero `p_filesz`,
//! placed at their **LMA** (`p_paddr`) — not their VMA: flash segments have
//! LMA == VMA, but `.data` has a RAM VMA and a *flash* LMA. Gaps between
//! covered ranges are zero-filled. Segments with `p_filesz == 0` (bss) are
//! excluded from the span — they occupy no flash bytes.
//!
//! The result must equal, byte for byte, what the board holds in its active
//! flash region after an upload of these exact bytes: that is the keystone
//! invariant linking this extractor to the app's `__fw_image_end` self-hash
//! (acceptance test 1).

/// A PT_LOAD segment with file-backed content.
#[derive(Clone)]
struct Seg {
    /// Offset into the source ELF bytes.
    off: usize,
    /// Physical address where the segment is loaded in flash.
    lma: u64,
    /// Number of bytes copied from the file.
    filesz: usize,
}

/// The extracted image and its address span.
#[derive(Debug, PartialEq)]
pub struct Image {
    pub bytes: Vec<u8>,
    /// Lowest LMA covered (where this image belongs in flash).
    pub origin: u64,
    /// One past the highest byte covered (`origin + bytes.len()`).
    pub end: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    NotAnElf,
    BigEndian,
    UnsupportedClass(u8),
    Truncated,
    NoLoadSegments,
    SegmentOutOfRange,
    OverlappingSegments,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotAnElf => write!(f, "not an ELF file"),
            Error::BigEndian => write!(f, "big-endian ELF (expected little-endian)"),
            Error::UnsupportedClass(c) => write!(f, "unsupported ELF class {c}"),
            Error::Truncated => write!(f, "truncated ELF header or program headers"),
            Error::NoLoadSegments => write!(f, "no PT_LOAD segments with file data"),
            Error::SegmentOutOfRange => write!(f, "segment extends past the end of the file"),
            Error::OverlappingSegments => write!(f, "PT_LOAD segments overlap in LMA space"),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

const PT_LOAD: u32 = 1;

pub fn extract(data: &[u8]) -> Result<Image> {
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        return Err(Error::NotAnElf);
    }
    let ei_class = data[4]; // 1 = 32-bit, 2 = 64-bit
    if data[5] != 1 {
        return Err(Error::BigEndian);
    }

    let segs: Vec<Seg> = match ei_class {
        1 => collect_32(data)?,
        2 => collect_64(data)?,
        c => return Err(Error::UnsupportedClass(c)),
    };

    build_image(data, &segs)
}

/// Read the program headers of a little-endian ELF32 (thumbv7em-none-eabihf).
fn collect_32(data: &[u8]) -> Result<Vec<Seg>> {
    // ELF32 header: e_phoff@28 (u32), e_phentsize@42 (u16), e_phnum@44 (u16).
    let phoff = rd32(data, 28)? as usize;
    let phentsize = rd16(data, 42)? as usize;
    let phnum = rd16(data, 44)? as usize;
    if phentsize < 32 {
        return Err(Error::Truncated);
    }

    (0..phnum)
        .map(|i| {
            let at = phoff.checked_add(i * phentsize).ok_or(Error::Truncated)?;
            if at + 32 > data.len() {
                return Err(Error::Truncated);
            }
            let p_type = rd32(data, at)?;
            Ok(Seg {
                off: rd32(data, at + 4)? as usize,
                lma: rd32(data, at + 12)? as u64,
                filesz: rd32(data, at + 16)? as usize,
            })
            .map(|s| (p_type, s))
        })
        .collect::<Result<Vec<(u32, Seg)>>>()?
        .into_iter()
        .filter(|(p_type, s)| *p_type == PT_LOAD && s.filesz > 0)
        .map(|(_, s)| Ok(s))
        .collect()
}

/// Read the program headers of a little-endian ELF64.
fn collect_64(data: &[u8]) -> Result<Vec<Seg>> {
    // ELF64 header: e_phoff@32 (u64), e_phentsize@54 (u16), e_phnum@56 (u16).
    let phoff = rd64(data, 32)? as usize;
    let phentsize = rd16(data, 54)? as usize;
    let phnum = rd16(data, 56)? as usize;
    if phentsize < 56 {
        return Err(Error::Truncated);
    }

    (0..phnum)
        .map(|i| {
            let at = phoff.checked_add(i * phentsize).ok_or(Error::Truncated)?;
            if at + 56 > data.len() {
                return Err(Error::Truncated);
            }
            let p_type = rd64(data, at)? as u32;
            Ok(Seg {
                off: rd64(data, at + 16)? as usize,
                lma: rd64(data, at + 32)?,
                filesz: rd64(data, at + 40)? as usize,
            })
            .map(|s| (p_type, s))
        })
        .collect::<Result<Vec<(u32, Seg)>>>()?
        .into_iter()
        .filter(|(p_type, s)| *p_type == PT_LOAD && s.filesz > 0)
        .map(|(_, s)| Ok(s))
        .collect()
}

/// Lay the segments out at their LMAs with zero-filled gaps.
fn build_image(data: &[u8], segs_in: &[Seg]) -> Result<Image> {
    if segs_in.is_empty() {
        return Err(Error::NoLoadSegments);
    }

    let mut segs = segs_in.to_vec();
    segs.sort_by_key(|s| s.lma);

    for s in &segs {
        if s.off.checked_add(s.filesz).map_or(true, |e| e > data.len()) {
            return Err(Error::SegmentOutOfRange);
        }
    }
    for pair in segs.windows(2) {
        if pair[0].lma + pair[0].filesz as u64 > pair[1].lma {
            return Err(Error::OverlappingSegments);
        }
    }

    let origin = segs.iter().map(|s| s.lma).min().unwrap();
    let end = segs
        .iter()
        .map(|s| s.lma + s.filesz as u64)
        .max()
        .unwrap();

    let mut bytes = vec![0u8; (end - origin) as usize];
    for s in &segs {
        let at = (s.lma - origin) as usize;
        bytes[at..at + s.filesz].copy_from_slice(&data[s.off..s.off + s.filesz]);
    }

    Ok(Image { bytes, origin, end })
}

/// Little-endian readers for the fixed-width header/program-header fields.
macro_rules! rd_impl {
    ($name:ident, $ty:ty, $size:expr) => {
        fn $name(data: &[u8], at: usize) -> Result<$ty> {
            if at + $size > data.len() {
                return Err(Error::Truncated);
            }
            let mut b = [0u8; $size];
            b.copy_from_slice(&data[at..at + $size]);
            Ok(<$ty>::from_le_bytes(b))
        }
    };
}
rd_impl!(rd16, u16, 2);
rd_impl!(rd32, u32, 4);
rd_impl!(rd64, u64, 8);

#[cfg(test)]
mod tests {
    use super::*;

    // -- synthetic ELF builders -------------------------------------------

    struct SegSpec {
        lma: u64,
        filesz: usize,
        payload: Vec<u8>,
    }

    /// Build a little-endian ELF `bits` (32 or 64) whose PT_LOAD segments carry
    /// the given payloads at the given LMAs. Returns (elf_bytes, expected_image).
    fn build_elf(bits: u8, segs: &[SegSpec]) -> (Vec<u8>, Vec<u8>) {
        let phentsize = if bits == 32 { 32 } else { 56 };
        let hdr_size = if bits == 32 { 52 } else { 64 };
        let phoff = hdr_size;
        let data_off = phoff + phentsize * segs.len();

        // Compute the expected image independently.
        let origin = segs.iter().map(|s| s.lma).min().unwrap();
        let end = segs
            .iter()
            .map(|s| s.lma + s.filesz as u64)
            .max()
            .unwrap();
        let mut expected = vec![0u8; (end - origin) as usize];
        for s in segs {
            let at = (s.lma - origin) as usize;
            expected[at..at + s.filesz].copy_from_slice(&s.payload);
        }

        let mut buf = vec![0u8; data_off + segs.iter().map(|s| s.filesz).sum::<usize>()];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = if bits == 32 { 1 } else { 2 };
        buf[5] = 1; // little-endian

        let mut off = data_off;
        for (i, s) in segs.iter().enumerate() {
            let at = phoff + i * phentsize;
            if bits == 32 {
                w32(&mut buf, at, PT_LOAD);
                w32(&mut buf, at + 4, off as u32);
                w32(&mut buf, at + 8, s.lma as u32); // vaddr == lma for these
                w32(&mut buf, at + 12, s.lma as u32);
                w32(&mut buf, at + 16, s.filesz as u32);
                w32(&mut buf, at + 20, s.filesz as u32); // memsz
            } else {
                w64(&mut buf, at, PT_LOAD as u64);
                w64(&mut buf, at + 16, off as u64);
                w64(&mut buf, at + 24, s.lma);
                w64(&mut buf, at + 32, s.lma);
                w64(&mut buf, at + 40, s.filesz as u64);
                w64(&mut buf, at + 48, s.filesz as u64);
            }
            buf[off..off + s.filesz].copy_from_slice(&s.payload);
            off += s.filesz;
        }

        // Header fields (per-class offsets).
        if bits == 32 {
            w32(&mut buf, 28, phoff as u32);
            w16(&mut buf, 42, phentsize as u16);
            w16(&mut buf, 44, segs.len() as u16);
        } else {
            w64(&mut buf, 32, phoff as u64);
            w16(&mut buf, 54, phentsize as u16);
            w16(&mut buf, 56, segs.len() as u16);
        }

        (buf, expected)
    }

    fn w16(buf: &mut [u8], at: usize, v: u16) {
        buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn w32(buf: &mut [u8], at: usize, v: u32) {
        buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn w64(buf: &mut [u8], at: usize, v: u64) {
        buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }

    // -- tests -------------------------------------------------------------

    #[test]
    fn elf32_single_segment() {
        let payload: Vec<u8> = (0..100u16).map(|i| (i % 251) as u8).collect();
        let (elf, expected) = build_elf(32, &[SegSpec { lma: 0x0800_0000, filesz: payload.len(), payload: payload.clone() }]);
        let img = extract(&elf).unwrap();
        assert_eq!(img.bytes, expected);
        assert_eq!(img.origin, 0x0800_0000);
        assert_eq!(img.end, 0x0800_0000 + payload.len() as u64);
    }

    #[test]
    fn elf32_gap_zero_filled() {
        let a = vec![0xAAu8; 10];
        let b = vec![0xBBu8; 10];
        // 20-byte gap between the two segments (LMA 0x100..0x114).
        let (elf, expected) = build_elf(
            32,
            &[
                SegSpec { lma: 0x0800_0000, filesz: 10, payload: a },
                SegSpec { lma: 0x0800_0114, filesz: 10, payload: b },
            ],
        );
        let img = extract(&elf).unwrap();
        assert_eq!(img.bytes, expected);
        assert_eq!(&img.bytes[16..32], &[0u8; 16]); // the gap is zero-filled
    }

    #[test]
    fn data_segment_placed_at_lma_not_vma() {
        // Model the real firmware layout: .data has a RAM VMA but a flash LMA.
        let text = vec![0x11u8; 64];
        let data = vec![0x22u8; 8];
        // Manually build an ELF32 where .data's p_vaddr != p_paddr.
        let phentsize = 32usize;
        let hdr = 52usize;
        let phoff = hdr;
        let data_off = phoff + phentsize * 2;
        let mut buf = vec![0u8; data_off + text.len() + data.len()];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 1;
        buf[5] = 1;

        // seg0: text at LMA==VMA 0x0800_0000
        let at0 = phoff;
        w32(&mut buf, at0, PT_LOAD);
        w32(&mut buf, at0 + 4, data_off as u32);
        w32(&mut buf, at0 + 8, 0x0800_0000);
        w32(&mut buf, at0 + 12, 0x0800_0000);
        w32(&mut buf, at0 + 16, text.len() as u32);
        w32(&mut buf, at0 + 20, text.len() as u32);

        // seg1: data at VMA 0x2000_0000 but LMA 0x0800_0040 (right after text)
        let at1 = phoff + phentsize;
        w32(&mut buf, at1, PT_LOAD);
        w32(&mut buf, at1 + 4, (data_off + text.len()) as u32);
        w32(&mut buf, at1 + 8, 0x2000_0000); // VMA in RAM
        w32(&mut buf, at1 + 12, 0x0800_0040); // LMA in flash
        w32(&mut buf, at1 + 16, data.len() as u32);
        w32(&mut buf, at1 + 20, data.len() as u32);

        buf[data_off..data_off + text.len()].copy_from_slice(&text);
        buf[data_off + text.len()..].copy_from_slice(&data);

        w32(&mut buf, 28, phoff as u32);
        w16(&mut buf, 42, phentsize as u16);
        w16(&mut buf, 44, 2);

        let img = extract(&buf).unwrap();
        assert_eq!(img.origin, 0x0800_0000);
        // Span covers text (64) + data at LMA 0x40 (8) = 0x48, NOT the RAM VMA.
        assert_eq!(img.end, 0x0800_0048);
        assert_eq!(&img.bytes[0..64], &text);
        assert_eq!(&img.bytes[64..72], &data);
    }

    #[test]
    fn no_file_backed_load_segments_error() {
        // A filesz==0 (bss) segment carries no flash bytes; an ELF whose only
        // program header is not a file-backed PT_LOAD yields no image.
        let mut buf = vec![0u8; 52 + 32];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 1;
        buf[5] = 1;
        w32(&mut buf, 28, 52); // phoff
        w16(&mut buf, 42, 32); // phentsize
        w16(&mut buf, 44, 1); // one phdr
        // That phdr is all zeros => p_type 0 (not LOAD), filesz 0.
        assert!(matches!(extract(&buf), Err(Error::NoLoadSegments)));
    }

    #[test]
    fn rejects_not_an_elf() {
        assert_eq!(extract(&[0u8; 16]), Err(Error::NotAnElf));
        let mut b = vec![0u8; 64];
        b[0..3].copy_from_slice(b"\x7fEL"); // three of the four magic bytes
        assert_eq!(extract(&b), Err(Error::NotAnElf));
    }

    #[test]
    fn rejects_big_endian() {
        let (elf, _) = build_elf(32, &[SegSpec { lma: 0x100, filesz: 4, payload: vec![1, 2, 3, 4] }]);
        let mut be = elf;
        be[5] = 2; // big-endian marker
        assert_eq!(extract(&be), Err(Error::BigEndian));
    }

    #[test]
    fn rejects_unsupported_class() {
        let (mut elf, _) = build_elf(32, &[SegSpec { lma: 0x100, filesz: 4, payload: vec![1, 2, 3, 4] }]);
        elf[4] = 9; // bogus class
        assert_eq!(extract(&elf), Err(Error::UnsupportedClass(9)));
    }

    #[test]
    fn elf64_single_segment() {
        let payload: Vec<u8> = (0..40u32).map(|i| (i % 199) as u8).collect();
        let (elf, expected) = build_elf(64, &[SegSpec { lma: 0x4000_0000, filesz: payload.len(), payload: payload.clone() }]);
        let img = extract(&elf).unwrap();
        assert_eq!(img.bytes, expected);
        assert_eq!(img.origin, 0x4000_0000);
    }

    #[test]
    fn overlapping_segments_rejected() {
        // Hand-build two segments whose LMA ranges overlap.
        let phentsize = 32usize;
        let phoff = 52usize;
        let data_off = phoff + phentsize * 2;
        let mut buf = vec![0u8; data_off + 16];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 1;
        buf[5] = 1;
        for (i, lma) in [0x0800_0000u32, 0x0800_0008u32].iter().enumerate() {
            let at = phoff + i * phentsize;
            w32(&mut buf, at, PT_LOAD);
            w32(&mut buf, at + 4, data_off as u32);
            w32(&mut buf, at + 8, *lma);
            w32(&mut buf, at + 12, *lma);
            w32(&mut buf, at + 16, 16); // filesz 16, overlapping
            w32(&mut buf, at + 20, 16);
        }
        for i in 0..16 {
            buf[data_off + i] = i as u8;
        }
        w32(&mut buf, 28, phoff as u32);
        w16(&mut buf, 42, phentsize as u16);
        w16(&mut buf, 44, 2);
        assert_eq!(extract(&buf), Err(Error::OverlappingSegments));
    }

    #[test]
    fn real_firmware_shape() {
        // Mirror the verified store artifact's segment table (LMA/filesz), to lock
        // the keystone model: extraction span end must equal __fw_image_end.
        let segs = [
            (0x0801_e000u64, 0x188usize, 0xA5u8), // vector table
            (0x0801_e188, 0x13778, 0x3C),         // .text
            (0x0803_1900, 0x2e50, 0x7D),          // .rodata
            (0x0803_4750, 0x50, 0xE2),            // .data (flash LMA)
        ];
        let specs: Vec<SegSpec> = segs
            .iter()
            .map(|(lma, filesz, seed)| SegSpec {
                lma: *lma,
                filesz: *filesz,
                payload: (0..*filesz)
                    .map(|i| (i.wrapping_mul(*seed as usize).wrapping_add(*seed as usize)) as u8)
                    .collect(),
            })
            .collect();
        let (elf, expected) = build_elf(32, &specs);
        let img = extract(&elf).unwrap();
        assert_eq!(img.bytes, expected);
        // Span end must be 0x0803_47a0 (last LMA+filesz), matching __fw_image_end.
        assert_eq!(img.end, 0x0803_4750 + 0x50);
        assert_eq!(img.origin, 0x0801_e000);
    }
}
