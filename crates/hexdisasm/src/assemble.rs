//! x86/x64 text-to-bytes assembling, built on `iced-x86`.
//!
//! The assembler accepts a single instruction line in NASM, Intel, or AT&T
//! (GAS) syntax and encodes it at a caller-supplied instruction pointer and
//! execution mode. It covers the common integer/control-flow instruction set
//! (data movement, arithmetic, shifts, branches/calls, stack operations, string
//! setup, and the zero-operand control instructions). Unsupported or malformed
//! instructions return an [`AssembleError`] instead of guessing at bytes.
//!
//! Like [`crate::decode`], this module is GUI-independent.

use std::fmt;

use iced_x86::{
    Code, Encoder, EncodingKind, MemorySize, Mnemonic, OpCodeOperandKind, OpKind, Register,
};

use crate::{Bitness, Syntax};

/// Error returned when an instruction line cannot be parsed or encoded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssembleError {
    message: String,
}

impl AssembleError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for AssembleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AssembleError {}

/// Assembles one x86/x64 instruction line into machine bytes.
///
/// `ip` is the address the instruction will be placed at; relative branch and
/// RIP-relative encodings are resolved against it. `bitness` selects the
/// execution mode (16/32/64-bit) and `syntax` selects how operands are parsed
/// (NASM/Intel use destination-first order, AT&T uses source-first order with
/// `%` registers and `$` immediates).
///
/// # Errors
///
/// Returns an [`AssembleError`] when the text is empty, malformed, uses an
/// unsupported instruction form, or cannot be encoded in the requested mode.
pub fn assemble(
    text: &str,
    ip: u64,
    bitness: Bitness,
    syntax: Syntax,
) -> Result<Vec<u8>, AssembleError> {
    let parsed = parse_instruction(text, syntax).map_err(AssembleError::new)?;

    // A memory operand without an explicit size can be ambiguous (e.g.
    // `inc [rax]`); gather matching forms first so we can report that instead
    // of silently picking the shortest encoding.
    let mut candidates: Vec<(usize, Code, Vec<u8>)> = Vec::new();
    let mut memory_sizes = Vec::new();
    let mut any_unhinted_memory = false;
    for operand in &parsed.operands {
        if let OperandKind::Mem(mem) = &operand.kind {
            if mem.size_hint.is_none() {
                any_unhinted_memory = true;
            }
        }
    }

    // `xchg` accepts its operands in either order; if the natural order does
    // not match a form, retry with the operands swapped.
    let swapped_operands = if parsed.mnemonic_names.iter().any(|n| n == "xchg")
        && parsed.operands.len() == 2
    {
        let mut swapped = parsed.operands.clone();
        swapped.reverse();
        Some(swapped)
    } else {
        None
    };

    for code in Code::values() {
        if code == Code::INVALID
            || code.encoding() != EncodingKind::Legacy
            || !code.op_code().is_available_in_mode(bitness as u32)
        {
            continue;
        }
        let code_mnemonic = code_mnemonic(code);
        if !parsed.mnemonic_names.iter().any(|n| n == &code_mnemonic) {
            continue;
        }
        let op_kinds = code.op_code().op_kinds();
        if op_kinds.iter().any(|k| !supported_kind(*k)) {
            continue;
        }
        let implicit_only = op_kinds.iter().all(|k| is_implicit_kind(*k));
        if !implicit_only && op_kinds.len() != parsed.operands.len() {
            continue;
        }
        if is_branch_code(code) && !branch_mode_matches(code, bitness) {
            continue;
        }
        if parsed.branch_hint.is_some() && !is_branch_code(code) {
            continue;
        }
        if let Some(hint) = parsed.branch_hint {
            if !branch_matches_hint(code, hint, bitness) {
                continue;
            }
        }

        let attempts = if swapped_operands.is_some() { 2 } else { 1 };
        let mut encoded: Option<Vec<u8>> = None;
        for attempt in 0..attempts {
            let operands = match attempt {
                0 => &parsed.operands,
                _ => swapped_operands.as_ref().unwrap(),
            };
            let mut instruction = iced_x86::Instruction::default();
            instruction.set_code(code);
            let mut rip_rel_disp: Option<i128> = None;
            let mut ok = true;
            if implicit_only {
                if apply_implicit_instruction(&mut instruction, op_kinds, operands, bitness)
                    .is_err()
                {
                    ok = false;
                }
            } else {
                for (idx, kind) in op_kinds.iter().enumerate() {
                    match apply_operand(
                        &mut instruction,
                        idx as u32,
                        *kind,
                        &operands[idx],
                        code,
                        bitness,
                        ip,
                    ) {
                        Ok(fixup) => {
                            if let Some(disp) = fixup {
                                rip_rel_disp = Some(disp);
                            }
                        }
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
            }
            if !ok {
                continue;
            }
            if parsed.lock {
                instruction.set_has_lock_prefix(true);
            }
            if parsed.rep {
                instruction.set_has_repe_prefix(true);
            }
            if parsed.repne {
                instruction.set_has_repne_prefix(true);
            }
            if let Ok(bytes) =
                encode_with_rip_fixup(&mut instruction, ip, bitness, rip_rel_disp)
            {
                encoded = Some(bytes);
                break;
            }
        }
        let Some(bytes) = encoded else {
            continue;
        };
        let mem_size = code.op_code().memory_size().size();
        if op_kinds_has_memory(op_kinds) {
            memory_sizes.push(mem_size);
        }
        let rank = candidate_rank(code, op_kinds);
        candidates.push((rank as usize, code, bytes));
    }

    if candidates.is_empty() {
        return Err(AssembleError::new(format!(
            "unsupported or invalid instruction: {text}"
        )));
    }

    if any_unhinted_memory {
        let first = *memory_sizes.first().unwrap_or(&0);
        if memory_sizes.iter().any(|&size| size != first) {
            return Err(AssembleError::new(
                "ambiguous memory operand size; add byte/word/dword/qword",
            ));
        }
    }

    // Prefer the shortest encoding (short branches/immediates when they fit),
    // then the conventional r/m-destination form for register-register ops.
    candidates.sort_by_key(|(rank, code, bytes)| (bytes.len(), *rank, *code as usize));
    let (_, _, bytes) = candidates.remove(0);
    Ok(bytes)
}

/// Parses a single instruction line into mnemonic candidates and operands.
struct ParsedInstruction {
    mnemonic_names: Vec<String>,
    operands: Vec<ParsedOperand>,
    branch_hint: Option<BranchHint>,
    lock: bool,
    rep: bool,
    repne: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BranchHint {
    Short,
    Near,
}

#[derive(Clone, Debug)]
struct ParsedOperand {
    kind: OperandKind,
    indirect: bool,
}

#[derive(Clone, Debug)]
enum OperandKind {
    Reg(Register),
    Imm(i128),
    Mem(MemOperand),
}

#[derive(Clone, Debug)]
struct MemOperand {
    size_hint: Option<usize>,
    segment: Option<Register>,
    base: Option<Register>,
    index: Option<Register>,
    scale: u32,
    disp: i128,
    /// GAS/NASM `(%rip)` / `[rip+disp]`: `disp` is relative to the next IP.
    rip_relative_disp: bool,
    /// NASM `[rel target]`: `disp` is the absolute target address.
    rip_absolute_target: bool,
    /// GAS bare numeric memory operand emitted for absolute targets (or
    /// branches). Branch matching may reinterpret it as a direct target.
    bare: bool,
}

impl MemOperand {
    fn new() -> Self {
        Self {
            size_hint: None,
            segment: None,
            base: None,
            index: None,
            scale: 1,
            disp: 0,
            rip_relative_disp: false,
            rip_absolute_target: false,
            bare: false,
        }
    }
}

fn split_first_token(text: &str) -> (&str, &str) {
    let trimmed = text.trim_start();
    match trimmed.find(char::is_whitespace) {
        Some(pos) => (&trimmed[..pos], &trimmed[pos..]),
        None => (trimmed, ""),
    }
}

fn parse_instruction(text: &str, syntax: Syntax) -> Result<ParsedInstruction, String> {
    // Strip trailing line comments (`;` for NASM, `#` for GAS) outside any
    // operand text. Neither character is meaningful inside our supported
    // expressions.
    let line = text
        .split_once(';')
        .map(|(head, _)| head)
        .unwrap_or(text)
        .split_once('#')
        .map(|(head, _)| head)
        .unwrap_or(text)
        .trim();
    if line.is_empty() {
        return Err("empty instruction".to_string());
    }

    let mut remaining = line;
    let mut lock = false;
    let mut rep = false;
    let mut repne = false;
    let first;
    // Prefixes can be written one or more times before the mnemonic.
    loop {
        let (token, after) = split_first_token(remaining);
        match token.to_ascii_lowercase().as_str() {
            "lock" => {
                lock = true;
                remaining = after;
            }
            "rep" | "repe" | "repz" => {
                rep = true;
                remaining = after;
            }
            "repne" | "repnz" => {
                repne = true;
                remaining = after;
            }
            _ => {
                first = token.to_ascii_lowercase();
                remaining = after;
                break;
            }
        }
        if remaining.trim().is_empty() {
            return Err("missing instruction after prefix".to_string());
        }
    }
    let rest = remaining.trim();

    let (mnemonic_names, gas_sizes) = mnemonic_names(&first, syntax);
    let mut branch_hint = None;
    let mut operands = if rest.is_empty() {
        Vec::new()
    } else {
        parse_operand_list(rest, syntax, &mut branch_hint)?
    };
    apply_gas_size_hints(&mut operands, syntax, &gas_sizes);
    if syntax == Syntax::Gas && !first.starts_with("enter") {
        operands.reverse();
    }
    if syntax == Syntax::Gas && first == "enter" {
        // AT&T prints ENTER's two immediates in Intel order (imm16, imm8).
    }

    Ok(ParsedInstruction {
        mnemonic_names,
        operands,
        branch_hint,
        lock,
        rep,
        repne,
    })
}

/// Parses one comma-separated operand list (respecting `[]` and `()` nesting).
fn parse_operand_list(
    rest: &str,
    syntax: Syntax,
    branch_hint: &mut Option<BranchHint>,
) -> Result<Vec<ParsedOperand>, String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth_square = 0i32;
    let mut depth_paren = 0i32;
    for ch in rest.chars() {
        match ch {
            '[' => {
                depth_square += 1;
                current.push(ch);
            }
            ']' => {
                depth_square -= 1;
                current.push(ch);
            }
            '(' => {
                depth_paren += 1;
                current.push(ch);
            }
            ')' => {
                depth_paren -= 1;
                current.push(ch);
            }
            ',' if depth_square == 0 && depth_paren == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if depth_square != 0 || depth_paren != 0 {
        return Err("unbalanced brackets in operand".to_string());
    }
    parts.push(current.trim().to_string());

    let mut out = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        let mut part = part;
        if i == 0 {
            // NASM/Intel branch size qualifiers appear before the target.
            let lower = part.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("short") {
                if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                    *branch_hint = Some(BranchHint::Short);
                    part = part["short".len()..].trim().to_string();
                }
            } else if let Some(rest) = lower.strip_prefix("near") {
                if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                    *branch_hint = Some(BranchHint::Near);
                    part = part["near".len()..].trim().to_string();
                }
            }
        }
        if part.is_empty() {
            return Err("empty operand".to_string());
        }
        out.push(parse_operand(&part, syntax)?);
    }
    Ok(out)
}

fn parse_operand(text: &str, syntax: Syntax) -> Result<ParsedOperand, String> {
    let mut text = text.trim();
    let mut indirect = false;
    if let Some(rest) = text.strip_prefix('*') {
        indirect = true;
        text = rest.trim();
    }
    match syntax {
        Syntax::Gas => parse_gas_operand(text, indirect),
        Syntax::Nasm | Syntax::Intel => parse_intel_operand(text, indirect),
    }
}

fn parse_gas_operand(text: &str, indirect: bool) -> Result<ParsedOperand, String> {
    if let Some(rest) = text.strip_prefix('$') {
        let value = parse_int_literal(rest.trim())?;
        return Ok(ParsedOperand {
            kind: OperandKind::Imm(value),
            indirect,
        });
    }
    if text.starts_with('%') && !text.contains(':') && !text.contains('(') {
        let reg = parse_register(text)
            .ok_or_else(|| format!("unknown register '{text}'"))?;
        return Ok(ParsedOperand {
            kind: OperandKind::Reg(reg),
            indirect,
        });
    }
    if text.contains(':') || text.contains('(') || starts_numeric(text) {
        let mem = parse_gas_memory(text)?;
        return Ok(ParsedOperand {
            kind: OperandKind::Mem(mem),
            indirect,
        });
    }
    if let Some(reg) = parse_register(text) {
        return Ok(ParsedOperand {
            kind: OperandKind::Reg(reg),
            indirect,
        });
    }
    Err(format!("cannot parse operand '{text}'"))
}

fn parse_gas_memory(text: &str) -> Result<MemOperand, String> {
    let mut mem = MemOperand::new();
    let mut rest = text.trim();

    // Optional segment override `%fs:...` or `fs:...`.
    if let Some(colon) = rest.find(':') {
        let before_paren = rest.find('(').unwrap_or(usize::MAX);
        if colon < before_paren {
            let seg_text = rest[..colon].trim().trim_start_matches('%');
            let seg = parse_register(seg_text)
                .filter(|r| r.is_segment_register())
                .ok_or_else(|| format!("invalid segment override '{seg_text}'"))?;
            mem.segment = Some(seg);
            rest = rest[colon + 1..].trim();
        }
    }

    if let Some(open) = rest.find('(') {
        if !rest.ends_with(')') {
            return Err(format!("malformed memory operand '{text}'"));
        }
        let disp_text = rest[..open].trim();
        if !disp_text.is_empty() {
            mem.disp = parse_int_literal(disp_text)?;
        }
        let inside = &rest[open + 1..rest.len() - 1];
        let parts: Vec<&str> = inside.split(',').map(|p| p.trim()).collect();
        if parts.len() > 3 {
            return Err(format!("too many fields in memory operand '{text}'"));
        }
        if parts.len() == 1 && parts[0].is_empty() {
            return Err(format!("empty memory operand '{text}'"));
        }
        if let Some(base) = parts.first() {
            if !base.is_empty() {
                let reg = parse_register(base)
                    .ok_or_else(|| format!("unknown base register '{base}'"))?;
                if reg == Register::RIP || reg == Register::EIP {
                    mem.rip_relative_disp = true;
                }
                mem.base = Some(reg);
            }
        }
        if let Some(index) = parts.get(1) {
            if !index.is_empty() {
                let reg = parse_register(index)
                    .ok_or_else(|| format!("unknown index register '{index}'"))?;
                mem.index = Some(reg);
            }
        }
        if let Some(scale) = parts.get(2) {
            if !scale.is_empty() {
                let value = parse_int_literal(scale)?;
                if !matches!(value, 1 | 2 | 4 | 8) {
                    return Err(format!("invalid scale '{scale}' (expected 1, 2, 4, or 8)"));
                }
                mem.scale = value as u32;
            }
        }
    } else {
        mem.bare = true;
        mem.disp = parse_int_literal(rest)?;
    }
    Ok(mem)
}

fn parse_intel_operand(text: &str, indirect: bool) -> Result<ParsedOperand, String> {
    if text.contains('[') {
        let mem = parse_intel_memory(text)?;
        return Ok(ParsedOperand {
            kind: OperandKind::Mem(mem),
            indirect,
        });
    }
    if let Some(reg) = parse_register(text) {
        return Ok(ParsedOperand {
            kind: OperandKind::Reg(reg),
            indirect,
        });
    }
    if let Ok(value) = parse_int_literal(text) {
        return Ok(ParsedOperand {
            kind: OperandKind::Imm(value),
            indirect,
        });
    }
    Err(format!("cannot parse operand '{text}'"))
}

fn parse_intel_memory(text: &str) -> Result<MemOperand, String> {
    let mut mem = MemOperand::new();
    let mut rest = text.trim();
    let mut size_hint = None;
    let mut segment = None;
    let mut rel = false;

    // Consume leading qualifiers/segment before `[`.
    let Some(bracket) = rest.find('[') else {
        return Err(format!("malformed memory operand '{text}'"));
    };
    if bracket > 0 {
        let prefix = rest[..bracket].trim();
        for raw_token in prefix.split_whitespace() {
            let token = raw_token.trim_end_matches(':');
            if let Some(seg) = parse_register(token).filter(|r| r.is_segment_register()) {
                segment = Some(seg);
            } else if let Some(size) = size_keyword(token) {
                size_hint = Some(size);
            } else if !token.eq_ignore_ascii_case("ptr") {
                return Err(format!("cannot parse memory operand '{text}'"));
            }
        }
        rest = rest[bracket..].trim();
    }
    if !rest.starts_with('[') {
        return Err(format!("malformed memory operand '{text}'"));
    }
    let Some(close) = rest.rfind(']') else {
        return Err(format!("malformed memory operand '{text}'"));
    };
    if close != rest.len() - 1 {
        return Err(format!("trailing text after memory operand '{text}'"));
    }
    let mut inside = rest[1..close].trim();
    loop {
        // Inside qualifiers: segment `fs:`, size keywords, `rel`.
        if let Some(colon) = inside.find(':') {
            let seg_text = inside[..colon].trim();
            if !seg_text.contains('+')
                && !seg_text.contains('-')
                && !seg_text.contains('*')
                && !seg_text.contains('[')
            {
                let seg = parse_register(seg_text.trim_start_matches('%'))
                    .filter(|r| r.is_segment_register())
                    .ok_or_else(|| format!("invalid segment override '{seg_text}'"))?;
                segment = Some(seg);
                inside = inside[colon + 1..].trim();
                continue;
            }
        }
        let token = inside
            .split(|c: char| c.is_whitespace() || c == '[')
            .next()
            .unwrap_or("");
        if token.eq_ignore_ascii_case("rel") {
            rel = true;
            inside = inside[token.len()..].trim();
            continue;
        }
        if let Some(size) = size_keyword(token) {
            size_hint = Some(size);
            inside = inside[token.len()..].trim();
            continue;
        }
        if token.eq_ignore_ascii_case("ptr") {
            inside = inside[token.len()..].trim();
            continue;
        }
        break;
    }
    mem.size_hint = size_hint;
    mem.segment = segment;

    if rel {
        let target = parse_int_literal(inside)?;
        if target < 0 {
            return Err("RIP-relative target must not be negative".to_string());
        }
        mem.base = Some(Register::RIP);
        mem.rip_absolute_target = true;
        mem.disp = target;
        return Ok(mem);
    }

    // Split the expression on + / - at top level.
    let compact: String = inside.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return Err(format!("empty memory operand '{}'", text));
    }
    let mut terms: Vec<(i32, String)> = Vec::new();
    let mut current = String::new();
    let mut sign = 1i32;
    for ch in compact.chars() {
        if ch == '+' || ch == '-' {
            if current.is_empty() {
                if ch == '-' {
                    sign = -sign;
                }
                continue;
            }
            terms.push((sign, std::mem::take(&mut current)));
            sign = if ch == '-' { -1 } else { 1 };
        } else {
            current.push(ch);
        }
    }
    if current.is_empty() {
        return Err(format!("malformed memory expression '{text}'"));
    }
    terms.push((sign, current));

    for (term_sign, term) in terms {
        if let Some((lhs, rhs)) = term.split_once('*') {
            if term_sign < 0 {
                return Err("index register cannot be negated".to_string());
            }
            let reg = parse_register(lhs)
                .ok_or_else(|| format!("invalid index register '{lhs}'"))?;
            let scale = parse_int_literal(rhs)?;
            if !matches!(scale, 1 | 2 | 4 | 8) {
                return Err(format!("invalid scale '{rhs}' (expected 1, 2, 4, or 8)"));
            }
            if mem.index.is_some() {
                return Err("multiple index registers in memory operand".to_string());
            }
            mem.index = Some(reg);
            mem.scale = scale as u32;
        } else if let Some(reg) = parse_register(&term) {
            if term_sign < 0 {
                return Err("register cannot be negated in memory operand".to_string());
            }
            if reg == Register::RIP || reg == Register::EIP {
                if mem.base.is_some() || mem.index.is_some() {
                    return Err("RIP-relative addressing cannot combine registers".to_string());
                }
                mem.base = Some(reg);
                mem.rip_relative_disp = true;
            } else if mem.base.is_none() {
                mem.base = Some(reg);
            } else if mem.index.is_none() {
                mem.index = Some(reg);
                mem.scale = 1;
            } else {
                return Err("too many registers in memory operand".to_string());
            }
        } else {
            let value = parse_int_literal(&term)?;
            if term_sign < 0 {
                mem.disp -= value;
            } else {
                mem.disp += value;
            }
        }
    }
    Ok(mem)
}

fn size_keyword(token: &str) -> Option<usize> {
    match token.to_ascii_lowercase().as_str() {
        "byte" => Some(1),
        "word" => Some(2),
        "dword" => Some(4),
        "qword" => Some(8),
        "tbyte" => Some(10),
        "fword" => Some(6),
        "oword" | "xmmword" => Some(16),
        "ymmword" => Some(32),
        "zmmword" => Some(64),
        "mmword" => Some(8),
        _ => None,
    }
}

fn starts_numeric(text: &str) -> bool {
    let mut chars = text.trim().chars();
    match chars.next() {
        Some(c) if c.is_ascii_digit() => true,
        Some('-' | '+') => chars.next().is_some_and(|c| c.is_ascii_digit()),
        _ => false,
    }
}

/// Parses an integer literal with optional sign, accepting decimal, `0x` hex,
/// NASM `...h` hex, and `0b`/`...b` binary.
fn parse_int_literal(text: &str) -> Result<i128, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("missing integer".to_string());
    }
    let (negative, digits) = if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (false, rest)
    } else {
        (false, text)
    };
    if digits.is_empty() {
        return Err(format!("invalid integer '{text}'"));
    }
    let lower = digits.to_ascii_lowercase();
    let (radix, body): (u32, &str) = if let Some(hex) = lower.strip_prefix("0x") {
        (16, &digits[digits.len() - hex.len()..])
    } else if let Some(bin) = lower.strip_prefix("0b") {
        (2, &digits[digits.len() - bin.len()..])
    } else if lower.ends_with('h') && lower.len() > 1 {
        (16, &digits[..digits.len() - 1])
    } else if lower.ends_with('b') && lower.len() > 1 && lower[..lower.len() - 1].chars().all(|c| matches!(c, '0' | '1')) {
        (2, &digits[..digits.len() - 1])
    } else {
        (10, digits)
    };
    if body.is_empty() {
        return Err(format!("invalid integer '{text}'"));
    }
    // NASM hex with a trailing `h` must begin with a decimal digit; reject
    // stray identifier-like text.
    let nasm_hex = radix == 16
        && lower.ends_with('h')
        && !lower.starts_with("0x");
    if nasm_hex && body.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return Err(format!("hex literal '{text}' must start with a digit"));
    }
    let value = u128::from_str_radix(body, radix)
        .map_err(|_| format!("invalid integer '{text}'"))?;
    if negative {
        if value > (i128::MAX as u128) + 1 {
            return Err(format!("integer '{text}' out of range"));
        }
        Ok(-(value as i128))
    } else {
        if value > u64::MAX as u128 {
            return Err(format!("integer '{text}' out of range"));
        }
        Ok(value as i128)
    }
}

fn parse_register(text: &str) -> Option<Register> {
    let name = text.trim().trim_start_matches('%').to_ascii_lowercase();
    for &(n, reg) in REGISTER_NAMES {
        if n == name {
            return Some(reg);
        }
    }
    // r8..r15 with 8/16/32/64-bit suffixes.
    let rest = name.strip_prefix('r')?;
    let (num_text, suffix) = if let Some(n) = rest.strip_suffix('b') {
        (n, 8)
    } else if let Some(n) = rest.strip_suffix('w') {
        (n, 16)
    } else if let Some(n) = rest.strip_suffix('d') {
        (n, 32)
    } else {
        (rest, 64)
    };
    let num: u32 = num_text.parse().ok()?;
    if !(8..=15).contains(&num) {
        return None;
    }
    let base = match suffix {
        8 => Register::R8L,
        16 => Register::R8W,
        32 => Register::R8D,
        _ => Register::R8,
    };
    Some(
        Register::try_from(base as usize + (num - 8) as usize)
            .unwrap_or(Register::None),
    )
}

const REGISTER_NAMES: &[(&str, Register)] = &[
    ("al", Register::AL),
    ("cl", Register::CL),
    ("dl", Register::DL),
    ("bl", Register::BL),
    ("ah", Register::AH),
    ("ch", Register::CH),
    ("dh", Register::DH),
    ("bh", Register::BH),
    ("spl", Register::SPL),
    ("bpl", Register::BPL),
    ("sil", Register::SIL),
    ("dil", Register::DIL),
    ("ax", Register::AX),
    ("cx", Register::CX),
    ("dx", Register::DX),
    ("bx", Register::BX),
    ("sp", Register::SP),
    ("bp", Register::BP),
    ("si", Register::SI),
    ("di", Register::DI),
    ("eax", Register::EAX),
    ("ecx", Register::ECX),
    ("edx", Register::EDX),
    ("ebx", Register::EBX),
    ("esp", Register::ESP),
    ("ebp", Register::EBP),
    ("esi", Register::ESI),
    ("edi", Register::EDI),
    ("rax", Register::RAX),
    ("rcx", Register::RCX),
    ("rdx", Register::RDX),
    ("rbx", Register::RBX),
    ("rsp", Register::RSP),
    ("rbp", Register::RBP),
    ("rsi", Register::RSI),
    ("rdi", Register::RDI),
    ("rip", Register::RIP),
    ("eip", Register::EIP),
    ("es", Register::ES),
    ("cs", Register::CS),
    ("ss", Register::SS),
    ("ds", Register::DS),
    ("fs", Register::FS),
    ("gs", Register::GS),
];

/// Size information implied by a GAS mnemonic suffix.
struct GasSizes {
    /// Source operand size for two-suffix forms (`movzbl`, `movsbl`).
    source: Option<usize>,
    /// Destination operand size for two-suffix forms.
    dest: Option<usize>,
    /// Single suffix applied to memory operands (`addq`, `movb`).
    single: Option<usize>,
}

impl GasSizes {
    fn none() -> Self {
        Self {
            source: None,
            dest: None,
            single: None,
        }
    }
}

fn size_from_gas_letter(c: char) -> Option<usize> {
    match c {
        'b' => Some(1),
        'w' => Some(2),
        'l' => Some(4),
        'q' => Some(8),
        _ => None,
    }
}

/// True if `name` is an iced mnemonic (or a common GAS alias), so a trailing
/// size suffix can be stripped (`movq` -> `mov`, while `sub` is not `su`+`b`).
fn is_known_mnemonic_name(name: &str) -> bool {
    if matches!(name, "sal") {
        return true;
    }
    Mnemonic::values().any(|m| format!("{m:?}").eq_ignore_ascii_case(name))
}

fn canonical_mnemonic(name: &str) -> Option<&'static str> {
    match name {
        "cltq" => Some("cdqe"),
        "cqto" => Some("cqo"),
        "cltd" => Some("cdq"),
        "cwtl" => Some("cwde"),
        "cbtw" => Some("cbw"),
        "lret" | "lretl" | "lretq" | "lretw" => Some("retf"),
        "sal" => Some("shl"),
        "jz" => Some("je"),
        "jnz" => Some("jne"),
        "jc" => Some("jb"),
        "jnc" => Some("jae"),
        "jnae" => Some("jb"),
        "jnb" => Some("jae"),
        "jna" => Some("jbe"),
        "jnbe" => Some("ja"),
        "jnge" => Some("jl"),
        "jnl" => Some("jge"),
        "jng" => Some("jle"),
        "jnle" => Some("jg"),
        "jpe" => Some("jp"),
        "jpo" => Some("jnp"),
        "loopz" => Some("loope"),
        "loopnz" => Some("loopne"),
        _ => None,
    }
}

fn mnemonic_names(raw: &str, syntax: Syntax) -> (Vec<String>, GasSizes) {
    let mut names = Vec::new();
    let mut sizes = GasSizes::none();
    let push = |name: &str, names: &mut Vec<String>| {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    };

    if syntax == Syntax::Gas {
        if raw == "movabs" {
            push("mov", &mut names);
        } else if let Some(suffix) = raw.strip_prefix("movz") {
            if suffix.len() <= 2 && suffix.chars().all(|c| size_from_gas_letter(c).is_some()) {
                push("movzx", &mut names);
                let bytes: Vec<char> = suffix.chars().collect();
                if bytes.len() == 1 {
                    sizes.single = size_from_gas_letter(bytes[0]);
                } else if bytes.len() == 2 {
                    sizes.source = size_from_gas_letter(bytes[0]);
                    sizes.dest = size_from_gas_letter(bytes[1]);
                }
            }
        } else if let Some(suffix) = raw.strip_prefix("movs") {
            if suffix.len() == 2 && suffix.chars().all(|c| size_from_gas_letter(c).is_some()) {
                let bytes: Vec<char> = suffix.chars().collect();
                let src = size_from_gas_letter(bytes[0]);
                let dst = size_from_gas_letter(bytes[1]);
                sizes.source = src;
                sizes.dest = dst;
                if raw == "movslq" {
                    push("movsxd", &mut names);
                } else {
                    push("movsx", &mut names);
                }
            }
        } else if matches!(
            raw,
            "movs" | "cmps" | "stos" | "lods" | "scas"
        ) {
            // GAS spells the string instructions without a size suffix and
            // lets the operand registers/memory select the width.
            for suffix in ["b", "w", "d", "q"] {
                push(&format!("{raw}{suffix}"), &mut names);
            }
        }
    } else if raw == "movabs" {
        push("mov", &mut names);
    }

    if let Some(c) = canonical_mnemonic(raw) {
        push(c, &mut names);
    } else if !names.contains(&raw.to_string()) {
        if syntax == Syntax::Gas {
            if let Some(last) = raw.chars().last() {
                if let Some(size) = size_from_gas_letter(last) {
                    if raw.len() > 1 {
                        let base = &raw[..raw.len() - 1];
                        if is_known_mnemonic_name(base) {
                            if let Some(canonical) = canonical_mnemonic(base) {
                                push(canonical, &mut names);
                            } else {
                                push(base, &mut names);
                            }
                            if sizes.source.is_none() && sizes.dest.is_none() {
                                sizes.single = Some(size);
                            }
                        }
                    }
                }
            }
        }
        push(raw, &mut names);
    } else {
        push(raw, &mut names);
    }

    // Nasm/Intel/AT&T print size-free family names for some flag/string ops.
    for name in names.clone() {
        match name.as_str() {
            "pushf" => {
                for n in ["pushfw", "pushfd", "pushfq"] {
                    push(n, &mut names);
                }
            }
            "popf" => {
                for n in ["popfw", "popfd", "popfq"] {
                    push(n, &mut names);
                }
            }
            "iret" => {
                for n in ["iretw", "iretd", "iretq"] {
                    push(n, &mut names);
                }
            }
            _ => {}
        }
    }
    (names, sizes)
}

fn apply_gas_size_hints(operands: &mut [ParsedOperand], syntax: Syntax, sizes: &GasSizes) {
    if syntax != Syntax::Gas {
        return;
    }
    if sizes.source.is_some() || sizes.dest.is_some() {
        if let Some(op) = operands.get_mut(0) {
            if let OperandKind::Mem(mem) = &mut op.kind {
                if mem.size_hint.is_none() {
                    mem.size_hint = sizes.source;
                }
            }
        }
        if let Some(op) = operands.get_mut(1) {
            if let OperandKind::Mem(mem) = &mut op.kind {
                if mem.size_hint.is_none() {
                    mem.size_hint = sizes.dest;
                }
            }
        }
    } else if let Some(size) = sizes.single {
        for op in operands {
            if let OperandKind::Mem(mem) = &mut op.kind {
                if mem.size_hint.is_none() {
                    mem.size_hint = Some(size);
                }
            }
        }
    }
}

fn code_mnemonic(code: Code) -> String {
    format!("{:?}", code.mnemonic()).to_ascii_lowercase()
}

fn supported_kind(kind: OpCodeOperandKind) -> bool {
    use OpCodeOperandKind as K;
    matches!(
        kind,
        K::None
            | K::mem
            | K::mem_mpx
            | K::mem_mib
            | K::r8_or_mem
            | K::r16_or_mem
            | K::r32_or_mem
            | K::r32_or_mem_mpx
            | K::r64_or_mem
            | K::r64_or_mem_mpx
            | K::r8_reg
            | K::r16_reg
            | K::r32_reg
            | K::r64_reg
            | K::r8_opcode
            | K::r16_opcode
            | K::r32_opcode
            | K::r64_opcode
            | K::r16_rm
            | K::r32_rm
            | K::r64_rm
            | K::seg_reg
            | K::es
            | K::cs
            | K::ss
            | K::ds
            | K::fs
            | K::gs
            | K::al
            | K::cl
            | K::ax
            | K::dx
            | K::eax
            | K::rax
            | K::imm8
            | K::imm8_const_1
            | K::imm8sex16
            | K::imm8sex32
            | K::imm8sex64
            | K::imm16
            | K::imm32
            | K::imm32sex64
            | K::imm64
            | K::br16_1
            | K::br16_2
            | K::br32_1
            | K::br32_4
            | K::br64_1
            | K::br64_4
            | K::es_rDI
            | K::seg_rSI
            | K::seg_rDI
    )
}

fn is_implicit_kind(kind: OpCodeOperandKind) -> bool {
    use OpCodeOperandKind as K;
    matches!(
        kind,
        K::es_rDI
            | K::seg_rSI
            | K::seg_rDI
            | K::al
            | K::cl
            | K::ax
            | K::dx
            | K::eax
            | K::rax
    )
}

fn fixed_register_kind(kind: OpCodeOperandKind) -> Option<Register> {
    use OpCodeOperandKind as K;
    match kind {
        K::al => Some(Register::AL),
        K::cl => Some(Register::CL),
        K::ax => Some(Register::AX),
        K::dx => Some(Register::DX),
        K::eax => Some(Register::EAX),
        K::rax => Some(Register::RAX),
        _ => None,
    }
}

fn string_memory_opkind(kind: OpCodeOperandKind, bitness: Bitness) -> Option<OpKind> {
    use OpCodeOperandKind as K;
    match (kind, bitness) {
        (K::es_rDI, Bitness::Bits16) => Some(OpKind::MemoryESDI),
        (K::es_rDI, Bitness::Bits32) => Some(OpKind::MemoryESEDI),
        (K::es_rDI, Bitness::Bits64) => Some(OpKind::MemoryESRDI),
        (K::seg_rSI, Bitness::Bits16) => Some(OpKind::MemorySegSI),
        (K::seg_rSI, Bitness::Bits32) => Some(OpKind::MemorySegESI),
        (K::seg_rSI, Bitness::Bits64) => Some(OpKind::MemorySegRSI),
        (K::seg_rDI, Bitness::Bits16) => Some(OpKind::MemorySegDI),
        (K::seg_rDI, Bitness::Bits32) => Some(OpKind::MemorySegEDI),
        (K::seg_rDI, Bitness::Bits64) => Some(OpKind::MemorySegRDI),
        _ => None,
    }
}

fn apply_implicit_operand(
    instruction: &mut iced_x86::Instruction,
    idx: u32,
    kind: OpCodeOperandKind,
    bitness: Bitness,
) -> Result<(), String> {
    if let Some(reg) = fixed_register_kind(kind) {
        set_register(instruction, idx, reg);
        return Ok(());
    }
    let op_kind = string_memory_opkind(kind, bitness)
        .ok_or_else(|| "unsupported implicit operand".to_string())?;
    instruction.set_op_kind(idx, op_kind);
    Ok(())
}

fn implicit_operand_matches(
    kind: OpCodeOperandKind,
    operand: &ParsedOperand,
    bitness: Bitness,
) -> bool {
    if let Some(expected) = fixed_register_kind(kind) {
        return matches!(&operand.kind, OperandKind::Reg(r) if *r == expected);
    }
    let Some(expected_base) = string_memory_base(kind, bitness) else {
        return false;
    };
    match &operand.kind {
        OperandKind::Mem(mem) => {
            !mem.rip_relative_disp
                && !mem.rip_absolute_target
                && mem.index.is_none()
                && mem.disp == 0
                && mem.base == Some(expected_base)
        }
        _ => false,
    }
}

/// Fills a string instruction's implicit operands. NASM prints none, Intel
/// prints only the memory operand(s), and AT&T prints all of them; fixed
/// implicit registers may therefore be omitted from the parsed operand list.
fn apply_implicit_instruction(
    instruction: &mut iced_x86::Instruction,
    op_kinds: &[OpCodeOperandKind],
    operands: &[ParsedOperand],
    bitness: Bitness,
) -> Result<(), String> {
    let mut next = 0usize;
    for (idx, kind) in op_kinds.iter().enumerate() {
        let idx = idx as u32;
        match operands.get(next) {
            Some(operand) if implicit_operand_matches(*kind, operand, bitness) => {
                if let Some(reg) = fixed_register_kind(*kind) {
                    set_register(instruction, idx, reg);
                } else if let OperandKind::Mem(mem) = &operand.kind {
                    if *kind == OpCodeOperandKind::seg_rSI {
                        if let Some(seg) = mem.segment {
                            instruction.set_segment_prefix(seg);
                        }
                    }
                    let op_kind = string_memory_opkind(*kind, bitness)
                        .ok_or_else(|| "unsupported implicit memory operand".to_string())?;
                    instruction.set_op_kind(idx, op_kind);
                }
                next += 1;
            }
            Some(operand) => {
                // A fixed implicit register may be omitted; an unmatched
                // memory operand is a real error.
                let fixed = fixed_register_kind(*kind);
                let is_reg = matches!(operand.kind, OperandKind::Reg(_));
                if fixed.is_some() || is_reg {
                    apply_implicit_operand(instruction, idx, *kind, bitness)?;
                } else {
                    return Err("operand does not match implicit string register".to_string());
                }
            }
            None => apply_implicit_operand(instruction, idx, *kind, bitness)?,
        }
    }
    if next != operands.len() {
        return Err("too many operands for string instruction".to_string());
    }
    Ok(())
}

fn string_memory_base(kind: OpCodeOperandKind, bitness: Bitness) -> Option<Register> {
    use OpCodeOperandKind as K;
    match (kind, bitness) {
        (K::es_rDI, Bitness::Bits16) | (K::seg_rDI, Bitness::Bits16) => Some(Register::DI),
        (K::es_rDI, Bitness::Bits32) | (K::seg_rDI, Bitness::Bits32) => Some(Register::EDI),
        (K::es_rDI, Bitness::Bits64) | (K::seg_rDI, Bitness::Bits64) => Some(Register::RDI),
        (K::seg_rSI, Bitness::Bits16) => Some(Register::SI),
        (K::seg_rSI, Bitness::Bits32) => Some(Register::ESI),
        (K::seg_rSI, Bitness::Bits64) => Some(Register::RSI),
        _ => None,
    }
}

fn branch_mode_matches(code: Code, bitness: Bitness) -> bool {
    let kinds = code.op_code().op_kinds();
    let matches = |a: OpCodeOperandKind, b: OpCodeOperandKind| kinds.iter().any(|k| *k == a || *k == b);
    match bitness {
        Bitness::Bits16 => matches(
            OpCodeOperandKind::br16_1,
            OpCodeOperandKind::br16_2,
        ),
        Bitness::Bits32 => matches(
            OpCodeOperandKind::br32_1,
            OpCodeOperandKind::br32_4,
        ),
        Bitness::Bits64 => matches(
            OpCodeOperandKind::br64_1,
            OpCodeOperandKind::br64_4,
        ),
    }
}

fn is_branch_code(code: Code) -> bool {
    let kinds = code.op_code().op_kinds();
    kinds.iter().any(|k| {
        matches!(
            k,
            OpCodeOperandKind::br16_1
                | OpCodeOperandKind::br16_2
                | OpCodeOperandKind::br32_1
                | OpCodeOperandKind::br32_4
                | OpCodeOperandKind::br64_1
                | OpCodeOperandKind::br64_4
        )
    })
}

fn branch_matches_hint(code: Code, hint: BranchHint, bitness: Bitness) -> bool {
    let short = code.op_code().op_kinds().iter().any(|k| {
        matches!(
            k,
            OpCodeOperandKind::br16_1 | OpCodeOperandKind::br32_1 | OpCodeOperandKind::br64_1
        )
    });
    if short {
        return hint == BranchHint::Short;
    }
    // The bitness-specific long branch form exists only for the current mode.
    let bitness_prefix = match bitness {
        Bitness::Bits16 => OpCodeOperandKind::br16_2,
        Bitness::Bits32 => OpCodeOperandKind::br32_4,
        Bitness::Bits64 => OpCodeOperandKind::br64_4,
    };
    let matches_long = code.op_code().op_kinds().contains(&bitness_prefix);
    hint == BranchHint::Near && matches_long
}

fn op_kinds_has_memory(kinds: &[OpCodeOperandKind]) -> bool {
    kinds.iter().any(|k| {
        matches!(
            k,
            OpCodeOperandKind::mem
                | OpCodeOperandKind::mem_mpx
                | OpCodeOperandKind::mem_mib
                | OpCodeOperandKind::r8_or_mem
                | OpCodeOperandKind::r16_or_mem
                | OpCodeOperandKind::r32_or_mem
                | OpCodeOperandKind::r32_or_mem_mpx
                | OpCodeOperandKind::r64_or_mem
                | OpCodeOperandKind::r64_or_mem_mpx
        )
    })
}

fn candidate_rank(code: Code, kinds: &[OpCodeOperandKind]) -> u8 {
    use OpCodeOperandKind as K;
    // Prefer the conventional opcode `/r` direction (`r/m, reg`, e.g. `89 /r`)
    // when both a `r/m, reg` and `reg, r/m` form exist for the same text.
    let op0_rm = kinds.first().is_some_and(|k| {
        matches!(
            k,
            K::mem
                | K::mem_mpx
                | K::mem_mib
                | K::r8_or_mem
                | K::r16_or_mem
                | K::r32_or_mem
                | K::r32_or_mem_mpx
                | K::r64_or_mem
                | K::r64_or_mem_mpx
        )
    });
    let op1_reg = kinds.get(1).is_some_and(|k| {
        matches!(
            k,
            K::r8_reg
                | K::r16_reg
                | K::r32_reg
                | K::r64_reg
                | K::r8_opcode
                | K::r16_opcode
                | K::r32_opcode
                | K::r64_opcode
                | K::seg_reg
        )
    });
    if op0_rm && op1_reg && code.op_code().op_count() == 2 {
        0
    } else {
        1
    }
}

fn is_gpr8(reg: Register) -> bool {
    Register::AL <= reg && reg <= Register::R15L
}
fn is_gpr16(reg: Register) -> bool {
    Register::AX <= reg && reg <= Register::R15W
}
fn is_gpr32(reg: Register) -> bool {
    Register::EAX <= reg && reg <= Register::R15D
}
fn is_gpr64(reg: Register) -> bool {
    Register::RAX <= reg && reg <= Register::R15
}

fn set_register(instruction: &mut iced_x86::Instruction, idx: u32, reg: Register) {
    instruction.set_op_kind(idx, OpKind::Register);
    instruction.set_op_register(idx, reg);
}

fn apply_operand(
    instruction: &mut iced_x86::Instruction,
    idx: u32,
    kind: OpCodeOperandKind,
    operand: &ParsedOperand,
    code: Code,
    bitness: Bitness,
    ip: u64,
) -> Result<Option<i128>, String> {
    use OpCodeOperandKind as K;
    match kind {
        K::None => Err("unexpected empty operand".to_string()),
        K::mem | K::mem_mpx | K::mem_mib => match &operand.kind {
            OperandKind::Mem(mem) => apply_memory(instruction, idx, mem, operand.indirect, code, bitness, ip),
            _ => Err("expected memory operand".to_string()),
        },
        K::r8_or_mem => match &operand.kind {
            OperandKind::Reg(r) if is_gpr8(*r) => {
                set_register(instruction, idx, *r);
                Ok(None)
            }
            OperandKind::Mem(mem) => apply_memory(instruction, idx, mem, operand.indirect, code, bitness, ip),
            _ => Err("expected r/m8 operand".to_string()),
        },
        K::r16_or_mem => match &operand.kind {
            OperandKind::Reg(r) if is_gpr16(*r) => {
                set_register(instruction, idx, *r);
                Ok(None)
            }
            OperandKind::Mem(mem) => apply_memory(instruction, idx, mem, operand.indirect, code, bitness, ip),
            _ => Err("expected r/m16 operand".to_string()),
        },
        K::r32_or_mem | K::r32_or_mem_mpx => match &operand.kind {
            OperandKind::Reg(r) if is_gpr32(*r) => {
                set_register(instruction, idx, *r);
                Ok(None)
            }
            OperandKind::Mem(mem) => apply_memory(instruction, idx, mem, operand.indirect, code, bitness, ip),
            _ => Err("expected r/m32 operand".to_string()),
        },
        K::r64_or_mem | K::r64_or_mem_mpx => match &operand.kind {
            OperandKind::Reg(r) if is_gpr64(*r) => {
                set_register(instruction, idx, *r);
                Ok(None)
            }
            OperandKind::Mem(mem) => apply_memory(instruction, idx, mem, operand.indirect, code, bitness, ip),
            _ => Err("expected r/m64 operand".to_string()),
        },
        K::r8_reg | K::r8_opcode | K::r16_reg | K::r16_rm | K::r16_opcode | K::r32_reg
        | K::r32_rm | K::r32_opcode | K::r64_reg | K::r64_rm | K::r64_opcode => {
            let reg = match &operand.kind {
                OperandKind::Reg(r) => *r,
                _ => return Err("expected register operand".to_string()),
            };
            let fits = match kind {
                K::r8_reg | K::r8_opcode => is_gpr8(reg),
                K::r16_reg | K::r16_rm | K::r16_opcode => is_gpr16(reg),
                K::r32_reg | K::r32_rm | K::r32_opcode => is_gpr32(reg),
                _ => is_gpr64(reg),
            };
            if !fits {
                return Err("register size does not match instruction form".to_string());
            }
            set_register(instruction, idx, reg);
            Ok(None)
        }
        K::seg_reg => match &operand.kind {
            OperandKind::Reg(r) if r.is_segment_register() => {
                set_register(instruction, idx, *r);
                Ok(None)
            }
            _ => Err("expected segment register".to_string()),
        },
        K::es_rDI | K::seg_rSI | K::seg_rDI => {
            let expected_base = string_memory_base(kind, bitness)
                .ok_or_else(|| "unsupported implicit memory operand".to_string())?;
            match &operand.kind {
                OperandKind::Mem(mem)
                    if !mem.rip_relative_disp
                        && !mem.rip_absolute_target
                        && mem.index.is_none()
                        && mem.disp == 0
                        && mem.base == Some(expected_base) =>
                {
                    if kind == K::seg_rSI {
                        if let Some(seg) = mem.segment {
                            instruction.set_segment_prefix(seg);
                        }
                    }
                    let op_kind = string_memory_opkind(kind, bitness)
                        .ok_or_else(|| "unsupported implicit memory operand".to_string())?;
                    instruction.set_op_kind(idx, op_kind);
                    Ok(None)
                }
                _ => Err("operand does not match implicit string register".to_string()),
            }
        }
        K::al | K::cl | K::ax | K::dx | K::eax | K::rax | K::es | K::cs | K::ss | K::ds
        | K::fs | K::gs => {
            let expected = match kind {
                K::al => Register::AL,
                K::cl => Register::CL,
                K::ax => Register::AX,
                K::dx => Register::DX,
                K::eax => Register::EAX,
                K::rax => Register::RAX,
                K::es => Register::ES,
                K::cs => Register::CS,
                K::ss => Register::SS,
                K::ds => Register::DS,
                K::fs => Register::FS,
                _ => Register::GS,
            };
            match &operand.kind {
                OperandKind::Reg(r) if *r == expected => {
                    set_register(instruction, idx, expected);
                    Ok(None)
                }
                _ => Err("operand does not match fixed register".to_string()),
            }
        }
        K::imm8 | K::imm8_const_1 | K::imm8sex16 | K::imm8sex32 | K::imm8sex64
        | K::imm16 | K::imm32 | K::imm32sex64 | K::imm64 => {
            let value = match &operand.kind {
                OperandKind::Imm(v) => *v,
                _ => return Err("expected immediate operand".to_string()),
            };
            apply_immediate(instruction, idx, kind, value, code)
        }
        K::br16_1 | K::br16_2 | K::br32_1 | K::br32_4 | K::br64_1 | K::br64_4 => {
            let target = match &operand.kind {
                OperandKind::Imm(v) => *v,
                OperandKind::Mem(mem)
                    if mem.bare
                        && !operand.indirect
                        && mem.base.is_none()
                        && mem.index.is_none()
                        && mem.segment.is_none()
                        && mem.size_hint.is_none()
                        && !mem.rip_absolute_target
                        && !mem.rip_relative_disp =>
                {
                    mem.disp
                }
                _ => return Err("expected branch target".to_string()),
            };
            if target < 0 {
                return Err("branch target must not be negative".to_string());
            }
            let op_kind = match kind {
                K::br16_1 | K::br16_2 => OpKind::NearBranch16,
                K::br32_1 | K::br32_4 => OpKind::NearBranch32,
                _ => OpKind::NearBranch64,
            };
            instruction.set_op_kind(idx, op_kind);
            match op_kind {
                OpKind::NearBranch16 => {
                    if target > u16::MAX as i128 {
                        return Err("branch target does not fit in 16 bits".to_string());
                    }
                    instruction.set_near_branch16(target as u16);
                }
                OpKind::NearBranch32 => {
                    if target > u32::MAX as i128 {
                        return Err("branch target does not fit in 32 bits".to_string());
                    }
                    instruction.set_near_branch32(target as u32);
                }
                _ => {
                    if target > u64::MAX as i128 {
                        return Err("branch target does not fit in 64 bits".to_string());
                    }
                    instruction.set_near_branch64(target as u64);
                }
            }
            Ok(None)
        }
        _ => Err("unsupported operand kind".to_string()),
    }
}

fn apply_immediate(
    instruction: &mut iced_x86::Instruction,
    idx: u32,
    kind: OpCodeOperandKind,
    value: i128,
    code: Code,
) -> Result<Option<i128>, String> {
    use OpCodeOperandKind as K;
    let op_kinds = code.op_code().op_kinds();
    let is_second_imm8 = kind == K::imm8
        && idx > 0
        && idx as usize + 1 == op_kinds.len()
        && matches!(
            op_kinds[idx as usize - 1],
            K::imm8 | K::imm8_const_1 | K::imm16
        );
    let op_kind = if is_second_imm8 {
        OpKind::Immediate8_2nd
    } else {
        match kind {
            K::imm8 | K::imm8_const_1 => OpKind::Immediate8,
            K::imm8sex16 => OpKind::Immediate8to16,
            K::imm8sex32 => OpKind::Immediate8to32,
            K::imm8sex64 => OpKind::Immediate8to64,
            K::imm16 => OpKind::Immediate16,
            K::imm32 => OpKind::Immediate32,
            K::imm32sex64 => OpKind::Immediate32to64,
            K::imm64 => OpKind::Immediate64,
            _ => return Err("not an immediate operand".to_string()),
        }
    };
    instruction.set_op_kind(idx, op_kind);
    match kind {
        K::imm8_const_1 => {
            if value != 1 {
                return Err("immediate must be 1 for this instruction".to_string());
            }
            instruction.set_immediate8(1);
        }
        K::imm8 => {
            if !(-128..=255).contains(&value) {
                return Err("immediate does not fit in 8 bits".to_string());
            }
            let byte = value as u8;
            if is_second_imm8 {
                instruction.set_immediate8_2nd(byte);
            } else {
                instruction.set_immediate8(byte);
            }
        }
        K::imm16 => {
            if !(-32768..=65535).contains(&value) {
                return Err("immediate does not fit in 16 bits".to_string());
            }
            instruction.set_immediate16(value as u16);
        }
        K::imm32 => {
            if value < i32::MIN as i128 || value > u32::MAX as i128 {
                return Err("immediate does not fit in 32 bits".to_string());
            }
            instruction.set_immediate32(value as u32);
        }
        K::imm64 => {
            if value < i64::MIN as i128 || value > u64::MAX as i128 {
                return Err("immediate does not fit in 64 bits".to_string());
            }
            instruction.set_immediate64(value as u64);
        }
        K::imm8sex16 => {
            let ok = (-128..=127).contains(&value) || (0xFF80..=0xFFFF).contains(&value);
            if !ok {
                return Err("signed 8-bit immediate out of range".to_string());
            }
            instruction.set_immediate8(value as u8);
        }
        K::imm8sex32 => {
            let ok = (-128..=127).contains(&value)
                || (0xFFFF_FF80..=0xFFFF_FFFF).contains(&value);
            if !ok {
                return Err("signed 8-bit immediate out of range".to_string());
            }
            instruction.set_immediate8(value as u8);
        }
        K::imm8sex64 => {
            let ok = (-128..=127).contains(&value)
                || (0xFFFF_FFFF_FFFF_FF80u128 as i128..=u64::MAX as i128).contains(&value);
            if !ok {
                return Err("signed 8-bit immediate out of range".to_string());
            }
            instruction.set_immediate8(value as u8);
        }
        K::imm32sex64 => {
            let ok = (i32::MIN as i128..=i32::MAX as i128).contains(&value)
                || (0xFFFF_FFFF_8000_0000u128 as i128..=u64::MAX as i128).contains(&value);
            if !ok {
                return Err("signed 32-bit immediate out of range".to_string());
            }
            instruction.set_immediate32(value as u32);
        }
        _ => return Err("unsupported immediate kind".to_string()),
    }
    Ok(None)
}

fn apply_memory(
    instruction: &mut iced_x86::Instruction,
    idx: u32,
    mem: &MemOperand,
    indirect: bool,
    code: Code,
    bitness: Bitness,
    ip: u64,
) -> Result<Option<i128>, String> {
    // AT&T writes direct branches as bare numbers (`jmp 0x1010`) and indirect
    // jumps/calls as `*...`. Do not let a direct branch target match an
    // indirect-memory `jmp`/`call` form.
    if mem.bare
        && !indirect
        && matches!(code.mnemonic(), Mnemonic::Jmp | Mnemonic::Call)
    {
        return Err("direct branch target cannot be an indirect memory operand".to_string());
    }
    let expected_size = code.op_code().memory_size().size();
    // Indirect `jmp`/`call` memory operands default to the mode's operand size
    // (16/32/64 bits) when no size hint is given (`call *0x1010` in AT&T).
    let mode_default = match bitness {
        Bitness::Bits16 => 2,
        Bitness::Bits32 => 4,
        Bitness::Bits64 => 8,
    };
    if mem.size_hint.is_none()
        && matches!(code.mnemonic(), Mnemonic::Jmp | Mnemonic::Call)
        && expected_size != 0
        && expected_size != mode_default
    {
        return Err("indirect branch memory size does not match mode".to_string());
    }
    if let Some(hint) = mem.size_hint {
        if expected_size != 0 && hint != expected_size {
            return Err("memory operand size does not match instruction".to_string());
        }
    }
    instruction.set_op_kind(idx, OpKind::Memory);
    if let Some(seg) = mem.segment {
        instruction.set_segment_prefix(seg);
    }
    if let Some(base) = mem.base {
        instruction.set_memory_base(base);
    }
    if let Some(index) = mem.index {
        instruction.set_memory_index(index);
    }
    instruction.set_memory_index_scale(mem.scale);

    if mem.rip_absolute_target {
        if mem.disp < 0 || mem.disp > u64::MAX as i128 {
            return Err("RIP-relative target out of range".to_string());
        }
        instruction.set_memory_displ_size(1);
        instruction.set_memory_displacement64(mem.disp as u64);
        return Ok(None);
    }
    if mem.rip_relative_disp {
        // First encode with a nearby target so the distance check passes; the
        // caller re-encodes with `ip + len + disp` once the length is known.
        instruction.set_memory_displ_size(1);
        let guess = (ip as i128 + mem.disp) as u64;
        instruction.set_memory_displacement64(guess);
        return Ok(Some(mem.disp));
    }

    let has_regs = mem.base.is_some() || mem.index.is_some();
    if !has_regs {
        if mem.disp < 0 || mem.disp > u64::MAX as i128 {
            return Err("absolute memory address out of range".to_string());
        }
        let displ_size = if bitness == Bitness::Bits16 { 2 } else { 4 };
        instruction.set_memory_displ_size(displ_size);
        instruction.set_memory_displacement64(mem.disp as u64);
        return Ok(None);
    }
    if mem.disp < i64::MIN as i128 || mem.disp > i64::MAX as i128 {
        return Err("memory displacement out of range".to_string());
    }
    let displ_size = if mem.disp == 0 { 0 } else { 1 };
    instruction.set_memory_displ_size(displ_size);
    instruction.set_memory_displacement64(mem.disp as i64 as u64);
    Ok(None)
}

fn encode_with_rip_fixup(
    instruction: &mut iced_x86::Instruction,
    ip: u64,
    bitness: Bitness,
    rip_rel_disp: Option<i128>,
) -> Result<Vec<u8>, String> {
    let mut encoder = Encoder::new(bitness as u32);
    encoder
        .encode(instruction, ip)
        .map_err(|e| e.to_string())?;
    let mut bytes = encoder.take_buffer();
    if let Some(disp) = rip_rel_disp {
        let len = bytes.len() as i128;
        let target = ip as i128 + len + disp;
        if target < 0 || target > u64::MAX as i128 {
            return Err("RIP-relative target out of range".to_string());
        }
        instruction.set_memory_displacement64(target as u64);
        let mut encoder = Encoder::new(bitness as u32);
        encoder
            .encode(instruction, ip)
            .map_err(|e| e.to_string())?;
        bytes = encoder.take_buffer();
    }
    Ok(bytes)
}

// Keep the import used for compile-time assertions of the iced memory-size API.
#[allow(dead_code)]
fn _memory_size_size(size: MemorySize) -> usize {
    size.size()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disassemble;

    fn asm(text: &str, bitness: Bitness, syntax: Syntax) -> Vec<u8> {
        assemble(text, 0x1000, bitness, syntax).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn assembles_basic_instructions() {
        assert_eq!(asm("nop", Bitness::Bits64, Syntax::Nasm), [0x90]);
        assert_eq!(
            asm("mov rax, rbx", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x89, 0xD8]
        );
        assert_eq!(
            asm("add rax, 1", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x83, 0xC0, 0x01]
        );
        assert_eq!(
            asm("mov eax, 12345678h", Bitness::Bits64, Syntax::Nasm),
            [0xB8, 0x78, 0x56, 0x34, 0x12]
        );
        assert_eq!(
            asm(
                "mov rax, 1122334455667788h",
                Bitness::Bits64,
                Syntax::Nasm
            ),
            [0x48, 0xB8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(asm("ret", Bitness::Bits64, Syntax::Nasm), [0xC3]);
        assert_eq!(
            asm("ret 8", Bitness::Bits64, Syntax::Nasm),
            [0xC2, 0x08, 0x00]
        );
        assert_eq!(
            asm("int 80h", Bitness::Bits64, Syntax::Nasm),
            [0xCD, 0x80]
        );
    }

    #[test]
    fn assembles_memory_operands() {
        // SIB + disp32: lea rax, [rbx + rcx*4 + 0x12345678]
        assert_eq!(
            asm(
                "lea rax, [rbx+rcx*4+12345678h]",
                Bitness::Bits64,
                Syntax::Nasm
            ),
            [0x48, 0x8D, 0x84, 0x8B, 0x78, 0x56, 0x34, 0x12]
        );
        // RIP-relative: target 0x1017 from ip 0x1000 with a 7-byte encoding.
        assert_eq!(
            asm("mov rax, [rel 1017h]", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("mov rax, [rip+16]", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("mov rax, [rip+16]", Bitness::Bits64, Syntax::Intel),
            [0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("mov 0x10(%rip), %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0x8B, 0x05, 0x10, 0x00, 0x00, 0x00]
        );
        // Segment override + memory operand size.
        assert_eq!(
            asm(
                "mov qword ptr fs:[0x28], 1",
                Bitness::Bits64,
                Syntax::Intel
            ),
            [0x64, 0x67, 0x48, 0xC7, 0x04, 0x25, 0x28, 0, 0, 0, 1, 0, 0, 0]
        );
        assert_eq!(
            asm("mov %fs:0x18, %eax", Bitness::Bits64, Syntax::Gas),
            [0x64, 0x67, 0x8B, 0x04, 0x25, 0x18, 0, 0, 0]
        );
        // Zero-displacement base registers that need mod=01 disp8=0.
        assert_eq!(
            asm("lea rax, [rbp]", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x8D, 0x45, 0x00]
        );
        assert_eq!(
            asm("lea rax, [r13]", Bitness::Bits64, Syntax::Nasm),
            [0x49, 0x8D, 0x45, 0x00]
        );
        // 16-bit addressing.
        assert_eq!(
            asm("mov ax, [bx+si]", Bitness::Bits16, Syntax::Nasm),
            [0x8B, 0x00]
        );
    }

    #[test]
    fn branches_resolve_targets_and_pick_width() {
        // Short when the target fits in i8.
        assert_eq!(
            asm("je 1010h", Bitness::Bits64, Syntax::Nasm),
            [0x74, 0x0E]
        );
        assert_eq!(
            asm("jmp 1010h", Bitness::Bits64, Syntax::Nasm),
            [0xEB, 0x0E]
        );
        // Near when it does not.
        assert_eq!(
            asm("je 1100h", Bitness::Bits64, Syntax::Nasm),
            [0x0F, 0x84, 0xFA, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("jmp 1100h", Bitness::Bits64, Syntax::Nasm),
            [0xE9, 0xFB, 0x00, 0x00, 0x00]
        );
        // Explicit short/near.
        assert_eq!(
            asm("je near 1010h", Bitness::Bits64, Syntax::Nasm),
            [0x0F, 0x84, 0x0A, 0x00, 0x00, 0x00]
        );
        assert!(assemble(
            "je short 1100h",
            0x1000,
            Bitness::Bits64,
            Syntax::Nasm
        )
        .is_err());
        // Calls are rel32 in 64-bit mode (not rel16 with an operand-size prefix).
        assert_eq!(
            asm("call 1010h", Bitness::Bits64, Syntax::Nasm),
            [0xE8, 0x0B, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("call 0x1010", Bitness::Bits64, Syntax::Gas),
            [0xE8, 0x0B, 0x00, 0x00, 0x00]
        );
        // 32-bit and 16-bit modes use their own branch operand sizes.
        assert_eq!(
            asm("call 1010h", Bitness::Bits32, Syntax::Nasm),
            [0xE8, 0x0B, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("call 1010h", Bitness::Bits16, Syntax::Nasm),
            [0xE8, 0x0D, 0x00]
        );
        // Indirect branches: register and memory forms.
        assert_eq!(
            asm("jmp rax", Bitness::Bits64, Syntax::Nasm),
            [0xFF, 0xE0]
        );
        assert_eq!(
            asm("call qword ptr [rax]", Bitness::Bits64, Syntax::Intel),
            [0xFF, 0x10]
        );
        assert_eq!(
            asm("call *0x1010", Bitness::Bits64, Syntax::Gas),
            [0x67, 0xFF, 0x14, 0x25, 0x10, 0x10, 0x00, 0x00]
        );
    }

    #[test]
    fn gas_syntax_suffixes_and_aliases() {
        assert_eq!(
            asm("mov %rbx, %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0x89, 0xD8]
        );
        assert_eq!(
            asm("movl $1, (%rbx)", Bitness::Bits64, Syntax::Gas),
            [0xC7, 0x03, 0x01, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            asm("addq $0xffffffffffffffff, %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0x83, 0xC0, 0xFF]
        );
        assert_eq!(
            asm("movzbl (%rax), %eax", Bitness::Bits64, Syntax::Gas),
            [0x0F, 0xB6, 0x00]
        );
        assert_eq!(
            asm("movsbq %al, %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0x0F, 0xBE, 0xC0]
        );
        assert_eq!(
            asm("movslq %eax, %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0x63, 0xC0]
        );
        assert_eq!(
            asm("movabs $0x1122334455667788, %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0xB8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(
            asm("jb 0x1010", Bitness::Bits64, Syntax::Gas),
            [0x72, 0x0E]
        );
        assert_eq!(
            asm("jz 0x1010", Bitness::Bits64, Syntax::Gas),
            [0x74, 0x0E]
        );
        assert_eq!(
            asm("salq $1, %rax", Bitness::Bits64, Syntax::Gas),
            [0x48, 0xD1, 0xE0]
        );
    }

    #[test]
    fn assembles_string_ops_and_rex_prefixes() {
        assert_eq!(
            asm("rep movsb", Bitness::Bits64, Syntax::Nasm),
            [0xF3, 0xA4]
        );
        assert_eq!(
            asm("repne scasb", Bitness::Bits64, Syntax::Nasm),
            [0xF2, 0xAE]
        );
        assert_eq!(
            asm("stosq", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0xAB]
        );
        assert_eq!(
            asm("stosq [rdi]", Bitness::Bits64, Syntax::Intel),
            [0x48, 0xAB]
        );
        assert_eq!(
            asm("stos %rax, (%rdi)", Bitness::Bits64, Syntax::Gas),
            [0x48, 0xAB]
        );
        assert_eq!(
            asm("lock add dword ptr [rax], 1", Bitness::Bits64, Syntax::Intel),
            [0xF0, 0x83, 0x00, 0x01]
        );
        assert_eq!(
            asm("enter 16, 0", Bitness::Bits64, Syntax::Nasm),
            [0xC8, 0x10, 0x00, 0x00]
        );
    }

    #[test]
    fn xchg_accepts_either_operand_order() {
        assert_eq!(
            asm("xchg rbx, rax", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x93]
        );
        assert_eq!(
            asm("xchg rax, rbx", Bitness::Bits64, Syntax::Nasm),
            [0x48, 0x93]
        );
        assert_eq!(
            asm("xchg cl, byte ptr [rax]", Bitness::Bits64, Syntax::Intel),
            [0x86, 0x08]
        );
        assert_eq!(
            asm("xchg byte ptr [rax], cl", Bitness::Bits64, Syntax::Intel),
            [0x86, 0x08]
        );
    }

    #[test]
    fn round_trips_decode_assemble_all_syntaxes() {
        let corpus = [
            "nop",
            "mov rax, rbx",
            "mov eax, 12345678h",
            "mov al, 0ffh",
            "mov rax, 1122334455667788h",
            "add rax, 1",
            "add rax, 12345678h",
            "sub rsp, 8",
            "xor eax, eax",
            "cmp byte ptr [rax], 0",
            "imul eax, ebx, 7",
            "shl rax, 1",
            "sar rax, cl",
            "lea rax, [rbx+rcx*4+12345678h]",
            "lea rax, [rbp]",
            "mov qword ptr [r13], 1",
            "mov byte ptr [rax], 42",
            "mov rax, [rip+16]",
            "mov rax, [rel 1017h]",
            "mov rax, [qword 1234h]",
            "mov eax, [fs:18h]",
            "push rax",
            "push 12345678h",
            "pop qword ptr [rax]",
            "call 1010h",
            "call qword ptr [rax]",
            "jmp 1100h",
            "jmp rax",
            "je 1010h",
            "jne 1100h",
            "jit",
            "ret",
            "ret 8",
            "syscall",
            "cpuid",
            "int 80h",
            "movzx rax, byte ptr [rbx]",
            "movsx eax, bx",
            "movsxd rax, eax",
            "xchg rbx, rax",
            "xchg byte ptr [rax], cl",
            "setne al",
            "rep movsb",
            "repne scasb",
            "stosq",
            "lodsq",
            "lock add dword ptr [rax], 1",
            "enter 16, 0",
            "cdqe",
            "cqo",
            "bt rax, 5",
            "bswap eax",
            "tzcnt rax, rbx",
        ];
        for line in corpus.iter().filter(|l| **l != "jit") {
            let bytes = asm(line, Bitness::Bits64, Syntax::Nasm);
            for syntax in [Syntax::Nasm, Syntax::Intel, Syntax::Gas] {
                let decoded = disassemble(&bytes, 0x1000, Bitness::Bits64, syntax);
                assert!(!decoded[0].invalid, "{line} ({syntax:?}) decoded as bad");
                let text = format!("{} {}", decoded[0].mnemonic, decoded[0].operands);
                let reassembled = assemble(text.trim(), 0x1000, Bitness::Bits64, syntax)
                    .unwrap_or_else(|e| panic!("{syntax:?} `{}`: {e}", text.trim()));
                assert_eq!(reassembled, bytes, "{syntax:?} `{}`", text.trim());
            }
        }
    }

    #[test]
    fn round_trips_16_and_32_bit_forms() {
        for (bitness, lines) in [
            (
                Bitness::Bits16,
                vec!["mov ax, [bx+si]", "add ax, 1", "jmp 1010h", "call 1010h"],
            ),
            (
                Bitness::Bits32,
                vec!["mov eax, [ebx+ecx*2+8]", "add eax, 1", "jmp 1010h", "call 1010h"],
            ),
        ] {
            for line in lines {
                let bytes = asm(line, bitness, Syntax::Nasm);
                for syntax in [Syntax::Nasm, Syntax::Intel, Syntax::Gas] {
                    let decoded = disassemble(&bytes, 0x1000, bitness, syntax);
                    assert!(!decoded[0].invalid, "{line} ({syntax:?})");
                    let text = format!("{} {}", decoded[0].mnemonic, decoded[0].operands);
                    let reassembled = assemble(text.trim(), 0x1000, bitness, syntax)
                        .unwrap_or_else(|e| panic!("{bitness:?} {syntax:?} `{}`: {e}", text.trim()));
                    assert_eq!(reassembled, bytes, "{bitness:?} {syntax:?} `{}`", text.trim());
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_or_unsupported_instructions() {
        for (text, bitness, syntax) in [
            ("", Bitness::Bits64, Syntax::Nasm),
            ("frobnicate", Bitness::Bits64, Syntax::Nasm),
            ("mov rax, [rbx", Bitness::Bits64, Syntax::Nasm),
            ("mov eax, byte ptr [rbx]", Bitness::Bits64, Syntax::Intel),
            ("mov rax, cr0", Bitness::Bits64, Syntax::Nasm),
            ("vaddps ymm0, ymm1, ymm2", Bitness::Bits64, Syntax::Nasm),
            ("mov rax, 1", Bitness::Bits32, Syntax::Nasm),
            ("je short 1100h", Bitness::Bits64, Syntax::Nasm),
            ("mov rax, [rax*3]", Bitness::Bits64, Syntax::Nasm),
            ("mov rax, missing", Bitness::Bits64, Syntax::Nasm),
        ] {
            let result = assemble(text, 0x1000, bitness, syntax);
            assert!(result.is_err(), "expected error for {text:?}");
            if text.is_empty() {
                assert!(result.unwrap_err().to_string().contains("empty"));
            }
        }
    }
}
