//! CLI entry point for the CodeTracer Fuel recorder.
//!
//! Supports the `record` subcommand which either:
//! - Builds a Sway project with `forc` and records it (when a project dir
//!   with Forc.toml is given)
//! - Records FuelVM bytecode from a .bin file (when --bytecode is given),
//!   using the forc debug symbols next to it for source locations
//!
//! # Usage
//!
//! ```text
//! codetracer-fuel-recorder record <PROJECT_DIR> --out-dir <output-dir>
//!
//! codetracer-fuel-recorder record --bytecode <FILE.bin> --out-dir <output-dir>
//! ```
//!
//! The recorder always writes traces in the canonical CodeTracer multi-stream
//! CTFS format (see `Recorder-CLI-Conventions.md` §4 in `codetracer-specs`).
//! No `--format` flag is exposed: human-readable conversion is handled
//! out-of-band by `ct print` (shipped with `codetracer-trace-format-nim`).
//!
//! # Environment variables
//!
//! * `CODETRACER_FUEL_RECORDER_OUT_DIR` — fallback for `--out-dir` when the
//!   flag is not given. The CLI flag always wins.
//! * `CODETRACER_FUEL_RECORDER_DISABLED` — set to `1` or `true` to skip
//!   recording entirely. The recorder still validates inputs (where
//!   applicable) but emits no trace artefacts.
//! * `CODETRACER_FUEL_RECORDER_LOG_LEVEL` — recorder log verbosity (advisory;
//!   the Fuel recorder currently logs to stderr unconditionally).

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use eyre::{Context, Result};

use codetracer_fuel_recorder::abi_decoder::AbiSchema;
use codetracer_fuel_recorder::debug_info::ForcDebugInfo;
use codetracer_fuel_recorder::interpreter::ContractCode;
use codetracer_fuel_recorder::recorder::FuelRecorder;
use codetracer_fuel_recorder::replay::{self, ReplayConfig};
use codetracer_fuel_recorder::source_level::{RecordedContract, write_disassembly};
use codetracer_fuel_recorder::source_map::SwaySourceMap;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Environment variable used as a fallback for `--out-dir` when the CLI
/// flag is omitted.  Convention: see `Recorder-CLI-Conventions.md` §5.
const ENV_OUT_DIR: &str = "CODETRACER_FUEL_RECORDER_OUT_DIR";

/// Environment variable that, when set to `1`/`true`, disables tracing
/// entirely — the recorder runs as a transparent pass-through.
const ENV_DISABLED: &str = "CODETRACER_FUEL_RECORDER_DISABLED";

/// Default output directory used when neither `--out-dir` nor
/// `CODETRACER_FUEL_RECORDER_OUT_DIR` is set.
const DEFAULT_OUT_DIR: &str = "./ct-traces/";

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

/// CodeTracer Fuel recorder -- record Sway/FuelVM execution traces.
///
/// Traces are always written in the canonical CTFS multi-stream format.
/// To convert a recorded `.ct` bundle to JSON / text for inspection, use
/// `ct print` from `codetracer-trace-format-nim`.
#[derive(Debug, Parser)]
#[command(
    name = "codetracer-fuel-recorder",
    version,
    about = "Record Sway smart-contract execution traces for CodeTracer (CTFS-only). \
             Use `ct print` from codetracer-trace-format-nim for human-readable conversion.",
    long_about = "Record Sway/FuelVM execution traces for CodeTracer.\n\
                  \n\
                  Output is always written in the canonical CodeTracer CTFS\n\
                  multi-stream format. Use `ct print` (shipped with the\n\
                  codetracer-trace-format-nim sibling) to convert a recorded\n\
                  `.ct` bundle to JSON or other human-readable forms.\n\
                  \n\
                  Environment variables:\n\
                    CODETRACER_FUEL_RECORDER_OUT_DIR    fallback for --out-dir\n\
                    CODETRACER_FUEL_RECORDER_DISABLED   set to 1/true to skip recording\n\
                    CODETRACER_FUEL_RECORDER_LOG_LEVEL  log verbosity (advisory)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Build and record a Sway project, or record raw FuelVM bytecode.
    ///
    /// When PROJECT_DIR is given (must contain a Forc.toml), compiles and
    /// executes the Sway project. When --bytecode is given, executes raw
    /// FuelVM bytecode from a .bin file.
    Record(RecordArgs),

    /// Replay an on-chain transaction from a fuel-core node.
    ///
    /// Fetches a transaction by ID from a fuel-core GraphQL API, extracts
    /// involved contracts, fetches their bytecode, and replays via dryRun
    /// or historical execution.
    Replay(ReplayArgs),

    /// Print version information.
    Version,
}

#[derive(Debug, clap::Args)]
struct RecordArgs {
    /// Path to the Sway project directory (must contain Forc.toml).
    /// Not required when --bytecode is provided.
    project_dir: Option<PathBuf>,

    /// Path to a raw FuelVM bytecode file (.bin).
    #[arg(long = "bytecode")]
    bytecode: Option<PathBuf>,

    /// Directory where the trace files will be written.
    ///
    /// The directory will be created if it does not exist.  Falls back to
    /// the `CODETRACER_FUEL_RECORDER_OUT_DIR` environment variable when the
    /// flag is omitted.
    #[arg(short = 'o', long = "out-dir")]
    out_dir: Option<PathBuf>,

    /// Path to a Sway ABI JSON file (e.g. `out/debug/<name>-abi.json`).
    #[arg(long = "abi")]
    abi: Option<PathBuf>,

    /// forc debug symbols for --bytecode: the `debug_symbols.obj` (DWARF)
    /// or a JSON source map from `forc build -g <file>.json`.
    ///
    /// Defaults to the debug symbols forc wrote next to the bytecode.
    /// Without any, the trace steps through a disassembly listing written
    /// to the output directory.
    #[arg(long = "debug-symbols")]
    debug_symbols: Option<PathBuf>,

    /// GraphQL debug API endpoint for remote tracing fallback.
    ///
    /// When provided, the recorder can use fuel-core's GraphQL debug API
    /// instead of embedded fuel-vm execution. Requires fuel-core to be
    /// running with --debug. Note: this is slow (one round-trip per
    /// instruction) and is only recommended as a fallback.
    #[arg(long = "graphql-endpoint")]
    graphql_endpoint: Option<String>,
}

#[derive(Debug, clap::Args)]
struct ReplayArgs {
    /// GraphQL RPC URL of the fuel-core node.
    #[arg(long = "rpc-url", default_value = "http://localhost:4000/v1/graphql")]
    rpc_url: String,

    /// Transaction ID to replay (hex string with 0x prefix).
    #[arg(long = "tx-id")]
    tx_id: String,

    /// Directory containing forc build output for source maps.
    ///
    /// When provided, the replayer will look for source maps in
    /// `<source-dir>/out/debug/` to enable source-level debugging.
    /// Without this, only disassembly-level replay is available.
    #[arg(long = "source-dir")]
    source_dir: Option<PathBuf>,

    /// Directory where the replay output will be written.
    ///
    /// Falls back to `CODETRACER_FUEL_RECORDER_OUT_DIR` when omitted.
    #[arg(short = 'o', long = "out-dir")]
    out_dir: Option<PathBuf>,

    /// Enable historical execution (state rewind) for replay at the
    /// original block height. Requires fuel-core running with
    /// --historical-execution flag.
    #[arg(long = "historical-execution")]
    historical_execution: bool,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve the effective output directory:
///   1. `--out-dir` if given on the CLI.
///   2. `CODETRACER_FUEL_RECORDER_OUT_DIR` env var.
///   3. `DEFAULT_OUT_DIR` ("./ct-traces/").
fn resolve_out_dir(cli_out_dir: Option<PathBuf>) -> PathBuf {
    if let Some(path) = cli_out_dir {
        return path;
    }
    if let Some(value) = std::env::var_os(ENV_OUT_DIR)
        && !value.is_empty()
    {
        return PathBuf::from(value);
    }
    PathBuf::from(DEFAULT_OUT_DIR)
}

/// Whether the recorder is disabled via env var.  When true, the CLI
/// must execute its target operation in pass-through mode without
/// emitting any trace artefacts.
fn recording_disabled() -> bool {
    match std::env::var(ENV_DISABLED) {
        Ok(value) => {
            let v = value.trim();
            v == "1" || v.eq_ignore_ascii_case("true")
        }
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Record(args) => record(args),
        Commands::Replay(args) => run_replay(args),
        Commands::Version => {
            println!("codetracer-fuel-recorder {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// `record` implementation
// ---------------------------------------------------------------------------

/// Execute the `record` subcommand.
fn record(args: RecordArgs) -> Result<()> {
    if recording_disabled() {
        // Pass-through: the Fuel recorder doesn't run a separate target
        // process — it executes the Sway project / bytecode itself — so
        // disabling recording simply means "don't emit any trace artefacts".
        eprintln!("{ENV_DISABLED} is set; skipping trace recording (no output written).");
        return Ok(());
    }

    let out_dir = resolve_out_dir(args.out_dir);

    // Load ABI if provided
    let abi = match &args.abi {
        Some(abi_path) => Some(load_abi(abi_path)?),
        None => None,
    };

    if let Some(bytecode_path) = &args.bytecode {
        let debug_symbols = match &args.debug_symbols {
            Some(path) => Some(path.clone()),
            None => ForcDebugInfo::discover(bytecode_path),
        };
        return record_bytecode(bytecode_path, debug_symbols.as_deref(), &out_dir, abi, None);
    }

    // Project dir mode: build the Sway project with forc, then record it.
    let project_dir_arg = args
        .project_dir
        .ok_or_else(|| eyre::eyre!("either PROJECT_DIR or --bytecode must be provided"))?;

    let canonical_arg = project_dir_arg
        .canonicalize()
        .with_context(|| format!("project directory not found: {}", project_dir_arg.display()))?;

    // If given a .sw file (e.g. from `ct record path/to/src/main.sw`), walk up
    // to the enclosing Sway project directory containing `Forc.toml`.
    let project_dir = if canonical_arg.is_file() {
        canonical_arg
            .ancestors()
            .skip(1)
            .find(|dir| dir.join("Forc.toml").is_file())
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                eyre::eyre!(
                    "no Forc.toml found in any parent of: {}",
                    canonical_arg.display()
                )
            })?
    } else {
        canonical_arg
    };

    let forc_toml = project_dir.join("Forc.toml");
    if !forc_toml.exists() {
        return Err(eyre::eyre!(
            "no Forc.toml found in project directory: {}",
            project_dir.display()
        ));
    }

    // Build into a private directory so recording never rewrites the
    // project's own `out/`.
    let build_dir = tempfile::Builder::new()
        .prefix("codetracer-fuel-forc-")
        .tempdir()
        .context("cannot create a build directory for forc")?;
    forc_build(&project_dir, build_dir.path())?;

    let bytecode_path = single_bin_in(build_dir.path())?;
    let debug_symbols = ForcDebugInfo::discover(&bytecode_path).ok_or_else(|| {
        eyre::eyre!(
            "forc build of {} produced no debug symbols in {}",
            project_dir.display(),
            build_dir.path().display()
        )
    })?;
    let abi = match abi {
        Some(abi) => Some(abi),
        None => {
            let stem = bytecode_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let abi_path = build_dir.path().join(format!("{stem}-abi.json"));
            if abi_path.is_file() {
                Some(load_abi(&abi_path)?)
            } else {
                None
            }
        }
    };

    // Contracts the program depends on are built and deployed before it
    // runs, as forc's `[contract-dependencies]` describe them.
    let mut contract_builds = Vec::new();
    let mut contracts = Vec::new();
    for dep in contract_dependencies(&project_dir)? {
        let build = tempfile::Builder::new()
            .prefix("codetracer-fuel-forc-")
            .tempdir()
            .context("cannot create a build directory for forc")?;
        contracts.push(build_contract(&dep.dir, build.path(), dep.salt)?);
        contract_builds.push(build);
    }
    let program_source = project_entry_source(&project_dir)?;
    if contracts.is_empty() {
        return record_bytecode(
            &bytecode_path,
            Some(&debug_symbols),
            &out_dir,
            abi,
            Some(&program_source),
        );
    }

    let bytecode = std::fs::read(&bytecode_path)
        .with_context(|| format!("failed to read bytecode file: {}", bytecode_path.display()))?;
    let program_name = bytecode_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("fuel-program");
    let recorder = match abi {
        Some(abi) => FuelRecorder::with_abi(program_name, &out_dir, abi),
        None => FuelRecorder::new(program_name, &out_dir),
    };
    let debug = ForcDebugInfo::load(&debug_symbols)?;
    recorder.record_with_contracts(bytecode, &debug, &contracts, Some(&program_source))?;
    eprintln!("Trace output written to {}", out_dir.display());
    Ok(())
}

/// A `[contract-dependencies]` entry with local source: the contract's
/// project directory and the salt forc derives its `CONTRACT_ID` with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ContractDependency {
    dir: PathBuf,
    salt: fuel_types::Salt,
}

/// The contract dependencies of `project_dir`, and of theirs, each once,
/// dependencies first.
///
/// Both forms forc accepts are read: `name = { path = "...", salt = "0x..." }`
/// under `[contract-dependencies]`, and a `[contract-dependencies.name]`
/// table. Only path dependencies can be recorded: a contract that comes
/// from a registry or git has no local source to build here.
fn contract_dependencies(project_dir: &Path) -> Result<Vec<ContractDependency>> {
    fn visit(
        dir: &Path,
        path: &mut Vec<PathBuf>,
        seen: &mut Vec<ContractDependency>,
    ) -> Result<()> {
        if let Some(at) = path.iter().position(|p| p == dir) {
            let cycle: Vec<String> = path[at..]
                .iter()
                .chain(std::iter::once(&dir.to_path_buf()))
                .map(|p| p.display().to_string())
                .collect();
            return Err(eyre::eyre!(
                "contract dependency cycle: {}",
                cycle.join(" -> ")
            ));
        }
        path.push(dir.to_path_buf());
        let toml_path = dir.join("Forc.toml");
        let toml = std::fs::read_to_string(&toml_path)
            .with_context(|| format!("cannot read {}", toml_path.display()))?;
        let entries = parse_contract_dependencies(&toml)
            .map_err(|e| eyre::eyre!("{}: {e}", toml_path.display()))?;
        for (name, fields) in entries {
            let field = |key: &str| {
                fields
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            };
            let Some(rel) = field("path") else {
                return Err(eyre::eyre!(
                    "{}: contract dependency `{name}` has no local `path`; only path \
                     dependencies can be built and deployed for recording",
                    toml_path.display()
                ));
            };
            let salt = match field("salt") {
                None => fuel_types::Salt::zeroed(),
                // fuel-types' parser takes one optional `0x` itself.
                Some(text) => text.parse().map_err(|e| {
                    eyre::eyre!(
                        "{}: contract dependency `{name}` has a bad salt `{text}`: {e}",
                        toml_path.display()
                    )
                })?,
            };
            let dep = ContractDependency {
                dir: dir
                    .join(rel)
                    .canonicalize()
                    .with_context(|| format!("contract dependency not found: {rel}"))?,
                salt,
            };
            if !seen.contains(&dep) {
                visit(&dep.dir, path, seen)?;
                seen.push(dep);
            }
        }
        path.pop();
        Ok(())
    }
    let mut seen = Vec::new();
    let root = project_dir
        .canonicalize()
        .with_context(|| format!("project not found: {}", project_dir.display()))?;
    visit(&root, &mut Vec::new(), &mut seen)?;
    Ok(seen)
}

/// The project's entry source file: `src/<entry>` from `Forc.toml`, or
/// `src/main.sw` when `entry` is omitted, which is forc's default.
fn project_entry_source(project_dir: &Path) -> Result<PathBuf> {
    let toml_path = project_dir.join("Forc.toml");
    let toml = std::fs::read_to_string(&toml_path)
        .with_context(|| format!("cannot read {}", toml_path.display()))?;
    let entry = forc_project_entry(&toml).unwrap_or_else(|| "main.sw".to_string());
    let path = project_dir.join("src").join(entry);
    Ok(path.canonicalize().unwrap_or(path))
}

/// The `entry` field of the `[project]` table, if the manifest names one.
fn forc_project_entry(toml: &str) -> Option<String> {
    let mut in_project = false;
    for raw in toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_project = header.trim() == "project";
            continue;
        }
        if !in_project {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "entry" {
            continue;
        }
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        if !unquoted.is_empty() {
            return Some(unquoted.to_string());
        }
    }
    None
}

/// The `[contract-dependencies]` entries of a `Forc.toml`, in order, each
/// as its name and its `key = "string"` fields. A dependency given as a
/// bare string (a version) has no fields.
fn parse_contract_dependencies(toml: &str) -> Result<Vec<(String, Vec<(String, String)>)>> {
    /// The byte offsets in `text` that are outside strings, with their
    /// characters. A basic string (`"..."`) may escape a quote with `\`.
    fn outside_strings(text: &str) -> Vec<(usize, char)> {
        let mut out = Vec::new();
        let (mut quote, mut escaped) = (None, false);
        for (i, c) in text.char_indices() {
            match quote {
                None => {
                    if c == '"' || c == '\'' {
                        quote = Some(c);
                    } else {
                        out.push((i, c));
                    }
                }
                Some(_) if escaped => escaped = false,
                Some('"') if c == '\\' => escaped = true,
                Some(q) if c == q => quote = None,
                Some(_) => {}
            }
        }
        out
    }
    /// `text` up to a `#` that is not inside a string.
    fn strip_comment(text: &str) -> &str {
        match outside_strings(text).into_iter().find(|(_, c)| *c == '#') {
            Some((i, _)) => &text[..i],
            None => text,
        }
    }
    /// `text` split at each `sep` that is not inside a string.
    fn split_outside_strings(text: &str, sep: char) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut from = 0;
        for (i, c) in outside_strings(text) {
            if c == sep {
                parts.push(&text[from..i]);
                from = i + c.len_utf8();
            }
        }
        parts.push(&text[from..]);
        parts
    }
    /// The value of a string literal: a basic string's escapes resolved, a
    /// literal (`'...'`) one as written.
    fn unquote(text: &str) -> Option<String> {
        let t = text.trim();
        if let Some(lit) = t.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
            return Some(lit.to_string());
        }
        let inner = t.strip_prefix('"')?.strip_suffix('"')?;
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                // `\uXXXX` / `\UXXXXXXXX`: a Unicode scalar value.
                u @ ('u' | 'U') => {
                    let len = if u == 'u' { 4 } else { 8 };
                    let digits: String = chars.by_ref().take(len).collect();
                    if digits.len() != len {
                        return None;
                    }
                    out.push(char::from_u32(u32::from_str_radix(&digits, 16).ok()?)?);
                }
                other => out.push(other),
            }
        }
        Some(out)
    }
    /// `key = value`, split at the first `=` outside strings, with a
    /// dotted key (`name.path`) split into its parts.
    fn key_value(line: &str) -> Option<(Vec<String>, &str)> {
        let (at, _) = outside_strings(line).into_iter().find(|(_, c)| *c == '=')?;
        let key = split_outside_strings(&line[..at], '.')
            .into_iter()
            .map(|part| {
                let part = part.trim();
                unquote(part).unwrap_or_else(|| part.to_string())
            })
            .collect();
        Some((key, line[at + 1..].trim()))
    }
    fn fields(text: &str) -> Result<Vec<(String, String)>> {
        let Some(inner) = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')) else {
            // `name = "1.0"`: a registry version, no fields.
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for part in split_outside_strings(inner, ',') {
            if part.trim().is_empty() {
                continue;
            }
            let (key, value) = key_value(part)
                .ok_or_else(|| eyre::eyre!("cannot read `{}` in `{text}`", part.trim()))?;
            if let Some(value) = unquote(value) {
                out.push((key.join("."), value));
            }
        }
        Ok(out)
    }

    enum Section {
        Other,
        Inline,
        Table(usize),
    }
    let mut section = Section::Other;
    let mut entries: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in toml.lines().map(|l| strip_comment(l).trim()) {
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            // A header's dotted key may space its dots and quote its parts.
            let parts: Vec<String> = split_outside_strings(header, '.')
                .into_iter()
                .map(|part| {
                    let part = part.trim();
                    unquote(part).unwrap_or_else(|| part.to_string())
                })
                .collect();
            section = match parts.as_slice() {
                [table] if table == "contract-dependencies" => Section::Inline,
                [table, name] if table == "contract-dependencies" => {
                    entries.push((name.clone(), Vec::new()));
                    Section::Table(entries.len() - 1)
                }
                _ => Section::Other,
            };
            continue;
        }
        match section {
            Section::Other => {}
            Section::Inline => {
                let (key, value) =
                    key_value(line).ok_or_else(|| eyre::eyre!("cannot read `{line}`"))?;
                match key.split_first() {
                    // `name = { path = "..." }` or `name = "1.0"`.
                    Some((name, [])) => entries.push((name.clone(), fields(value)?)),
                    // A dotted key: `name.path = "..."`.
                    Some((name, field)) => {
                        let at = match entries.iter().position(|(n, _)| n == name) {
                            Some(at) => at,
                            None => {
                                entries.push((name.clone(), Vec::new()));
                                entries.len() - 1
                            }
                        };
                        if let Some(value) = unquote(value) {
                            entries[at].1.push((field.join("."), value));
                        }
                    }
                    None => return Err(eyre::eyre!("cannot read `{line}`")),
                }
            }
            Section::Table(i) => {
                let (key, value) =
                    key_value(line).ok_or_else(|| eyre::eyre!("cannot read `{line}`"))?;
                if let Some(value) = unquote(value) {
                    entries[i].1.push((key.join("."), value));
                }
            }
        }
    }
    Ok(entries)
}

/// Build the contract project in `dir` into `out_dir` and load what
/// recording it needs: code, initial storage, debug symbols and ABI.
fn build_contract(dir: &Path, out_dir: &Path, salt: fuel_types::Salt) -> Result<RecordedContract> {
    forc_build(dir, out_dir)?;
    let bin = single_bin_in(out_dir)?;
    let stem = bin
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let bytecode = std::fs::read(&bin)
        .with_context(|| format!("failed to read bytecode file: {}", bin.display()))?;
    let symbols = ForcDebugInfo::discover(&bin).ok_or_else(|| {
        eyre::eyre!(
            "forc build of {} produced no debug symbols in {}",
            dir.display(),
            out_dir.display()
        )
    })?;
    let debug = ForcDebugInfo::load(&symbols)?;
    let abi_path = out_dir.join(format!("{stem}-abi.json"));
    let abi = if abi_path.is_file() {
        Some(load_abi(&abi_path)?)
    } else {
        None
    };
    let slots_path = out_dir.join(format!("{stem}-storage_slots.json"));
    let storage_slots = if slots_path.is_file() {
        let json = std::fs::read_to_string(&slots_path)
            .with_context(|| format!("cannot read {}", slots_path.display()))?;
        parse_storage_slots(&json)
            .with_context(|| format!("cannot parse {}", slots_path.display()))?
    } else {
        Vec::new()
    };
    Ok(RecordedContract {
        code: ContractCode {
            bytecode,
            storage_slots,
            salt,
        },
        debug,
        abi,
    })
}

/// Parse forc's `<name>-storage_slots.json`: `[{"key": hex, "value": hex}]`.
fn parse_storage_slots(json: &str) -> Result<Vec<fuel_tx::StorageSlot>> {
    let doc: serde_json::Value = serde_json::from_str(json)?;
    let bytes32 = |v: &serde_json::Value| -> Result<fuel_types::Bytes32> {
        let text = v
            .as_str()
            .ok_or_else(|| eyre::eyre!("expected a hex string, got {v}"))?;
        text.trim_start_matches("0x")
            .parse()
            .map_err(|e| eyre::eyre!("bad storage slot word {text}: {e}"))
    };
    doc.as_array()
        .ok_or_else(|| eyre::eyre!("expected an array of storage slots"))?
        .iter()
        .map(|slot| {
            Ok(fuel_tx::StorageSlot::new(
                bytes32(&slot["key"])?,
                bytes32(&slot["value"])?,
            ))
        })
        .collect()
}

/// Read and parse a Sway ABI JSON file.
fn load_abi(path: &Path) -> Result<AbiSchema> {
    let abi_json = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read ABI file: {}", path.display()))?;
    AbiSchema::from_json(&abi_json)
        .with_context(|| format!("failed to parse ABI file: {}", path.display()))
}

/// Run `forc build` for `project_dir`, placing the artefacts in `out_dir`.
fn forc_build(project_dir: &Path, out_dir: &Path) -> Result<()> {
    eprintln!("Building {} with forc", project_dir.display());
    let mut cmd = std::process::Command::new("forc");
    cmd.arg("build")
        .arg("--path")
        .arg(project_dir)
        .arg("--output-directory")
        .arg(out_dir)
        // The JSON source map is complete; forc's default DWARF form drops
        // its last entry.
        .arg("--output-debug")
        .arg(out_dir.join("debug_symbols.json"));
    if project_dir.join("Forc.lock").is_file() {
        cmd.arg("--offline");
    }
    let output = cmd.output().map_err(|e| {
        eyre::eyre!(
            "recording a Sway project needs `forc` (the Sway toolchain, 0.70.x) on PATH \
                 to build {}: {e}. Install forc, or build the project yourself and record \
                 the result with --bytecode <project>/out/debug/<name>.bin",
            project_dir.display()
        )
    })?;
    if !output.status.success() {
        return Err(eyre::eyre!(
            "forc build failed for {} ({}):\n{}{}",
            project_dir.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

/// The one `.bin` bytecode file forc wrote into `dir`.
fn single_bin_in(dir: &Path) -> Result<PathBuf> {
    let bins: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read forc output: {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "bin"))
        .collect();
    match bins.as_slice() {
        [bin] => Ok(bin.clone()),
        [] => Err(eyre::eyre!(
            "forc build produced no bytecode in {}",
            dir.display()
        )),
        _ => Err(eyre::eyre!(
            "forc build produced several bytecode files in {}: {bins:?}",
            dir.display()
        )),
    }
}

/// Record a trace from FuelVM bytecode.
///
/// With forc debug symbols the trace is source-level: real source files,
/// lines and function frames. Without them there is no source to point
/// at, so the trace steps through a disassembly listing of the bytecode
/// written next to the trace (line `n` = instruction `n - 1`).
fn record_bytecode(
    bytecode_path: &Path,
    debug_symbols: Option<&Path>,
    out_dir: &Path,
    abi: Option<AbiSchema>,
    program_source: Option<&Path>,
) -> Result<()> {
    let bytecode = std::fs::read(bytecode_path)
        .with_context(|| format!("failed to read bytecode file: {}", bytecode_path.display()))?;

    let program_name = bytecode_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("fuel-program");

    let recorder = if let Some(abi) = abi {
        FuelRecorder::with_abi(program_name, out_dir, abi)
    } else {
        FuelRecorder::new(program_name, out_dir)
    };

    if let Some(symbols) = debug_symbols {
        let debug = ForcDebugInfo::load(symbols)?;
        eprintln!("Using debug symbols {}", symbols.display());
        recorder.record_with_debug_info(bytecode, &debug, program_source)?;
    } else {
        eprintln!(
            "warning: no forc debug symbols found next to {}; recording against a \
             disassembly listing (pass --debug-symbols for source-level traces)",
            bytecode_path.display()
        );
        std::fs::create_dir_all(out_dir)
            .with_context(|| format!("cannot create output dir: {}", out_dir.display()))?;
        let listing = out_dir
            .canonicalize()
            .unwrap_or_else(|_| out_dir.to_path_buf())
            .join(format!("{program_name}.fuelasm"));
        write_disassembly(&bytecode, &listing)?;
        let num_instructions = bytecode.len() / 4;
        let entries: Vec<(usize, PathBuf, u32)> = (0..num_instructions)
            .map(|i| (i, listing.clone(), (i + 1) as u32))
            .collect();
        let source_map = SwaySourceMap::from_line_mapping(entries);
        recorder.record(bytecode, &source_map, &listing)?;
    }

    eprintln!("Trace output written to {}", out_dir.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// `replay` implementation
// ---------------------------------------------------------------------------

/// Execute the `replay` subcommand.
fn run_replay(args: ReplayArgs) -> Result<()> {
    if recording_disabled() {
        eprintln!("{ENV_DISABLED} is set; skipping replay (no output written).");
        return Ok(());
    }

    let out_dir = resolve_out_dir(args.out_dir);

    let config = ReplayConfig {
        rpc_url: args.rpc_url,
        tx_id: args.tx_id,
        source_dir: args.source_dir,
        output_dir: out_dir,
        historical_execution: args.historical_execution,
    };

    let summary = replay::replay_transaction(&config)?;

    eprintln!();
    eprintln!("Replay complete:");
    eprintln!("  Transaction: {}", summary.tx_id);
    if let Some(height) = summary.block_height {
        eprintln!("  Block height: {}", height);
    }
    eprintln!("  Contracts: {}", summary.contract_ids.len());
    eprintln!("  Bytecode fetched: {}", summary.contracts_with_bytecode);
    eprintln!("  Source maps: {}", summary.has_source_maps);
    eprintln!("  Dry run receipts: {}", summary.dry_run_receipts);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(root: &Path, name: &str, deps: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Forc.toml"),
            format!("[project]\nname = \"{name}\"\nentry = \"main.sw\"\n\n{deps}"),
        )
        .unwrap();
        dir.canonicalize().unwrap()
    }

    /// Both spellings forc accepts, with keys whose names contain `path`.
    #[test]
    fn contract_dependencies_reads_inline_and_table_forms() {
        let root = tempfile::tempdir().unwrap();
        let leaf = package(root.path(), "leaf", "");
        let xpath = package(root.path(), "xpath_c", "");
        let tabled = package(root.path(), "tabled", "");
        let script = package(
            root.path(),
            "script",
            "[contract-dependencies]\n\
             xpath_c = { path = \"../xpath_c\" }\n\
             leaf = { path = \"../leaf\", salt = \"0x0000000000000000000000000000000000000000000000000000000000000001\" } # salted\n\
             \n[contract-dependencies.tabled]\npath = \"../tabled\"\n",
        );
        let deps = contract_dependencies(&script).expect("dependencies");
        let dirs: Vec<PathBuf> = deps.iter().map(|d| d.dir.clone()).collect();
        assert_eq!(dirs, vec![xpath, leaf, tabled]);
        let salt: fuel_types::Salt = format!("{:064x}", 1).parse().unwrap();
        assert_eq!(
            deps.iter().map(|d| d.salt).collect::<Vec<_>>(),
            vec![fuel_types::Salt::zeroed(), salt, fuel_types::Salt::zeroed()],
            "the `salt` forc derives CONTRACT_ID with is kept"
        );
    }

    /// Dotted keys and escaped quotes are TOML too.
    #[test]
    fn contract_dependencies_reads_dotted_keys_and_escapes() {
        let entries = parse_contract_dependencies(
            "[contract-dependencies]\n\
             dotted.path = \"../dotted\"\n\
             dotted.salt = \"0x01\"\n\
             quoted = { path = \"../q\\\"x # y\", salt = \"0x02\" } # comment\n",
        )
        .expect("parses");
        assert_eq!(
            entries,
            vec![
                (
                    "dotted".to_string(),
                    vec![
                        ("path".to_string(), "../dotted".to_string()),
                        ("salt".to_string(), "0x01".to_string())
                    ]
                ),
                (
                    "quoted".to_string(),
                    vec![
                        ("path".to_string(), "../q\"x # y".to_string()),
                        ("salt".to_string(), "0x02".to_string())
                    ]
                ),
            ]
        );
    }

    /// Table headers may space their dots; `\\u` escapes are decoded; a
    /// salt has exactly one optional `0x`.
    #[test]
    fn contract_dependencies_read_spaced_headers_and_unicode_escapes() {
        let entries = parse_contract_dependencies(
            "[ contract-dependencies . spaced ]\npath = \"..\\u002Fspaced\"\n",
        )
        .expect("parses");
        assert_eq!(
            entries,
            vec![(
                "spaced".to_string(),
                vec![("path".to_string(), "../spaced".to_string())]
            )]
        );

        let root = tempfile::tempdir().unwrap();
        package(root.path(), "leaf", "");
        let script = package(
            root.path(),
            "script",
            &format!(
                "[contract-dependencies]\nleaf = {{ path = \"../leaf\", salt = \"0x0x{}\" }}\n",
                "0".repeat(64)
            ),
        );
        let err = contract_dependencies(&script).unwrap_err();
        assert!(err.to_string().contains("bad salt"), "{err}");
    }

    /// Two dependencies that share a dependency are not a cycle: the
    /// shared one is built once, before both.
    #[test]
    fn contract_dependency_diamonds_are_not_cycles() {
        let root = tempfile::tempdir().unwrap();
        let d = package(root.path(), "d", "");
        let b = package(
            root.path(),
            "b",
            "[contract-dependencies]\nd = { path = \"../d\" }\n",
        );
        let c = package(
            root.path(),
            "c",
            "[contract-dependencies]\nd = { path = \"../d\" }\n",
        );
        let a = package(
            root.path(),
            "a",
            "[contract-dependencies]\nb = { path = \"../b\" }\nc = { path = \"../c\" }\n",
        );
        let dirs: Vec<PathBuf> = contract_dependencies(&a)
            .expect("a diamond is fine")
            .into_iter()
            .map(|dep| dep.dir)
            .collect();
        assert_eq!(dirs, vec![d, b, c]);
    }

    /// Two contracts that depend on each other are an error, not an
    /// endless recursion.
    #[test]
    fn contract_dependency_cycles_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        package(
            root.path(),
            "a",
            "[contract-dependencies]\nb = { path = \"../b\" }\n",
        );
        package(
            root.path(),
            "b",
            "[contract-dependencies]\na = { path = \"../a\" }\n",
        );
        let err = contract_dependencies(&root.path().join("a")).unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
    }

    /// `[project] entry` is read when present; other tables are ignored.
    #[test]
    fn forc_project_entry_reads_the_project_table() {
        assert_eq!(
            forc_project_entry("[project]\nname = \"p\"\nentry = \"start.sw\"\n"),
            Some("start.sw".to_string())
        );
        assert_eq!(
            forc_project_entry("[project]\nname = \"p\"\n\n[dependencies]\nentry = \"nope.sw\"\n"),
            None
        );
        assert_eq!(forc_project_entry("[project]\nname = \"p\"\n"), None);
    }
}
