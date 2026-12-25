#!/usr/bin/env python3
import json
import sys
import struct


def sanitize(s):
    """Remove null bytes that would crash GTK."""
    if isinstance(s, str):
        return s.replace('\x00', '\\0')
    return s


def sanitize_dict(d):
    """Recursively sanitize strings in a dict/list."""
    if isinstance(d, dict):
        return {sanitize(k): sanitize_dict(v) for k, v in d.items()}
    elif isinstance(d, list):
        return [sanitize_dict(v) for v in d]
    elif isinstance(d, str):
        return sanitize(d)
    return d


def respond(req_id, ok=True, **fields):
    msg = {"id": req_id, "ok": ok}
    msg.update(fields)
    msg = sanitize_dict(msg)
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def read_u8(data, offset):
    return data[offset]


def read_u16(data, offset):
    return struct.unpack_from("<H", data, offset)[0]


def read_u32(data, offset):
    return struct.unpack_from("<I", data, offset)[0]


def read_u64(data, offset):
    return struct.unpack_from("<Q", data, offset)[0]


def read_i32(data, offset):
    return struct.unpack_from("<i", data, offset)[0]


def detect_file_type(data):
    """Detect file type from magic bytes."""
    if len(data) < 4:
        return "Unknown (too small)"

    # PE (DOS MZ header)
    if data[0:2] == b"MZ":
        # Check for PE signature at offset in DOS header
        if len(data) >= 64:
            pe_offset = read_u32(data, 0x3C)
            if pe_offset + 4 <= len(data) and data[pe_offset:pe_offset+4] == b"PE\0\0":
                return "PE (Windows Executable)"
        return "DOS MZ (possible PE)"

    # ELF
    if data[0:4] == b"\x7fELF":
        ei_class = data[4] if len(data) > 4 else 0
        ei_data = data[5] if len(data) > 5 else 0
        ei_version = data[6] if len(data) > 6 else 0
        ei_osabi = data[7] if len(data) > 7 else 0
        e_type = read_u16(data, 0x10) if len(data) >= 0x12 else 0
        e_machine = read_u16(data, 0x12) if len(data) >= 0x14 else 0

        cls_str = "32-bit" if ei_class == 1 else "64-bit" if ei_class == 2 else "unknown"
        endian_str = "LE" if ei_data == 1 else "BE" if ei_data == 2 else "?"
        type_str = {
            0: "NONE", 1: "REL", 2: "EXEC", 3: "DYN", 4: "CORE"
        }.get(e_type, f"0x{e_type:X}")
        machine_str = {
            0x03: "x86", 0x3E: "x86-64", 0x28: "ARM", 0xB7: "AArch64",
            0x08: "MIPS", 0x14: "PPC", 0x15: "PPC64", 0x2A: "SPARC",
            0x32: "RISC-V"
        }.get(e_machine, f"0x{e_machine:X}")
        return f"ELF {cls_str} {endian_str} {type_str} ({machine_str})"

    # Mach-O
    if data[0:4] in (b"\xfe\xed\xfa\xce", b"\xce\xfa\xed\xfe",
                      b"\xfe\xed\xfa\xcf", b"\xcf\xfa\xed\xfe"):
        return "Mach-O (macOS/iOS)"

    # ZIP/JAR/APK/DOCX/etc
    if data[0:4] == b"PK\x03\x04":
        return "ZIP archive"
    if data[0:4] == b"PK\x05\x06":
        return "ZIP archive (empty)"
    if data[0:4] == b"PK\x07\x08":
        return "ZIP archive (spanned)"

    # RAR
    if data[0:7] == b"Rar!\x1a\x07\x00":
        return "RAR archive"
    if data[0:7] == b"Rar!\x1a\x07\x01\x00":
        return "RAR5 archive"

    # GZIP
    if data[0:3] == b"\x1f\x8b\x08":
        return "GZIP compressed"

    # BZIP2
    if data[0:3] == b"BZh":
        return "BZIP2 compressed"

    # 7z
    if data[0:6] == b"7z\xbc\xaf'\x1c":
        return "7z archive"

    # TAR
    if len(data) >= 512 and data[257:263] == b"ustar\0":
        return "TAR archive"
    if len(data) >= 512 and data[257:263] == b"ustar ":
        return "TAR archive (POSIX)"

    # PDF
    if data[0:5] == b"%PDF-":
        return "PDF document"

    # PNG
    if data[0:8] == b"\x89PNG\r\n\x1a\n":
        return "PNG image"

    # JPEG
    if data[0:3] == b"\xff\xd8\xff":
        return "JPEG image"

    # GIF
    if data[0:6] in (b"GIF87a", b"GIF89a"):
        return "GIF image"

    # BMP
    if data[0:2] == b"BM":
        return "BMP image"

    # TIFF
    if data[0:4] in (b"II\x2a\0", b"MM\0\x2a"):
        return "TIFF image"

    # ICO
    if data[0:4] == b"\0\0\x01\0":
        return "ICO icon"

    # WebP
    if data[0:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "WebP image"

    # MP3
    if data[0:3] == b"ID3" or (data[0:2] == b"\xff\xfb"):
        return "MP3 audio"

    # WAV
    if data[0:4] == b"RIFF" and data[8:12] == b"WAVE":
        return "WAV audio"

    # OGG
    if data[0:4] == b"OggS":
        return "OGG container"

    # FLAC
    if data[0:4] == b"fLaC":
        return "FLAC audio"

    # MP4/MOV
    if data[4:8] == b"ftyp":
        return "MP4/MOV video"

    # AVI
    if data[0:4] == b"RIFF" and data[8:12] == b"AVI ":
        return "AVI video"

    # WebM/MKV
    if data[0:4] == b"\x1aE\xdf\xa3":
        return "WebM/MKV video"

    # DEB
    if data[0:4] == b"!<ar":
        if len(data) > 60 and b"debian-binary" in data[:200]:
            return "DEB package"

    # RPM
    if data[0:4] == b"\xed\xab\xee\xdb":
        return "RPM package"

    # SQLite
    if data[0:16] == b"SQLite format 3\0":
        return "SQLite database"

    # ISO
    if len(data) >= 32776 and data[32768:32773] == b"CD001":
        return "ISO 9660 image"

    # Python bytecode
    if data[0:4] in (b"\x03\xf3\r\n", b"\x42\x0d\r\n", b"\x55\x0d\r\n"):
        return "Python bytecode (.pyc)"

    # Shell script
    if data[0:2] == b"#!":
        first_line = data.split(b"\n")[0]
        return f"Script ({first_line[:60].decode('utf-8', 'replace')})"

    # Text file heuristic
    if all(32 <= b < 127 or b in (9, 10, 13) for b in data[:min(512, len(data))]):
        return "Text file"

    return "Binary (unknown format)"


def parse_pe_header(data):
    """Parse PE header and return fields for sidebar."""
    fields = []

    if len(data) < 64 or data[0:2] != b"MZ":
        return fields

    # DOS header
    pe_offset = read_u32(data, 0x3C)
    fields.append(("DOS MZ @ 0", "Yes"))
    fields.append(("PE offset", f"0x{pe_offset:X}"))

    if pe_offset + 4 > len(data):
        fields.append(("PE signature", "Truncated"))
        return fields

    if data[pe_offset:pe_offset+4] != b"PE\0\0":
        fields.append(("PE signature", "Missing"))
        return fields

    fields.append(("PE signature", "PE\\0\\0 (valid)"))

    # COFF header (20 bytes)
    coff_offset = pe_offset + 4
    if coff_offset + 20 > len(data):
        fields.append(("COFF header", "Truncated"))
        return fields

    machine = read_u16(data, coff_offset)
    num_sections = read_u16(data, coff_offset + 2)
    time_date_stamp = read_u32(data, coff_offset + 4)
    ptr_to_symbol_table = read_u32(data, coff_offset + 8)
    num_symbols = read_u32(data, coff_offset + 12)
    size_of_optional_header = read_u16(data, coff_offset + 16)
    characteristics = read_u16(data, coff_offset + 18)

    machine_str = {
        0x014c: "i386 (x86)",
        0x8664: "x64 (AMD64)",
        0x01c0: "ARM",
        0xaa64: "ARM64",
        0x0166: "MIPS",
        0x01a2: "SH3",
        0x01a3: "SH4",
        0x01a6: "SH5",
        0x0ebc: "EBC",
        0x01f0: "PowerPC",
        0x0200: "IA64",
        0x9041: "Mitsubishi M32R",
    }.get(machine, f"0x{machine:04X}")

    fields.append(("Machine", machine_str))
    fields.append(("Sections", str(num_sections)))
    fields.append(("Timestamp", f"0x{time_date_stamp:08X}"))
    fields.append(("Opt header size", str(size_of_optional_header)))

    char_flags = []
    if characteristics & 0x0001: char_flags.append("NO_RELOC")
    if characteristics & 0x0002: char_flags.append("EXECUTABLE")
    if characteristics & 0x0004: char_flags.append("LINE_NUMS")
    if characteristics & 0x0008: char_flags.append("LOCAL_SYMS")
    if characteristics & 0x0010: char_flags.append("AGGRESSIVE_WS")
    if characteristics & 0x0020: char_flags.append("LARGE_ADDR")
    if characteristics & 0x0080: char_flags.append("BYTES_REV_LO")
    if characteristics & 0x0100: char_flags.append("32BIT_MACHINE")
    if characteristics & 0x0200: char_flags.append("DEBUG_STRIPPED")
    if characteristics & 0x0400: char_flags.append("REMOVABLE_RUN")
    if characteristics & 0x0800: char_flags.append("NET_RUN")
    if characteristics & 0x1000: char_flags.append("SYSTEM")
    if characteristics & 0x2000: char_flags.append("DLL")
    if characteristics & 0x4000: char_flags.append("UP_SYSTEM")
    if characteristics & 0x8000: char_flags.append("BYTES_REV_HI")
    fields.append(("Characteristics", ", ".join(char_flags) if char_flags else f"0x{characteristics:04X}"))

    # Optional header
    opt_offset = coff_offset + 20
    if size_of_optional_header > 0 and opt_offset + size_of_optional_header <= len(data):
        magic = read_u16(data, opt_offset)
        is_pe32plus = (magic == 0x20b)

        if is_pe32plus:
            # PE32+ (64-bit) - Optional header starts at opt_offset + 2 (after magic)
            # Standard fields (offsets from start of optional header)
            oh = opt_offset + 2
            if opt_offset + 2 + 0x70 <= len(data):
                major_linker = read_u8(data, oh + 0x00)
                minor_linker = read_u8(data, oh + 0x01)
                size_of_code = read_u32(data, oh + 0x04)
                size_of_initialized_data = read_u32(data, oh + 0x08)
                size_of_uninitialized_data = read_u32(data, oh + 0x0C)
                address_of_entry_point = read_u32(data, oh + 0x10)
                base_of_code = read_u32(data, oh + 0x14)
                # NT additional fields
                image_base = read_u64(data, oh + 0x18)
                section_alignment = read_u32(data, oh + 0x20)
                file_alignment = read_u32(data, oh + 0x24)
                major_os_version = read_u16(data, oh + 0x28)
                minor_os_version = read_u16(data, oh + 0x2A)
                major_image_version = read_u16(data, oh + 0x2C)
                minor_image_version = read_u16(data, oh + 0x2E)
                major_subsystem_version = read_u16(data, oh + 0x30)
                minor_subsystem_version = read_u16(data, oh + 0x32)
                win32_version_value = read_u32(data, oh + 0x34)
                size_of_image = read_u32(data, oh + 0x38)
                size_of_headers = read_u32(data, oh + 0x3C)
                checksum = read_u32(data, oh + 0x40)
                subsystem = read_u16(data, oh + 0x44)
                dll_characteristics = read_u16(data, oh + 0x46)
                size_of_stack_reserve = read_u64(data, oh + 0x48)
                size_of_stack_commit = read_u64(data, oh + 0x50)
                size_of_heap_reserve = read_u64(data, oh + 0x58)
                size_of_heap_commit = read_u64(data, oh + 0x60)
                loader_flags = read_u32(data, oh + 0x68)
                number_of_rva_and_sizes = read_u32(data, oh + 0x6C)

                fields.append(("Format", "PE32+ (64-bit)"))
                fields.append(("Entry point", f"0x{address_of_entry_point:08X}"))
                fields.append(("Image base", f"0x{image_base:016X}"))
                fields.append(("Section align", f"0x{section_alignment:X}"))
                fields.append(("File align", f"0x{file_alignment:X}"))
                fields.append(("Size of image", f"0x{size_of_image:X}"))
                fields.append(("Size of headers", f"0x{size_of_headers:X}"))
                fields.append(("Checksum", f"0x{checksum:08X}"))

                subsystem_str = {
                    0: "Unknown", 1: "Native", 2: "Windows GUI", 3: "Windows CUI",
                    5: "OS/2 CUI", 7: "POSIX CUI", 9: "Windows CE GUI", 10: "EFI App",
                    11: "EFI Boot Driver", 12: "EFI Runtime Driver", 13: "EFI ROM",
                    14: "XBOX", 16: "Windows Boot App"
                }.get(subsystem, f"0x{subsystem:X}")
                fields.append(("Subsystem", subsystem_str))

                dll_char_flags = []
                if dll_characteristics & 0x0020: dll_char_flags.append("HIGH_ENTROPY_VA")
                if dll_characteristics & 0x0040: dll_char_flags.append("DYNAMIC_BASE")
                if dll_characteristics & 0x0080: dll_char_flags.append("FORCE_INTEGRITY")
                if dll_characteristics & 0x0100: dll_char_flags.append("NX_COMPAT")
                if dll_characteristics & 0x0200: dll_char_flags.append("NO_ISOLATION")
                if dll_characteristics & 0x0400: dll_char_flags.append("NO_SEH")
                if dll_characteristics & 0x0800: dll_char_flags.append("NO_BIND")
                if dll_characteristics & 0x1000: dll_char_flags.append("APPCONTAINER")
                if dll_characteristics & 0x2000: dll_char_flags.append("WDM_DRIVER")
                if dll_characteristics & 0x4000: dll_char_flags.append("GUARD_CF")
                if dll_characteristics & 0x8000: dll_char_flags.append("TERMINAL_SERVER")
                fields.append(("DLL chars", ", ".join(dll_char_flags) if dll_char_flags else f"0x{dll_characteristics:04X}"))
        else:
            # PE32 (32-bit) - Optional header starts at opt_offset + 2 (after magic)
            oh = opt_offset + 2
            if opt_offset + 2 + 0x60 <= len(data):
                major_linker = read_u8(data, oh + 0x00)
                minor_linker = read_u8(data, oh + 0x01)
                size_of_code = read_u32(data, oh + 0x04)
                size_of_initialized_data = read_u32(data, oh + 0x08)
                size_of_uninitialized_data = read_u32(data, oh + 0x0C)
                address_of_entry_point = read_u32(data, oh + 0x10)
                base_of_code = read_u32(data, oh + 0x14)
                base_of_data = read_u32(data, oh + 0x18)
                # NT additional fields
                image_base = read_u32(data, oh + 0x1C)
                section_alignment = read_u32(data, oh + 0x20)
                file_alignment = read_u32(data, oh + 0x24)
                major_os_version = read_u16(data, oh + 0x28)
                minor_os_version = read_u16(data, oh + 0x2A)
                major_image_version = read_u16(data, oh + 0x2C)
                minor_image_version = read_u16(data, oh + 0x2E)
                major_subsystem_version = read_u16(data, oh + 0x30)
                minor_subsystem_version = read_u16(data, oh + 0x32)
                win32_version_value = read_u32(data, oh + 0x34)
                size_of_image = read_u32(data, oh + 0x38)
                size_of_headers = read_u32(data, oh + 0x3C)
                checksum = read_u32(data, oh + 0x40)
                subsystem = read_u16(data, oh + 0x44)
                dll_characteristics = read_u16(data, oh + 0x46)
                size_of_stack_reserve = read_u32(data, oh + 0x48)
                size_of_stack_commit = read_u32(data, oh + 0x4C)
                size_of_heap_reserve = read_u32(data, oh + 0x50)
                size_of_heap_commit = read_u32(data, oh + 0x54)
                loader_flags = read_u32(data, oh + 0x58)
                number_of_rva_and_sizes = read_u32(data, oh + 0x5C)

                fields.append(("Format", "PE32 (32-bit)"))
                fields.append(("Entry point", f"0x{address_of_entry_point:08X}"))
                fields.append(("Image base", f"0x{image_base:08X}"))
                fields.append(("Section align", f"0x{section_alignment:X}"))
                fields.append(("File align", f"0x{file_alignment:X}"))
                fields.append(("Size of image", f"0x{size_of_image:X}"))
                fields.append(("Size of headers", f"0x{size_of_headers:X}"))
                fields.append(("Checksum", f"0x{checksum:08X}"))

                subsystem_str = {
                    0: "Unknown", 1: "Native", 2: "Windows GUI", 3: "Windows CUI",
                    5: "OS/2 CUI", 7: "POSIX CUI", 9: "Windows CE GUI", 10: "EFI App",
                    11: "EFI Boot Driver", 12: "EFI Runtime Driver", 13: "EFI ROM",
                    14: "XBOX", 16: "Windows Boot App"
                }.get(subsystem, f"0x{subsystem:X}")
                fields.append(("Subsystem", subsystem_str))

                dll_char_flags = []
                if dll_characteristics & 0x0020: dll_char_flags.append("HIGH_ENTROPY_VA")
                if dll_characteristics & 0x0040: dll_char_flags.append("DYNAMIC_BASE")
                if dll_characteristics & 0x0080: dll_char_flags.append("FORCE_INTEGRITY")
                if dll_characteristics & 0x0100: dll_char_flags.append("NX_COMPAT")
                if dll_characteristics & 0x0200: dll_char_flags.append("NO_ISOLATION")
                if dll_characteristics & 0x0400: dll_char_flags.append("NO_SEH")
                if dll_characteristics & 0x0800: dll_char_flags.append("NO_BIND")
                if dll_characteristics & 0x1000: dll_char_flags.append("APPCONTAINER")
                if dll_characteristics & 0x2000: dll_char_flags.append("WDM_DRIVER")
                if dll_characteristics & 0x4000: dll_char_flags.append("GUARD_CF")
                if dll_characteristics & 0x8000: dll_char_flags.append("TERMINAL_SERVER")
                fields.append(("DLL chars", ", ".join(dll_char_flags) if dll_char_flags else f"0x{dll_characteristics:04X}"))

    # Section headers
    sect_offset = opt_offset + size_of_optional_header
    if num_sections > 0 and sect_offset + num_sections * 40 <= len(data):
        fields.append(("--- Sections ---", f"{num_sections} sections"))
        for i in range(min(num_sections, 8)):
            s_off = sect_offset + i * 40
            name = data[s_off:s_off+8].split(b"\0")[0].decode("ascii", "replace")
            virt_size = read_u32(data, s_off + 8)
            virt_addr = read_u32(data, s_off + 12)
            raw_size = read_u32(data, s_off + 16)
            raw_ptr = read_u32(data, s_off + 20)
            characteristics = read_u32(data, s_off + 36)

            char_str = []
            if characteristics & 0x00000020: char_str.append("CODE")
            if characteristics & 0x00000040: char_str.append("INIT_DATA")
            if characteristics & 0x00000080: char_str.append("UNINIT_DATA")
            if characteristics & 0x02000000: char_str.append("MEM_EXECUTE")
            if characteristics & 0x04000000: char_str.append("MEM_READ")
            if characteristics & 0x08000000: char_str.append("MEM_WRITE")
            if characteristics & 0x10000000: char_str.append("MEM_SHARED")
            if characteristics & 0x20000000: char_str.append("MEM_EXEC")
            if characteristics & 0x40000000: char_str.append("MEM_READ")
            if characteristics & 0x80000000: char_str.append("MEM_WRITE")

            fields.append((f"  {name}", f"VA=0x{virt_addr:08X} VS=0x{virt_size:X} RS=0x{raw_size:X} RP=0x{raw_ptr:X} [{', '.join(char_str)}]"))

    return fields


def parse_elf_header(data):
    """Parse ELF header and return fields for sidebar."""
    fields = []

    if len(data) < 0x40 or data[0:4] != b"\x7fELF":
        return fields

    ei_class = data[4]  # 1=32-bit, 2=64-bit
    ei_data = data[5]   # 1=LE, 2=BE
    ei_version = data[6]
    ei_osabi = data[7]
    ei_abiversion = data[8]

    is_64bit = (ei_class == 2)
    is_le = (ei_data == 1)

    if is_64bit:
        # ELF64
        if len(data) < 0x40:
            return fields

        e_type = read_u16(data, 0x10)
        e_machine = read_u16(data, 0x12)
        e_version = read_u32(data, 0x14)
        e_entry = read_u64(data, 0x18)
        e_phoff = read_u64(data, 0x20)
        e_shoff = read_u64(data, 0x28)
        e_flags = read_u32(data, 0x30)
        e_ehsize = read_u16(data, 0x34)
        e_phentsize = read_u16(data, 0x36)
        e_phnum = read_u16(data, 0x38)
        e_shentsize = read_u16(data, 0x3A)
        e_shnum = read_u16(data, 0x3C)
        e_shstrndx = read_u16(data, 0x3E)

        fields.append(("Class", "ELF64"))
    else:
        # ELF32
        if len(data) < 0x34:
            return fields

        e_type = read_u16(data, 0x10)
        e_machine = read_u16(data, 0x12)
        e_version = read_u32(data, 0x14)
        e_entry = read_u32(data, 0x18)
        e_phoff = read_u32(data, 0x1C)
        e_shoff = read_u32(data, 0x20)
        e_flags = read_u32(data, 0x24)
        e_ehsize = read_u16(data, 0x28)
        e_phentsize = read_u16(data, 0x2A)
        e_phnum = read_u16(data, 0x2C)
        e_shentsize = read_u16(data, 0x2E)
        e_shnum = read_u16(data, 0x30)
        e_shstrndx = read_u16(data, 0x32)

        fields.append(("Class", "ELF32"))

    fields.append(("Endianness", "Little-endian" if is_le else "Big-endian"))

    type_str = {
        0: "NONE", 1: "REL (Relocatable)", 2: "EXEC (Executable)",
        3: "DYN (Shared object)", 4: "CORE (Core file)"
    }.get(e_type, f"0x{e_type:X}")
    fields.append(("Type", type_str))

    machine_str = {
        0x00: "None", 0x02: "SPARC", 0x03: "x86", 0x08: "MIPS",
        0x14: "PPC", 0x15: "PPC64", 0x16: "S390", 0x28: "ARM",
        0x2A: "SPARC v9", 0x32: "RISC-V", 0x3E: "x86-64",
        0xB7: "AArch64", 0xF3: "RISC-V (alt)"
    }.get(e_machine, f"0x{e_machine:04X}")
    fields.append(("Machine", machine_str))
    fields.append(("Entry point", f"0x{e_entry:X}"))
    fields.append(("Program headers", f"{e_phnum} at 0x{e_phoff:X}"))
    fields.append(("Section headers", f"{e_shnum} at 0x{e_shoff:X}"))
    fields.append(("Flags", f"0x{e_flags:X}"))

    osabi_str = {
        0: "System V", 1: "HP-UX", 2: "NetBSD", 3: "Linux",
        4: "GNU Hurd", 6: "Solaris", 7: "AIX", 8: "IRIX",
        9: "FreeBSD", 10: "Tru64", 11: "Modesto", 12: "OpenBSD",
        13: "OpenVMS", 14: "NonStop", 15: "AROS", 16: "FenixOS",
        17: "CloudABI", 97: "ARM", 255: "Standalone"
    }.get(ei_osabi, f"0x{ei_osabi:X}")
    fields.append(("OS/ABI", f"{osabi_str} (v{ei_abiversion})"))

    # Program headers (brief)
    if e_phnum > 0 and e_phoff + e_phnum * e_phentsize <= len(data):
        fields.append(("--- Program Headers ---", f"{e_phnum} segments"))
        p_type_names = {
            0: "NULL", 1: "LOAD", 2: "DYNAMIC", 3: "INTERP", 4: "NOTE",
            5: "SHLIB", 6: "PHDR", 7: "TLS", 0x60000000: "LOOS",
            0x6FFFFFFF: "HIOS", 0x70000000: "LOPROC", 0x7FFFFFFF: "HIPROC"
        }
        for i in range(min(e_phnum, 6)):
            p_off = e_phoff + i * e_phentsize
            if is_64bit:
                if p_off + 0x38 > len(data):
                    break
                p_type = read_u32(data, p_off)
                p_flags = read_u32(data, p_off + 4)
                p_offset = read_u64(data, p_off + 8)
                p_vaddr = read_u64(data, p_off + 16)
                p_paddr = read_u64(data, p_off + 24)
                p_filesz = read_u64(data, p_off + 32)
                p_memsz = read_u64(data, p_off + 40)
                p_align = read_u64(data, p_off + 48)
            else:
                if p_off + 0x20 > len(data):
                    break
                p_type = read_u32(data, p_off)
                p_offset = read_u32(data, p_off + 4)
                p_vaddr = read_u32(data, p_off + 8)
                p_paddr = read_u32(data, p_off + 12)
                p_filesz = read_u32(data, p_off + 16)
                p_memsz = read_u32(data, p_off + 20)
                p_flags = read_u32(data, p_off + 24)
                p_align = read_u32(data, p_off + 28)

            type_name = p_type_names.get(p_type, f"0x{p_type:X}")
            flag_str = []
            if p_flags & 1: flag_str.append("X")
            if p_flags & 2: flag_str.append("W")
            if p_flags & 4: flag_str.append("R")
            fields.append((f"  PH{i} {type_name}",
                          f"V=0x{p_vaddr:X} F=0x{p_offset:X} FS=0x{p_filesz:X} MS=0x{p_memsz:X} [{''.join(flag_str)}]"))

    return fields


def get_detailed_pe_header(data):
    """Get detailed PE header info for command output."""
    output = []

    if len(data) < 64 or data[0:2] != b"MZ":
        return "Not a valid PE file (no MZ signature)"

    pe_offset = read_u32(data, 0x3C)
    output.append(f"DOS Header:")
    output.append(f"  e_magic: MZ (0x{read_u16(data, 0):04X})")
    output.append(f"  e_lfanew (PE offset): 0x{pe_offset:08X}")

    if pe_offset + 4 > len(data) or data[pe_offset:pe_offset+4] != b"PE\0\0":
        return "\n".join(output) + "\n\nInvalid PE signature"

    output.append(f"\nPE Signature: PE\\0\\0 (at offset 0x{pe_offset:X})")

    coff_offset = pe_offset + 4
    machine = read_u16(data, coff_offset)
    num_sections = read_u16(data, coff_offset + 2)
    time_date_stamp = read_u32(data, coff_offset + 4)
    ptr_to_symbol_table = read_u32(data, coff_offset + 8)
    num_symbols = read_u32(data, coff_offset + 12)
    size_of_optional_header = read_u16(data, coff_offset + 16)
    characteristics = read_u16(data, coff_offset + 18)

    machine_str = {
        0x014c: "IMAGE_FILE_MACHINE_I386 (x86)",
        0x8664: "IMAGE_FILE_MACHINE_AMD64 (x64)",
        0x01c0: "IMAGE_FILE_MACHINE_ARM",
        0xaa64: "IMAGE_FILE_MACHINE_ARM64",
    }.get(machine, f"Unknown (0x{machine:04X})")

    output.append(f"\nCOFF File Header:")
    output.append(f"  Machine: {machine_str}")
    output.append(f"  NumberOfSections: {num_sections}")
    output.append(f"  TimeDateStamp: 0x{time_date_stamp:08X} ({time_date_stamp})")
    output.append(f"  PointerToSymbolTable: 0x{ptr_to_symbol_table:08X}")
    output.append(f"  NumberOfSymbols: {num_symbols}")
    output.append(f"  SizeOfOptionalHeader: {size_of_optional_header}")
    output.append(f"  Characteristics: 0x{characteristics:04X}")

    char_flags = []
    flag_names = {
        0x0001: "IMAGE_FILE_RELOCS_STRIPPED",
        0x0002: "IMAGE_FILE_EXECUTABLE_IMAGE",
        0x0004: "IMAGE_FILE_LINE_NUMS_STRIPPED",
        0x0008: "IMAGE_FILE_LOCAL_SYMS_STRIPPED",
        0x0010: "IMAGE_FILE_AGGRESIVE_WS_TRIM",
        0x0020: "IMAGE_FILE_LARGE_ADDRESS_AWARE",
        0x0080: "IMAGE_FILE_BYTES_REVERSED_LO",
        0x0100: "IMAGE_FILE_32BIT_MACHINE",
        0x0200: "IMAGE_FILE_DEBUG_STRIPPED",
        0x0400: "IMAGE_FILE_REMOVABLE_RUN_FROM_SWAP",
        0x0800: "IMAGE_FILE_NET_RUN_FROM_SWAP",
        0x1000: "IMAGE_FILE_SYSTEM",
        0x2000: "IMAGE_FILE_DLL",
        0x4000: "IMAGE_FILE_UP_SYSTEM_ONLY",
        0x8000: "IMAGE_FILE_BYTES_REVERSED_HI",
    }
    for flag, name in flag_names.items():
        if characteristics & flag:
            char_flags.append(name)
    output.append(f"    {', '.join(char_flags) if char_flags else 'None'}")

    # Optional header
    opt_offset = coff_offset + 20
    if size_of_optional_header > 0 and opt_offset + size_of_optional_header <= len(data):
        magic = read_u16(data, opt_offset)
        is_pe32plus = (magic == 0x20b)
        magic_str = "PE32+ (64-bit)" if is_pe32plus else "PE32 (32-bit)" if magic == 0x10b else f"Unknown (0x{magic:04X})"

        output.append(f"\nOptional Header ({magic_str}):")

        if is_pe32plus:
            # PE32+ fields
            major_linker = read_u16(data, opt_offset + 0x1C)
            minor_linker = read_u16(data, opt_offset + 0x1E)
            size_of_code = read_u32(data, opt_offset + 0x20)
            size_of_initialized_data = read_u32(data, opt_offset + 0x24)
            size_of_uninitialized_data = read_u32(data, opt_offset + 0x28)
            address_of_entry_point = read_u32(data, opt_offset + 0x2C)
            base_of_code = read_u32(data, opt_offset + 0x30)
            image_base = read_u64(data, opt_offset + 0x30)
            section_alignment = read_u32(data, opt_offset + 0x38)
            file_alignment = read_u32(data, opt_offset + 0x3C)
            major_os_version = read_u16(data, opt_offset + 0x40)
            minor_os_version = read_u16(data, opt_offset + 0x42)
            major_image_version = read_u16(data, opt_offset + 0x44)
            minor_image_version = read_u16(data, opt_offset + 0x46)
            major_subsystem_version = read_u16(data, opt_offset + 0x48)
            minor_subsystem_version = read_u16(data, opt_offset + 0x4A)
            win32_version_value = read_u32(data, opt_offset + 0x4C)
            size_of_image = read_u32(data, opt_offset + 0x50)
            size_of_headers = read_u32(data, opt_offset + 0x54)
            checksum = read_u32(data, opt_offset + 0x58)
            subsystem = read_u16(data, opt_offset + 0x5C)
            dll_characteristics = read_u16(data, opt_offset + 0x5E)
            size_of_stack_reserve = read_u64(data, opt_offset + 0x60)
            size_of_stack_commit = read_u64(data, opt_offset + 0x68)
            size_of_heap_reserve = read_u64(data, opt_offset + 0x70)
            size_of_heap_commit = read_u64(data, opt_offset + 0x78)
            loader_flags = read_u32(data, opt_offset + 0x80)
            number_of_rva_and_sizes = read_u32(data, opt_offset + 0x84)

            output.append(f"  Magic: 0x{magic:04X} (PE32+)")
            output.append(f"  MajorLinkerVersion: {major_linker}")
            output.append(f"  MinorLinkerVersion: {minor_linker}")
            output.append(f"  SizeOfCode: 0x{size_of_code:X} ({size_of_code})")
            output.append(f"  SizeOfInitializedData: 0x{size_of_initialized_data:X}")
            output.append(f"  SizeOfUninitializedData: 0x{size_of_uninitialized_data:X}")
            output.append(f"  AddressOfEntryPoint: 0x{address_of_entry_point:08X}")
            output.append(f"  BaseOfCode: 0x{base_of_code:08X}")
            output.append(f"  ImageBase: 0x{image_base:016X}")
            output.append(f"  SectionAlignment: 0x{section_alignment:X}")
            output.append(f"  FileAlignment: 0x{file_alignment:X}")
            output.append(f"  MajorOperatingSystemVersion: {major_os_version}")
            output.append(f"  MinorOperatingSystemVersion: {minor_os_version}")
            output.append(f"  MajorImageVersion: {major_image_version}")
            output.append(f"  MinorImageVersion: {minor_image_version}")
            output.append(f"  MajorSubsystemVersion: {major_subsystem_version}")
            output.append(f"  MinorSubsystemVersion: {minor_subsystem_version}")
            output.append(f"  Win32VersionValue: 0x{win32_version_value:08X}")
            output.append(f"  SizeOfImage: 0x{size_of_image:X} ({size_of_image})")
            output.append(f"  SizeOfHeaders: 0x{size_of_headers:X} ({size_of_headers})")
            output.append(f"  CheckSum: 0x{checksum:08X}")

            subsystem_str = {
                0: "IMAGE_SUBSYSTEM_UNKNOWN", 1: "IMAGE_SUBSYSTEM_NATIVE",
                2: "IMAGE_SUBSYSTEM_WINDOWS_GUI", 3: "IMAGE_SUBSYSTEM_WINDOWS_CUI",
                5: "IMAGE_SUBSYSTEM_OS2_CUI", 7: "IMAGE_SUBSYSTEM_POSIX_CUI",
                9: "IMAGE_SUBSYSTEM_WINDOWS_CE_GUI", 10: "IMAGE_SUBSYSTEM_EFI_APPLICATION",
                11: "IMAGE_SUBSYSTEM_EFI_BOOT_SERVICE_DRIVER",
                12: "IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER", 13: "IMAGE_SUBSYSTEM_EFI_ROM",
                14: "IMAGE_SUBSYSTEM_XBOX", 16: "IMAGE_SUBSYSTEM_WINDOWS_BOOT_APPLICATION"
            }.get(subsystem, f"Unknown (0x{subsystem:X})")
            output.append(f"  Subsystem: {subsystem_str}")

            dll_char_names = {
                0x0020: "IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA",
                0x0040: "IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE",
                0x0080: "IMAGE_DLLCHARACTERISTICS_FORCE_INTEGRITY",
                0x0100: "IMAGE_DLLCHARACTERISTICS_NX_COMPAT",
                0x0200: "IMAGE_DLLCHARACTERISTICS_NO_ISOLATION",
                0x0400: "IMAGE_DLLCHARACTERISTICS_NO_SEH",
                0x0800: "IMAGE_DLLCHARACTERISTICS_NO_BIND",
                0x1000: "IMAGE_DLLCHARACTERISTICS_APPCONTAINER",
                0x2000: "IMAGE_DLLCHARACTERISTICS_WDM_DRIVER",
                0x4000: "IMAGE_DLLCHARACTERISTICS_GUARD_CF",
                0x8000: "IMAGE_DLLCHARACTERISTICS_TERMINAL_SERVER_AWARE",
            }
            dll_flags = [name for flag, name in dll_char_names.items() if dll_characteristics & flag]
            output.append(f"  DllCharacteristics: 0x{dll_characteristics:04X}")
            output.append(f"    {', '.join(dll_flags) if dll_flags else 'None'}")
            output.append(f"  SizeOfStackReserve: 0x{size_of_stack_reserve:X}")
            output.append(f"  SizeOfStackCommit: 0x{size_of_stack_commit:X}")
            output.append(f"  SizeOfHeapReserve: 0x{size_of_heap_reserve:X}")
            output.append(f"  SizeOfHeapCommit: 0x{size_of_heap_commit:X}")
            output.append(f"  LoaderFlags: 0x{loader_flags:08X}")
            output.append(f"  NumberOfRvaAndSizes: {number_of_rva_and_sizes}")

            # Data directories
            if number_of_rva_and_sizes > 0:
                data_dir_offset = opt_offset + 0x88
                dir_names = [
                    "Export Table", "Import Table", "Resource Table", "Exception Table",
                    "Certificate Table", "Base Relocation Table", "Debug",
                    "Architecture", "Global Ptr", "TLS Table", "Load Config Table",
                    "Bound Import", "IAT", "Delay Import Descriptor", "CLR Runtime Header",
                    "Reserved"
                ]
                output.append(f"\n  Data Directories ({number_of_rva_and_sizes}):")
                for i in range(min(number_of_rva_and_sizes, 16)):
                    if data_dir_offset + 8 > len(data):
                        break
                    rva = read_u32(data, data_dir_offset)
                    size = read_u32(data, data_dir_offset + 4)
                    name = dir_names[i] if i < len(dir_names) else f"Directory {i}"
                    if rva != 0 or size != 0:
                        output.append(f"    [{i}] {name}: RVA=0x{rva:08X} Size=0x{size:X}")
                    data_dir_offset += 8

        else:
            # PE32 fields
            major_linker = read_u16(data, opt_offset + 0x1C)
            minor_linker = read_u16(data, opt_offset + 0x1E)
            size_of_code = read_u32(data, opt_offset + 0x20)
            size_of_initialized_data = read_u32(data, opt_offset + 0x24)
            size_of_uninitialized_data = read_u32(data, opt_offset + 0x28)
            address_of_entry_point = read_u32(data, opt_offset + 0x2C)
            base_of_code = read_u32(data, opt_offset + 0x30)
            base_of_data = read_u32(data, opt_offset + 0x34)
            image_base = read_u32(data, opt_offset + 0x34)
            section_alignment = read_u32(data, opt_offset + 0x38)
            file_alignment = read_u32(data, opt_offset + 0x3C)
            major_os_version = read_u16(data, opt_offset + 0x40)
            minor_os_version = read_u16(data, opt_offset + 0x42)
            major_image_version = read_u16(data, opt_offset + 0x44)
            minor_image_version = read_u16(data, opt_offset + 0x46)
            major_subsystem_version = read_u16(data, opt_offset + 0x48)
            minor_subsystem_version = read_u16(data, opt_offset + 0x4A)
            win32_version_value = read_u32(data, opt_offset + 0x4C)
            size_of_image = read_u32(data, opt_offset + 0x50)
            size_of_headers = read_u32(data, opt_offset + 0x54)
            checksum = read_u32(data, opt_offset + 0x58)
            subsystem = read_u16(data, opt_offset + 0x5C)
            dll_characteristics = read_u16(data, opt_offset + 0x5E)
            size_of_stack_reserve = read_u32(data, opt_offset + 0x60)
            size_of_stack_commit = read_u32(data, opt_offset + 0x64)
            size_of_heap_reserve = read_u32(data, opt_offset + 0x68)
            size_of_heap_commit = read_u32(data, opt_offset + 0x6C)
            loader_flags = read_u32(data, opt_offset + 0x70)
            number_of_rva_and_sizes = read_u32(data, opt_offset + 0x74)

            output.append(f"  Magic: 0x{magic:04X} (PE32)")
            output.append(f"  MajorLinkerVersion: {major_linker}")
            output.append(f"  MinorLinkerVersion: {minor_linker}")
            output.append(f"  SizeOfCode: 0x{size_of_code:X}")
            output.append(f"  SizeOfInitializedData: 0x{size_of_initialized_data:X}")
            output.append(f"  SizeOfUninitializedData: 0x{size_of_uninitialized_data:X}")
            output.append(f"  AddressOfEntryPoint: 0x{address_of_entry_point:08X}")
            output.append(f"  BaseOfCode: 0x{base_of_code:08X}")
            output.append(f"  BaseOfData: 0x{base_of_data:08X}")
            output.append(f"  ImageBase: 0x{image_base:08X}")
            output.append(f"  SectionAlignment: 0x{section_alignment:X}")
            output.append(f"  FileAlignment: 0x{file_alignment:X}")
            output.append(f"  MajorOperatingSystemVersion: {major_os_version}")
            output.append(f"  MinorOperatingSystemVersion: {minor_os_version}")
            output.append(f"  MajorImageVersion: {major_image_version}")
            output.append(f"  MinorImageVersion: {minor_image_version}")
            output.append(f"  MajorSubsystemVersion: {major_subsystem_version}")
            output.append(f"  MinorSubsystemVersion: {minor_subsystem_version}")
            output.append(f"  Win32VersionValue: 0x{win32_version_value:08X}")
            output.append(f"  SizeOfImage: 0x{size_of_image:X}")
            output.append(f"  SizeOfHeaders: 0x{size_of_headers:X}")
            output.append(f"  CheckSum: 0x{checksum:08X}")

            subsystem_str = {
                0: "IMAGE_SUBSYSTEM_UNKNOWN", 1: "IMAGE_SUBSYSTEM_NATIVE",
                2: "IMAGE_SUBSYSTEM_WINDOWS_GUI", 3: "IMAGE_SUBSYSTEM_WINDOWS_CUI",
                5: "IMAGE_SUBSYSTEM_OS2_CUI", 7: "IMAGE_SUBSYSTEM_POSIX_CUI",
                9: "IMAGE_SUBSYSTEM_WINDOWS_CE_GUI", 10: "IMAGE_SUBSYSTEM_EFI_APPLICATION",
                11: "IMAGE_SUBSYSTEM_EFI_BOOT_SERVICE_DRIVER",
                12: "IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER", 13: "IMAGE_SUBSYSTEM_EFI_ROM",
                14: "IMAGE_SUBSYSTEM_XBOX", 16: "IMAGE_SUBSYSTEM_WINDOWS_BOOT_APPLICATION"
            }.get(subsystem, f"Unknown (0x{subsystem:X})")
            output.append(f"  Subsystem: {subsystem_str}")

            dll_char_names = {
                0x0020: "IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA",
                0x0040: "IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE",
                0x0080: "IMAGE_DLLCHARACTERISTICS_FORCE_INTEGRITY",
                0x0100: "IMAGE_DLLCHARACTERISTICS_NX_COMPAT",
                0x0200: "IMAGE_DLLCHARACTERISTICS_NO_ISOLATION",
                0x0400: "IMAGE_DLLCHARACTERISTICS_NO_SEH",
                0x0800: "IMAGE_DLLCHARACTERISTICS_NO_BIND",
                0x1000: "IMAGE_DLLCHARACTERISTICS_APPCONTAINER",
                0x2000: "IMAGE_DLLCHARACTERISTICS_WDM_DRIVER",
                0x4000: "IMAGE_DLLCHARACTERISTICS_GUARD_CF",
                0x8000: "IMAGE_DLLCHARACTERISTICS_TERMINAL_SERVER_AWARE",
            }
            dll_flags = [name for flag, name in dll_char_names.items() if dll_characteristics & flag]
            output.append(f"  DllCharacteristics: 0x{dll_characteristics:04X}")
            output.append(f"    {', '.join(dll_flags) if dll_flags else 'None'}")
            output.append(f"  SizeOfStackReserve: 0x{size_of_stack_reserve:X}")
            output.append(f"  SizeOfStackCommit: 0x{size_of_stack_commit:X}")
            output.append(f"  SizeOfHeapReserve: 0x{size_of_heap_reserve:X}")
            output.append(f"  SizeOfHeapCommit: 0x{size_of_heap_commit:X}")
            output.append(f"  LoaderFlags: 0x{loader_flags:08X}")
            output.append(f"  NumberOfRvaAndSizes: {number_of_rva_and_sizes}")

            # Data directories
            if number_of_rva_and_sizes > 0:
                data_dir_offset = opt_offset + 0x78
                dir_names = [
                    "Export Table", "Import Table", "Resource Table", "Exception Table",
                    "Certificate Table", "Base Relocation Table", "Debug",
                    "Architecture", "Global Ptr", "TLS Table", "Load Config Table",
                    "Bound Import", "IAT", "Delay Import Descriptor", "CLR Runtime Header",
                    "Reserved"
                ]
                output.append(f"\n  Data Directories ({number_of_rva_and_sizes}):")
                for i in range(min(number_of_rva_and_sizes, 16)):
                    if data_dir_offset + 8 > len(data):
                        break
                    rva = read_u32(data, data_dir_offset)
                    size = read_u32(data, data_dir_offset + 4)
                    name = dir_names[i] if i < len(dir_names) else f"Directory {i}"
                    if rva != 0 or size != 0:
                        output.append(f"    [{i}] {name}: RVA=0x{rva:08X} Size=0x{size:X}")
                    data_dir_offset += 8

    # Section headers
    sect_offset = opt_offset + size_of_optional_header
    if num_sections > 0:
        output.append(f"\nSection Headers ({num_sections}):")
        for i in range(num_sections):
            s_off = sect_offset + i * 40
            if s_off + 40 > len(data):
                output.append(f"  [Truncated]")
                break
            name = data[s_off:s_off+8].split(b"\0")[0].decode("ascii", "replace")
            virt_size = read_u32(data, s_off + 8)
            virt_addr = read_u32(data, s_off + 12)
            raw_size = read_u32(data, s_off + 16)
            raw_ptr = read_u32(data, s_off + 20)
            ptr_to_reloc = read_u32(data, s_off + 24)
            ptr_to_line = read_u32(data, s_off + 28)
            num_reloc = read_u16(data, s_off + 32)
            num_line = read_u16(data, s_off + 34)
            characteristics = read_u32(data, s_off + 36)

            char_str = []
            sect_flag_names = {
                0x00000020: "CNT_CODE",
                0x00000040: "CNT_INITIALIZED_DATA",
                0x00000080: "CNT_UNINITIALIZED_DATA",
                0x00000100: "LNK_OTHER",
                0x00000200: "LNK_INFO",
                0x00000800: "LNK_REMOVE",
                0x00001000: "LNK_COMDAT",
                0x00008000: "GPREL",
                0x00020000: "MEM_PURGEABLE",
                0x00040000: "MEM_16BIT",
                0x00080000: "MEM_LOCKED",
                0x00100000: "MEM_PRELOAD",
                0x00200000: "ALIGN_1BYTES",
                0x00300000: "ALIGN_2BYTES",
                0x00400000: "ALIGN_4BYTES",
                0x00500000: "ALIGN_8BYTES",
                0x00600000: "ALIGN_16BYTES",
                0x00700000: "ALIGN_32BYTES",
                0x00800000: "ALIGN_64BYTES",
                0x00900000: "ALIGN_128BYTES",
                0x00A00000: "ALIGN_256BYTES",
                0x00B00000: "ALIGN_512BYTES",
                0x00C00000: "ALIGN_1024BYTES",
                0x00D00000: "ALIGN_2048BYTES",
                0x00E00000: "ALIGN_4096BYTES",
                0x00F00000: "ALIGN_8192BYTES",
                0x01000000: "LNK_NRELOC_OVFL",
                0x02000000: "MEM_DISCARDABLE",
                0x04000000: "MEM_NOT_CACHED",
                0x08000000: "MEM_NOT_PAGED",
                0x10000000: "MEM_SHARED",
                0x20000000: "MEM_EXECUTE",
                0x40000000: "MEM_READ",
                0x80000000: "MEM_WRITE",
            }
            for flag, flag_name in sect_flag_names.items():
                if characteristics & flag:
                    char_str.append(flag_name)

            output.append(f"  [{i}] {name}")
            output.append(f"      VirtualSize: 0x{virt_size:X}  VirtualAddress: 0x{virt_addr:08X}")
            output.append(f"      SizeOfRawData: 0x{raw_size:X}  PointerToRawData: 0x{raw_ptr:08X}")
            output.append(f"      PointerToRelocations: 0x{ptr_to_reloc:08X}  PointerToLinenumbers: 0x{ptr_to_line:08X}")
            output.append(f"      NumberOfRelocations: {num_reloc}  NumberOfLinenumbers: {num_line}")
            output.append(f"      Characteristics: 0x{characteristics:08X}")
            output.append(f"        {', '.join(char_str) if char_str else 'None'}")

    return "\n".join(output)


def handle(req):
    req_id = req.get("id")
    op = req.get("op")
    file_path = req.get("file")
    selection_start = req.get("selection_start")
    selection_end = req.get("selection_end")
    offset = req.get("offset")

    # Read file header (first 4KB should be enough for most headers)
    data = b""
    if file_path:
        try:
            with open(file_path, "rb") as f:
                data = f.read(8192)
        except Exception as e:
            data = b""

    if op == "hello":
        respond(req_id, ok=True, name="File Header Information", version="0.1.0",
                capabilities=["inspect", "commands"])
        return True

    if op == "shutdown":
        respond(req_id, ok=True)
        return False

    if op == "inspect":
        fields = []
        file_type = detect_file_type(data)
        fields.append({"label": "File type", "value": file_type})

        if data.startswith(b"MZ"):
            pe_fields = parse_pe_header(data)
            for label, value in pe_fields:
                fields.append({"label": label, "value": value})
        elif data.startswith(b"\x7fELF"):
            elf_fields = parse_elf_header(data)
            for label, value in elf_fields:
                fields.append({"label": label, "value": value})

        # If no specific fields, show hex of first bytes
        if len(fields) == 1:
            hex_preview = " ".join(f"{b:02X}" for b in data[:32])
            if len(data) > 32:
                hex_preview += " ..."
            fields.append({"label": "First 32 bytes", "value": hex_preview})

        respond(req_id, ok=True, fields=fields)
        return True

    if op == "list_commands":
        commands = []
        if data.startswith(b"MZ"):
            commands.append({
                "id": "detailed_pe",
                "name": "Show detailed PE header",
                "description": "Display full PE/COFF/Optional header with all fields and data directories"
            })
        commands.append({
            "id": "hex_dump_header",
            "name": "Hex dump first 512 bytes",
            "description": "Show hex dump of the file header area"
        })
        respond(req_id, ok=True, commands=commands)
        return True

    if op == "invoke_command":
        command = req.get("command")
        if command == "detailed_pe":
            if not data.startswith(b"MZ"):
                respond(req_id, ok=False, error="Not a PE file")
                return True
            detailed = get_detailed_pe_header(data)
            respond(req_id, ok=True, message=detailed)
            return True
        elif command == "hex_dump_header":
            lines = []
            for i in range(0, min(512, len(data)), 16):
                chunk = data[i:i+16]
                hex_part = " ".join(f"{b:02X}" for b in chunk)
                ascii_part = "".join(chr(b) if 32 <= b < 127 else "." for b in chunk)
                lines.append(f"{i:08X}  {hex_part:<48}  {ascii_part}")
            respond(req_id, ok=True, message="\n".join(lines))
            return True
        respond(req_id, ok=False, error=f"unknown command: {command}")
        return True

    if op == "transform_selection":
        respond(req_id, ok=False, error="not supported")
        return True

    if op == "analyze":
        respond(req_id, ok=False, error="not supported")
        return True

    if op == "get_annotations":
        respond(req_id, ok=True, annotations=[])
        return True

    if op == "set_annotation":
        respond(req_id, ok=False, error="not supported")
        return True

    respond(req_id, ok=False, error=f"unsupported op: {op}")
    return True


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as e:
            sys.stdout.write(json.dumps({"id": None, "ok": False, "error": f"invalid json: {e}"}) + "\n")
            sys.stdout.flush()
            continue
        try:
            if not handle(req):
                break
        except Exception as e:
            respond(req.get("id"), ok=False, error=str(e))


if __name__ == "__main__":
    main()
