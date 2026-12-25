//! x86/x64 instruction decoding and text formatting, built on `iced-x86`.
//!
//! This module turns a byte window into a linear list of [`DecodedInstruction`]
//! values. It is GUI-independent: the caller supplies a byte slice, a starting
//! address (`ip`), the execution mode ([`Bitness`]), and the assembly syntax to
//! render with ([`Syntax`]). Undecodable bytes become one-byte `(bad)` entries so
//! a disassembly view never desynchronises from the underlying bytes.

use iced_x86::{
    Decoder, DecoderOptions, Formatter, FormatterOutput, FormatterTextKind, GasFormatter,
    Instruction, IntelFormatter, NasmFormatter,
};

/// Assembly syntax used for the rendered mnemonic/operand text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Syntax {
    /// NASM syntax (the default for this crate).
    Nasm,
    /// Intel syntax (MASM-style).
    Intel,
    /// AT&T syntax (GNU `objdump -d` style).
    Gas,
}

/// x86 execution mode to decode against (also the operand/address size).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Bitness {
    /// 16-bit mode.
    Bits16 = 16,
    /// 32-bit protected mode.
    Bits32 = 32,
    /// 64-bit long mode.
    Bits64 = 64,
}

impl Bitness {
    fn bits(self) -> u32 {
        self as u32
    }
}

/// Control-flow category of an instruction, simplified from iced-x86's richer enum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowControl {
    /// Falls through to the next instruction.
    Next,
    /// Unconditional direct or relative branch (jmp).
    Branch,
    /// Conditional branch (je/jne/jg/…).
    ConditionalBranch,
    /// Direct call.
    Call,
    /// Return.
    Return,
    /// Anything else (indirect branches/calls, interrupts, exceptions).
    Other,
}

/// One decoded instruction in a linear sweep.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedInstruction {
    /// Address of the instruction's first byte (equals `ip +` byte offset).
    pub offset: u64,
    /// Length in bytes.
    pub len: usize,
    /// The raw instruction bytes (`bytes.len() == len`).
    pub bytes: Vec<u8>,
    /// Rendered mnemonic (e.g. `"mov"`, or `"(bad)"` for undecodable bytes).
    pub mnemonic: String,
    /// Rendered operands (e.g. `"rax,rbx"`; empty when there are none).
    pub operands: String,
    /// Control-flow category.
    pub flow: FlowControl,
    /// Resolved target of a direct branch/call, if any.
    pub target: Option<u64>,
    /// True when this entry represents an undecodable byte, not a real instruction.
    pub invalid: bool,
}

/// Collects formatter text into a `String` via the `FormatterOutput` trait.
struct StringOutput(String);

impl FormatterOutput for StringOutput {
    fn write(&mut self, text: &str, _kind: FormatterTextKind) {
        self.0.push_str(text);
    }
}

/// Formats an instruction's mnemonic and operands into two separate strings.
fn format_parts<F: Formatter>(formatter: &mut F, instruction: &Instruction) -> (String, String) {
    let mut mnemonic = StringOutput(String::new());
    formatter.format_mnemonic(instruction, &mut mnemonic);
    let mut operands = StringOutput(String::new());
    formatter.format_all_operands(instruction, &mut operands);
    (mnemonic.0, operands.0)
}

fn flow_control(instruction: &Instruction) -> FlowControl {
    use iced_x86::FlowControl as Iced;
    match instruction.flow_control() {
        Iced::Next => FlowControl::Next,
        Iced::UnconditionalBranch => FlowControl::Branch,
        Iced::ConditionalBranch => FlowControl::ConditionalBranch,
        Iced::Call => FlowControl::Call,
        Iced::Return => FlowControl::Return,
        _ => FlowControl::Other,
    }
}

fn branch_target(instruction: &Instruction, flow: FlowControl) -> Option<u64> {
    match flow {
        FlowControl::Branch | FlowControl::ConditionalBranch | FlowControl::Call => {
            Some(instruction.near_branch_target())
        }
        _ => None,
    }
}

/// Decodes `code` linearly, starting at address `ip`, rendering with `syntax`.
///
/// The sweep stops when `code` is exhausted. Undecodable bytes are emitted as
/// one-byte `invalid` entries (`mnemonic == "(bad)"`) so the caller can keep the
/// disassembly aligned with the byte offsets.
pub fn disassemble(
    code: &[u8],
    ip: u64,
    bitness: Bitness,
    syntax: Syntax,
) -> Vec<DecodedInstruction> {
    let mut out = Vec::new();
    let mut cursor = 0usize; // byte offset into `code`

    while cursor < code.len() {
        let current_ip = ip + cursor as u64;
        let rest = &code[cursor..];
        // A fresh decoder per instruction keeps `position`/`ip` in lockstep; reusing
        // one decoder and calling `set_position` after an invalid instruction leaves
        // the decoder's `ip` advanced by iced-x86's (unreliable) invalid length.
        let mut decoder = Decoder::with_ip(bitness.bits(), rest, current_ip, DecoderOptions::NONE);
        let mut instruction = Instruction::default();
        decoder.decode_out(&mut instruction);

        if instruction.is_invalid() {
            // Undecodable byte: emit exactly one `(bad)` entry and skip one byte.
            // iced-x86 may report a length > 1 for the invalid instruction (e.g. it
            // treats 64-bit `into` as two bytes), so we do not trust it here — a
            // one-byte-per-entry sweep keeps the view aligned with the hex grid.
            let byte = rest[0];
            out.push(DecodedInstruction {
                offset: current_ip,
                len: 1,
                bytes: vec![byte],
                mnemonic: "(bad)".to_string(),
                operands: String::new(),
                flow: FlowControl::Other,
                target: None,
                invalid: true,
            });
            cursor += 1;
            continue;
        }

        let len = instruction.len().max(1);
        let bytes = rest.get(..len).unwrap_or(rest).to_vec();
        let (mnemonic, operands) = match syntax {
            Syntax::Nasm => format_parts(&mut NasmFormatter::new(), &instruction),
            Syntax::Intel => {
                // Render RIP-relative addresses as `[rip+disp]` rather than a
                // bare absolute address, so the text can be reassembled (the
                // assembler would otherwise read it as an absolute memory
                // operand). NASM already renders these reassemblably as
                // `[rel target]`; GAS uses `disp(%rip)`.
                let mut formatter = IntelFormatter::new();
                formatter.options_mut().set_rip_relative_addresses(true);
                format_parts(&mut formatter, &instruction)
            }
            Syntax::Gas => {
                let mut formatter = GasFormatter::new();
                formatter.options_mut().set_rip_relative_addresses(true);
                format_parts(&mut formatter, &instruction)
            }
        };
        let flow = flow_control(&instruction);
        let target = branch_target(&instruction, flow);

        out.push(DecodedInstruction {
            offset: current_ip,
            len,
            bytes,
            mnemonic,
            operands,
            flow,
            target,
            invalid: false,
        });
        cursor += len;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode64(bytes: &[u8], ip: u64) -> Vec<DecodedInstruction> {
        disassemble(bytes, ip, Bitness::Bits64, Syntax::Nasm)
    }

    #[test]
    fn decodes_nop() {
        let insns = decode64(&[0x90], 0x1000);
        assert_eq!(insns.len(), 1);
        let n = &insns[0];
        assert!(!n.invalid);
        assert_eq!(n.offset, 0x1000);
        assert_eq!(n.len, 1);
        assert_eq!(n.bytes, vec![0x90]);
        assert_eq!(n.mnemonic, "nop");
        assert_eq!(n.flow, FlowControl::Next);
        assert_eq!(n.target, None);
    }

    #[test]
    fn decodes_mov_register_register() {
        // 48 89 D8 = mov rax, rbx
        let insns = decode64(&[0x48, 0x89, 0xD8], 0);
        assert_eq!(insns.len(), 1);
        let n = &insns[0];
        assert_eq!(n.mnemonic, "mov");
        assert_eq!(n.len, 3);
        assert!(n.operands.contains("rax"));
        assert!(n.operands.contains("rbx"));
    }

    #[test]
    fn decodes_ret() {
        let insns = decode64(&[0xC3], 0);
        assert_eq!(insns[0].mnemonic, "ret");
        assert_eq!(insns[0].flow, FlowControl::Return);
    }

    #[test]
    fn resolves_short_jump_target() {
        // EB 05 = jmp +5; next_ip = ip + 2, target = ip + 2 + 5
        let insns = decode64(&[0xEB, 0x05], 0x1000);
        assert_eq!(insns[0].flow, FlowControl::Branch);
        assert_eq!(insns[0].len, 2);
        assert_eq!(insns[0].target, Some(0x1007));
    }

    #[test]
    fn resolves_call_target_backwards() {
        // E8 FC FF FF FF = call -4 (rel32)
        let insns = decode64(&[0xE8, 0xFC, 0xFF, 0xFF, 0xFF], 0x1000);
        assert_eq!(insns[0].flow, FlowControl::Call);
        assert_eq!(insns[0].len, 5);
        // next_ip = 0x1005, target = 0x1005 - 4 = 0x1001
        assert_eq!(insns[0].target, Some(0x1001));
    }

    #[test]
    fn undecodable_byte_in_64bit_mode_is_bad_entry() {
        // 0xCE (into) is invalid in 64-bit long mode.
        let insns = decode64(&[0xCE], 0);
        assert_eq!(insns.len(), 1);
        assert!(insns[0].invalid);
        assert_eq!(insns[0].len, 1);
        assert_eq!(insns[0].mnemonic, "(bad)");
    }

    #[test]
    fn same_byte_is_valid_in_32bit_mode() {
        let insns = disassemble(&[0xCE], 0, Bitness::Bits32, Syntax::Nasm);
        assert_eq!(insns.len(), 1);
        assert!(!insns[0].invalid);
        assert_eq!(insns[0].mnemonic, "into");
    }

    #[test]
    fn sweep_recovers_after_bad_byte() {
        // [into(CE, bad in 64-bit)] [nop(90)] [ret(C3)]
        let code = [0xCE, 0x90, 0xC3];
        let insns = decode64(&code, 0x10);
        assert_eq!(insns.len(), 3);
        assert!(insns[0].invalid);
        assert_eq!(insns[0].offset, 0x10);
        assert_eq!(insns[1].mnemonic, "nop");
        assert_eq!(insns[1].offset, 0x11);
        assert_eq!(insns[2].mnemonic, "ret");
        assert_eq!(insns[2].offset, 0x12);
    }

    #[test]
    fn gas_syntax_uses_percent_registers() {
        // 48 89 D8 = mov rax, rbx  (AT&T: mov %rbx, %rax)
        let insns = disassemble(&[0x48, 0x89, 0xD8], 0, Bitness::Bits64, Syntax::Gas);
        assert_eq!(insns[0].mnemonic, "mov");
        assert!(insns[0].operands.contains("%rax"));
        assert!(insns[0].operands.contains("%rbx"));
    }
}
