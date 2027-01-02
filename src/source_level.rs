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
//! * **Contract calls** (`CALL`) open a frame named after the ABI method in
//!   the call's encoded method name, with its arguments decoded against the
//!   callee's ABI; the contract's own debug symbols map its steps, and its
//!   `ret`/`retd` ends the frame with the `ReturnData` value decoded.
//! * **Variables**: forc's debug symbols carry no variable names or
//!   locations, so variables come from the source and the program's own
//!   effects: scalar parameters (from the argument registers, by the
//!   declaration's types), scalar `let`s (from the store that initialises
//!   them, re-read when a reference changes them), `configurable`s (from
//!   the bytecode), and values passed to `log(<name>)` (from the receipt,
//!   decoded against the ABI's `loggedTypes`).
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

use crate::abi_decoder::{
    AbiSchema, AbiSignature, AbiType, AbiValue, decode_value, decode_value_prefix,
};
use crate::debug_info::{ForcDebugInfo, SourceLoc};
use crate::interpreter::{ContractCode, FuelInterpreter};
use crate::recorder::{FuelRecorder, emit_receipt_special_event, emit_typed_log_data_event};
use fuel_types::ContractId;
use fuel_vm::consts::VM_MAX_RAM;

/// FuelVM ABI registers emitted by `forc 0.70.x`:
/// - `$$arg0..$$arg5` = registers 58 down to 53
/// - `$$locbase`      = register 59
/// - `$$retv`         = register 61
const REG_ARG0: usize = 58;
const MAX_REG_ARGS: usize = 6;
const REG_RETV: usize = 61;

/// A value that fits a register: an unsigned integer of a given width, or
/// a `bool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scalar {
    /// An integer, with its Sway type name (`u8` .. `u64`).
    Int(&'static str),
    Bool,
}

impl Scalar {
    /// Bytes the value occupies in memory.
    fn width(self) -> usize {
        match self {
            Scalar::Int("u8") | Scalar::Bool => 1,
            Scalar::Int("u16") => 2,
            Scalar::Int("u32") => 4,
            Scalar::Int(_) => 8,
        }
    }
}

/// A generic type parameter of a function, with the type the call being
/// recorded instantiates it with, when the call site names one.
type Generic = (String, Option<String>);

/// The scalar a Sway type spelling denotes, if any. A generic type
/// parameter denotes the scalar it is instantiated with; one whose
/// instantiation is unknown denotes nothing (its register could hold a
/// value of any width, or the address of an aggregate).
fn scalar_type(ty: &str, generics: &[Generic]) -> Option<Scalar> {
    match ty.trim() {
        "u8" => Some(Scalar::Int("u8")),
        "u16" => Some(Scalar::Int("u16")),
        "u32" => Some(Scalar::Int("u32")),
        "u64" => Some(Scalar::Int("u64")),
        "bool" => Some(Scalar::Bool),
        t => match generics.iter().find(|(g, _)| g == t)? {
            (_, Some(bound)) => scalar_type(bound, &[]),
            (_, None) => None,
        },
    }
}

/// The type arguments a call of `name` on `call_site` gives in turbofish
/// form (`add::<u32>(3, 4)` gives `["u32"]`), if it gives any.
fn turbofish_args(call_site: &str, name: &str) -> Option<Vec<String>> {
    let needle = format!("{name}::<");
    let (at, _) = call_site.match_indices(&needle).find(|(i, _)| {
        !call_site[..*i]
            .chars()
            .next_back()
            .is_some_and(is_ident_char)
    })?;
    let rest = &call_site[at + needle.len()..];
    let mut depth = 0usize;
    let mut args = Vec::new();
    let mut from = 0;
    for (i, c) in rest.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.checked_sub(1)?,
            '>' if depth == 0 => {
                args.push(rest[from..i].trim().to_string());
                return Some(args);
            }
            '>' => depth -= 1,
            ',' if depth == 0 => {
                args.push(rest[from..i].trim().to_string());
                from = i + 1;
            }
            _ => {}
        }
    }
    None
}

/// How a parameter's register is read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParamKind {
    /// The register holds the value.
    Value(Scalar),
    /// The register holds the address of a scalar (`&T` / `&mut T`).
    Ref {
        mutable: bool,
        target: Scalar,
        type_name: String,
    },
}

fn param_kind(ty: &str, generics: &[Generic]) -> Option<ParamKind> {
    let ty = ty.trim();
    if let Some(rest) = ty.strip_prefix('&') {
        let rest = rest.trim_start();
        let (mutable, target) = match rest.strip_prefix("mut ") {
            Some(t) => (true, t),
            None => (false, rest),
        };
        return Some(ParamKind::Ref {
            mutable,
            target: scalar_type(target, generics)?,
            type_name: ty.to_string(),
        });
    }
    scalar_type(ty, generics).map(ParamKind::Value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReturnKind {
    Unit,
    /// A value returned in `$$retv`.
    Scalar(Scalar),
    /// A value returned through memory (structs, `b256`, ...): `$$retv`
    /// holds its address, not the value.
    Other,
}

#[derive(Debug, Clone)]
struct FunctionInfo {
    name: String,
    /// Parameters in register order; `None` for one whose value the
    /// register does not hold (a struct passed by address, ...).
    params: Vec<(String, Option<ParamKind>)>,
    return_kind: ReturnKind,
}

/// A source local whose value lives at a known address in the frame.
struct Local {
    name: String,
    addr: u64,
    /// Bytes its slot occupies (a narrow integer may fill a whole word).
    width: usize,
    scalar: Scalar,
    /// The bytes last reported for it.
    last: Vec<u8>,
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
    /// Locals stored to memory so far, re-read on each later step of the
    /// frame so a write through a reference shows up on the local itself.
    locals: Vec<Local>,
    /// The line of this frame's latest step while no log receipt has been
    /// named from it yet: a `log(<name>)` line names one receipt at most.
    log_line: Option<(PathBuf, u32)>,
    /// For a contract method's frame: the contract and the method's output
    /// type, decoded from the `ReturnData` receipt it returns with.
    contract_return: Option<(ContractId, AbiType)>,
    /// Whether this frame is a contract call: the callee's `ret`/`retd`
    /// ends it together with every frame the callee left open.
    contract_call: bool,
}

impl Frame {
    fn new(return_addr: u64, return_kind: ReturnKind, hidden: bool) -> Self {
        Self {
            return_addr,
            last: None,
            return_kind,
            hidden,
            locals: Vec::new(),
            log_line: None,
            contract_return: None,
            contract_call: false,
        }
    }
}

fn is_stdlib_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("/.forc/registry/std-") || s.contains("\\.forc\\registry\\std-")
}

/// Identifier characters of a Sway name.
fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The name of the `impl` block enclosing line `decl_idx` (0-based) of
/// `lines`, qualified the way Rust prints it: `<Type as Trait>` for a trait
/// impl, `Type` for an inherent one.
fn enclosing_impl(lines: &[String], decl_idx: usize) -> Option<String> {
    let mut open: Vec<Option<String>> = Vec::new();
    let mut header: Option<String> = None;
    for line in lines.iter().take(decl_idx) {
        let code = line.split("//").next().unwrap_or("");
        let t = code.trim_start();
        if t.strip_prefix("impl")
            .is_some_and(|r| r.starts_with(|c: char| c.is_whitespace() || c == '<'))
        {
            header = Some(t.split('{').next().unwrap_or(t).trim().to_string());
        }
        for c in code.chars() {
            match c {
                '{' => open.push(header.take()),
                '}' => {
                    open.pop();
                }
                _ => {}
            }
        }
    }
    let header = open.into_iter().rev().flatten().next()?;
    let mut rest = header.strip_prefix("impl")?.trim_start();
    // Skip the impl's own generic parameters: `impl<T> Trait for Type<T>`.
    if rest.starts_with('<') {
        let mut depth = 0;
        let end = rest.char_indices().find_map(|(i, c)| {
            match c {
                '<' => depth += 1,
                '>' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(i)
        })?;
        rest = rest[end + 1..].trim_start();
    }
    let rest = rest.split(" where ").next().unwrap_or(rest).trim();
    Some(match rest.split_once(" for ") {
        Some((tr, ty)) => format!("<{} as {}>", ty.trim(), tr.trim()),
        None => rest.to_string(),
    })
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

    /// Parse `[pub] fn <name>[<generics>](param: Type, ...) [-> RetType]`
    /// starting at `loc`. A function inside an `impl` block is named with
    /// the impl: `<English as Greet>::greet`. `call_site` is the text of
    /// the line the function is called from: its turbofish, if any, gives
    /// the generic parameters' types.
    fn declared_at(&mut self, loc: &SourceLoc, call_site: Option<&str>) -> Option<FunctionInfo> {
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
            .take_while(|c| is_ident_char(*c))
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
        let sig_before_brace = sig.split('{').next().unwrap_or(&sig).to_string();

        // Generic parameters: `fn add<T, U>(`.
        let after_name = sig_before_brace
            .split_once(&format!("fn {name}"))
            .map(|(_, r)| r.trim_start())
            .unwrap_or("");
        let generic_names: Vec<String> = match after_name.strip_prefix('<') {
            Some(g) => g
                .split('>')
                .next()
                .unwrap_or("")
                .split(',')
                .map(|p| p.split(':').next().unwrap_or("").trim().to_string())
                .filter(|p| !p.is_empty())
                .collect(),
            None => Vec::new(),
        };
        let bound = call_site
            .and_then(|text| turbofish_args(text, &name))
            .filter(|args| args.len() == generic_names.len());
        let generics: Vec<Generic> = generic_names
            .into_iter()
            .enumerate()
            .map(|(i, g)| (g, bound.as_ref().map(|b| b[i].clone())))
            .collect();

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
                    if !pname.is_empty() && pname.chars().all(is_ident_char) {
                        params.push((pname.to_string(), param_kind(rhs, &generics)));
                    }
                } else if part == "self" || part == "mut self" || part == "ref mut self" {
                    // `self` takes an argument register like any parameter.
                    params.push(("self".to_string(), None));
                }
            }
        }

        let return_kind = match sig_before_brace.split_once("->") {
            Some((_, rt)) => {
                let rt = rt.split(" where ").next().unwrap_or(rt).trim();
                if rt == "()" || rt.is_empty() {
                    ReturnKind::Unit
                } else {
                    scalar_type(rt, &generics).map_or(ReturnKind::Other, ReturnKind::Scalar)
                }
            }
            None => ReturnKind::Unit,
        };

        let name = match enclosing_impl(lines, start_idx) {
            Some(owner) => format!("{owner}::{name}"),
            None => name,
        };
        Some(FunctionInfo {
            name,
            params,
            return_kind,
        })
    }

    /// Where the contract method `method` is implemented: the `fn
    /// method(` line inside an `impl ... for Contract` block of one of
    /// `paths` (the contract's own sources, not the std library), rather
    /// than its prototype in the `abi` declaration.
    fn contract_method_decl(&mut self, paths: &[&Path], method: &str) -> Option<(PathBuf, u32)> {
        let needle = format!("fn {method}(");
        let mut prototype = None;
        for path in paths.iter().filter(|p| !is_stdlib_path(p)) {
            let Some(lines) = self.lines_for(path) else {
                continue;
            };
            for (idx, line) in lines.iter().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                let Some(at) = code.find(&needle) else {
                    continue;
                };
                if code[..at].chars().next_back().is_some_and(is_ident_char) {
                    continue;
                }
                let found = (path.to_path_buf(), idx as u32 + 1);
                if enclosing_impl(lines, idx)
                    .is_some_and(|owner| owner.starts_with("<Contract as "))
                {
                    return Some(found);
                }
                prototype.get_or_insert(found);
            }
        }
        prototype
    }

    fn info_for(
        &mut self,
        loc: Option<&SourceLoc>,
        call_site: Option<&str>,
        entry_index: usize,
    ) -> FunctionInfo {
        match loc {
            Some(loc) => self
                .declared_at(loc, call_site)
                .unwrap_or_else(|| FunctionInfo {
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

    /// [`Self::assignment_target_at`], with the stored scalar's type: the
    /// `let` annotation's width when it names one, else `u64` / `bool`.
    /// `None` when the annotation names an aggregate (`[u64; 4]`, a
    /// struct): a store on that line writes a field or an element, not the
    /// whole value.
    fn assignment_scalar_at(&mut self, loc: &SourceLoc) -> Option<(String, Scalar)> {
        let (name, is_bool) = self.assignment_target_at(loc)?;
        if is_bool {
            return Some((name, Scalar::Bool));
        }
        let lines = self.lines_for(&loc.path)?;
        let line = lines.get((loc.line as usize).checked_sub(1)?)?;
        let annotation = line
            .split('=')
            .next()
            .and_then(|lhs| lhs.split_once(':'))
            .map(|(_, ty)| ty);
        match annotation {
            Some(ty) => scalar_type(ty, &[]).map(|s| (name, s)),
            None => Some((name, Scalar::Int("u64"))),
        }
    }

    /// The identifier passed to the one `log(<ident>)` call on `line`.
    fn log_argument_at(&mut self, path: &Path, line: u32) -> Option<String> {
        let lines = self.lines_for(path)?;
        let text = lines.get((line as usize).checked_sub(1)?)?;
        let code = text.split("//").next().unwrap_or("");
        let mut found = None;
        for (i, _) in code.match_indices("log(") {
            if code[..i].chars().next_back().is_some_and(is_ident_char) {
                continue;
            }
            if found.is_some() {
                return None;
            }
            let arg = code[i + 4..].split(')').next()?.trim();
            found = Some(arg.to_string());
        }
        found.filter(|a| {
            !a.is_empty()
                && a.chars().all(is_ident_char)
                && !a.starts_with(|c: char| c.is_ascii_digit())
        })
    }
}

/// The most elements of a collection a trace value lists (the
/// type-representation guidelines' collection limit).
const MAX_ELEMENTS: usize = 100;
/// The most characters of a string a trace value holds.
const MAX_TEXT_CHARS: usize = 1000;

/// The first [`MAX_ELEMENTS`] of `items`, converted, and how many
/// further elements are left out.
fn elements_within_limit<T>(
    items: &[T],
    convert: impl FnMut(&T) -> ValueRecord,
) -> (Vec<ValueRecord>, usize) {
    let out = items.iter().take(MAX_ELEMENTS).map(convert).collect();
    (out, items.len().saturating_sub(MAX_ELEMENTS))
}

/// `elements`, followed by a marker when `left_out` elements are left out.
fn with_more_marker(
    writer: &mut NimTraceWriter,
    (mut elements, left_out): (Vec<ValueRecord>, usize),
) -> Vec<ValueRecord> {
    if left_out > 0 {
        elements.push(ValueRecord::Raw {
            r: format!("[... {left_out} more]"),
            type_id: TraceWriter::ensure_type_id(writer, TypeKind::Raw, "raw"),
        });
    }
    elements
}

/// `text`, cut to [`MAX_TEXT_CHARS`] characters and marked with `...` when
/// longer.
fn text_within_limit(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// Interns the trace types of decoded values.
struct ValueTypes {
    u8: codetracer_trace_types::TypeId,
}

impl ValueTypes {
    fn new(writer: &mut NimTraceWriter) -> Self {
        Self {
            u8: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u8"),
        }
    }

    fn scalar(&self, writer: &mut NimTraceWriter, scalar: Scalar, raw: u64) -> ValueRecord {
        match scalar {
            Scalar::Bool => ValueRecord::Bool {
                b: raw != 0,
                type_id: TraceWriter::ensure_type_id(writer, TypeKind::Bool, "bool"),
            },
            Scalar::Int(name) => {
                let type_id = TraceWriter::ensure_type_id(writer, TypeKind::Int, name);
                match i64::try_from(raw) {
                    Ok(i) => ValueRecord::Int { i, type_id },
                    // A u64 past i64::MAX is a BigInt, not a negative Int.
                    Err(_) => ValueRecord::BigInt {
                        b: raw.to_be_bytes().to_vec(),
                        negative: false,
                        type_id,
                    },
                }
            }
        }
    }

    /// A scalar of `scalar`'s width read from big-endian memory bytes.
    fn scalar_from_bytes(
        &self,
        writer: &mut NimTraceWriter,
        scalar: Scalar,
        bytes: &[u8],
    ) -> ValueRecord {
        let raw = bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
        self.scalar(writer, scalar, raw)
    }

    fn bytes(&self, bytes: &[u8]) -> Vec<ValueRecord> {
        bytes
            .iter()
            .map(|b| ValueRecord::Int {
                i: i64::from(*b),
                type_id: self.u8,
            })
            .collect()
    }

    /// The trace value of a decoded ABI value: structs, enums and tuples
    /// keep their shape; arrays, `Vec`s, `b256` and `Bytes` are sequences
    /// (only `Bytes` a slice); integers carry their width as their type.
    fn abi(&self, writer: &mut NimTraceWriter, value: &AbiValue) -> ValueRecord {
        fn ty(
            writer: &mut NimTraceWriter,
            kind: TypeKind,
            name: &str,
        ) -> codetracer_trace_types::TypeId {
            TraceWriter::ensure_type_id(writer, kind, name)
        }
        match value {
            AbiValue::Unit => ValueRecord::Tuple {
                elements: Vec::new(),
                type_id: ty(writer, TypeKind::Tuple, "()"),
            },
            AbiValue::Bool(b) => ValueRecord::Bool {
                b: *b,
                type_id: ty(writer, TypeKind::Bool, "bool"),
            },
            AbiValue::UInt { bits, value, wide } => {
                let type_id = ty(writer, TypeKind::Int, &format!("u{bits}"));
                match wide {
                    None if *value <= i64::MAX as u64 => ValueRecord::Int {
                        i: *value as i64,
                        type_id,
                    },
                    _ => {
                        let be = wide.clone().unwrap_or_else(|| value.to_be_bytes().to_vec());
                        let first = be.iter().position(|b| *b != 0).unwrap_or(be.len());
                        ValueRecord::BigInt {
                            b: be[first..].to_vec(),
                            negative: false,
                            type_id,
                        }
                    }
                }
            }
            AbiValue::B256(bytes) => ValueRecord::Sequence {
                elements: self.bytes(bytes),
                is_slice: false,
                type_id: ty(writer, TypeKind::Array, "b256"),
            },
            AbiValue::Str(t, text) => ValueRecord::String {
                text: text_within_limit(text),
                type_id: ty(writer, TypeKind::String, &t.name()),
            },
            AbiValue::Struct { ty: t, fields } => {
                let type_id = ty(writer, TypeKind::Struct, &t.name());
                ValueRecord::Struct {
                    field_values: fields.iter().map(|(_, v)| self.abi(writer, v)).collect(),
                    type_id,
                }
            }
            AbiValue::Enum {
                ty: t,
                variant,
                value,
            } => {
                let type_id = ty(writer, TypeKind::Variant, &t.name());
                ValueRecord::Variant {
                    discriminator: variant.clone(),
                    contents: Box::new(self.abi(writer, value)),
                    type_id,
                }
            }
            AbiValue::Tuple(t, items) => {
                let type_id = ty(writer, TypeKind::Tuple, &t.name());
                ValueRecord::Tuple {
                    elements: items.iter().map(|v| self.abi(writer, v)).collect(),
                    type_id,
                }
            }
            AbiValue::Array(t, items) | AbiValue::Vec(t, items) => {
                let kind = if matches!(value, AbiValue::Array(..)) {
                    TypeKind::Array
                } else {
                    TypeKind::Seq
                };
                let type_id = ty(writer, kind, &t.name());
                ValueRecord::Sequence {
                    elements: {
                        let limited = elements_within_limit(items, |v| self.abi(writer, v));
                        with_more_marker(writer, limited)
                    },
                    is_slice: false,
                    type_id,
                }
            }
            AbiValue::Bytes(t, bytes) => {
                let type_id = ty(writer, TypeKind::Slice, &t.name());
                ValueRecord::Sequence {
                    elements: {
                        let limited = elements_within_limit(bytes, |b| ValueRecord::Int {
                            i: i64::from(*b),
                            type_id: self.u8,
                        });
                        with_more_marker(writer, limited)
                    },
                    is_slice: true,
                    type_id,
                }
            }
        }
    }
}

/// A contract the recorded script calls: its code, deployed before the
/// script runs, and the forc build outputs that describe it.
pub struct RecordedContract {
    pub code: ContractCode,
    pub debug: ForcDebugInfo,
    pub abi: Option<AbiSchema>,
}

/// A contract call whose callee has not executed yet.
struct PendingContractCall {
    return_addr: u64,
    site: ContractCallSite,
}

/// What a `CALL` instruction's parameters say about the call.
#[derive(Debug, PartialEq)]
struct ContractCallSite {
    contract: ContractId,
    /// The method name the call encodes, when it is readable and has at most
    /// `MAX_METHOD_NAME_BYTES`.
    method: Option<String>,
    /// How a longer name is shown: its start and its length.
    long_name: Option<String>,
    /// The decoded arguments, or why they could not be decoded.
    args: std::result::Result<Vec<(String, AbiValue)>, String>,
}

impl ContractCallSite {
    /// The name of the call's frame.
    fn frame_name(&self) -> String {
        self.method
            .clone()
            .or_else(|| self.long_name.clone())
            .unwrap_or_else(|| format!("<call to {:#x}>", self.contract))
    }
}

/// The `configurable` constants of `abi`, decoded from `bytecode` (where
/// the SDKs write configured values), or why one cannot be: an indirect
/// one (a heap type) is not read.
fn configurable_values(
    abi: &AbiSchema,
    bytecode: &[u8],
) -> Vec<(String, std::result::Result<AbiValue, String>)> {
    abi.configurables
        .iter()
        .map(|c| {
            if c.indirect {
                return (
                    c.name.clone(),
                    Err(format!(
                        "configurable `{}` of type {} is stored indirectly, on the heap, \
                         and is not read",
                        c.name,
                        c.ty.name()
                    )),
                );
            }
            let value = bytecode
                .get(c.offset..)
                .and_then(|slot| decode_value_prefix(&c.ty, slot))
                .ok_or_else(|| {
                    format!(
                        "cannot decode configurable `{}` of type {} at offset {}",
                        c.name,
                        c.ty.name(),
                        c.offset
                    )
                });
            (c.name.clone(), value)
        })
        .collect()
}

/// The most bytes of a method name that is looked up. A call can give any
/// bytes as the name, and a longer one is not read in full.
const MAX_METHOD_NAME_BYTES: usize = 256;
/// The bytes of a longer name that are shown.
const LONG_NAME_SHOWN: usize = 64;

/// The start of a longer name as text, without a character that is cut off at
/// its end. `None` when it is no text a recording can hold.
fn long_name_start(bytes: &[u8]) -> Option<&str> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    (!text.contains('\0')).then_some(text)
}

/// The most argument bytes read for one contract call.
const MAX_CALL_ARGS_BYTES: u64 = 1 << 20;

/// Read the `CALL` parameters at `base` (contract id, then the two call
/// parameters): Sway's encoding-v1 `contract_call` passes the encoded
/// method name in the first and the encoded argument tuple in the second.
/// `sp` and `hp` are the caller's stack and heap pointers: the encoded
/// arguments sit on the stack (below `sp`) or on the heap (from `hp` to the
/// end of memory), and are read up to the end of that region.
/// `signature(contract, method)` is the method's ABI signature.
///
/// `None` only when the contract id itself is unreadable (the VM then
/// panics on the `CALL`).
fn read_contract_call<'a>(
    memory: &dyn Fn(u64, usize) -> Option<Vec<u8>>,
    base: u64,
    sp: u64,
    hp: u64,
    signature: impl Fn(&ContractId, &str) -> Option<&'a AbiSignature>,
) -> Option<ContractCallSite> {
    let word = |b: &[u8]| -> Option<u64> { Some(u64::from_be_bytes(b.try_into().ok()?)) };
    let contract = ContractId::from(<[u8; 32]>::try_from(memory(base, 32)?.as_slice()).ok()?);
    let params = memory(base + 32, 16);
    let name = params.as_ref().and_then(|p| {
        let method_ptr = word(&p[..8])?;
        let len = usize::try_from(word(&memory(method_ptr, 8)?)?).ok()?;
        Some((method_ptr.checked_add(8)?, len))
    });
    let method = name
        .filter(|(_, len)| *len <= MAX_METHOD_NAME_BYTES)
        .and_then(|(at, len)| String::from_utf8(memory(at, len)?).ok());
    // Parameters of another kind of call can give a length that no memory holds.
    let in_memory = |at: u64, len: usize| {
        at.checked_add(len as u64)
            .is_some_and(|end| end <= sp || (at >= hp && end <= VM_MAX_RAM))
    };
    let long_name = name
        .filter(|(at, len)| *len > MAX_METHOD_NAME_BYTES && in_memory(*at, *len))
        .and_then(|(at, len)| {
            let start = memory(at, LONG_NAME_SHOWN)?;
            Some(format!("{}... ({len} bytes)", long_name_start(&start)?))
        });
    let args = (|| {
        if long_name.is_some() {
            return Err(format!(
                "a method name of more than {MAX_METHOD_NAME_BYTES} bytes is not looked up"
            ));
        }
        let method = method.as_deref().ok_or("the method name is unreadable")?;
        let sig = signature(&contract, method)
            .ok_or_else(|| format!("no ABI signature for `{method}`"))?;
        if sig.inputs.is_empty() {
            return Ok(Vec::new());
        }
        let args_ptr = params
            .as_ref()
            .and_then(|p| word(&p[8..16]))
            .ok_or("the argument pointer is unreadable")?;
        let end = if args_ptr < sp {
            sp
        } else if args_ptr >= hp && args_ptr < VM_MAX_RAM {
            VM_MAX_RAM
        } else {
            return Err(format!(
                "the arguments at {args_ptr:#x} are outside the stack and the heap"
            ));
        };
        let window = (end - args_ptr).min(MAX_CALL_ARGS_BYTES);
        let bytes = memory(args_ptr, window as usize)
            .ok_or_else(|| format!("the arguments at {args_ptr:#x} are unreadable"))?;
        let tuple = AbiType::Tuple(sig.inputs.iter().map(|(_, t)| t.clone()).collect());
        match decode_value_prefix(&tuple, &bytes) {
            Some(AbiValue::Tuple(_, items)) => Ok(sig
                .inputs
                .iter()
                .map(|(name, _)| name.clone())
                .zip(items)
                .collect()),
            _ => Err(format!(
                "the {window} bytes at {args_ptr:#x} do not decode as {}",
                tuple.name()
            )),
        }
    })();
    Some(ContractCallSite {
        contract,
        method,
        long_name,
        args,
    })
}

impl FuelRecorder {
    /// Record `bytecode` at source level using forc's debug symbols.
    pub fn record_with_debug_info(&self, bytecode: Vec<u8>, debug: &ForcDebugInfo) -> Result<()> {
        self.record_with_contracts(bytecode, debug, &[])
    }

    /// Record a script that calls `contracts`, at source level: each
    /// contract is deployed first, and its steps are mapped with its own
    /// debug symbols. A call into a contract is a frame named after the
    /// ABI method it calls.
    pub fn record_with_contracts(
        &self,
        bytecode: Vec<u8>,
        debug: &ForcDebugInfo,
        contracts: &[RecordedContract],
    ) -> Result<()> {
        let by_id: HashMap<ContractId, &RecordedContract> =
            contracts.iter().map(|c| (c.code.id(), c)).collect();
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

        TraceWriter::ensure_type_id(&mut writer, TypeKind::Int, "u64");
        TraceWriter::ensure_type_id(&mut writer, TypeKind::Bool, "bool");
        let types = ValueTypes::new(&mut writer);

        // `configurable` constants, read from the bytecode the program runs
        // (where the SDKs write configured values).
        let mut configurables = self
            .abi
            .as_ref()
            .map(|abi| configurable_values(abi, &bytecode))
            .unwrap_or_default();

        let interp = FuelInterpreter::new(bytecode)?
            .with_contracts(contracts.iter().map(|c| c.code.clone()).collect());
        let mut names = FunctionNames::default();
        // The top-level frame ends when the script does.
        let mut top = Frame::new(u64::MAX, ReturnKind::Unit, false);
        top.last = Some((entry.path.clone(), entry.line));
        let mut frames: Vec<Frame> = vec![top];
        // Return address of a call whose callee has not executed yet.
        let mut pending_call: Option<u64> = None;
        let mut pending_contract_call: Option<PendingContractCall> = None;
        // Set when a contract executed `ret`/`retd`: its call has ended.
        let mut contract_returned = false;
        let mut prev_receipt_count = 0usize;

        // A predicate is verified rather than run as a script; its steps
        // come the same way.
        let predicate = self
            .abi
            .as_ref()
            .is_some_and(|abi| abi.program_type == "predicate");
        let mut on_step =
            |step: &crate::interpreter::StepState,
             memory: &dyn Fn(u64, usize) -> Option<Vec<u8>>| {
                let abs_pc = step.registers[RegId::PC.to_u8() as usize];
                let index = (step.pc / 4) as usize;

                for receipt in &step.receipts[prev_receipt_count..] {
                    self.emit_receipt(
                        &mut writer,
                        &types,
                        &mut names,
                        &mut frames,
                        &by_id,
                        receipt,
                    );
                }
                prev_receipt_count = step.receipts.len();

                // Returns: execution arrived back at an open frame's return
                // address, or a contract returned to its caller (closing every
                // frame it still had open).
                let mut unwinding = std::mem::take(&mut contract_returned)
                    && frames.iter().any(|f| f.contract_call);
                while frames.len() > 1
                    && (unwinding || frames.last().is_some_and(|f| f.return_addr == abs_pc))
                {
                    let popped = frames.pop().unwrap();
                    if popped.contract_call {
                        unwinding = false;
                    }
                    if !popped.hidden {
                        let ret_raw = step.registers[REG_RETV];
                        let ret_val = match (&popped.contract_return, popped.return_kind) {
                            (Some((id, output)), _) => {
                                contract_return_value(&step.receipts, id, output)
                                    .map(|v| types.abi(&mut writer, &v))
                                    .unwrap_or(NONE_VALUE)
                            }
                            (None, ReturnKind::Unit | ReturnKind::Other) => NONE_VALUE,
                            (None, ReturnKind::Scalar(s)) => types.scalar(&mut writer, s, ret_raw),
                        };
                        TraceWriter::register_return(&mut writer, ret_val);
                        if let Some(caller) = frames.last_mut() {
                            // The caller resumes: its next mapped instruction is a
                            // new step even on the line it left from.
                            caller.last = None;
                        }
                    }
                }

                // The script's own code, or a deployed contract's.
                let context_debug = if step.contract == ContractId::zeroed() {
                    Some(debug)
                } else {
                    by_id.get(&step.contract).map(|c| &c.debug)
                };
                let loc = context_debug.and_then(|d| d.lookup(index));

                // A contract call: this is the first instruction of the callee.
                // Every call opens a frame, decoded or not, so the callee's
                // return closes its own frame and not its caller's.
                if let Some(PendingContractCall { return_addr, site }) =
                    pending_contract_call.take()
                {
                    let decl = site.method.as_deref().and_then(|method| {
                        let contract = by_id.get(&site.contract)?;
                        names.contract_method_decl(&contract.debug.paths(), method)
                    });
                    let (decl_path, decl_line) =
                        decl.unwrap_or_else(|| (entry.path.clone(), entry.line));
                    let fn_id = TraceWriter::ensure_function_id(
                        &mut writer,
                        &site.frame_name(),
                        &decl_path,
                        Line(decl_line as i64),
                    );
                    // `arg` also makes each argument a variable of the
                    // callee's first step.
                    match &site.args {
                        Ok(args) => {
                            for (name, value) in args {
                                let val = types.abi(&mut writer, value);
                                writer.arg(name, val);
                            }
                        }
                        // Arguments that cannot be decoded are reported,
                        // not left out silently.
                        Err(reason) => {
                            let type_id =
                                TraceWriter::ensure_type_id(&mut writer, TypeKind::Error, "error");
                            writer.arg(
                                "<arguments>",
                                ValueRecord::Error {
                                    msg: reason.clone(),
                                    type_id,
                                },
                            );
                        }
                    }
                    TraceWriter::register_call(&mut writer, fn_id, vec![]);
                    let mut frame = Frame::new(return_addr, ReturnKind::Other, false);
                    frame.contract_call = true;
                    frame.contract_return = site.method.as_ref().and_then(|method| {
                        let sig = by_id
                            .get(&site.contract)?
                            .abi
                            .as_ref()?
                            .signatures
                            .get(method)?;
                        Some((site.contract, sig.output.clone()))
                    });
                    frames.push(frame);
                }

                // Calls: the previous instruction was a call, so this is the
                // callee's entry.
                if let Some(return_addr) = pending_call.take() {
                    let parent_hidden = frames.last().is_some_and(|f| f.hidden);
                    let callee_hidden =
                        parent_hidden || loc.is_some_and(|l| is_stdlib_path(&l.path));
                    if callee_hidden {
                        frames.push(Frame::new(return_addr, ReturnKind::Unit, true));
                    } else {
                        // The caller's last step is the line making the call.
                        let call_site =
                            frames
                                .last()
                                .and_then(|f| f.last.clone())
                                .and_then(|(path, line)| {
                                    names
                                        .lines_for(&path)?
                                        .get((line as usize).checked_sub(1)?)
                                        .cloned()
                                });
                        let info = names.info_for(loc, call_site.as_deref(), index);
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
                        for (k, (param_name, kind)) in
                            info.params.iter().take(MAX_REG_ARGS).enumerate()
                        {
                            let raw = step.registers[REG_ARG0 - k];
                            let val = match kind {
                                None => continue,
                                Some(ParamKind::Value(s)) => types.scalar(&mut writer, *s, raw),
                                Some(ParamKind::Ref {
                                    mutable,
                                    target,
                                    type_name,
                                }) => {
                                    let Some(bytes) = memory(raw, target.width()) else {
                                        continue;
                                    };
                                    let dereferenced =
                                        types.scalar_from_bytes(&mut writer, *target, &bytes);
                                    ValueRecord::Reference {
                                        dereferenced: Box::new(dereferenced),
                                        address: raw,
                                        mutable: *mutable,
                                        type_id: TraceWriter::ensure_type_id(
                                            &mut writer,
                                            TypeKind::Pointer,
                                            type_name,
                                        ),
                                    }
                                }
                            };
                            // Also a variable of the callee's first step.
                            writer.arg(param_name, val);
                        }
                        TraceWriter::register_call(&mut writer, fn_id, vec![]);
                        frames.push(Frame::new(return_addr, info.return_kind, false));
                    }
                }

                let top_return = frames.last().map(|f| f.return_addr).unwrap_or(u64::MAX);
                let leaves_frame = match &step.instruction {
                    // `ret` / `retd` end the script.
                    Some(Instruction::RET(_)) | Some(Instruction::RETD(_)) => {
                        contract_returned = step.contract != ContractId::zeroed();
                        true
                    }
                    Some(Instruction::CALL(call)) => {
                        let (params, ..) = call.unpack();
                        let base = step.registers[params.to_u8() as usize];
                        let site = read_contract_call(
                            memory,
                            base,
                            step.registers[RegId::SP.to_u8() as usize],
                            step.registers[RegId::HP.to_u8() as usize],
                            |id, method| by_id.get(id)?.abi.as_ref()?.signatures.get(method),
                        );
                        if let Some(site) = site {
                            pending_contract_call = Some(PendingContractCall {
                                return_addr: abs_pc + 4,
                                site,
                            });
                        }
                        false
                    }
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
                        frame.log_line = frame.last.clone();
                        for (name, value) in configurables.drain(..) {
                            let record = match value {
                                Ok(value) => types.abi(&mut writer, &value),
                                // One that cannot be read says why.
                                Err(msg) => ValueRecord::Error {
                                    msg,
                                    type_id: TraceWriter::ensure_type_id(
                                        &mut writer,
                                        TypeKind::Error,
                                        "error",
                                    ),
                                },
                            };
                            TraceWriter::register_variable_with_full_value(
                                &mut writer,
                                &name,
                                record,
                            );
                        }
                        // Locals written since their last report (through a
                        // reference, by a callee) show their new value.
                        for local in &mut frame.locals {
                            if let Some(now) = memory(local.addr, local.width)
                                && now != local.last
                            {
                                let value =
                                    types.scalar_from_bytes(&mut writer, local.scalar, &now);
                                TraceWriter::register_variable_with_full_value(
                                    &mut writer,
                                    &local.name,
                                    value,
                                );
                                local.last = now;
                            }
                        }
                    }

                    // Capture live Sway local variable stores (`SW` for u64 / `SB` for bool)
                    // whose debug span matches the start of a `let` or assignment statement.
                    let store: Option<(usize, u64, usize)> = match &step.instruction {
                        Some(Instruction::SW(sw)) => {
                            let (base, val_reg, imm) = sw.unpack();
                            let addr = step.registers[base.to_u8() as usize]
                                .wrapping_add(u64::from(imm) * 8);
                            Some((val_reg.to_u8() as usize, addr, 8))
                        }
                        Some(Instruction::SB(sb)) => {
                            let (base, val_reg, imm) = sb.unpack();
                            let addr =
                                step.registers[base.to_u8() as usize].wrapping_add(u64::from(imm));
                            Some((val_reg.to_u8() as usize, addr, 1))
                        }
                        _ => None,
                    };
                    if let Some((val_idx, addr, width)) = store
                        && let Some((var_name, scalar)) = names.assignment_scalar_at(loc)
                    {
                        let raw = step.registers[val_idx];
                        let val = types.scalar(&mut writer, scalar, raw);
                        TraceWriter::register_variable_with_full_value(&mut writer, &var_name, val);
                        // The stored bytes, as memory will hold them once the
                        // store executes.
                        let stored = raw.to_be_bytes()[8 - width..].to_vec();
                        let local = Local {
                            name: var_name,
                            addr,
                            width,
                            scalar,
                            last: stored,
                        };
                        match frame.locals.iter_mut().find(|l| l.name == local.name) {
                            Some(existing) => *existing = local,
                            None => frame.locals.push(local),
                        }
                    }
                }
            };
        let outcome = if predicate {
            interp.run_predicate_with_memory(&mut on_step)?
        } else {
            interp.run_with_memory(&mut on_step)?
        };

        for receipt in &outcome.final_receipts[prev_receipt_count..] {
            match receipt {
                // The script's own termination closes the top-level frame
                // below; `ScriptResult` repeats the outcome of the receipt
                // before it.
                Receipt::Return { .. }
                | Receipt::ReturnData { .. }
                | Receipt::ScriptResult { .. } => {}
                _ => self.emit_receipt(
                    &mut writer,
                    &types,
                    &mut names,
                    &mut frames,
                    &by_id,
                    receipt,
                ),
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

    /// Route a receipt to the event stream. A `LogData` receipt whose type
    /// the ABI's `loggedTypes` names is decoded: its io event renders the
    /// value, and when the visible frame's current line is `log(<name>)`
    /// the value is also recorded as the step variable `<name>` (forc's
    /// debug symbols name no variables, so a logged value is the trace's
    /// source of composite values).
    fn emit_receipt(
        &self,
        writer: &mut NimTraceWriter,
        types: &ValueTypes,
        names: &mut FunctionNames,
        frames: &mut [Frame],
        contracts: &HashMap<ContractId, &RecordedContract>,
        receipt: &Receipt,
    ) {
        let decoded = match receipt {
            Receipt::LogData {
                id,
                rb,
                data: Some(data),
                ..
            } => if *id == ContractId::zeroed() {
                self.abi.as_ref()
            } else {
                contracts.get(id).and_then(|c| c.abi.as_ref())
            }
            .and_then(|abi| abi.logged_types.get(rb))
            .and_then(|ty| Some((ty, decode_value(ty, data)?))),
            _ => None,
        };
        let Some((ty, value)) = decoded else {
            emit_receipt_special_event(writer, receipt);
            return;
        };
        emit_typed_log_data_event(writer, receipt, &ty.name(), &value.render());

        // The value is named after the `log(<name>)` line of the innermost
        // visible frame's latest step. Each step names one receipt at most:
        // a later `log` whose call the debug symbols leave unmapped would
        // otherwise take the name of the one before it.
        let Some(frame) = frames.iter_mut().rev().find(|f| !f.hidden) else {
            return;
        };
        let Some((path, line)) = frame.log_line.take() else {
            return;
        };
        if let Some(name) = names.log_argument_at(&path, line)
            && !frame.locals.iter().any(|l| l.name == name)
        {
            let record = types.abi(writer, &value);
            TraceWriter::register_variable_with_full_value(writer, &name, record);
        }
    }
}

/// The value contract `id` returned with: its latest `ReturnData` receipt
/// decoded as `output`, or its latest `Return` for a word-sized output.
fn contract_return_value(
    receipts: &[Receipt],
    id: &ContractId,
    output: &AbiType,
) -> Option<AbiValue> {
    receipts.iter().rev().find_map(|r| match r {
        Receipt::ReturnData {
            id: rid,
            data: Some(data),
            ..
        } if rid == id => decode_value(output, data),
        Receipt::Return { id: rid, val, .. } if rid == id => {
            decode_value(output, &val.to_be_bytes()[8 - output_width(output)?..])
        }
        _ => None,
    })
}

/// The byte width of a word-sized ABI type.
fn output_width(ty: &AbiType) -> Option<usize> {
    match ty {
        AbiType::Bool => Some(1),
        AbiType::UInt(bits @ (8 | 16 | 32 | 64)) => Some(usize::from(*bits) / 8),
        _ => None,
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

    /// A store on a `let` whose annotation names an aggregate (`[u64; 4]`,
    /// a struct) is a field or element store, not a scalar local.
    #[test]
    fn assignment_scalar_skips_aggregate_annotations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.sw");
        std::fs::write(
            &path,
            "fn main() {\n    let xs: [u64; 4] = [1, 2, 3, 4];\n    let p: Point = Point { x: 1, y: 2 };\n    let n: u32 = 5;\n    let m = 6;\n}\n",
        )
        .expect("write");
        let mut names = FunctionNames::default();
        let at = |line| SourceLoc {
            path: path.clone(),
            line,
            column: 5,
        };
        assert_eq!(names.assignment_scalar_at(&at(2)), None, "array");
        assert_eq!(names.assignment_scalar_at(&at(3)), None, "struct");
        assert_eq!(
            names.assignment_scalar_at(&at(4)),
            Some(("n".to_string(), Scalar::Int("u32")))
        );
        assert_eq!(
            names.assignment_scalar_at(&at(5)),
            Some(("m".to_string(), Scalar::Int("u64"))),
            "an unannotated store keeps the word-wide default"
        );
    }

    /// A generic parameter takes the type the call site instantiates it
    /// with; without a turbofish its register is not read.
    #[test]
    fn generic_params_take_the_call_sites_instantiation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.sw");
        std::fs::write(&path, "fn add<T>(a: T, b: T) -> T {\n    a + b\n}\n").expect("write");
        let mut names = FunctionNames::default();
        let decl = SourceLoc {
            path: path.clone(),
            line: 1,
            column: 1,
        };
        let u32_ = Some(ParamKind::Value(Scalar::Int("u32")));
        let info = names
            .declared_at(&decl, Some("    let small: u32 = add::<u32>(3, 4);"))
            .expect("function info");
        assert_eq!(
            info.params,
            vec![("a".to_string(), u32_.clone()), ("b".to_string(), u32_)]
        );
        assert_eq!(info.return_kind, ReturnKind::Scalar(Scalar::Int("u32")));

        let info = names
            .declared_at(&decl, Some("    let x = add(a, b);"))
            .expect("function info");
        assert_eq!(
            info.params,
            vec![("a".to_string(), None), ("b".to_string(), None)]
        );
        assert_eq!(info.return_kind, ReturnKind::Other);

        assert_eq!(
            turbofish_args("x = pair::<u8, Vec<u64>>(1, v);", "pair"),
            Some(vec!["u8".to_string(), "Vec<u64>".to_string()])
        );
        assert_eq!(turbofish_args("x = repair::<u8>(1);", "pair"), None);
    }

    /// A memory image whose stack ends at `sp` and whose heap starts at `hp`:
    /// a read that reaches into the unallocated gap between them fails, as
    /// it does in the VM.
    fn vm_memory(sp: u64, hp: u64, image: Vec<u8>) -> impl Fn(u64, usize) -> Option<Vec<u8>> {
        move |addr, len| {
            let end = addr.checked_add(len as u64)?;
            let readable = end <= sp || (addr >= hp && end <= VM_MAX_RAM);
            (readable && end <= image.len() as u64)
                .then(|| image[addr as usize..end as usize].to_vec())
        }
    }

    fn put(image: &mut [u8], at: u64, bytes: &[u8]) {
        image[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    }

    /// Arguments encoded on the stack, close below `sp`, are read up to
    /// `sp` (a fixed-size window would run into unallocated memory).
    #[test]
    fn contract_call_arguments_on_the_stack_are_decoded() {
        let (sp, hp) = (0x10000u64, 0x20000u64);
        let mut image = vec![0u8; sp as usize];
        let args_ptr = sp - 16;
        put(&mut image, 0x100, &[7; 32]);
        put(&mut image, 0x120, &0x200u64.to_be_bytes());
        put(&mut image, 0x128, &args_ptr.to_be_bytes());
        put(&mut image, 0x200, &3u64.to_be_bytes());
        put(&mut image, 0x208, b"add");
        put(&mut image, args_ptr, &20u64.to_be_bytes());
        put(&mut image, args_ptr + 8, &22u64.to_be_bytes());
        let memory = vm_memory(sp, hp, image);
        let sig = AbiSignature {
            inputs: vec![
                ("a".to_string(), AbiType::UInt(64)),
                ("b".to_string(), AbiType::UInt(64)),
            ],
            output: AbiType::UInt(64),
        };
        let site = read_contract_call(&memory, 0x100, sp, hp, |_, m| (m == "add").then_some(&sig))
            .expect("call site");
        assert_eq!(site.contract, ContractId::from([7; 32]));
        assert_eq!(site.method.as_deref(), Some("add"));
        let args = site.args.expect("arguments decode");
        assert_eq!(
            args.iter()
                .map(|(n, v)| (n.as_str(), v.render()))
                .collect::<Vec<_>>(),
            vec![("a", "20".to_string()), ("b", "22".to_string())]
        );
    }

    /// A configurable that cannot be decoded is kept, with the reason,
    /// rather than dropped.
    #[test]
    fn undecodable_configurables_are_reported() {
        let u64_id = "1506e6f44c1d6291cdf46395a8e573276a4fa79e8ace3fc891e092ef32d1b0a0";
        let json = format!(
            r#"{{"programType": "script", "concreteTypes": [{{"type": "u64", "concreteTypeId": "{u64_id}"}}],
               "metadataTypes": [], "functions": [], "loggedTypes": [],
               "configurables": [{{"name": "GOOD", "concreteTypeId": "{u64_id}", "offset": 0}},
                                 {{"name": "HEAP", "concreteTypeId": "{u64_id}", "offset": 0, "indirect": true}},
                                 {{"name": "ODD", "concreteTypeId": "dead", "offset": 0}},
                                 {{"name": "PAST", "concreteTypeId": "{u64_id}", "offset": 64}}]}}"#
        );
        let abi = AbiSchema::from_json(&json).expect("abi");
        let values = configurable_values(&abi, &7u64.to_be_bytes());
        let names: Vec<&str> = values.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["GOOD", "HEAP", "ODD", "PAST"]);
        assert_eq!(
            values[0].1.as_ref().map(AbiValue::render),
            Ok("7".to_string())
        );
        for (name, value) in &values[1..] {
            assert!(value.is_err(), "{name}: {value:?}");
        }
    }

    /// An argument pointer past the end of memory is reported, not
    /// computed with: the VM does not validate it.
    #[test]
    fn contract_call_argument_pointer_past_memory_is_reported() {
        let (sp, hp) = (0x10000u64, 0x20000u64);
        let mut image = vec![0u8; sp as usize];
        put(&mut image, 0x100, &[7; 32]);
        put(&mut image, 0x120, &0x200u64.to_be_bytes());
        put(&mut image, 0x128, &(VM_MAX_RAM + 8).to_be_bytes());
        put(&mut image, 0x200, &3u64.to_be_bytes());
        put(&mut image, 0x208, b"add");
        let memory = vm_memory(sp, hp, image);
        let sig = AbiSignature {
            inputs: vec![("a".to_string(), AbiType::UInt(64))],
            output: AbiType::UInt(64),
        };
        let site = read_contract_call(&memory, 0x100, sp, hp, |_, _| Some(&sig)).expect("site");
        assert!(site.args.is_err(), "{:?}", site.args);
    }

    /// A method without parameters has no arguments to read, wherever its
    /// argument pointer points.
    #[test]
    fn contract_call_without_parameters_reads_no_arguments() {
        let (sp, hp) = (0x10000u64, 0x20000u64);
        let mut image = vec![0u8; sp as usize];
        put(&mut image, 0x100, &[7; 32]);
        put(&mut image, 0x120, &0x200u64.to_be_bytes());
        put(&mut image, 0x128, &(sp + 8).to_be_bytes());
        put(&mut image, 0x200, &3u64.to_be_bytes());
        put(&mut image, 0x208, b"get");
        let memory = vm_memory(sp, hp, image);
        let sig = AbiSignature {
            inputs: Vec::new(),
            output: AbiType::UInt(64),
        };
        let site = read_contract_call(&memory, 0x100, sp, hp, |_, _| Some(&sig)).expect("site");
        assert_eq!(site.args, Ok(Vec::new()));
    }

    /// A call whose method name cannot be read still names its contract,
    /// and says why its arguments are missing.
    #[test]
    fn unreadable_contract_call_is_reported() {
        let (sp, hp) = (0x10000u64, 0x20000u64);
        let mut image = vec![0u8; sp as usize];
        put(&mut image, 0x100, &[9; 32]);
        put(&mut image, 0x120, &0x200u64.to_be_bytes());
        put(&mut image, 0x200, &2u64.to_be_bytes());
        put(&mut image, 0x208, &[0xff, 0xfe]);
        let memory = vm_memory(sp, hp, image);
        let site = read_contract_call(&memory, 0x100, sp, hp, |_, _| None).expect("call site");
        assert_eq!(site.contract, ContractId::from([9; 32]));
        assert_eq!(site.method, None);
        assert!(site.args.is_err(), "{:?}", site.args);
    }

    /// The call site of a call whose method name is `len` times the letter
    /// `a`, and the most bytes that were read from memory at once.
    fn call_named(len: usize) -> (ContractCallSite, usize) {
        let (sp, hp) = (0x10000u64, 0x20000u64);
        let mut image = vec![0u8; sp as usize];
        put(&mut image, 0x100, &[7; 32]);
        put(&mut image, 0x120, &0x200u64.to_be_bytes());
        put(&mut image, 0x200, &(len as u64).to_be_bytes());
        put(&mut image, 0x208, &vec![b'a'; len]);
        let memory = vm_memory(sp, hp, image);
        let most = std::cell::Cell::new(0);
        let counted = |addr: u64, len: usize| {
            most.set(most.get().max(len));
            memory(addr, len)
        };
        let site = read_contract_call(&counted, 0x100, sp, hp, |_, _| None).expect("call site");
        (site, most.get())
    }

    /// A name that is too long to be looked up is not read in full, and is not
    /// taken for a method.
    #[test]
    fn a_long_method_name_is_not_read_in_full() {
        let (site, most) = call_named(256);
        assert_eq!(site.method, Some("a".repeat(256)));
        assert_eq!(most, 256);

        let (site, most) = call_named(50_000);
        assert!(most <= 256, "{most} bytes read at once");
        assert_eq!(site.method, None);
        assert!(site.args.is_err(), "{:?}", site.args);
    }

    /// Such a name is shown by its start and its length, and the recording
    /// says why there are no arguments.
    #[test]
    fn a_long_method_name_is_shown_shortened() {
        let (longest, _) = call_named(MAX_METHOD_NAME_BYTES);
        assert_eq!(longest.long_name, None);
        assert_eq!(longest.frame_name(), "a".repeat(256));

        let (longer, _) = call_named(MAX_METHOD_NAME_BYTES + 1);
        assert_eq!(longer.method, None);
        let shown = format!("{}... (257 bytes)", "a".repeat(64));
        assert_eq!(longer.frame_name(), shown);
        let why = longer.args.expect_err("no arguments");
        assert!(why.contains("more than 256 bytes"), "{why}");
    }

    /// A length that reaches past the stack or the heap is no name's, and the
    /// call is shown by its contract, like every call without a readable name.
    #[test]
    fn a_name_longer_than_memory_is_no_name() {
        let (sp, hp) = (0x10000u64, VM_MAX_RAM - 0x1000);
        let to_stack_end = sp - 0x208;
        let to_heap_end = VM_MAX_RAM - (hp + 8);
        for (at, len, named) in [
            (0x200, to_stack_end, true),
            (0x200, to_stack_end + 1, false),
            (0x200, VM_MAX_RAM, false),
            (0x200, u64::MAX, false),
            (hp, to_heap_end, true),
            (hp, to_heap_end + 1, false),
        ] {
            let site = call_with_name(sp, hp, at, len, &[b'a'; 64]);
            assert_eq!(site.long_name.is_some(), named, "{len} at {at:#x}");
            if !named {
                is_shown_by_its_contract(&site);
            }
        }
    }

    /// A call whose method name lies at `at`: its length `len`, then `start`.
    fn call_with_name(sp: u64, hp: u64, at: u64, len: u64, start: &[u8]) -> ContractCallSite {
        let mut image = vec![0u8; VM_MAX_RAM as usize];
        put(&mut image, 0x100, &[7; 32]);
        put(&mut image, 0x120, &at.to_be_bytes());
        put(&mut image, at, &len.to_be_bytes());
        put(&mut image, at + 8, start);
        let memory = vm_memory(sp, hp, image);
        read_contract_call(&memory, 0x100, sp, hp, |_, _| None).expect("call site")
    }

    fn is_shown_by_its_contract(site: &ContractCallSite) {
        let contract = format!("<call to {:#x}>", ContractId::from([7; 32]));
        assert_eq!(site.frame_name(), contract);
        let why = site.args.as_ref().expect_err("no arguments");
        assert!(why.contains("unreadable"), "{why}");
    }

    /// A longer name whose start is no text is not shown, and the call is
    /// shown by its contract.
    #[test]
    fn a_call_with_a_long_name_that_is_no_text_is_shown_by_its_contract() {
        let (sp, hp) = (0x10000u64, 0x20000u64);
        for byte in [0xff, 0] {
            is_shown_by_its_contract(&call_with_name(sp, hp, 0x200, 300, &[byte; 64]));
        }
    }

    /// The start of a longer name is shown only when it is text. A character
    /// that is cut off at its end is left out.
    #[test]
    fn a_long_name_is_shown_when_it_is_text() {
        assert_eq!(long_name_start(b"name"), Some("name"));
        assert_eq!(long_name_start("na\u{e9}".as_bytes()), Some("na\u{e9}"));
        assert_eq!(long_name_start(b"na\xc3"), Some("na"));
        assert_eq!(long_name_start(b"n\xffame"), None);
        assert_eq!(long_name_start(b"n\0ame"), None);
    }

    /// A contract method is declared where the contract implements it, not
    /// where its `abi` block lists the prototype.
    #[test]
    fn contract_method_decl_is_the_impl() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.sw");
        std::fs::write(
            &path,
            "contract;\n\nabi Calculator {\n    fn add(a: u64, b: u64) -> u64;\n}\n\nimpl Calculator for Contract {\n    fn add(a: u64, b: u64) -> u64 {\n        a + b\n    }\n}\n",
        )
        .expect("write");
        let mut names = FunctionNames::default();
        assert_eq!(
            names.contract_method_decl(&[path.as_path()], "add"),
            Some((path.clone(), 8))
        );
        assert_eq!(names.contract_method_decl(&[path.as_path()], "sub"), None);
    }

    /// Collections past the limit list their first elements and say how
    /// many are left out; long strings are cut and marked.
    #[test]
    fn values_respect_the_collection_and_string_limits() {
        let int = |i: &usize| ValueRecord::Int {
            i: *i as i64,
            type_id: codetracer_trace_types::TypeId(0),
        };
        let small: Vec<usize> = (0..MAX_ELEMENTS).collect();
        let (out, left_out) = elements_within_limit(&small, int);
        assert_eq!((out.len(), left_out), (MAX_ELEMENTS, 0));
        let large: Vec<usize> = (0..MAX_ELEMENTS + 7).collect();
        let (out, left_out) = elements_within_limit(&large, int);
        assert_eq!((out.len(), left_out), (MAX_ELEMENTS, 7));
        assert_eq!(out[MAX_ELEMENTS - 1], int(&(MAX_ELEMENTS - 1)));

        let short = "é".repeat(MAX_TEXT_CHARS);
        assert_eq!(text_within_limit(&short), short);
        let long = "é".repeat(MAX_TEXT_CHARS + 1);
        assert_eq!(text_within_limit(&long), format!("{short}..."));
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
            .declared_at(
                &SourceLoc {
                    path: path.clone(),
                    line: 1,
                    column: 1,
                },
                None,
            )
            .expect("function info");
        assert_eq!(info.name, "compute");
        assert_eq!(
            info.params,
            vec![
                ("x".to_string(), Some(ParamKind::Value(Scalar::Int("u64")))),
                ("flag".to_string(), Some(ParamKind::Value(Scalar::Bool)))
            ]
        );
        assert_eq!(info.return_kind, ReturnKind::Scalar(Scalar::Bool));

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
