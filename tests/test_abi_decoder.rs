//! Behaviour of the Sway ABI JSON parser and the encoding-v1 value decoder.
//!
//! The ABI fixtures below follow the spec-1.x shape forc 0.70 writes:
//! parameter and output types are `concreteTypeId` references into
//! `concreteTypes`, and generic or aggregate types are described in
//! `metadataTypes`. Each test states the behaviour it pins.

use codetracer_fuel_recorder::abi_decoder::{
    AbiSchema, AbiType, AbiValue, decode_value, decode_value_prefix,
};
use serde_json::{Value, json};

const UNIT: &str = "2e38e77b22c314a449e91fafed92a43826ac6aa403ae6a8acb6cf58239fbaf5d";
const U64: &str = "1506e6f44c1d6291cdf46395a8e573276a4fa79e8ace3fc891e092ef32d1b0a0";
const BOOL: &str = "b760f44fa5965c2474a3b471467a22c43185152129295af588b022ae50b50903";

fn word(n: u64) -> Vec<u8> {
    n.to_be_bytes().to_vec()
}

/// A spec-1.x script ABI with the given extra concrete and metadata types,
/// `main`'s inputs and output, and the remaining top-level sections.
fn abi(
    concrete: Vec<Value>,
    metadata: Vec<Value>,
    inputs: Value,
    output: &str,
    extra: Value,
) -> AbiSchema {
    let mut concrete_types = vec![
        json!({"type": "()", "concreteTypeId": UNIT}),
        json!({"type": "u64", "concreteTypeId": U64}),
        json!({"type": "bool", "concreteTypeId": BOOL}),
    ];
    concrete_types.extend(concrete);
    let mut doc = json!({
        "programType": "script",
        "specVersion": "1.2",
        "encodingVersion": "1",
        "concreteTypes": concrete_types,
        "metadataTypes": metadata,
        "functions": [{"name": "main", "inputs": inputs, "output": output, "attributes": null}],
        "loggedTypes": [],
        "messagesTypes": [],
        "configurables": []
    });
    for (k, v) in extra.as_object().into_iter().flatten() {
        doc[k] = v.clone();
    }
    AbiSchema::from_json(&doc.to_string()).expect("ABI parses")
}

/// The typed type of `main`'s single input.
fn input_type(schema: &AbiSchema) -> AbiType {
    let sig = schema.signatures.get("main").expect("main has a signature");
    assert_eq!(sig.inputs.len(), 1, "{:?}", sig.inputs);
    sig.inputs[0].1.clone()
}

fn option_metadata() -> Vec<Value> {
    vec![
        json!({"type": "()", "metadataTypeId": 0}),
        json!({"type": "enum std::option::Option", "metadataTypeId": 1,
               "components": [{"name": "None", "typeId": 0}, {"name": "Some", "typeId": 2}],
               "typeParameters": [2]}),
        json!({"type": "generic T", "metadataTypeId": 2}),
    ]
}

fn option_u64() -> AbiType {
    AbiType::Enum {
        name: "enum std::option::Option<u64>".into(),
        variants: vec![
            ("None".into(), AbiType::Unit),
            ("Some".into(), AbiType::UInt(64)),
        ],
    }
}

// ---------------------------------------------------------------------------
// ABI JSON parsing
// ---------------------------------------------------------------------------

/// A function without an `output` (the older ABI shape allows it) parses,
/// and reports no output type.
#[test]
fn function_without_output_has_no_output_type() {
    let json = r#"{"programType": "contract", "functions": [
        {"name": "ping", "inputs": [{"name": "n", "type": "u64"}]}]}"#;
    let schema = AbiSchema::from_json(json).expect("a function without output parses");
    assert_eq!(schema.function_output_type("ping"), None);
    assert_eq!(
        schema.function_params("ping"),
        vec![("n".to_string(), "u64".to_string())]
    );
}

/// Each function is looked up by its own name.
#[test]
fn lookups_pick_the_named_function() {
    let json = r#"{"functions": [
        {"name": "first", "inputs": [{"name": "a", "type": "bool"}], "output": {"name": "", "type": "bool"}},
        {"name": "second", "inputs": [{"name": "b", "type": "u64"}], "output": {"name": "", "type": "u64"}}]}"#;
    let schema = AbiSchema::from_json(json).unwrap();
    assert_eq!(schema.function_names(), vec!["first", "second"]);
    assert_eq!(
        schema.function_params("second"),
        vec![("b".to_string(), "u64".to_string())]
    );
    assert_eq!(schema.function_output_type("second"), Some("u64"));
    assert_eq!(schema.function_output_type("first"), Some("bool"));
    assert!(schema.function_params("missing").is_empty());
    assert_eq!(schema.function_output_type("missing"), None);
}

/// A `logId` may be written as a string (forc 0.70) or as a number.
#[test]
fn logged_types_accept_string_and_numeric_log_ids() {
    let schema = abi(
        vec![],
        vec![],
        json!([]),
        UNIT,
        json!({"loggedTypes": [
            {"logId": "7", "concreteTypeId": U64},
            {"logId": 9, "concreteTypeId": BOOL}
        ]}),
    );
    assert_eq!(schema.logged_types.get(&7), Some(&AbiType::UInt(64)));
    assert_eq!(schema.logged_types.get(&9), Some(&AbiType::Bool));
}

/// Every function of a spec-1.x ABI gets a typed signature, whether a type
/// is referenced as a bare id string or as a `{"concreteTypeId": ..}` object.
#[test]
fn spec_1_functions_have_typed_signatures() {
    let schema = abi(
        vec![],
        vec![],
        json!([{"name": "x", "concreteTypeId": U64}, {"name": "flag", "concreteTypeId": BOOL}]),
        BOOL,
        json!({}),
    );
    let sig = schema.signatures.get("main").expect("main has a signature");
    assert_eq!(
        sig.inputs,
        vec![
            ("x".to_string(), AbiType::UInt(64)),
            ("flag".to_string(), AbiType::Bool)
        ]
    );
    assert_eq!(sig.output, AbiType::Bool);
}

/// A configurable keeps its byte offset in the bytecode and whether its slot
/// holds a pointer; `indirect` defaults to false when the ABI omits it.
#[test]
fn configurables_keep_offset_and_indirection() {
    let schema = abi(
        vec![],
        vec![],
        json!([]),
        UNIT,
        json!({"configurables": [
            {"name": "LIMIT", "concreteTypeId": U64, "offset": 1234},
            {"name": "ENABLED", "concreteTypeId": BOOL, "offset": 1242, "indirect": true}
        ]}),
    );
    let c = &schema.configurables;
    assert_eq!(c.len(), 2);
    assert_eq!(
        (c[0].name.as_str(), c[0].offset, c[0].indirect),
        ("LIMIT", 1234, false)
    );
    assert_eq!(c[0].ty, AbiType::UInt(64));
    assert_eq!(
        (c[1].name.as_str(), c[1].offset, c[1].indirect),
        ("ENABLED", 1242, true)
    );
}

/// The type table is preserved for both ABI shapes: `types` in the older one,
/// `concreteTypes` in spec 1.x.
#[test]
fn type_table_is_preserved_for_both_abi_shapes() {
    let schema = abi(vec![], vec![], json!([]), UNIT, json!({}));
    assert_eq!(schema.types.len(), 3, "{:?}", schema.types);
    let old = AbiSchema::from_json(r#"{"types": [{"typeId": 0, "type": "u64"}], "functions": []}"#)
        .unwrap();
    assert_eq!(old.types.len(), 1);
}

/// Primitive concrete types resolve to their decodable form.
#[test]
fn primitive_concrete_types_resolve() {
    for (name, expected) in [
        ("u8", AbiType::UInt(8)),
        ("u16", AbiType::UInt(16)),
        ("u32", AbiType::UInt(32)),
        ("u256", AbiType::UInt(256)),
        ("b256", AbiType::B256),
        ("str", AbiType::Str),
        ("str[5]", AbiType::StrArray(5)),
        (
            "raw untyped slice",
            AbiType::Bytes {
                name: "raw untyped slice".into(),
            },
        ),
    ] {
        let schema = abi(
            vec![json!({"type": name, "concreteTypeId": "aa"})],
            vec![],
            json!([{"name": "v", "concreteTypeId": "aa"}]),
            UNIT,
            json!({}),
        );
        assert_eq!(input_type(&schema), expected, "{name}");
    }
}

/// A generic concrete type (`Option<u64>`) substitutes its type arguments
/// into the generic metadata type; a unit variant whose type is the `()`
/// metadata type is `Unit`.
#[test]
fn generic_concrete_type_substitutes_its_arguments() {
    let schema = abi(
        vec![
            json!({"type": "enum std::option::Option<u64>", "concreteTypeId": "opt",
                    "metadataTypeId": 1, "typeArguments": [U64]}),
        ],
        option_metadata(),
        json!([{"name": "o", "concreteTypeId": "opt"}]),
        UNIT,
        json!({}),
    );
    let ty = input_type(&schema);
    assert_eq!(ty, option_u64());
    let none = decode_value(&ty, &word(0)).expect("None decodes");
    assert_eq!(none.render(), "Option::None");
    let some = decode_value(&ty, &[word(1), word(42)].concat()).expect("Some decodes");
    assert_eq!(some.render(), "Option::Some(42)");
}

/// A generic type reached through a struct field is named with its type
/// arguments, as a concrete type is (forc writes them without spaces:
/// `enum std::result::Result<u64,str>`).
#[test]
fn generic_component_is_named_with_its_arguments() {
    let mut metadata = option_metadata();
    metadata.extend([
        json!({"type": "enum std::result::Result", "metadataTypeId": 4,
               "components": [{"name": "Ok", "typeId": 5}, {"name": "Err", "typeId": 6}],
               "typeParameters": [5, 6]}),
        json!({"type": "generic T", "metadataTypeId": 5}),
        json!({"type": "generic E", "metadataTypeId": 6}),
        json!({"type": "struct Wrapper", "metadataTypeId": 3,
               "components": [
                   {"name": "inner", "typeId": 1,
                    "typeArguments": [{"name": "", "typeId": U64}]},
                   {"name": "outcome", "typeId": 4,
                    "typeArguments": [{"name": "", "typeId": U64}, {"name": "", "typeId": BOOL}]}]}),
    ]);
    let schema = abi(
        vec![json!({"type": "struct Wrapper", "concreteTypeId": "wr", "metadataTypeId": 3})],
        metadata,
        json!([{"name": "w", "concreteTypeId": "wr"}]),
        UNIT,
        json!({}),
    );
    assert_eq!(
        input_type(&schema),
        AbiType::Struct {
            name: "struct Wrapper".into(),
            fields: vec![
                ("inner".into(), option_u64()),
                (
                    "outcome".into(),
                    AbiType::Enum {
                        name: "enum std::result::Result<u64,bool>".into(),
                        variants: vec![
                            ("Ok".into(), AbiType::UInt(64)),
                            ("Err".into(), AbiType::Bool),
                        ],
                    }
                ),
            ],
        }
    );
}

/// `Vec<T>` resolves to a vector of the substituted element type, not to
/// the struct forc's metadata describes it as.
#[test]
fn std_vec_resolves_to_a_vector() {
    let metadata = vec![
        json!({"type": "generic T", "metadataTypeId": 0}),
        json!({"type": "raw untyped ptr", "metadataTypeId": 1}),
        json!({"type": "struct std::vec::RawVec", "metadataTypeId": 2,
               "components": [{"name": "ptr", "typeId": 1}, {"name": "cap", "typeId": U64}],
               "typeParameters": [0]}),
        json!({"type": "struct std::vec::Vec", "metadataTypeId": 3,
               "components": [{"name": "buf", "typeId": 2,
                               "typeArguments": [{"name": "", "typeId": 0}]},
                              {"name": "len", "typeId": U64}],
               "typeParameters": [0]}),
    ];
    let schema = abi(
        vec![
            json!({"type": "struct std::vec::Vec<u64>", "concreteTypeId": "vv",
                    "metadataTypeId": 3, "typeArguments": [U64]}),
        ],
        metadata,
        json!([{"name": "v", "concreteTypeId": "vv"}]),
        UNIT,
        json!({}),
    );
    let ty = input_type(&schema);
    assert_eq!(
        ty,
        AbiType::Vec {
            name: "struct std::vec::Vec<u64>".into(),
            elem: Box::new(AbiType::UInt(64)),
        }
    );
    let bytes = [word(2), word(3), word(4)].concat();
    assert_eq!(decode_value(&ty, &bytes).unwrap().render(), "[3, 4]");
}

/// `std::string::String` and `std::bytes::Bytes` are both byte buffers.
#[test]
fn string_and_bytes_resolve_to_byte_buffers() {
    for name in ["struct std::string::String", "struct std::bytes::Bytes"] {
        let schema = abi(
            vec![json!({"type": name, "concreteTypeId": "ss", "metadataTypeId": 0})],
            vec![json!({"type": name, "metadataTypeId": 0, "components": []})],
            json!([{"name": "s", "concreteTypeId": "ss"}]),
            UNIT,
            json!({}),
        );
        let ty = input_type(&schema);
        assert_eq!(ty, AbiType::Bytes { name: name.into() }, "{name}");
        let bytes = [word(2), b"hi".to_vec()].concat();
        assert_eq!(decode_value(&ty, &bytes).unwrap().render(), "0x6869");
    }
}

/// Tuple and array metadata types resolve to tuples and fixed arrays.
#[test]
fn tuple_and_array_metadata_types_resolve() {
    let schema = abi(
        vec![json!({"type": "(u64, bool)", "concreteTypeId": "tt", "metadataTypeId": 0})],
        vec![
            json!({"type": "(_, _)", "metadataTypeId": 0, "components": [
            {"name": "__tuple_element", "typeId": U64},
            {"name": "__tuple_element", "typeId": BOOL}]}),
        ],
        json!([{"name": "t", "concreteTypeId": "tt"}]),
        UNIT,
        json!({}),
    );
    assert_eq!(
        input_type(&schema),
        AbiType::Tuple(vec![AbiType::UInt(64), AbiType::Bool])
    );

    let schema = abi(
        vec![json!({"type": "[u64; 3]", "concreteTypeId": "ar", "metadataTypeId": 0})],
        vec![
            json!({"type": "[_; 3]", "metadataTypeId": 0, "components": [
            {"name": "__array_element", "typeId": U64}]}),
        ],
        json!([{"name": "a", "concreteTypeId": "ar"}]),
        UNIT,
        json!({}),
    );
    let ty = input_type(&schema);
    assert_eq!(ty, AbiType::Array(Box::new(AbiType::UInt(64)), 3));
    assert_eq!(ty.name(), "[u64; 3]");
}

/// A malformed, self-referential type graph is reported as unsupported
/// instead of recursing without bound.
#[test]
fn self_referential_type_is_unsupported_not_a_crash() {
    let schema = abi(
        vec![json!({"type": "struct Loop", "concreteTypeId": "lp",
                    "metadataTypeId": 0, "typeArguments": ["lp"]})],
        vec![
            json!({"type": "struct Loop", "metadataTypeId": 0, "components": [],
                    "typeParameters": [1]}),
        ],
        json!([]),
        UNIT,
        json!({"loggedTypes": [{"logId": "1", "concreteTypeId": "lp"}]}),
    );
    assert!(
        matches!(schema.logged_types[&1], AbiType::Unsupported(_)),
        "{:?}",
        schema.logged_types[&1]
    );
}

// ---------------------------------------------------------------------------
// Type names
// ---------------------------------------------------------------------------

/// `AbiType::name` spells types as the ABI writes them.
#[test]
fn type_names_use_sway_spelling() {
    assert_eq!(AbiType::StrArray(8).name(), "str[8]");
    assert_eq!(
        AbiType::Tuple(vec![AbiType::UInt(64), AbiType::B256, AbiType::Bool]).name(),
        "(u64, b256, bool)"
    );
    assert_eq!(
        AbiType::Array(Box::new(AbiType::UInt(8)), 4).name(),
        "[u8; 4]"
    );
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Structs and enums render with their short name: the last path segment,
/// without `struct `/`enum ` and without generic arguments.
#[test]
fn render_uses_short_type_names() {
    let some = decode_value(&option_u64(), &[word(1), word(42)].concat()).unwrap();
    assert_eq!(some.render(), "Option::Some(42)");

    let point = AbiType::Struct {
        name: "struct geometry::Point".into(),
        fields: vec![("x".into(), AbiType::UInt(8))],
    };
    assert_eq!(
        decode_value(&point, &[1]).unwrap().render(),
        "Point { x: 1 }"
    );
}

/// `u256`, `b256` and byte buffers render as 0x-prefixed hex.
#[test]
fn wide_values_render_as_hex() {
    let mut wide = [0u8; 32];
    wide[0] = 0xab;
    wide[31] = 0x2a;
    let expected = format!("0xab{}2a", "00".repeat(30));
    assert_eq!(
        decode_value(&AbiType::UInt(256), &wide).unwrap().render(),
        expected
    );
    assert_eq!(
        decode_value(&AbiType::B256, &wide).unwrap().render(),
        expected
    );
    let bytes = AbiType::Bytes {
        name: "struct std::bytes::Bytes".into(),
    };
    let encoded = [word(2), vec![0x01, 0xff]].concat();
    assert_eq!(decode_value(&bytes, &encoded).unwrap().render(), "0x01ff");
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// A `u256` is 32 big-endian bytes; its low 64 bits are kept as `value`.
#[test]
fn u256_keeps_its_low_word_and_all_bytes() {
    let mut bytes = [0u8; 32];
    bytes[0] = 1;
    bytes[31] = 42;
    match decode_value(&AbiType::UInt(256), &bytes).expect("u256 decodes") {
        AbiValue::UInt { bits, value, wide } => {
            assert_eq!(bits, 256);
            assert_eq!(value, 42);
            assert_eq!(wide.as_deref(), Some(&bytes[..]));
        }
        v => panic!("not a UInt: {v:?}"),
    }
    assert!(decode_value(&AbiType::UInt(256), &bytes[..31]).is_none());
}

/// A `bool` is one byte, 0 or 1; anything else is not a bool.
#[test]
fn bool_accepts_only_zero_and_one() {
    assert_eq!(
        decode_value(&AbiType::Bool, &[0]),
        Some(AbiValue::Bool(false))
    );
    assert_eq!(
        decode_value(&AbiType::Bool, &[1]),
        Some(AbiValue::Bool(true))
    );
    assert_eq!(decode_value(&AbiType::Bool, &[2]), None);
}

/// A length-prefixed value may end exactly at the end of the input.
#[test]
fn length_prefixed_values_may_fill_the_input() {
    let s = decode_value(&AbiType::Str, &[word(4), b"boom".to_vec()].concat());
    assert_eq!(s.map(|v| v.render()), Some("\"boom\"".to_string()));

    let bytes = AbiType::Bytes {
        name: "struct std::bytes::Bytes".into(),
    };
    assert!(decode_value(&bytes, &[word(3), vec![1, 2, 3]].concat()).is_some());

    let vec_u8 = AbiType::Vec {
        name: "struct std::vec::Vec<u8>".into(),
        elem: Box::new(AbiType::UInt(8)),
    };
    let v = decode_value(&vec_u8, &[word(3), vec![1, 2, 3]].concat());
    assert_eq!(v.map(|v| v.render()), Some("[1, 2, 3]".to_string()));
    assert!(
        decode_value_prefix(&AbiType::Str, &[word(5), b"boom".to_vec()].concat()).is_none(),
        "a length past the input"
    );
}

/// Vectors of zero-sized elements (empty arrays, `str[0]`) decode: they
/// take no bytes, so their length is bounded by the zero-sized budget, not
/// by the input left.
#[test]
fn vectors_of_empty_elements_decode() {
    for elem in [
        AbiType::Array(Box::new(AbiType::UInt(64)), 0),
        AbiType::StrArray(0),
    ] {
        let ty = AbiType::Vec {
            name: "struct std::vec::Vec<_>".into(),
            elem: Box::new(elem.clone()),
        };
        let v = decode_value(&ty, &word(5));
        assert!(
            matches!(&v, Some(AbiValue::Vec(_, items)) if items.len() == 5),
            "{elem:?}: {v:?}"
        );
    }
}

/// A struct with a non-zero-sized field is not zero-sized: only its `()`
/// field is charged to the zero-sized budget, not the struct itself, so a
/// vector of 40000 of them (40000 zero-sized values, within the budget)
/// decodes.
#[test]
fn long_vector_of_partly_zero_sized_structs_decodes() {
    let elem = AbiType::Struct {
        name: "struct Tagged".into(),
        fields: vec![
            ("tag".into(), AbiType::Unit),
            ("v".into(), AbiType::UInt(8)),
        ],
    };
    let ty = AbiType::Vec {
        name: "struct std::vec::Vec<Tagged>".into(),
        elem: Box::new(elem),
    };
    let n = 40_000u64;
    let bytes = [word(n), vec![7; n as usize]].concat();
    let v = decode_value(&ty, &bytes);
    assert!(
        matches!(&v, Some(AbiValue::Vec(_, items)) if items.len() == n as usize),
        "a 40000-element Vec<Tagged> decodes"
    );
}

/// A `str[N]` takes exactly N bytes, so a non-empty one is not zero-sized:
/// a long vector of them with all bytes present decodes.
#[test]
fn long_vector_of_fixed_strings_decodes() {
    let ty = AbiType::Vec {
        name: "struct std::vec::Vec<str[1]>".into(),
        elem: Box::new(AbiType::StrArray(1)),
    };
    let n = 70_000u64;
    let bytes = [word(n), vec![b'a'; n as usize]].concat();
    assert!(decode_value(&ty, &bytes).is_some());
}

/// A vector of non-zero-sized elements is bounded by the input left, not by
/// the zero-sized budget: a 70000-byte `Vec<u8>` decodes.
#[test]
fn long_vector_of_bytes_decodes() {
    let ty = AbiType::Vec {
        name: "struct std::vec::Vec<u8>".into(),
        elem: Box::new(AbiType::UInt(8)),
    };
    let n = 70_000u64;
    let bytes = [word(n), vec![1; n as usize]].concat();
    let v = decode_value(&ty, &bytes);
    assert!(matches!(&v, Some(AbiValue::Vec(_, items)) if items.len() == n as usize));
}

/// A type the decoder cannot read decodes to nothing, whatever the bytes.
#[test]
fn unsupported_types_do_not_decode() {
    let ty = AbiType::Unsupported("raw untyped ptr".into());
    assert_eq!(decode_value(&ty, &[]), None);
    assert_eq!(decode_value_prefix(&ty, &word(1)), None);
}

/// Every function in the ABI must have a name.
#[test]
fn nameless_function_is_rejected() {
    let json = r#"{"functions": [{"inputs": [], "output": {"name": "", "type": "u64"}}]}"#;
    assert!(AbiSchema::from_json(json).is_err());
}

/// A malformed metadata type that contains itself is reported as
/// unsupported instead of recursing without bound.
#[test]
fn self_containing_metadata_type_is_unsupported_not_a_crash() {
    let schema = abi(
        vec![json!({"type": "struct Node", "concreteTypeId": "nd", "metadataTypeId": 0})],
        vec![json!({"type": "struct Node", "metadataTypeId": 0,
                    "components": [{"name": "next", "typeId": 0}]})],
        json!([]),
        UNIT,
        json!({"loggedTypes": [{"logId": "1", "concreteTypeId": "nd"}]}),
    );
    assert!(
        matches!(schema.logged_types[&1], AbiType::Unsupported(_)),
        "{:?}",
        schema.logged_types[&1]
    );
}
