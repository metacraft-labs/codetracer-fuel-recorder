//! Sway construct coverage on real `forc` builds.
//!
//! One test per Sway construct family. Each compiles a program from
//! `test-programs/<name>/` with the real `forc` toolchain (in a scratch
//! copy, so the repository tree is never written to), records it through
//! the real recorder binary in project mode, and reads the resulting `.ct`
//! container back with `ct-print --full`. Nothing is mocked: the compiler,
//! its debug symbols and ABI, the FuelVM run, the trace writer and the
//! reader are all the production ones.
//!
//! Expected source lines are looked up in the fixture source by the text
//! of the line (see [`Fixture::line_of`]) rather than written as numbers,
//! so a test names the statement it expects execution to reach.
//!
//! Expected values come from the program text (the literals the fixture
//! computes with) or, for hash digests, from an independent computation
//! documented next to the constant.
//!
//! Typed values reach the trace through the FuelVM `LogData` receipts the
//! programs' `log()` calls produce: forc 0.70 debug symbols carry no
//! variable information, so a logged value, decoded against the ABI's
//! `loggedTypes`, is the trace's ground truth for a composite value.
//!
//! `forc` (0.70.x) and `ct-print` are hard prerequisites: when either is
//! missing the tests fail with a diagnostic instead of passing vacuously.
//! FuelLabs ships no Windows build of `forc`, so on Windows these tests are
//! marked ignored (visible in the test report) rather than skipped.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn recorder_bin() -> &'static str {
    env!("CARGO_BIN_EXE_codetracer-fuel-recorder")
}

fn ct_print_path() -> PathBuf {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX));
    assert!(
        p.exists(),
        "ct-print is required at {} (build it in the codetracer-trace-format-nim sibling)",
        p.display()
    );
    p
}

fn programs_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs")
}

/// Copy `Forc.toml` and every file under `src/` of a test program.
fn copy_package(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst.join("src")).expect("create package dir");
    std::fs::copy(src.join("Forc.toml"), dst.join("Forc.toml")).expect("copy Forc.toml");
    for entry in std::fs::read_dir(src.join("src")).expect("read src/") {
        let path = entry.expect("dir entry").path();
        if path.is_file() {
            std::fs::copy(&path, dst.join("src").join(path.file_name().unwrap()))
                .expect("copy source file");
        }
    }
}

/// A scratch copy of `test-programs/<name>` plus the sibling packages it
/// depends on by path.
struct Fixture {
    _scratch: tempfile::TempDir,
    dir: PathBuf,
}

impl Fixture {
    fn new(name: &str, siblings: &[&str]) -> Self {
        let scratch = tempfile::tempdir().expect("scratch dir");
        for package in std::iter::once(&name).chain(siblings) {
            copy_package(&programs_dir().join(package), &scratch.path().join(package));
        }
        // Canonical, so it compares equal to the paths forc writes into the
        // debug symbols.
        let dir = scratch
            .path()
            .join(name)
            .canonicalize()
            .expect("canonical project dir");
        Self {
            _scratch: scratch,
            dir,
        }
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn main_sw(&self) -> PathBuf {
        self.file("src/main.sw")
    }

    /// The 1-based line of `file` containing `needle`, which must occur on
    /// exactly one line.
    fn line_of(&self, file: &Path, needle: &str) -> i64 {
        let text = std::fs::read_to_string(file).expect("read fixture source");
        let hits: Vec<usize> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains(needle))
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(
            hits.len(),
            1,
            "`{needle}` must occur on exactly one line of {}; found on {hits:?}",
            file.display()
        );
        hits[0] as i64
    }

    fn main_line(&self, needle: &str) -> i64 {
        self.line_of(&self.main_sw(), needle)
    }

    /// `forc build` the project in place and return its `out/debug` dir.
    fn forc_build(&self) -> PathBuf {
        let out = Command::new("forc")
            .arg("build")
            .current_dir(&self.dir)
            .output()
            .unwrap_or_else(|e| {
                panic!("`forc` 0.70.x is required to build the Sway fixtures ({e})")
            });
        assert_success(&out, "forc build");
        self.dir.join("out").join("debug")
    }
}

fn run_recorder(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(recorder_bin())
        .args(args)
        .env_remove("CODETRACER_FUEL_RECORDER_DISABLED")
        .env_remove("CODETRACER_FUEL_RECORDER_OUT_DIR")
        .output()
        .expect("run the recorder")
}

fn assert_success(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed ({}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn ct_print_dir(dir: &Path) -> Value {
    let cts: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ct"))
        .collect();
    assert_eq!(
        cts.len(),
        1,
        "expected one .ct in {}: {cts:?}",
        dir.display()
    );
    let out = Command::new(ct_print_path())
        .arg("--full")
        .arg(&cts[0])
        .output()
        .expect("run ct-print");
    assert_success(&out, "ct-print --full");
    serde_json::from_slice(&out.stdout).expect("ct-print --full emits JSON")
}

/// Record the fixture in project mode (the recorder runs `forc build`).
fn record(fx: &Fixture) -> Value {
    let out_dir = tempfile::tempdir().expect("out dir");
    let out = run_recorder(&[
        "record".as_ref(),
        fx.dir.as_os_str(),
        "--out-dir".as_ref(),
        out_dir.path().as_os_str(),
    ]);
    assert_success(&out, "record <PROJECT_DIR>");
    ct_print_dir(out_dir.path())
}

fn events(doc: &Value) -> &Vec<Value> {
    doc["events"].as_array().expect("events array")
}

fn steps(doc: &Value) -> impl Iterator<Item = &Value> {
    events(doc).iter().filter(|e| e["kind"] == "step")
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Lines of every step recorded in `file`, in execution order.
fn step_lines_in(doc: &Value, file: &Path) -> Vec<i64> {
    steps(doc)
        .filter(|s| same_file(Path::new(s["path"].as_str().unwrap_or("")), file))
        .map(|s| s["line"].as_i64().expect("step line"))
        .collect()
}

/// Every frame of `function`, in call order.
fn frames_of<'a>(doc: &'a Value, function: &str) -> Vec<&'a Value> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "call_entry" && e["function"] == function)
        .collect()
}

/// The return value recorded for the frame with `call_key`.
fn return_of(doc: &Value, call_key: &Value) -> Value {
    events(doc)
        .iter()
        .find(|e| e["kind"] == "call_exit" && &e["call_key"] == call_key)
        .unwrap_or_else(|| panic!("no call_exit for call_key {call_key}"))["return_value"]
        .clone()
}

/// Lines of the steps whose innermost frame is `frame` (by its step range).
fn frame_step_lines(doc: &Value, frame: &Value) -> Vec<i64> {
    let first = frame["entry_step"].as_i64().expect("entry_step");
    let last = frame["exit_step"].as_i64().expect("exit_step");
    steps(doc)
        .filter(|s| {
            let i = s["step_index"].as_i64().unwrap();
            i >= first
                && i <= last
                && s["function"] == frame["function"]
                && s["depth"] == frame["depth"]
        })
        .map(|s| s["line"].as_i64().unwrap())
        .collect()
}

/// The single value step variable `name` took inside `frame` (by its step
/// range, at the frame's own depth).
fn frame_var(doc: &Value, frame: &Value, name: &str) -> Value {
    let first = frame["entry_step"].as_i64().expect("entry_step");
    let last = frame["exit_step"].as_i64().expect("exit_step");
    let values: Vec<Value> = steps(doc)
        .filter(|s| {
            let i = s["step_index"].as_i64().unwrap();
            i >= first && i <= last && s["depth"] == frame["depth"]
        })
        .flat_map(|s| s["vars"].as_array().into_iter().flatten())
        .filter(|v| v["varname"] == name)
        .map(|v| v["value"].clone())
        .collect();
    assert_eq!(
        values.len(),
        1,
        "`{name}` must be recorded exactly once in frame {frame}; got {values:?}"
    );
    values[0].clone()
}

/// Every value step variable `name` took, in order.
fn var_values(doc: &Value, name: &str) -> Vec<Value> {
    steps(doc)
        .flat_map(|s| s["vars"].as_array().into_iter().flatten())
        .filter(|v| v["varname"] == name)
        .map(|v| v["value"].clone())
        .collect()
}

/// The single value step variable `name` took.
fn only_value(doc: &Value, name: &str) -> Value {
    let values = var_values(doc, name);
    assert_eq!(
        values.len(),
        1,
        "step variable `{name}` must be recorded exactly once; got {values:?}"
    );
    values[0].clone()
}

/// The `types` table name of `value`'s type.
fn type_name(doc: &Value, value: &Value) -> String {
    let id = value["type_id"].as_u64().expect("type_id") as usize;
    doc["types"][id]
        .as_str()
        .unwrap_or_else(|| panic!("type id {id} not in types table {}", doc["types"]))
        .to_string()
}

fn int(v: &Value) -> i64 {
    assert_eq!(v["kind"], "Int", "expected an Int, got {v}");
    v["i"].as_i64().unwrap()
}

fn elements(v: &Value) -> &Vec<Value> {
    v["elements"]
        .as_array()
        .unwrap_or_else(|| panic!("expected elements in {v}"))
}

fn ints(v: &Value) -> Vec<i64> {
    elements(v).iter().map(int).collect()
}

/// `(io_kind, text)` of every io event, in order.
fn io_events(doc: &Value) -> Vec<(String, String)> {
    io_events_with_metadata(doc)
        .into_iter()
        .map(|(kind, text, _)| (kind, text))
        .collect()
}

/// `(io_kind, text, metadata)` of every io event, in order.
fn io_events_with_metadata(doc: &Value) -> Vec<(String, String, String)> {
    events(doc)
        .iter()
        .filter(|e| e["kind"] == "io")
        .map(|e| {
            let s = |k: &str| e[k].as_str().unwrap_or_default().to_string();
            (s("io_kind"), s("text"), s("metadata"))
        })
        .collect()
}

fn hex_bytes(hex: &str) -> Vec<i64> {
    (0..hex.len())
        .step_by(2)
        .map(|i| i64::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

/// A 32-byte value (`b256` or the `bits` of an identity type) holding `hex`.
fn assert_bytes32(v: &Value, hex: &str, what: &str) {
    assert_eq!(v["kind"], "Sequence", "{what} must be a Sequence; got {v}");
    assert_eq!(
        ints(v),
        hex_bytes(hex),
        "{what} must hold the 32 bytes 0x{hex}; got {v}"
    );
}

// ---------------------------------------------------------------------------
// Sway project shapes
// ---------------------------------------------------------------------------

/// The real forc source map drives the trace: every step of `main` lands on
/// the Sway line that produced it, in program order, and the logged sum
/// arrives decoded against the ABI.
#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_script_arith_via_ct_print_full() {
    let fx = Fixture::new("script_arith", &[]);
    let doc = record(&fx);

    let main = frames_of(&doc, "main");
    assert_eq!(main.len(), 1, "one `main` frame");
    let expected: Vec<i64> = [
        "fn main() -> u64",
        "let a: u64 = 10;",
        "let b: u64 = 32;",
        "let sum: u64 = a + b;",
        "log(sum);",
    ]
    .iter()
    .map(|l| fx.main_line(l))
    .collect();
    let lines = frame_step_lines(&doc, main[0]);
    assert_eq!(
        &lines[..expected.len()],
        &expected[..],
        "main's steps must follow the real Sway lines in order; got {lines:?}"
    );
    let first = fx.main_line("fn main() -> u64");
    let last = std::fs::read_to_string(fx.main_sw())
        .unwrap()
        .lines()
        .count() as i64;
    assert!(
        lines.iter().all(|l| (first..=last).contains(l)),
        "every step of main lies inside main's text ({first}..={last}); got {lines:?}"
    );
    assert_eq!(int(&only_value(&doc, "a")), 10);
    assert_eq!(int(&only_value(&doc, "b")), 32);
    assert_eq!(int(&var_values(&doc, "sum")[0]), 42);
    assert_eq!(int(&return_of(&doc, &main[0]["call_key"])), 42);

    let io = io_events(&doc);
    assert_eq!(io.len(), 1, "one log receipt; got {io:?}");
    assert_eq!(io[0].0, "EvmEvent");
    assert!(
        io[0].1.contains("type=u64 value=42"),
        "the logged sum must be decoded against the ABI as u64 42; got {}",
        io[0].1
    );
}

/// Steps inside a library function land on the library's own source file.
#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_library_via_ct_print_full() {
    let fx = Fixture::new("library_test", &["library_test_lib"]);
    let lib = fx.dir.parent().unwrap().join("library_test_lib/src/lib.sw");
    let doc = record(&fx);

    let add = frames_of(&doc, "add");
    assert_eq!(add.len(), 1, "one `add` frame");
    let lib_lines = step_lines_in(&doc, &lib);
    assert_eq!(
        lib_lines,
        vec![
            fx.line_of(&lib, "pub fn add(a: u64, b: u64) -> u64"),
            fx.line_of(&lib, "let sum = a + b;"),
        ],
        "the library function's steps must land on lib.sw"
    );
    assert!(
        frame_step_lines(&doc, add[0])
            .iter()
            .all(|l| lib_lines.contains(l)),
        "every step of `add` must be a lib.sw step"
    );
    let main_lines = step_lines_in(&doc, &fx.main_sw());
    assert!(
        main_lines.contains(&fx.main_line("let total = add(x, y);")),
        "the call site stays on main.sw; got {main_lines:?}"
    );
    let args = add[0]["args"].as_array().unwrap();
    let arg_values: Vec<(String, i64)> = args
        .iter()
        .map(|a| (a["varname"].as_str().unwrap().to_string(), int(&a["value"])))
        .collect();
    assert_eq!(arg_values, vec![("a".into(), 20), ("b".into(), 22)]);
    assert_eq!(int(&only_value(&doc, "sum")), 42);
    assert_eq!(int(&return_of(&doc, &add[0]["call_key"])), 42);
}

// ---------------------------------------------------------------------------
// Typed values
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_struct_decoding_via_ct_print_full() {
    let fx = Fixture::new("struct_decoding_test", &[]);
    let doc = record(&fx);

    let origin = only_value(&doc, "origin");
    assert_eq!(
        origin["kind"], "Struct",
        "origin must be a Struct; got {origin}"
    );
    assert_eq!(type_name(&doc, &origin), "struct Point");
    let fields = origin["field_values"].as_array().unwrap();
    assert_eq!(fields.iter().map(int).collect::<Vec<_>>(), vec![3, 4]);

    let rect = only_value(&doc, "rect");
    assert_eq!(rect["kind"], "Struct");
    assert_eq!(type_name(&doc, &rect), "struct Rectangle");
    let fields = rect["field_values"].as_array().unwrap();
    assert_eq!(fields.len(), 3, "Rectangle has three fields; got {rect}");
    assert_eq!(fields[0]["kind"], "Struct", "the nested origin is a Struct");
    assert_eq!(type_name(&doc, &fields[0]), "struct Point");
    assert_eq!(
        fields[0]["field_values"]
            .as_array()
            .unwrap()
            .iter()
            .map(int)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert_eq!(int(&fields[1]), 10);
    assert_eq!(int(&fields[2]), 20);

    // The field names of the Sway declarations, as the receipt decoder
    // renders the values.
    let io = io_events(&doc);
    assert_eq!(io.len(), 2, "two log receipts; got {io:?}");
    assert!(
        io[0]
            .1
            .contains("type=struct Point value=Point { x: 3, y: 4 }"),
        "got {}",
        io[0].1
    );
    assert!(
        io[1].1.contains(
            "type=struct Rectangle value=Rectangle { origin: Point { x: 3, y: 4 }, width: 10, height: 20 }"
        ),
        "got {}",
        io[1].1
    );
    assert_eq!(int(&var_values(&doc, "area")[0]), 200);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_enum_tagged_union_via_ct_print_full() {
    let fx = Fixture::new("enum_tagged_union_test", &[]);
    let doc = record(&fx);

    // One `report` frame per variant; in each, `log(outcome)` names the
    // decoded value after the logged variable.
    let calls = frames_of(&doc, "report");
    assert_eq!(calls.len(), 3, "report is called once per variant");
    let outcomes: Vec<Value> = calls
        .iter()
        .map(|c| frame_var(&doc, c, "outcome"))
        .collect();

    let success = &outcomes[0];
    assert_eq!(success["kind"], "Variant", "got {success}");
    assert_eq!(type_name(&doc, success), "enum Outcome");
    assert_eq!(success["discriminator"], "Success");
    assert_eq!(int(&success["contents"]), 42);
    assert_eq!(type_name(&doc, &success["contents"]), "u64");

    let failure = &outcomes[1];
    assert_eq!(failure["kind"], "Variant", "got {failure}");
    assert_eq!(type_name(&doc, failure), "enum Outcome");
    assert_eq!(failure["discriminator"], "Failure");
    assert_eq!(failure["contents"]["kind"], "String");
    assert_eq!(failure["contents"]["text"], "FAILED!!");
    assert_eq!(type_name(&doc, &failure["contents"]), "str[8]");

    let skipped = &outcomes[2];
    assert_eq!(skipped["kind"], "Variant", "got {skipped}");
    assert_eq!(skipped["discriminator"], "Skipped");
    assert_eq!(skipped["contents"]["kind"], "Tuple");
    assert!(
        elements(&skipped["contents"]).is_empty(),
        "Skipped carries ()"
    );

    let texts: Vec<String> = io_events(&doc).into_iter().map(|(_, t)| t).collect();
    assert_eq!(texts.len(), 3, "three log receipts; got {texts:?}");
    for (text, want) in texts.iter().zip([
        "value=Outcome::Success(42)",
        "value=Outcome::Failure(\"FAILED!!\")",
        "value=Outcome::Skipped",
    ]) {
        assert!(text.contains("type=enum Outcome "), "typed receipt: {text}");
        assert!(text.contains(want), "`{want}` expected in {text}");
        assert!(
            !text.contains(" u64="),
            "a typed receipt must not be guessed as a bare u64: {text}"
        );
    }
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_tuple_decoding_via_ct_print_full() {
    let fx = Fixture::new("tuple_decoding_test", &[]);
    let doc = record(&fx);

    let triple = only_value(&doc, "triple");
    assert_eq!(triple["kind"], "Tuple", "got {triple}");
    assert_eq!(type_name(&doc, &triple), "(u64, b256, bool)");
    let el = elements(&triple);
    assert_eq!(el.len(), 3);
    assert_eq!(int(&el[0]), 0x12345);
    assert_eq!(type_name(&doc, &el[0]), "u64");
    assert_bytes32(
        &el[1],
        "ab00000000000000000000000000000000000000000000000000000000000000",
        "triple.1",
    );
    assert_eq!(type_name(&doc, &el[1]), "b256");
    assert_eq!(el[2]["kind"], "Bool");
    assert_eq!(el[2]["b"], true);
    assert_eq!(type_name(&doc, &el[2]), "bool");
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_array_fixed_via_ct_print_full() {
    let fx = Fixture::new("array_fixed_test", &[]);
    let doc = record(&fx);

    let xs = only_value(&doc, "xs");
    assert_eq!(xs["kind"], "Sequence", "got {xs}");
    assert_eq!(type_name(&doc, &xs), "[u64; 4]");
    assert_eq!(ints(&xs), vec![1, 2, 3, 4]);
    assert_eq!(xs["is_slice"], false, "a fixed array owns its elements");

    // The loop's running total, recorded at each assignment.
    let totals: Vec<i64> = var_values(&doc, "total").iter().map(int).collect();
    assert_eq!(totals, vec![0, 1, 3, 6, 10], "the loop's running total");
    let indexes: Vec<i64> = var_values(&doc, "i").iter().map(int).collect();
    assert_eq!(indexes, vec![0, 1, 2, 3, 4], "the loop index");
    let main = &frames_of(&doc, "main")[0];
    assert_eq!(int(&return_of(&doc, &main["call_key"])), 10);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_vec_dynamic_via_ct_print_full() {
    let fx = Fixture::new("vec_dynamic_test", &[]);
    let doc = record(&fx);

    let v = var_values(&doc, "v");
    assert_eq!(v.len(), 4, "`v` is logged after each of the four pushes");
    let pushed = [7, 11, 13, 17];
    for (n, value) in v.iter().enumerate() {
        assert_eq!(value["kind"], "Sequence", "got {value}");
        assert_eq!(value["is_slice"], false, "a Vec owns its elements");
        assert_eq!(type_name(&doc, value), "struct std::vec::Vec<u64>");
        assert_eq!(
            ints(value),
            pushed[..=n].to_vec(),
            "after push {} the Vec holds the first {} values",
            n + 1,
            n + 1
        );
    }
    let main = &frames_of(&doc, "main")[0];
    assert_eq!(int(&return_of(&doc, &main["call_key"])), 4);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_bytes_via_ct_print_full() {
    let fx = Fixture::new("bytes_test", &[]);
    let doc = record(&fx);

    let data = only_value(&doc, "data");
    assert_eq!(data["kind"], "Sequence", "got {data}");
    assert_eq!(data["is_slice"], true, "Bytes is a byte slice");
    assert_eq!(type_name(&doc, &data), "struct std::bytes::Bytes");
    assert_eq!(
        ints(&data),
        b"hello".iter().map(|b| *b as i64).collect::<Vec<_>>()
    );
    for byte in elements(&data) {
        assert_eq!(type_name(&doc, byte), "u8");
    }
    let main = &frames_of(&doc, "main")[0];
    assert_eq!(
        int(&return_of(&doc, &main["call_key"])),
        b'e' as i64,
        "data.get(1) reads back the second byte"
    );
    let io = io_events(&doc);
    assert!(io[0].1.contains("value=0x68656c6c6f"), "got {}", io[0].1);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_option_result_via_ct_print_full() {
    let fx = Fixture::new("option_result_test", &[]);
    let doc = record(&fx);

    let options = frames_of(&doc, "report_option");
    assert_eq!(options.len(), 2, "report_option: Some, then None");
    let results = frames_of(&doc, "report_result");
    assert_eq!(results.len(), 2, "report_result: Ok, then Err");

    let some = frame_var(&doc, options[0], "option");
    assert_eq!(some["kind"], "Variant", "got {some}");
    assert_eq!(type_name(&doc, &some), "enum std::option::Option<u64>");
    assert_eq!(some["discriminator"], "Some");
    assert_eq!(int(&some["contents"]), 42);

    let none = frame_var(&doc, options[1], "option");
    assert_eq!(none["kind"], "Variant", "got {none}");
    assert_eq!(type_name(&doc, &none), "enum std::option::Option<u64>");
    assert_eq!(none["discriminator"], "None");
    assert!(elements(&none["contents"]).is_empty(), "None carries ()");

    let ok = frame_var(&doc, results[0], "result");
    assert_eq!(ok["kind"], "Variant", "got {ok}");
    assert_eq!(type_name(&doc, &ok), "enum std::result::Result<u64,str>");
    assert_eq!(ok["discriminator"], "Ok");
    assert_eq!(int(&ok["contents"]), 42);

    let err = frame_var(&doc, results[1], "result");
    assert_eq!(err["kind"], "Variant", "got {err}");
    assert_eq!(type_name(&doc, &err), "enum std::result::Result<u64,str>");
    assert_eq!(err["discriminator"], "Err");
    assert_eq!(err["contents"]["kind"], "String");
    assert_eq!(err["contents"]["text"], "boom");
    assert_eq!(type_name(&doc, &err["contents"]), "str");

    let texts: Vec<String> = io_events(&doc).into_iter().map(|(_, t)| t).collect();
    assert_eq!(texts.len(), 4, "four log receipts; got {texts:?}");
    for (text, want) in texts.iter().zip([
        "value=Option::Some(42)",
        "value=Option::None",
        "value=Result::Ok(42)",
        "value=Result::Err(\"boom\")",
    ]) {
        assert!(text.contains(want), "`{want}` expected in {text}");
    }
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_identity_address_contractid_via_ct_print_full() {
    let fx = Fixture::new("identity_address_contractid_test", &[]);
    let doc = record(&fx);
    let aa = "aa00000000000000000000000000000000000000000000000000000000000000";
    let bb = "bb00000000000000000000000000000000000000000000000000000000000000";
    let cc = "cc00000000000000000000000000000000000000000000000000000000000000";

    for (name, ty, hex) in [
        ("address", "struct std::address::Address", aa),
        ("contract_id", "struct std::contract_id::ContractId", bb),
        ("asset_id", "struct std::asset_id::AssetId", cc),
    ] {
        let v = only_value(&doc, name);
        assert_eq!(v["kind"], "Struct", "{name}: got {v}");
        assert_eq!(type_name(&doc, &v), ty);
        let fields = v["field_values"].as_array().unwrap();
        assert_eq!(fields.len(), 1, "{name} wraps one b256");
        assert_bytes32(&fields[0], hex, name);
    }

    for (name, variant, ty, hex) in [
        ("by_address", "Address", "struct std::address::Address", aa),
        (
            "by_contract",
            "ContractId",
            "struct std::contract_id::ContractId",
            bb,
        ),
    ] {
        let v = only_value(&doc, name);
        assert_eq!(v["kind"], "Variant", "{name}: got {v}");
        assert_eq!(type_name(&doc, &v), "enum std::identity::Identity");
        assert_eq!(v["discriminator"], variant);
        assert_eq!(type_name(&doc, &v["contents"]), ty);
        assert_bytes32(&v["contents"]["field_values"][0], hex, name);
    }
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_b256_via_ct_print_full() {
    let fx = Fixture::new("b256_test", &[]);
    let doc = record(&fx);
    let hex = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    let word = only_value(&doc, "word");
    assert_eq!(type_name(&doc, &word), "b256");
    assert_eq!(word["is_slice"], false, "a b256 is a value, not a view");
    assert_bytes32(&word, hex, "word");
    let io = io_events(&doc);
    assert!(
        io[0].1.contains(&format!("type=b256 value=0x{hex}")),
        "got {}",
        io[0].1
    );
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_integer_widths_via_ct_print_full() {
    let fx = Fixture::new("integer_widths_test", &[]);
    let doc = record(&fx);

    let mut type_ids = Vec::new();
    for (name, ty, want) in [
        ("narrow", "u8", 255),
        ("short", "u16", 256),
        ("medium", "u32", 65_536),
        ("wide", "u64", 4_294_967_296),
    ] {
        let v = only_value(&doc, name);
        assert_eq!(int(&v), want, "{name}");
        assert_eq!(type_name(&doc, &v), ty, "{name} carries its width");
        type_ids.push(v["type_id"].as_u64().unwrap());
    }
    type_ids.sort();
    type_ids.dedup();
    assert_eq!(type_ids.len(), 4, "each width has its own type");

    let texts: Vec<String> = io_events(&doc).into_iter().map(|(_, t)| t).collect();
    for (text, want) in texts.iter().zip([
        "type=u8 value=255",
        "type=u16 value=256",
        "type=u32 value=65536",
        "type=u64 value=4294967296",
    ]) {
        assert!(text.contains(want), "`{want}` expected in {text}");
        assert!(
            !text.contains("bool="),
            "a u8 receipt must not be guessed as a bool: {text}"
        );
    }
}

// ---------------------------------------------------------------------------
// Control flow and semantics
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_match_pattern_via_ct_print_full() {
    let fx = Fixture::new("match_pattern_test", &[]);
    let doc = record(&fx);

    let calls = frames_of(&doc, "classify");
    assert_eq!(calls.len(), 3, "classify is called once per variant");
    // forc compiles the match as a chain of pattern tests, one per arm in
    // source order, re-reading the scrutinee (`match o {`) before each, so
    // an arm's sequence passes the patterns before it.
    let l = |needle: &str| fx.main_line(needle);
    let entry = [l("fn classify(o: Outcome) -> u64"), l("log(o);")];
    let scrutinee = l("match o {");
    let success = l("Outcome::Success(v) => {");
    let failure = l("Outcome::Failure(code) => {");
    let skipped = l("Outcome::Skipped => {");
    let per_call: Vec<Vec<i64>> = calls.iter().map(|c| frame_step_lines(&doc, c)).collect();
    let arm = |tail: &[i64]| -> Vec<i64> { entry.iter().chain(tail).copied().collect() };
    assert_eq!(
        per_call,
        vec![
            arm(&[scrutinee, success, scrutinee, success, l("v + 1")]),
            arm(&[
                scrutinee,
                success,
                scrutinee,
                failure,
                scrutinee,
                failure,
                l("code * 2"),
            ]),
            arm(&[scrutinee, success, scrutinee, failure, scrutinee, skipped]),
        ],
        "each arm must produce its own step-line sequence"
    );

    // The scrutinee, decoded, at the step of `log(o)` in each call.
    let scrutinees = var_values(&doc, "o");
    let shown: Vec<String> = scrutinees
        .iter()
        .map(|o| {
            o["discriminator"]
                .as_str()
                .unwrap_or("<not a Variant>")
                .to_string()
        })
        .collect();
    assert_eq!(shown, vec!["Success", "Failure", "Skipped"]);
    assert_eq!(int(&scrutinees[0]["contents"]), 41);
    assert_eq!(int(&scrutinees[1]["contents"]), 5);
    assert_eq!(type_name(&doc, &scrutinees[0]), "enum Outcome");

    // The payload each arm bound, logged from inside the arm, in order.
    let texts: Vec<String> = io_events(&doc).into_iter().map(|(_, t)| t).collect();
    let values: Vec<&str> = texts
        .iter()
        .map(|t| t.split(" value=").nth(1).unwrap_or("<untyped>"))
        .collect();
    assert_eq!(
        values,
        vec![
            "Outcome::Success(41)",
            "41",
            "Outcome::Failure(5)",
            "5",
            "Outcome::Skipped",
        ]
    );
    let returns: Vec<i64> = calls
        .iter()
        .map(|c| int(&return_of(&doc, &c["call_key"])))
        .collect();
    assert_eq!(returns, vec![42, 10, 7], "41 + 1, 5 * 2 and 7");
    // An argument passed by address is not recorded as an integer.
    for c in &calls {
        assert!(
            c["args"].as_array().unwrap().is_empty(),
            "got {}",
            c["args"]
        );
    }
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_trait_impl_via_ct_print_full() {
    let fx = Fixture::new("trait_impl_test", &[]);
    let doc = record(&fx);

    let english = frames_of(&doc, "<English as Greet>::greet");
    let french = frames_of(&doc, "<French as Greet>::greet");
    assert_eq!(
        (english.len(), french.len()),
        (1, 1),
        "each impl's greet() is its own, impl-qualified frame; functions: {}",
        doc["functions"]
    );
    assert_eq!(
        frame_step_lines(&doc, english[0]).last(),
        Some(&fx.main_line("self.id + 100")),
        "English::greet runs the English impl body"
    );
    assert_eq!(
        frame_step_lines(&doc, french[0]).last(),
        Some(&fx.main_line("self.id + 200")),
        "French::greet runs the French impl body"
    );
    assert_eq!(int(&return_of(&doc, &english[0]["call_key"])), 101);
    assert_eq!(int(&return_of(&doc, &french[0]["call_key"])), 202);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_generic_function_via_ct_print_full() {
    let fx = Fixture::new("generic_function_test", &[]);
    let doc = record(&fx);

    let adds = frames_of(&doc, "add");
    assert_eq!(adds.len(), 2, "one frame per instantiated call");
    let body = vec![
        fx.main_line("fn add<T>(a: T, b: T) -> T"),
        fx.main_line("    a + b"),
    ];
    for frame in &adds {
        assert_eq!(
            frame_step_lines(&doc, frame),
            body,
            "both run the generic body"
        );
    }
    let args: Vec<Vec<i64>> = adds
        .iter()
        .map(|f| {
            f["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| int(&a["value"]))
                .collect()
        })
        .collect();
    assert_eq!(args, vec![vec![3, 4], vec![30, 40]]);
    let returns: Vec<i64> = adds
        .iter()
        .map(|f| int(&return_of(&doc, &f["call_key"])))
        .collect();
    assert_eq!(returns, vec![7, 70]);
    assert_eq!(int(&only_value(&doc, "small")), 7);
    assert_eq!(int(&only_value(&doc, "big")), 70);
}

/// Both monomorphisations of `add<T>` share one source declaration, and
/// forc 0.70.3's debug symbols carry no function names, so the trace cannot
/// tell `add::<u32>` from `add::<u64>`.
#[test]
#[ignore = "forc 0.70.3 debug symbols carry no monomorphised function names"]
fn test_generic_function_monomorphisations_are_named() {
    let fx = Fixture::new("generic_function_test", &[]);
    let doc = record(&fx);
    assert_eq!(
        frames_of(&doc, "add::<u32>").len(),
        1,
        "functions: {}",
        doc["functions"]
    );
    assert_eq!(
        frames_of(&doc, "add::<u64>").len(),
        1,
        "functions: {}",
        doc["functions"]
    );
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_ref_param_via_ct_print_full() {
    let fx = Fixture::new("ref_param_test", &[]);
    let doc = record(&fx);

    let read_it = &frames_of(&doc, "read_it")[0];
    let x = &read_it["args"][0]["value"];
    assert_eq!(
        x["kind"], "Reference",
        "&u64 is recorded as a reference; got {x}"
    );
    assert_eq!(x["mutable"], false);
    assert_eq!(int(&x["dereferenced"]), 10, "read_it sees the caller's 10");
    assert_eq!(int(&return_of(&doc, &read_it["call_key"])), 11);

    let bump = &frames_of(&doc, "bump")[0];
    let x = &bump["args"][0]["value"];
    assert_eq!(x["kind"], "Reference", "got {x}");
    assert_eq!(x["mutable"], true, "&mut u64 is a mutable reference");
    assert_eq!(int(&x["dereferenced"]), 10);

    // The write through `&mut` shows up on the caller's own local.
    let values: Vec<i64> = var_values(&doc, "value").iter().map(int).collect();
    assert_eq!(values, vec![10, 99], "`value` before and after bump()");
    let after_line = fx.main_line("let after: u64 = value;");
    let updated_on = steps(&doc)
        .find(|s| {
            s["vars"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| v["varname"] == "value" && v["value"]["i"] == 99)
        })
        .expect("a step showing value = 99");
    assert_eq!(
        updated_on["function"], "main",
        "the update is on main's frame"
    );
    assert_eq!(updated_on["line"].as_i64(), Some(after_line));
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_inline_asm_via_ct_print_full() {
    let fx = Fixture::new("inline_asm_test", &[]);
    let doc = record(&fx);

    let frame = &frames_of(&doc, "forty_two")[0];
    let asm_open = fx.main_line("asm(r1) {");
    let asm_close = fx.main_line("r1: u64");
    let lines = frame_step_lines(&doc, frame);
    let movi = fx.main_line("movi r1 i42;");
    assert!(
        lines.contains(&movi),
        "a step must land on the asm instruction's own line {movi}; got {lines:?}"
    );
    assert!(
        movi > asm_open && movi < asm_close + 1,
        "inside the asm block"
    );
    assert_eq!(
        int(&return_of(&doc, &frame["call_key"])),
        42,
        "r1 carries the literal"
    );
    assert_eq!(int(&only_value(&doc, "v")), 42);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_configurable_via_ct_print_full() {
    let fx = Fixture::new("configurable_test", &[]);
    let doc = record(&fx);
    let foo = var_values(&doc, "FOO");
    assert!(!foo.is_empty(), "FOO must be recorded as a variable");
    assert_eq!(int(&foo[0]), 7, "the configurable's default");
    assert_eq!(type_name(&doc, &foo[0]), "u64");

    // A configurable is set by rewriting its slot in the bytecode (what the
    // SDKs do); the trace reports the value the program actually ran with.
    let out_debug = fx.forc_build();
    let bin = out_debug.join("configurable_test.bin");
    let abi_path = out_debug.join("configurable_test-abi.json");
    let abi: Value = serde_json::from_slice(&std::fs::read(&abi_path).unwrap()).unwrap();
    let foo_abi = abi["configurables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "FOO")
        .expect("FOO in the ABI configurables");
    let offset = foo_abi["offset"].as_u64().unwrap() as usize;
    let mut code = std::fs::read(&bin).unwrap();
    assert_eq!(
        &code[offset..offset + 8],
        &7u64.to_be_bytes(),
        "the default in the bytecode"
    );
    code[offset..offset + 8].copy_from_slice(&1234u64.to_be_bytes());
    std::fs::write(&bin, &code).unwrap();

    let out_dir = tempfile::tempdir().unwrap();
    let out = run_recorder(&[
        "record".as_ref(),
        "--bytecode".as_ref(),
        bin.as_os_str(),
        "--debug-symbols".as_ref(),
        out_debug.join("debug_symbols.obj").as_os_str(),
        "--abi".as_ref(),
        abi_path.as_os_str(),
        "--out-dir".as_ref(),
        out_dir.path().as_os_str(),
    ]);
    assert_success(&out, "record --bytecode (configured)");
    let doc = ct_print_dir(out_dir.path());
    assert_eq!(
        int(&var_values(&doc, "FOO")[0]),
        1234,
        "the configured value"
    );
    let io = io_events(&doc);
    assert!(io[0].1.contains("type=u64 value=1234"), "got {}", io[0].1);
}

// ---------------------------------------------------------------------------
// Std-lib builtins and receipts
// ---------------------------------------------------------------------------

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_log_builtin_via_ct_print_full() {
    let fx = Fixture::new("log_builtin_test", &[]);
    let doc = record(&fx);

    let io = io_events(&doc);
    assert_eq!(io.len(), 3, "one receipt per log() call; got {io:?}");
    for (kind, _) in &io {
        assert_eq!(kind, "EvmEvent");
    }
    assert!(io[0].1.contains("len=8"), "got {}", io[0].1);
    assert!(io[0].1.contains("type=u64 value=42"), "got {}", io[0].1);
    assert!(
        io[1].1.contains("type=str value=\"hello\""),
        "got {}",
        io[1].1
    );
    assert!(
        io[2]
            .1
            .contains("type=struct Point value=Point { x: 1, y: 2 }"),
        "got {}",
        io[2].1
    );
    let lines = step_lines_in(&doc, &fx.main_sw());
    for needle in [
        "log(42u64);",
        "log(\"hello\");",
        "log(Point { x: 1, y: 2 });",
    ] {
        assert!(
            lines.contains(&fx.main_line(needle)),
            "a step on `{needle}`; got {lines:?}"
        );
    }
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_require_revert_via_ct_print_full() {
    // require(false, "boom"): the message is logged, then the script
    // reverts with the std FAILED_REQUIRE_SIGNAL.
    let fx = Fixture::new("require_revert_test", &[]);
    let doc = record(&fx);
    let io = io_events_with_metadata(&doc);
    assert_eq!(
        io.len(),
        2,
        "the logged message, then the revert; got {io:?}"
    );
    assert_eq!(io[0].0, "EvmEvent");
    assert!(
        io[0].1.contains("type=str value=\"boom\""),
        "got {}",
        io[0].1
    );
    assert_eq!(io[1].0, "Error");
    assert_eq!(io[1].2, "FuelRevert", "got {:?}", io[1]);
    assert!(
        io[1]
            .1
            .contains(&format!("code={}", 0xffff_ffff_ffff_0000u64)),
        "require reverts with FAILED_REQUIRE_SIGNAL; got {}",
        io[1].1
    );
    assert!(
        step_lines_in(&doc, &fx.main_sw()).contains(&fx.main_line("require(limit > 5, \"boom\");")),
        "a step on the require"
    );

    // revert(42): one Error carrying the code.
    let fx = Fixture::new("revert_test", &[]);
    let doc = record(&fx);
    let io = io_events_with_metadata(&doc);
    assert_eq!(io.len(), 1, "got {io:?}");
    assert_eq!(io[0].0, "Error");
    assert_eq!(io[0].2, "FuelRevert", "got {:?}", io[0]);
    assert!(io[0].1.contains("code=42"), "got {}", io[0].1);
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_hashing_via_ct_print_full() {
    let fx = Fixture::new("hashing_test", &[]);
    let doc = record(&fx);
    // Sway hashes a `Bytes` value as its encoding: the u64 big-endian length
    // followed by the bytes, here 0000000000000003_010203.
    // sha256 of that: Python hashlib.
    let sha = "b070698d25c7754918e53fd317b4fe4feddb041a79c78d35d5c8dd6e135fa745";
    // keccak256 (original Keccak padding) of the same preimage: a reference
    // Keccak-f[1600] implementation, checked against keccak256("").
    let keccak = "ca7bd7f2ef5b291ef5c8f0c16de710c72258e0adb456d25b3d2f8ecf7228ffb7";

    // Each digest is logged; the receipts carry all three values.
    let texts: Vec<String> = io_events(&doc).into_iter().map(|(_, t)| t).collect();
    assert_eq!(texts.len(), 3, "three log receipts; got {texts:?}");
    for (text, hex) in texts.iter().zip([sha, keccak, sha]) {
        assert!(text.contains("type=b256 "), "typed receipt: {text}");
        assert!(
            text.contains(&format!("value=0x{hex}")),
            "0x{hex} expected in {text}"
        );
    }

    // forc maps the calls of the first two `log` lines; it leaves the
    // third one's instructions unmapped, so no step of `log(digest_hash);`
    // exists to name that receipt after. A line names one receipt at most:
    // the third must not reuse `digest_keccak`.
    for (name, hex) in [("digest_sha", sha), ("digest_keccak", keccak)] {
        let v = only_value(&doc, name);
        assert_eq!(type_name(&doc, &v), "b256", "{name}");
        assert_bytes32(&v, hex, name);
    }
    assert!(
        !step_lines_in(&doc, &fx.main_sw()).contains(&fx.main_line("log(digest_hash);")),
        "forc 0.70.3 maps no instruction to `log(digest_hash);`; if it now does, \
         name that receipt too"
    );
    assert!(var_values(&doc, "digest_hash").is_empty());
}

/// The std-lib hash functions are recorded as call frames.
#[test]
#[ignore = "the source-level recorder hides Sway std-lib frames by design; whether \
            sha256/keccak256 should appear in the call table is an open product question"]
fn test_hashing_std_calls_in_call_table() {
    let fx = Fixture::new("hashing_test", &[]);
    let doc = record(&fx);
    for f in ["sha256", "keccak256"] {
        assert_eq!(
            frames_of(&doc, f).len(),
            1,
            "functions: {}",
            doc["functions"]
        );
    }
}

#[test]
#[cfg_attr(windows, ignore = "forc is not available on Windows")]
fn test_panic_receipt_emits_io_error() {
    let fx = Fixture::new("panic_receipt_test", &[]);
    let doc = record(&fx);

    let io = io_events_with_metadata(&doc);
    assert_eq!(io.len(), 1, "exactly one event for the panic; got {io:?}");
    let (kind, text, metadata) = &io[0];
    assert_eq!(kind, "Error");
    assert_eq!(metadata, "FuelPanic", "got {:?}", io[0]);
    assert!(
        text.contains("ArithmeticError"),
        "the panic reason; got {text}"
    );

    // The trace up to the panic is kept: the failing frame and its line.
    let divide = frames_of(&doc, "divide");
    assert_eq!(divide.len(), 1);
    assert_eq!(
        frame_step_lines(&doc, divide[0]).last(),
        Some(&fx.main_line("a / b")),
        "the last step is the division"
    );
    let args: Vec<i64> = divide[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| int(&a["value"]))
        .collect();
    assert_eq!(args, vec![10, 0]);
}
