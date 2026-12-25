//! Lightweight x86 ELF/PE detection to auto-select execution mode.
//!
//! Reads just enough of a file's header to decide whether it is an x86 or x86-64
//! ELF or PE image and, if so, which bitness to decode as. This mirrors the logic
//! in the `file-header` example plugin but lives in-process so the disassembly view
//! can use the live document bytes rather than the on-disk file.

use crate::decode::Bitness;

/// Recognised executable container format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    /// ELF (Linux / System V).
    Elf,
    /// PE (Windows).
    Pe,
}

/// Result of header detection: bitness plus the image entry point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Detected {
    /// Execution mode to decode with.
    pub bitness: Bitness,
    /// Image entry point (ELF virtual address; PE RVA).
    pub entry: Option<u64>,
    /// Container format.
    pub format: Format,
}

fn u16_le(code: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(code.get(off..off + 2)?.try_into().ok()?))
}

fn u32_le(code: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(code.get(off..off + 4)?.try_into().ok()?))
}

fn u64_le(code: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(code.get(off..off + 8)?.try_into().ok()?))
}

/// Detects an x86/x64 ELF or PE header from the first bytes of a file.
///
/// Returns `None` when the bytes are not a recognised little-endian x86 ELF/PE
/// image. The caller should fall back to a manual bitness selection in that case.
pub fn detect(code: &[u8]) -> Option<Detected> {
    if code.len() >= 4 && &code[..4] == b"\x7fELF" {
        return detect_elf(code);
    }
    if code.len() >= 2 && &code[..2] == b"MZ" {
        return detect_pe(code);
    }
    None
}

fn detect_elf(code: &[u8]) -> Option<Detected> {
    let class = code.get(4).copied()?;
    let data = code.get(5).copied()?;
    if data != 1 {
        // Only little-endian images are supported for now.
        return None;
    }
    let bitness = match class {
        1 => Bitness::Bits32,
        2 => Bitness::Bits64,
        _ => return None,
    };
    let machine = u16_le(code, 0x12)?;
    match machine {
        0x03 | 0x3E => {} // EM_386 | EM_X86_64
        _ => return None,
    }
    let entry = match class {
        1 => u32_le(code, 0x18).map(|v| v as u64),
        _ => u64_le(code, 0x18),
    };
    Some(Detected {
        bitness,
        entry,
        format: Format::Elf,
    })
}

fn detect_pe(code: &[u8]) -> Option<Detected> {
    let pe_off = u32_le(code, 0x3C)? as usize;
    if code.get(pe_off..pe_off + 4)? != b"PE\0\0" {
        return None;
    }
    let machine = u16_le(code, pe_off + 4)?;
    let bitness = match machine {
        0x014C => Bitness::Bits32, // IMAGE_FILE_MACHINE_I386
        0x8664 => Bitness::Bits64, // IMAGE_FILE_MACHINE_AMD64
        _ => return None,
    };
    // AddressOfEntryPoint is at optional-header offset 16 (the optional header
    // starts at pe_off + 24, immediately after the 20-byte COFF header).
    let entry = u32_le(code, pe_off + 24 + 16).map(|v| v as u64);
    Some(Detected {
        bitness,
        entry,
        format: Format::Pe,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_elf64_x86_64() {
        let mut buf = vec![0u8; 0x40];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // little-endian
        buf[0x12..0x14].copy_from_slice(&0x3E_u16.to_le_bytes()); // EM_X86_64
        buf[0x18..0x20].copy_from_slice(&0x401000_u64.to_le_bytes());
        let d = detect(&buf).unwrap();
        assert_eq!(d.bitness, Bitness::Bits64);
        assert_eq!(d.entry, Some(0x401000));
        assert_eq!(d.format, Format::Elf);
    }

    #[test]
    fn detects_elf32_i386() {
        let mut buf = vec![0u8; 0x34];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 1; // ELFCLASS32
        buf[5] = 1;
        buf[0x12..0x14].copy_from_slice(&0x03_u16.to_le_bytes()); // EM_386
        buf[0x18..0x1C].copy_from_slice(&0x08048000_u32.to_le_bytes());
        let d = detect(&buf).unwrap();
        assert_eq!(d.bitness, Bitness::Bits32);
        assert_eq!(d.entry, Some(0x08048000));
        assert_eq!(d.format, Format::Elf);
    }

    #[test]
    fn detects_pe64() {
        let mut buf = vec![0u8; 0x200];
        buf[0..2].copy_from_slice(b"MZ");
        let pe_off = 0x80usize;
        buf[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        buf[pe_off + 4..pe_off + 6].copy_from_slice(&0x8664_u16.to_le_bytes()); // AMD64
        buf[pe_off + 24..pe_off + 26].copy_from_slice(&0x20B_u16.to_le_bytes()); // PE32+
        buf[pe_off + 40..pe_off + 44].copy_from_slice(&0x1000_u32.to_le_bytes()); // entry RVA
        let d = detect(&buf).unwrap();
        assert_eq!(d.bitness, Bitness::Bits64);
        assert_eq!(d.entry, Some(0x1000));
        assert_eq!(d.format, Format::Pe);
    }

    #[test]
    fn detects_pe32() {
        let mut buf = vec![0u8; 0x100];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3C..0x40].copy_from_slice(&0x40_u32.to_le_bytes());
        buf[0x40..0x44].copy_from_slice(b"PE\0\0");
        buf[0x44..0x46].copy_from_slice(&0x014C_u16.to_le_bytes()); // I386
        let d = detect(&buf).unwrap();
        assert_eq!(d.bitness, Bitness::Bits32);
        assert_eq!(d.format, Format::Pe);
    }

    #[test]
    fn unknown_bytes_are_none() {
        assert!(detect(b"not an executable").is_none());
        assert!(detect(&[]).is_none());
    }

    #[test]
    fn non_x86_elf_is_none() {
        let mut buf = vec![0u8; 0x40];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2;
        buf[5] = 1;
        buf[0x12..0x14].copy_from_slice(&0xB7_u16.to_le_bytes()); // EM_AARCH64
        assert!(detect(&buf).is_none());
    }
}
