//! Sway ABI JSON decoder.
//!
//! Parses Sway ABI JSON files to extract function signatures and type
//! information. This is used by the variable tracker to enrich heuristic
//! variable names with actual parameter names from the ABI.

use eyre::Result;

/// Top-level Sway ABI JSON schema.
#[derive(Debug, Clone)]
pub struct AbiSchema {
    /// The type of program (e.g. "script", "contract", "predicate").
    pub program_type: String,
    /// Function definitions.
    pub functions: Vec<AbiFunction>,
    /// Type definitions (not directly used yet, but preserved).
    pub types: Vec<serde_json::Value>,
    /// The type of each `log()` call site, keyed by its log id (the `rb`
    /// register of the `LogData` receipt). Only the forc 0.70 (spec 1.x)
    /// ABI carries these.
    pub logged_types: std::collections::HashMap<u64, AbiType>,
    /// The program's `configurable` constants, in declaration order.
    pub configurables: Vec<AbiConfigurable>,
    /// Each function's typed signature, keyed by name. Only the forc 0.70
    /// (spec 1.x) ABI carries these.
    pub signatures: std::collections::HashMap<String, AbiSignature>,
}

/// A function's parameters and output, as decodable types.
#[derive(Debug, Clone)]
pub struct AbiSignature {
    /// `(name, type)` of each parameter, in order.
    pub inputs: Vec<(String, AbiType)>,
    /// The output type.
    pub output: AbiType,
}

/// A `configurable` constant of a Sway program.
#[derive(Debug, Clone)]
pub struct AbiConfigurable {
    /// Its name in the Sway source.
    pub name: String,
    /// Its type.
    pub ty: AbiType,
    /// Byte offset of its encoded value in the bytecode.
    pub offset: usize,
    /// Whether the slot holds a pointer to the value (dynamically sized
    /// types) rather than the value itself.
    pub indirect: bool,
}

/// A function defined in the ABI.
#[derive(Debug, Clone)]
pub struct AbiFunction {
    /// Function name.
    pub name: String,
    /// Input parameters.
    pub inputs: Vec<AbiParam>,
    /// Output type.
    pub output: Option<AbiParam>,
}

/// A parameter or output type in the ABI.
#[derive(Debug, Clone)]
pub struct AbiParam {
    /// Parameter name (empty string for outputs).
    pub name: String,
    /// Type name (e.g. "u64", "bool", "struct MyStruct").
    pub type_name: String,
}

impl AbiSchema {
    /// Parse an ABI schema from a JSON string.
    ///
    /// Accepts both the ABI JSON forc 0.70 writes (spec version 1.x, where
    /// parameter and output types are `concreteTypeId` references into
    /// `concreteTypes`) and the older shape in which each parameter and the
    /// output carry a `type` of their own (a type name, or an index into
    /// `types`). Either way, types resolve to their Sway spelling
    /// (e.g. `u64`, `struct Point`).
    pub fn from_json(json: &str) -> Result<Self> {
        let doc: serde_json::Value =
            serde_json::from_str(json).map_err(|e| eyre::eyre!("failed to parse ABI JSON: {e}"))?;
        let concrete: std::collections::HashMap<&str, &str> = doc["concreteTypes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t["concreteTypeId"].as_str()?, t["type"].as_str()?)))
            .collect();
        let indexed: std::collections::HashMap<u64, &str> = doc["types"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t["typeId"].as_u64()?, t["type"].as_str()?)))
            .collect();

        let type_name = |v: &serde_json::Value, what: &str| -> Result<String> {
            if let Some(id) = v.as_str().filter(|id| concrete.contains_key(id)) {
                return Ok(concrete[id].to_string());
            }
            if let Some(id) = v["concreteTypeId"].as_str() {
                return concrete
                    .get(id)
                    .map(|t| t.to_string())
                    .ok_or_else(|| eyre::eyre!("{what}: unknown concreteTypeId {id}"));
            }
            match &v["type"] {
                serde_json::Value::String(t) => Ok(t.clone()),
                serde_json::Value::Number(n) => n
                    .as_u64()
                    .and_then(|i| indexed.get(&i))
                    .map(|t| t.to_string())
                    .ok_or_else(|| eyre::eyre!("{what}: unknown type index {n}")),
                _ => Err(eyre::eyre!("{what}: no type in {v}")),
            }
        };

        let mut functions = Vec::new();
        for f in doc["functions"].as_array().into_iter().flatten() {
            let name = f["name"]
                .as_str()
                .ok_or_else(|| eyre::eyre!("failed to parse ABI JSON: function without a name"))?
                .to_string();
            let mut inputs = Vec::new();
            for input in f["inputs"].as_array().into_iter().flatten() {
                inputs.push(AbiParam {
                    name: input["name"].as_str().unwrap_or_default().to_string(),
                    type_name: type_name(input, &format!("input of `{name}`"))?,
                });
            }
            let output = match &f["output"] {
                serde_json::Value::Null => None,
                out => Some(AbiParam {
                    name: out["name"].as_str().unwrap_or_default().to_string(),
                    type_name: type_name(out, &format!("output of `{name}`"))?,
                }),
            };
            functions.push(AbiFunction {
                name,
                inputs,
                output,
            });
        }

        let resolver = TypeResolver::new(&doc);
        let mut logged_types = std::collections::HashMap::new();
        for logged in doc["loggedTypes"].as_array().into_iter().flatten() {
            let id = match &logged["logId"] {
                serde_json::Value::String(s) => s.parse::<u64>().ok(),
                serde_json::Value::Number(n) => n.as_u64(),
                _ => None,
            };
            if let (Some(id), Some(cid)) = (id, logged["concreteTypeId"].as_str()) {
                logged_types.insert(id, resolver.concrete_or_unsupported(cid));
            }
        }
        let mut signatures = std::collections::HashMap::new();
        for f in doc["functions"].as_array().into_iter().flatten() {
            let Some(name) = f["name"].as_str() else {
                continue;
            };
            let typed = |v: &serde_json::Value| -> Option<AbiType> {
                let id = v.as_str().or_else(|| v["concreteTypeId"].as_str())?;
                resolver.concrete_at(id, 0)
            };
            let inputs: Option<Vec<(String, AbiType)>> = f["inputs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|i| Some((i["name"].as_str()?.to_string(), typed(i)?)))
                .collect();
            if let (Some(inputs), Some(output)) = (inputs, typed(&f["output"])) {
                signatures.insert(name.to_string(), AbiSignature { inputs, output });
            }
        }
        let mut configurables = Vec::new();
        for c in doc["configurables"].as_array().into_iter().flatten() {
            let (Some(name), Some(cid), Some(offset)) = (
                c["name"].as_str(),
                c["concreteTypeId"].as_str(),
                c["offset"].as_u64(),
            ) else {
                continue;
            };
            configurables.push(AbiConfigurable {
                name: name.to_string(),
                ty: resolver.concrete_or_unsupported(cid),
                offset: offset as usize,
                indirect: c["indirect"].as_bool().unwrap_or(false),
            });
        }

        Ok(AbiSchema {
            signatures,
            logged_types,
            configurables,
            program_type: doc["programType"].as_str().unwrap_or_default().to_string(),
            functions,
            types: doc["types"]
                .as_array()
                .or_else(|| doc["concreteTypes"].as_array())
                .cloned()
                .unwrap_or_default(),
        })
    }

    /// Get the parameter names and types for a function.
    ///
    /// Returns a list of (name, type) pairs in parameter order.
    pub fn function_params(&self, fn_name: &str) -> Vec<(String, String)> {
        self.functions
            .iter()
            .find(|f| f.name == fn_name)
            .map(|f| {
                f.inputs
                    .iter()
                    .map(|p| (p.name.clone(), p.type_name.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Get all function names in the ABI.
    pub fn function_names(&self) -> Vec<&str> {
        self.functions.iter().map(|f| f.name.as_str()).collect()
    }

    /// Get the output type name for a function, if defined.
    ///
    /// Used by the recorder to drive ABI-aware output decoders — e.g.
    /// when `output.type` is `(u64, b256, bool)` the recorder emits a
    /// `ValueRecord::Tuple` step variable on every LOGD step; when it
    /// is `enum Outcome` the recorder emits a `ValueRecord::Variant`
    /// with the discriminator + decoded inner contents.  See
    /// `src/recorder.rs::record` for the dispatch logic and
    /// `tests/test_tracer.rs::test_tuple_decoding_test_via_ct_print_full`
    /// /
    /// `tests/test_tracer.rs::test_enum_tagged_union_test_via_ct_print_full`
    /// for the regression pins.
    pub fn function_output_type(&self, fn_name: &str) -> Option<&str> {
        self.functions
            .iter()
            .find(|f| f.name == fn_name)
            .and_then(|f| f.output.as_ref())
            .map(|o| o.type_name.as_str())
    }
}

// ---------------------------------------------------------------------------
// Typed values: ABI types and the encoding-v1 decoder
// ---------------------------------------------------------------------------

/// A Sway type, as the ABI describes it.
#[derive(Debug, Clone, PartialEq)]
pub enum AbiType {
    /// `()`.
    Unit,
    /// `bool`.
    Bool,
    /// `u8`, `u16`, `u32`, `u64` or `u256`, by bit width.
    UInt(u16),
    /// `b256`.
    B256,
    /// `str`: a string slice.
    Str,
    /// `str[N]`: a fixed-size string.
    StrArray(usize),
    /// A struct, with its Sway name (`struct Point`) and fields in order.
    Struct {
        name: String,
        fields: Vec<(String, AbiType)>,
    },
    /// An enum, with its Sway name and variants in declaration order (the
    /// discriminant is the variant's index).
    Enum {
        name: String,
        variants: Vec<(String, AbiType)>,
    },
    /// A tuple.
    Tuple(Vec<AbiType>),
    /// `[T; N]`.
    Array(Box<AbiType>, usize),
    /// `std::vec::Vec<T>`, with its Sway name.
    Vec { name: String, elem: Box<AbiType> },
    /// `std::bytes::Bytes` (and the other byte buffers encoded the same way:
    /// `std::string::String`, `raw_slice`), with its Sway name.
    Bytes { name: String },
    /// A type this decoder does not know how to read.
    Unsupported(String),
}

/// The most zero-sized values (`()`, an empty struct, an array of them)
/// one decoded value may hold, however they are nested.
const MAX_ZERO_SIZED_ELEMENTS: usize = 1 << 16;

impl AbiType {
    /// Whether a value of this type takes no bytes in the encoding.
    fn is_zero_sized(&self) -> bool {
        match self {
            AbiType::Unit => true,
            AbiType::Struct { fields, .. } => fields.iter().all(|(_, t)| t.is_zero_sized()),
            AbiType::Tuple(items) => items.iter().all(AbiType::is_zero_sized),
            AbiType::Array(elem, n) => *n == 0 || elem.is_zero_sized(),
            AbiType::StrArray(n) => *n == 0,
            _ => false,
        }
    }

    /// The type's Sway spelling, as the ABI writes it.
    pub fn name(&self) -> String {
        match self {
            AbiType::Unit => "()".into(),
            AbiType::Bool => "bool".into(),
            AbiType::UInt(bits) => format!("u{bits}"),
            AbiType::B256 => "b256".into(),
            AbiType::Str => "str".into(),
            AbiType::StrArray(n) => format!("str[{n}]"),
            AbiType::Struct { name, .. }
            | AbiType::Enum { name, .. }
            | AbiType::Vec { name, .. }
            | AbiType::Bytes { name } => name.clone(),
            AbiType::Tuple(items) => format!(
                "({})",
                items
                    .iter()
                    .map(AbiType::name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            AbiType::Array(elem, n) => format!("[{}; {n}]", elem.name()),
            AbiType::Unsupported(name) => name.clone(),
        }
    }
}

/// A decoded Sway value.
#[derive(Debug, Clone, PartialEq)]
pub enum AbiValue {
    Unit,
    Bool(bool),
    /// An unsigned integer of `bits` width; `u256` keeps its 32 big-endian
    /// bytes in `wide`.
    UInt {
        bits: u16,
        value: u64,
        wide: Option<Vec<u8>>,
    },
    B256([u8; 32]),
    /// `str` or `str[N]`.
    Str(AbiType, String),
    Struct {
        ty: AbiType,
        fields: Vec<(String, AbiValue)>,
    },
    Enum {
        ty: AbiType,
        variant: String,
        value: Box<AbiValue>,
    },
    Tuple(AbiType, Vec<AbiValue>),
    Array(AbiType, Vec<AbiValue>),
    Vec(AbiType, Vec<AbiValue>),
    Bytes(AbiType, Vec<u8>),
}

/// Last path segment of a Sway type name, without `struct `/`enum ` and
/// generic arguments: `enum std::option::Option<u64>` -> `Option`.
fn short_name(name: &str) -> &str {
    let name = name
        .trim_start_matches("struct ")
        .trim_start_matches("enum ");
    let name = name.split('<').next().unwrap_or(name);
    name.rsplit("::").next().unwrap_or(name)
}

impl AbiValue {
    /// The value in Sway literal syntax: `Point { x: 1, y: 2 }`,
    /// `Option::Some(42)`, `"text"`, `0x0102...`, `[1, 2]`, `(1, true)`.
    pub fn render(&self) -> String {
        let hex = |b: &[u8]| -> String { b.iter().map(|b| format!("{b:02x}")).collect() };
        let list = |items: &[AbiValue]| -> String {
            items
                .iter()
                .map(AbiValue::render)
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            AbiValue::Unit => "()".into(),
            AbiValue::Bool(b) => b.to_string(),
            AbiValue::UInt { value, wide, .. } => match wide {
                Some(bytes) => format!("0x{}", hex(bytes)),
                None => value.to_string(),
            },
            AbiValue::B256(bytes) => format!("0x{}", hex(bytes)),
            AbiValue::Str(_, s) => format!("{s:?}"),
            AbiValue::Struct { ty, fields } => {
                let body = fields
                    .iter()
                    .map(|(n, v)| format!("{n}: {}", v.render()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{} {{ {body} }}", short_name(&ty.name()))
            }
            AbiValue::Enum { ty, variant, value } => {
                let prefix = format!("{}::{variant}", short_name(&ty.name()));
                match value.as_ref() {
                    AbiValue::Unit => prefix,
                    v => format!("{prefix}({})", v.render()),
                }
            }
            AbiValue::Tuple(_, items) => format!("({})", list(items)),
            AbiValue::Array(_, items) | AbiValue::Vec(_, items) => format!("[{}]", list(items)),
            AbiValue::Bytes(_, bytes) => format!("0x{}", hex(bytes)),
        }
    }
}

/// Reads values in the ABI's encoding version 1: integers big-endian at
/// their own width, `bool` one byte, `b256` 32 bytes, `str` / `Vec` /
/// `Bytes` a u64 length then the items, enums a u64 discriminant then the
/// variant's value, structs / tuples / arrays their items in order.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// Zero-sized elements this value may still decode (see
    /// [`MAX_ZERO_SIZED_ELEMENTS`]).
    zero_sized_left: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            zero_sized_left: MAX_ZERO_SIZED_ELEMENTS,
        }
    }
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let out = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(out)
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }

    fn len(&mut self) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        // A length can never exceed what is left to read.
        (n <= self.bytes.len() - self.pos).then_some(n)
    }

    fn value(&mut self, ty: &AbiType) -> Option<AbiValue> {
        // Every zero-sized value decoded, however deeply nested, is charged
        // to the value's budget: it takes no input bytes to bound it.
        if ty.is_zero_sized() {
            self.zero_sized_left = self.zero_sized_left.checked_sub(1)?;
        }
        Some(match ty {
            AbiType::Unit => AbiValue::Unit,
            AbiType::Bool => match self.take(1)?[0] {
                0 => AbiValue::Bool(false),
                1 => AbiValue::Bool(true),
                _ => return None,
            },
            AbiType::UInt(256) => {
                let bytes = self.take(32)?.to_vec();
                let low = u64::from_be_bytes(bytes[24..].try_into().ok()?);
                AbiValue::UInt {
                    bits: 256,
                    value: low,
                    wide: Some(bytes),
                }
            }
            AbiType::UInt(bits) => {
                let n = usize::from(*bits / 8);
                let value = self
                    .take(n)?
                    .iter()
                    .fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
                AbiValue::UInt {
                    bits: *bits,
                    value,
                    wide: None,
                }
            }
            AbiType::B256 => AbiValue::B256(self.take(32)?.try_into().ok()?),
            AbiType::Str => {
                let n = self.len()?;
                AbiValue::Str(
                    ty.clone(),
                    String::from_utf8_lossy(self.take(n)?).into_owned(),
                )
            }
            AbiType::StrArray(n) => AbiValue::Str(
                ty.clone(),
                String::from_utf8_lossy(self.take(*n)?).into_owned(),
            ),
            AbiType::Struct { fields, .. } => AbiValue::Struct {
                ty: ty.clone(),
                fields: fields
                    .iter()
                    .map(|(name, t)| Some((name.clone(), self.value(t)?)))
                    .collect::<Option<_>>()?,
            },
            AbiType::Enum { variants, .. } => {
                let index = usize::try_from(self.u64()?).ok()?;
                let (variant, inner) = variants.get(index)?;
                AbiValue::Enum {
                    ty: ty.clone(),
                    variant: variant.clone(),
                    value: Box::new(self.value(inner)?),
                }
            }
            AbiType::Tuple(items) => AbiValue::Tuple(
                ty.clone(),
                items.iter().map(|t| self.value(t)).collect::<Option<_>>()?,
            ),
            AbiType::Array(elem, n) => AbiValue::Array(
                ty.clone(),
                (0..*n).map(|_| self.value(elem)).collect::<Option<_>>()?,
            ),
            AbiType::Vec { elem, .. } => {
                let n = usize::try_from(self.u64()?).ok()?;
                // Each element takes at least one byte, except a zero-sized
                // one: those are charged to the value's budget as they are
                // decoded, which no real value exhausts, so a corrupt length
                // (or nested zero-sized values) cannot run the decoder out
                // of memory. Reject a length past it before decoding any.
                let bound = if elem.is_zero_sized() {
                    self.zero_sized_left
                } else {
                    self.bytes.len() - self.pos
                };
                if n > bound {
                    return None;
                }
                AbiValue::Vec(
                    ty.clone(),
                    (0..n).map(|_| self.value(elem)).collect::<Option<_>>()?,
                )
            }
            AbiType::Bytes { .. } => {
                let n = self.len()?;
                AbiValue::Bytes(ty.clone(), self.take(n)?.to_vec())
            }
            AbiType::Unsupported(_) => return None,
        })
    }
}

/// Decode `bytes`, which must hold exactly one value of `ty` in the ABI's
/// encoding version 1. `None` when they do not.
pub fn decode_value(ty: &AbiType, bytes: &[u8]) -> Option<AbiValue> {
    let mut reader = Reader::new(bytes);
    let value = reader.value(ty)?;
    (reader.pos == bytes.len()).then_some(value)
}

/// Decode a value of `ty` from the start of `bytes`, ignoring what follows
/// it (a configurable's slot in the bytecode is followed by the next one).
pub fn decode_value_prefix(ty: &AbiType, bytes: &[u8]) -> Option<AbiValue> {
    Reader::new(bytes).value(ty)
}

/// Resolves the spec-1.x ABI's `concreteTypes` / `metadataTypes` into
/// [`AbiType`] trees.
struct TypeResolver<'a> {
    concrete: std::collections::HashMap<&'a str, &'a serde_json::Value>,
    metadata: std::collections::HashMap<u64, &'a serde_json::Value>,
}

/// Generic parameter (metadata id) -> its concrete type.
type Substitution = std::collections::HashMap<u64, AbiType>;

/// The deepest nesting the resolver follows; ABI type graphs are acyclic,
/// this only bounds a malformed file.
const MAX_TYPE_DEPTH: usize = 32;

impl<'a> TypeResolver<'a> {
    fn new(doc: &'a serde_json::Value) -> Self {
        Self {
            concrete: doc["concreteTypes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| Some((t["concreteTypeId"].as_str()?, t)))
                .collect(),
            metadata: doc["metadataTypes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| Some((t["metadataTypeId"].as_u64()?, t)))
                .collect(),
        }
    }

    /// [`Self::concrete`], or [`AbiType::Unsupported`] naming why not: one
    /// logged type or configurable the decoder cannot read must not cost
    /// the recording the rest of the ABI.
    fn concrete_or_unsupported(&self, id: &str) -> AbiType {
        self.concrete(id)
            .unwrap_or_else(|e| AbiType::Unsupported(format!("<{e}>")))
    }

    fn concrete(&self, id: &str) -> Result<AbiType> {
        self.concrete_at(id, 0)
            .ok_or_else(|| eyre::eyre!("failed to parse ABI JSON: cannot resolve type {id}"))
    }

    fn concrete_at(&self, id: &str, depth: usize) -> Option<AbiType> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        let entry = self.concrete.get(id)?;
        let name = entry["type"].as_str()?;
        let Some(meta_id) = entry["metadataTypeId"].as_u64() else {
            return Some(primitive(name));
        };
        let meta = self.metadata.get(&meta_id)?;
        let mut subst = Substitution::new();
        let params = meta["typeParameters"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let args = entry["typeArguments"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for (param, arg) in params.iter().zip(&args) {
            subst.insert(param.as_u64()?, self.concrete_at(arg.as_str()?, depth + 1)?);
        }
        self.build(name, meta, &subst, depth)
    }

    /// The type a component's `typeId` (a concrete id string, or a
    /// metadata id with optional `typeArguments`) names.
    fn component(
        &self,
        c: &serde_json::Value,
        subst: &Substitution,
        depth: usize,
    ) -> Option<AbiType> {
        if depth > MAX_TYPE_DEPTH {
            return None;
        }
        if let Some(id) = c["typeId"].as_str() {
            return self.concrete_at(id, depth + 1);
        }
        let meta_id = c["typeId"].as_u64()?;
        if let Some(t) = subst.get(&meta_id) {
            return Some(t.clone());
        }
        let meta = self.metadata.get(&meta_id)?;
        let mut inner = Substitution::new();
        let params = meta["typeParameters"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let args = c["typeArguments"].as_array().cloned().unwrap_or_default();
        for (param, arg) in params.iter().zip(&args) {
            inner.insert(param.as_u64()?, self.component(arg, subst, depth + 1)?);
        }
        let name = meta["type"].as_str()?;
        let mut ty = self.build(name, meta, &inner, depth)?;
        // A generic struct/enum reached through a component is named with
        // its arguments, as concrete types are.
        if !params.is_empty() {
            let args: Vec<String> = params
                .iter()
                .filter_map(|p| inner.get(&p.as_u64()?).map(AbiType::name))
                .collect();
            let full = format!("{name}<{}>", args.join(","));
            match &mut ty {
                AbiType::Struct { name, .. }
                | AbiType::Enum { name, .. }
                | AbiType::Vec { name, .. }
                | AbiType::Bytes { name } => *name = full,
                _ => {}
            }
        }
        Some(ty)
    }

    fn build(
        &self,
        name: &str,
        meta: &serde_json::Value,
        subst: &Substitution,
        depth: usize,
    ) -> Option<AbiType> {
        let components: Vec<(String, AbiType)> = meta["components"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                Some((
                    c["name"].as_str().unwrap_or_default().to_string(),
                    self.component(c, subst, depth + 1)?,
                ))
            })
            .collect::<Option<_>>()?;
        let meta_name = meta["type"].as_str().unwrap_or(name);
        Some(if meta_name == "()" {
            AbiType::Unit
        } else if meta_name.starts_with("struct std::vec::Vec") {
            let elem = meta["typeParameters"]
                .as_array()
                .and_then(|p| p.first()?.as_u64())
                .and_then(|p| subst.get(&p).cloned())?;
            AbiType::Vec {
                name: name.to_string(),
                elem: Box::new(elem),
            }
        } else if meta_name == "struct std::bytes::Bytes"
            || meta_name == "struct std::string::String"
        {
            AbiType::Bytes {
                name: name.to_string(),
            }
        } else if meta_name.starts_with("struct ") {
            AbiType::Struct {
                name: name.to_string(),
                fields: components,
            }
        } else if meta_name.starts_with("enum ") {
            AbiType::Enum {
                name: name.to_string(),
                variants: components,
            }
        } else if meta_name.starts_with('(') {
            AbiType::Tuple(components.into_iter().map(|(_, t)| t).collect())
        } else if let Some(rest) = meta_name.strip_prefix("[_; ") {
            let n = rest.trim_end_matches(']').trim().parse().ok()?;
            let (_, elem) = components.into_iter().next()?;
            AbiType::Array(Box::new(elem), n)
        } else {
            primitive(meta_name)
        })
    }
}

/// A type with no components.
fn primitive(name: &str) -> AbiType {
    match name {
        "()" => AbiType::Unit,
        "bool" => AbiType::Bool,
        "u8" => AbiType::UInt(8),
        "u16" => AbiType::UInt(16),
        "u32" => AbiType::UInt(32),
        "u64" => AbiType::UInt(64),
        "u256" => AbiType::UInt(256),
        "b256" => AbiType::B256,
        "str" => AbiType::Str,
        "raw untyped slice" => AbiType::Bytes {
            name: name.to_string(),
        },
        other => other
            .strip_prefix("str[")
            .and_then(|n| n.strip_suffix(']'))
            .and_then(|n| n.parse().ok())
            .map(AbiType::StrArray)
            .unwrap_or_else(|| AbiType::Unsupported(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ABI JSON forc 0.70.3 writes for a script `fn main(x: u64) -> u64`.
    const FORC_0_70_ABI: &str = r#"{
      "programType": "script",
      "specVersion": "1.2",
      "encodingVersion": "1",
      "concreteTypes": [
        {"type": "()", "concreteTypeId": "2e38e77b22c314a449e91fafed92a43826ac6aa403ae6a8acb6cf58239fbaf5d"},
        {"type": "u64", "concreteTypeId": "1506e6f44c1d6291cdf46395a8e573276a4fa79e8ace3fc891e092ef32d1b0a0"}
      ],
      "metadataTypes": [],
      "functions": [
        {"name": "main",
         "inputs": [{"name": "x", "concreteTypeId": "1506e6f44c1d6291cdf46395a8e573276a4fa79e8ace3fc891e092ef32d1b0a0"}],
         "output": "1506e6f44c1d6291cdf46395a8e573276a4fa79e8ace3fc891e092ef32d1b0a0",
         "attributes": null}
      ],
      "loggedTypes": [],
      "messagesTypes": [],
      "configurables": []
    }"#;

    #[test]
    fn parses_forc_0_70_abi() {
        let abi = AbiSchema::from_json(FORC_0_70_ABI).expect("forc 0.70 ABI parses");
        assert_eq!(abi.program_type, "script");
        assert_eq!(abi.function_names(), vec!["main"]);
        assert_eq!(
            abi.function_params("main"),
            vec![("x".to_string(), "u64".to_string())]
        );
        assert_eq!(abi.function_output_type("main"), Some("u64"));
    }

    #[test]
    fn parses_type_name_abi() {
        let json = r#"{"programType": "script", "functions": [{"name": "main",
            "inputs": [{"name": "a", "type": "u64"}], "output": {"name": "", "type": "(u64, b256, bool)"}}]}"#;
        let abi = AbiSchema::from_json(json).unwrap();
        assert_eq!(
            abi.function_params("main"),
            vec![("a".to_string(), "u64".to_string())]
        );
        assert_eq!(abi.function_output_type("main"), Some("(u64, b256, bool)"));
    }

    #[test]
    fn parses_type_index_abi() {
        let json = r#"{"types": [{"typeId": 0, "type": "bool"}, {"typeId": 1, "type": "u64"}],
            "functions": [{"name": "main", "inputs": [{"name": "n", "type": 1}], "output": {"name": "", "type": 0}}]}"#;
        let abi = AbiSchema::from_json(json).unwrap();
        assert_eq!(
            abi.function_params("main"),
            vec![("n".to_string(), "u64".to_string())]
        );
        assert_eq!(abi.function_output_type("main"), Some("bool"));
    }

    #[test]
    fn rejects_unknown_type_reference() {
        let json = r#"{"concreteTypes": [], "functions": [{"name": "main", "inputs": [],
            "output": {"concreteTypeId": "dead"}}]}"#;
        assert!(AbiSchema::from_json(json).is_err());
    }

    fn word(n: u64) -> Vec<u8> {
        n.to_be_bytes().to_vec()
    }

    /// One logged type or configurable the decoder cannot resolve must not
    /// cost the recording the rest of the ABI: it decodes as unsupported.
    #[test]
    fn unresolvable_logged_and_configurable_types_are_unsupported() {
        let u64_id = "1506e6f44c1d6291cdf46395a8e573276a4fa79e8ace3fc891e092ef32d1b0a0";
        let json = FORC_0_70_ABI
            .replace(
                r#""loggedTypes": []"#,
                &format!(
                    r#""loggedTypes": [{{"logId": "1", "concreteTypeId": "dead"}},
                                       {{"logId": "2", "concreteTypeId": "{u64_id}"}}]"#
                ),
            )
            .replace(
                r#""configurables": []"#,
                r#""configurables": [{"name": "X", "concreteTypeId": "dead", "offset": 8}]"#,
            );
        let abi = AbiSchema::from_json(&json).expect("the rest of the ABI still loads");
        assert!(
            matches!(abi.logged_types[&1], AbiType::Unsupported(_)),
            "{:?}",
            abi.logged_types[&1]
        );
        assert_eq!(abi.logged_types[&2], AbiType::UInt(64));
        assert_eq!(abi.configurables.len(), 1);
        assert!(matches!(abi.configurables[0].ty, AbiType::Unsupported(_)));
        assert_eq!(abi.function_names(), vec!["main"]);
    }

    /// A `Vec` of zero-sized elements takes no bytes per element, so its
    /// length is not bounded by the input: an absurd one is rejected
    /// instead of being materialised.
    #[test]
    fn zero_sized_vec_length_is_bounded() {
        let ty = AbiType::Vec {
            name: "struct std::vec::Vec<()>".into(),
            elem: Box::new(AbiType::Unit),
        };
        assert_eq!(decode_value(&ty, &word(1 << 40)), None);
        let small = decode_value(&ty, &word(3)).expect("a short Vec<()> decodes");
        assert!(matches!(&small, AbiValue::Vec(_, items) if items.len() == 3));
    }

    /// The zero-sized element bound holds for one whole value, not per
    /// vector: nested vectors cannot multiply it.
    #[test]
    fn zero_sized_elements_are_bounded_across_a_value() {
        let inner = AbiType::Vec {
            name: "struct std::vec::Vec<()>".into(),
            elem: Box::new(AbiType::Unit),
        };
        let outer = AbiType::Vec {
            name: "struct std::vec::Vec<std::vec::Vec<()>>".into(),
            elem: Box::new(inner),
        };
        let encode = |outer_len: u64, inner_len: u64| -> Vec<u8> {
            let mut bytes = word(outer_len);
            for _ in 0..outer_len {
                bytes.extend(word(inner_len));
            }
            bytes
        };
        assert!(
            decode_value(&outer, &encode(3, 40_000)).is_none(),
            "120000 zero-sized elements in one value"
        );
        assert!(decode_value(&outer, &encode(3, 4)).is_some());

        // Each element may itself be many zero-sized values.
        let arrays = AbiType::Vec {
            name: "struct std::vec::Vec<[(); 50000]>".into(),
            elem: Box::new(AbiType::Array(Box::new(AbiType::Unit), 50_000)),
        };
        assert!(
            decode_value(&arrays, &word(3)).is_none(),
            "150000 zero-sized values in one value"
        );
    }

    fn outcome() -> AbiType {
        AbiType::Enum {
            name: "enum Outcome".into(),
            variants: vec![
                ("Success".into(), AbiType::UInt(64)),
                ("Failure".into(), AbiType::StrArray(8)),
                ("Skipped".into(), AbiType::Unit),
            ],
        }
    }

    /// Encoding v1: an enum is a u64 discriminant (the variant's index)
    /// followed by its payload; a unit variant has none.
    #[test]
    fn decodes_enum_variants_by_index() {
        let bytes = [word(0), word(42)].concat();
        let v = decode_value(&outcome(), &bytes).expect("Success decodes");
        assert_eq!(v.render(), "Outcome::Success(42)");

        let bytes = [word(1), b"FAILED!!".to_vec()].concat();
        let v = decode_value(&outcome(), &bytes).expect("Failure decodes");
        assert_eq!(v.render(), "Outcome::Failure(\"FAILED!!\")");

        let v = decode_value(&outcome(), &word(2)).expect("Skipped decodes");
        assert_eq!(v.render(), "Outcome::Skipped");

        assert!(decode_value(&outcome(), &word(3)).is_none(), "no variant 3");
    }

    /// Integers are big-endian at their own width; `str` and `Vec` carry a
    /// u64 length; structs, tuples and arrays concatenate their parts.
    #[test]
    fn decodes_widths_lengths_and_aggregates() {
        let point = AbiType::Struct {
            name: "struct Point".into(),
            fields: vec![
                ("x".into(), AbiType::UInt(8)),
                ("y".into(), AbiType::UInt(32)),
            ],
        };
        let v = decode_value(&point, &[3, 0, 0, 1, 0]).expect("Point decodes");
        assert_eq!(v.render(), "Point { x: 3, y: 256 }");

        let ty = AbiType::Tuple(vec![AbiType::Str, AbiType::Bool]);
        let bytes = [word(4), b"boom".to_vec(), vec![1]].concat();
        let v = decode_value(&ty, &bytes).expect("(str, bool) decodes");
        assert_eq!(v.render(), "(\"boom\", true)");

        let ty = AbiType::Vec {
            name: "struct std::vec::Vec<u16>".into(),
            elem: Box::new(AbiType::UInt(16)),
        };
        let bytes = [word(2), vec![0, 7, 1, 0]].concat();
        assert_eq!(
            decode_value(&ty, &bytes).expect("Vec decodes").render(),
            "[7, 256]"
        );

        let ty = AbiType::Array(Box::new(AbiType::UInt(64)), 2);
        let bytes = [word(5), word(6)].concat();
        assert_eq!(
            decode_value(&ty, &bytes).expect("array decodes").render(),
            "[5, 6]"
        );
    }

    /// `decode_value` wants the bytes to hold exactly one value;
    /// `decode_value_prefix` reads one from the front.
    #[test]
    fn exact_and_prefix_decoding() {
        let bytes = [word(9), vec![0xff]].concat();
        assert!(decode_value(&AbiType::UInt(64), &bytes).is_none());
        let v = decode_value_prefix(&AbiType::UInt(64), &bytes).expect("prefix decodes");
        assert_eq!(v.render(), "9");
        assert!(
            decode_value(&AbiType::UInt(64), &bytes[..7]).is_none(),
            "short input"
        );
    }
}
