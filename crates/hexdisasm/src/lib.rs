//! `hexdisasm` — GUI-independent x86/x64 disassembly for the HexForge hex editor.
//!
//! This crate decodes a byte window into a linear list of instructions and detects
//! x86/x64 ELF/PE headers so a GUI can auto-select the execution mode. Like
//! `hexcore`, it knows nothing about GTK and can be tested and benchmarked
//! headlessly.
//!
//! Modules:
//! - [`decode`] — x86/x64 decoding and text formatting on top of `iced-x86`.
//! - [`assemble`] — x86/x64 text-to-bytes assembling on top of `iced-x86`.
//! - [`detect`] — ELF/PE header detection for auto-selecting bitness.

pub mod assemble;
pub mod decode;
pub mod detect;

pub use assemble::{assemble, AssembleError};
pub use decode::{disassemble, Bitness, DecodedInstruction, FlowControl, Syntax};
pub use detect::{detect, Detected, Format};
