//! Source-level recording of forc-built programs.
//!
//! When `forc`'s debug symbols are available (see [`crate::debug_info`]),
//! the trace is built from them rather than from machine state:
//!
//! * **Steps** are the source locations the compiler attributed to the
//!   executed instructions. A step is recorded when execution reaches an
//!   instruction mapped to a different location than the frame's previous
//!   step; instructions the compiler left unmapped (prologues, glue) do not
//!   move the current position.
//! * **Frames** follow the FuelVM call convention forc emits: a call is a
//!   `JAL` that saves a return address (`jal $$reta $pc imm`), and the frame
//!   ends when execution arrives at that return address. The callee's first
//!   instruction is mapped to its declaration, which names the frame.
//! * **Locals** are not recorded: forc's debug symbols carry no variable
//!   names or locations, and machine registers are not source variables.
//!
//! Receipts (logs, panics, reverts, ...) are routed to the event stream
//! exactly as in the instruction-level recorder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use codetracer_trace_types::{Line, NONE_VALUE, TypeKind, ValueRecord};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use codetracer_trace_writer_nim::{NimTraceWriter, TraceEventsFileFormat};
use eyre::{Context, Result, eyre};
use fuel_asm::{Instruction, RawInstruction, RegId};
use fuel_tx::Receipt;

use crate::debug_info::{ForcDebugInfo, SourceLoc};
use crate::interpreter::FuelInterpreter;
use crate::recorder::{FuelRecorder, emit_receipt_special_event};

/// FuelVM ABI registers emitted by `forc 0.70.x`:
/// - `$$arg0..$$arg5` = registers 58 down to 53
/// - `$$locbase`      = register 59
/// - `$$retv`         = register 61
const REG_ARG0: usize = 58;
const MAX_REG_ARGS: usize = 6;
const REG_RETV: usize = 61;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReturnKind {
    Unit,
    U64,
    Bool,
}

#[derive(Debug, Clone)]
struct FunctionInfo {
    name: String,
    params: Vec<(String, bool)>,
    return_kind: ReturnKind,
}

/// An open source-level call frame.
struct Frame {
    /// Absolute address execution returns to when the frame ends.
    return_addr: u64,
    /// Location of the frame's most recent step.
    last: Option<(PathBuf, u32)>,
    /// Return value type parsed from the function declaration.
    return_kind: ReturnKind,
    /// Whether this frame belongs to Sway stdlib internals (`.forc/registry/std-`),
    /// which we hide from user-facing call stack / stepping while still capturing receipts.
    hidden: bool,
    /// Function parameters staged for emission on the first step inside the frame.
    pending_params: Vec<(String, ValueRecord)>,
}

fn is_stdlib_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("/.forc/registry/std-") || s.contains("\\.forc\\registry\\std-")
}

/// Names functions and parses local assignment targets from Sway source files.
#[derive(Default)]
struct FunctionNames {
    sources: HashMap<PathBuf, Option<Vec<String>>>,
}

impl FunctionNames {
    fn lines_for(&mut self, path: &Path) -> Option<&[String]> {
        self.sources
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                std::fs::read_to_string(path)
                    .ok()
                    .map(|s| s.lines().map(str::to_string).collect())
            })
            .as_deref()
    }

    /// Parse `[pub] fn <name>(param: Type, ...) [-> RetType]` starting at `loc`.
    fn declared_at(&mut self, loc: &SourceLoc) -> Option<FunctionInfo> {
        let lines = self.lines_for(&loc.path)?;
        let start_idx = (loc.line as usize).checked_sub(1)?;
        let line = lines.get(start_idx)?;
        let rest: String = line
            .chars()
            .skip((loc.column as usize).saturating_sub(1))
            .collect();
        let mut words = rest.split_whitespace();
        let mut word = words.next()?;
        if word == "pub" {
            word = words.next()?;
        }
        if word != "fn" {
            return None;
        }
        let name: String = words
            .next()?
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            return None;
        }

        // Gather signature text up to '{' (handles single or multi-line signatures).
        let mut sig = rest;
        for next_line in lines.iter().skip(start_idx + 1).take(8) {
            if sig.contains('{') {
                break;
            }
            sig.push(' ');
            sig.push_str(next_line.trim());
        }
        let sig_before_brace = sig.split('{').next().unwrap_or(&sig);

        let mut params = Vec::new();
        if let (Some(open), Some(close)) = (sig_before_brace.find('('), sig_before_brace.find(')'))
            && close > open
        {
            let inner = &sig_before_brace[open + 1..close];
            for part in inner.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some((lhs, rhs)) = part.split_once(':') {
                    let pname = lhs
                        .trim()
                        .trim_start_matches("mut ")
                        .trim_start_matches("ref ")
                        .trim();
                    let ptype = rhs.trim();
                    if !pname.is_empty()
                        && pname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        params.push((pname.to_string(), ptype == "bool"));
                    }
                }
            }
        }

        let return_kind = if let Some((_, ret_part)) = sig_before_brace.split_once("->") {
            let rt = ret_part.trim();
            if rt == "bool" {
                ReturnKind::Bool
            } else if rt == "()" || rt.is_empty() {
                ReturnKind::Unit
            } else {
                ReturnKind::U64
            }
        } else {
            ReturnKind::Unit
        };

        Some(FunctionInfo {
            name,
            params,
            return_kind,
        })
    }

    fn info_for(&mut self, loc: Option<&SourceLoc>, entry_index: usize) -> FunctionInfo {
        match loc {
            Some(loc) => self.declared_at(loc).unwrap_or_else(|| FunctionInfo {
                name: format!(
                    "<fn at {}:{}>",
                    loc.path.file_name().unwrap_or_default().to_string_lossy(),
                    loc.line
                ),
                params: Vec::new(),
                return_kind: ReturnKind::Unit,
            }),
            None => FunctionInfo {
                name: format!("<fn at instruction {entry_index}>"),
                params: Vec::new(),
                return_kind: ReturnKind::Unit,
            },
        }
    }

    /// If `loc` points to the start of a Sway `let [mut] <var>[: T] = ...` or
    /// `<var> = ...` assignment statement, return `(var_name, is_bool)`.
    fn assignment_target_at(&mut self, loc: &SourceLoc) -> Option<(String, bool)> {
        let lines = self.lines_for(&loc.path)?;
        let line = lines.get((loc.line as usize).checked_sub(1)?)?;
        let first_non_ws = line.chars().take_while(|c| c.is_whitespace()).count() + 1;
        if loc.column as usize != first_non_ws {
            return None;
        }
        let trimmed = line.trim_start();
        if let Some(after_let) = trimmed.strip_prefix("let ") {
            let after_mut = after_let
                .trim_start()
                .strip_prefix("mut ")
                .unwrap_or(after_let);
            let after_mut = after_mut.trim_start();
            let ident: String = after_mut
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if ident.is_empty() || ident.starts_with('_') {
                return None;
            }
            let eq_lhs = after_mut.split('=').next().unwrap_or("");
            let is_bool = eq_lhs.contains(": bool") || eq_lhs.contains(":bool");
            return Some((ident, is_bool));
        }

        // Plain reassignment: `<ident> = <rhs>;`
        let ident: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if ident.is_empty()
            || ident.starts_with('_')
            || matches!(
                ident.as_str(),
                "if" | "else"
                    | "while"
                    | "for"
                    | "return"
                    | "match"
                    | "fn"
                    | "pub"
                    | "let"
                    | "const"
                    | "log"
            )
        {
            return None;
        }
        let rest = trimmed[ident.len()..].trim_start();
        if rest.starts_with('=') && !rest.starts_with("==") {
            let rhs = rest[1..].trim();
            let is_bool = rhs == "true;" || rhs == "false;" || rhs.contains("==");
            return Some((ident, is_bool));
        }
        None
    }
}

impl FuelRecorder {
    /// Record `bytecode` at source level using forc's debug symbols.
    pub fn record_with_debug_info(&self, bytecode: Vec<u8>, debug: &ForcDebugInfo) -> Result<()> {
        let entry = debug
            .first()
            .cloned()
            .ok_or_else(|| eyre!("debug symbols map no instruction to source"))?;

        std::fs::create_dir_all(&self.trace_dir)
            .with_context(|| format!("cannot create output dir: {}", self.trace_dir.display()))?;
        let program_path_str = entry.path.to_string_lossy().into_owned();
        let mut writer = NimTraceWriter::new(&program_path_str, &[], TraceEventsFileFormat::Ctfs);
        let events_path = self.trace_dir.join("trace.bin");
        TraceWriter::begin_writing_trace_events(&mut writer, &events_path)
            .map_err(|e| eyre!("{e}"))?;
        TraceWriter::start(&mut writer, &entry.path, Line(entry.line as i64));

        let u64_type_id = TraceWriter::ensure_type_id(&mut writer, TypeKind::Int, "u64");
        let bool_type_id = TraceWriter::ensure_type_id(&mut writer, TypeKind::Bool, "bool");

        let interp = FuelInterpreter::new(bytecode)?;
        let mut names = FunctionNames::default();
        let mut frames: Vec<Frame> = vec![Frame {
            // The top-level frame ends when the script does.
            return_addr: u64::MAX,
            last: Some((entry.path.clone(), entry.line)),
            return_kind: ReturnKind::Unit,
            hidden: false,
            pending_params: Vec::new(),
        }];
        // Return address of a call whose callee has not executed yet.
        let mut pending_call: Option<u64> = None;
        let mut prev_receipt_count = 0usize;

        let outcome = interp.run(|step| {
            let abs_pc = step.registers[RegId::PC.to_u8() as usize];
            let index = (step.pc / 4) as usize;

            for receipt in &step.receipts[prev_receipt_count..] {
                emit_receipt_special_event(&mut writer, receipt);
            }
            prev_receipt_count = step.receipts.len();

            // Returns: execution arrived back at an open frame's return
            // address.
            while frames.len() > 1 && frames.last().is_some_and(|f| f.return_addr == abs_pc) {
                let popped = frames.pop().unwrap();
                if !popped.hidden {
                    let ret_raw = step.registers[REG_RETV];
                    let ret_val = match popped.return_kind {
                        ReturnKind::Unit => NONE_VALUE,
                        ReturnKind::U64 => ValueRecord::Int {
                            i: ret_raw as i64,
                            type_id: u64_type_id,
                        },
                        ReturnKind::Bool => ValueRecord::Bool {
                            b: ret_raw != 0,
                            type_id: bool_type_id,
                        },
                    };
                    TraceWriter::register_return(&mut writer, ret_val);
                    if let Some(caller) = frames.last_mut() {
                        // The caller resumes: its next mapped instruction is a
                        // new step even on the line it left from.
                        caller.last = None;
                    }
                }
            }

            let loc = debug.lookup(index);

            // Calls: the previous instruction was a call, so this is the
            // callee's entry.
            if let Some(return_addr) = pending_call.take() {
                let parent_hidden = frames.last().is_some_and(|f| f.hidden);
                let callee_hidden = parent_hidden || loc.is_some_and(|l| is_stdlib_path(&l.path));
                if callee_hidden {
                    frames.push(Frame {
                        return_addr,
                        last: None,
                        return_kind: ReturnKind::Unit,
                        hidden: true,
                        pending_params: Vec::new(),
                    });
                } else {
                    let info = names.info_for(loc, index);
                    let (decl_path, decl_line) = match loc {
                        Some(l) => (l.path.as_path(), l.line),
                        None => (entry.path.as_path(), entry.line),
                    };
                    let fn_id = TraceWriter::ensure_function_id(
                        &mut writer,
                        &info.name,
                        decl_path,
                        Line(decl_line as i64),
                    );
                    let mut pending_params = Vec::new();
                    for (k, (param_name, is_bool)) in
                        info.params.iter().take(MAX_REG_ARGS).enumerate()
                    {
                        let raw = step.registers[REG_ARG0 - k];
                        let val = if *is_bool {
                            ValueRecord::Bool {
                                b: raw != 0,
                                type_id: bool_type_id,
                            }
                        } else {
                            ValueRecord::Int {
                                i: raw as i64,
                                type_id: u64_type_id,
                            }
                        };
                        writer.arg(param_name, val.clone());
                        pending_params.push((param_name.clone(), val));
                    }
                    TraceWriter::register_call(&mut writer, fn_id, vec![]);
                    frames.push(Frame {
                        return_addr,
                        last: None,
                        return_kind: info.return_kind,
                        hidden: false,
                        pending_params,
                    });
                }
            }

            let top_return = frames.last().map(|f| f.return_addr).unwrap_or(u64::MAX);
            let leaves_frame = match &step.instruction {
                // `ret` / `retd` end the script.
                Some(Instruction::RET(_)) | Some(Instruction::RETD(_)) => true,
                // `jal $zero $$reta 0` is a function return.
                Some(Instruction::JAL(jal)) => {
                    let (ret_addr, target, offset) = jal.unpack();
                    if ret_addr == RegId::ZERO {
                        let dest = step.registers[target.to_u8() as usize]
                            .wrapping_add(u64::from(offset) * 4);
                        dest == top_return
                    } else {
                        pending_call = Some(abs_pc + 4);
                        false
                    }
                }
                _ => false,
            };

            let in_hidden = frames.last().is_some_and(|f| f.hidden);
            if !leaves_frame
                && !in_hidden
                && let Some(loc) = loc
                && !is_stdlib_path(&loc.path)
                && let Some(frame) = frames.last_mut()
            {
                if frame.last.as_ref() != Some(&(loc.path.clone(), loc.line)) {
                    TraceWriter::register_step(&mut writer, &loc.path, Line(loc.line as i64));
                    frame.last = Some((loc.path.clone(), loc.line));
                    if !frame.pending_params.is_empty() {
                        for (pname, pval) in frame.pending_params.drain(..) {
                            TraceWriter::register_variable_with_full_value(
                                &mut writer,
                                &pname,
                                pval,
                            );
                        }
                    }
                }

                // Capture live Sway local variable stores (`SW` for u64 / `SB` for bool)
                // whose debug span matches the start of a `let` or assignment statement.
                let store_val_reg: Option<usize> = match &step.instruction {
                    Some(Instruction::SW(sw)) => {
                        let (_base, val_reg, _imm) = sw.unpack();
                        Some(val_reg.to_u8() as usize)
                    }
                    Some(Instruction::SB(sb)) => {
                        let (_base, val_reg, _imm) = sb.unpack();
                        Some(val_reg.to_u8() as usize)
                    }
                    _ => None,
                };
                if let Some(val_idx) = store_val_reg
                    && let Some((var_name, is_bool)) = names.assignment_target_at(loc)
                {
                    let raw = step.registers[val_idx];
                    let val = if is_bool {
                        ValueRecord::Bool {
                            b: raw != 0,
                            type_id: bool_type_id,
                        }
                    } else {
                        ValueRecord::Int {
                            i: raw as i64,
                            type_id: u64_type_id,
                        }
                    };
                    TraceWriter::register_variable_with_full_value(&mut writer, &var_name, val);
                }
            }
        })?;

        for receipt in &outcome.final_receipts[prev_receipt_count..] {
            match receipt {
                // The script's own termination closes the top-level frame
                // below; `ScriptResult` repeats the outcome of the receipt
                // before it.
                Receipt::Return { .. }
                | Receipt::ReturnData { .. }
                | Receipt::ScriptResult { .. } => {}
                _ => emit_receipt_special_event(&mut writer, receipt),
            }
        }

        // Frames still open when the script ends (a panic or revert inside
        // a function), then the top-level frame.
        for frame in frames.into_iter().rev() {
            if !frame.hidden {
                TraceWriter::register_return(&mut writer, NONE_VALUE);
            }
        }

        TraceWriter::finish_writing_trace_events(&mut writer).map_err(|e| eyre!("{e}"))?;
        writer
            .write_meta_dat("codetracer-fuel-recorder")
            .map_err(|e| eyre!("{e}"))?;
        writer.close().map_err(|e| eyre!("{e}"))?;
        Ok(())
    }
}

/// Write a one-instruction-per-line disassembly of `bytecode` to `path`,
/// so that bytecode without debug symbols can be recorded against a file
/// that exists: line `n` is instruction `n - 1`.
pub fn write_disassembly(bytecode: &[u8], path: &Path) -> Result<()> {
    let mut text = String::new();
    for (i, word) in bytecode.chunks(4).enumerate() {
        let mut raw = [0u8; 4];
        raw[..word.len()].copy_from_slice(word);
        let rendered = match Instruction::try_from(RawInstruction::from_be_bytes(raw)) {
            Ok(instr) => format!("{instr:?}"),
            Err(_) => format!(".word 0x{}", hex(&raw)),
        };
        text.push_str(&format!("{:#06x}: {rendered}\n", i * 4));
    }
    std::fs::write(path, text)
        .with_context(|| format!("failed to write disassembly: {}", path.display()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdlib_paths_are_detected() {
        assert!(is_stdlib_path(Path::new(
            "/home/u/.forc/registry/std-0.70.3/src/logging.sw"
        )));
        assert!(is_stdlib_path(Path::new(
            "C:\\Users\\u\\.forc\\registry\\std-0.70.3\\src\\logging.sw"
        )));
        assert!(!is_stdlib_path(Path::new("/tmp/project/src/main.sw")));
    }

    #[test]
    fn declared_at_parses_params_and_return_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.sw");
        std::fs::write(
            &path,
            "fn compute(mut x: u64, flag: bool) -> bool {\n    let y: u64 = x + 1;\n    let mut ok: bool = flag;\n    ok = y == 2;\n    ok\n}\n",
        )
        .expect("write");

        let mut names = FunctionNames::default();
        let info = names
            .declared_at(&SourceLoc {
                path: path.clone(),
                line: 1,
                column: 1,
            })
            .expect("function info");
        assert_eq!(info.name, "compute");
        assert_eq!(
            info.params,
            vec![("x".to_string(), false), ("flag".to_string(), true)]
        );
        assert_eq!(info.return_kind, ReturnKind::Bool);

        assert_eq!(
            names.assignment_target_at(&SourceLoc {
                path: path.clone(),
                line: 2,
                column: 5,
            }),
            Some(("y".to_string(), false))
        );
        assert_eq!(
            names.assignment_target_at(&SourceLoc {
                path: path.clone(),
                line: 3,
                column: 5,
            }),
            Some(("ok".to_string(), true))
        );
        assert_eq!(
            names.assignment_target_at(&SourceLoc {
                path: path.clone(),
                line: 4,
                column: 5,
            }),
            Some(("ok".to_string(), true))
        );
        // Mid-line spans do not trigger assignment capture.
        assert_eq!(
            names.assignment_target_at(&SourceLoc {
                path,
                line: 2,
                column: 10,
            }),
            None
        );
    }
}
