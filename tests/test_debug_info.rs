//! Behaviour of the forc debug-symbol reader (`ForcDebugInfo`): loading the
//! JSON source map and the DWARF `debug_symbols.obj`, discovering them next
//! to the bytecode, and the instruction-index -> source-location map.

use std::path::{Path, PathBuf};

use codetracer_fuel_recorder::debug_info::{ForcDebugInfo, SourceLoc};

/// A JSON source map (`forc build -g <file>.json`) with the given `paths`,
/// `dependency_paths` and `(instruction index, path index, line, column)`
/// entries.
fn json_map(paths: &[&str], deps: &[&str], entries: &[(&str, usize, u32, u32)]) -> Vec<u8> {
    let map: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .map(|(index, path, line, col)| {
            (
                index.to_string(),
                serde_json::json!({"path": path, "range": {
                    "start": {"line": line, "col": col},
                    "end": {"line": line, "col": col + 1}}}),
            )
        })
        .collect();
    serde_json::json!({"dependency_paths": deps, "paths": paths, "map": map})
        .to_string()
        .into_bytes()
}

fn loc(path: &str, line: u32, column: u32) -> SourceLoc {
    SourceLoc {
        path: PathBuf::from(path),
        line,
        column,
    }
}

/// A little-endian ELF64 relocatable object holding the given sections.
fn elf_object(sections: &[(&str, Vec<u8>)]) -> Vec<u8> {
    const EHDR: usize = 64;
    const SHDR: usize = 64;
    let mut shstrtab = vec![0u8];
    let mut names = Vec::new();
    for (name, _) in sections {
        names.push(shstrtab.len() as u32);
        shstrtab.extend_from_slice(name.as_bytes());
        shstrtab.push(0);
    }
    let shstrtab_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");

    let mut body = Vec::new();
    let mut offsets = Vec::new();
    for (_, data) in sections {
        offsets.push(EHDR + body.len());
        body.extend_from_slice(data);
    }
    let shstrtab_offset = EHDR + body.len();
    body.extend_from_slice(&shstrtab);
    while !(EHDR + body.len()).is_multiple_of(8) {
        body.push(0);
    }
    let shoff = EHDR + body.len();
    let shnum = sections.len() + 2;

    let mut out = Vec::new();
    out.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&1u16.to_le_bytes()); // e_type: ET_REL
    out.extend_from_slice(&0u16.to_le_bytes()); // e_machine
    out.extend_from_slice(&1u32.to_le_bytes()); // e_version
    out.extend_from_slice(&0u64.to_le_bytes()); // e_entry
    out.extend_from_slice(&0u64.to_le_bytes()); // e_phoff
    out.extend_from_slice(&(shoff as u64).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    out.extend_from_slice(&(EHDR as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // e_phentsize
    out.extend_from_slice(&0u16.to_le_bytes()); // e_phnum
    out.extend_from_slice(&(SHDR as u16).to_le_bytes());
    out.extend_from_slice(&(shnum as u16).to_le_bytes());
    out.extend_from_slice(&((shnum - 1) as u16).to_le_bytes());
    assert_eq!(out.len(), EHDR);
    out.extend_from_slice(&body);

    let mut header = |name: u32, kind: u32, offset: usize, size: usize| {
        out.extend_from_slice(&name.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes()); // sh_flags
        out.extend_from_slice(&0u64.to_le_bytes()); // sh_addr
        out.extend_from_slice(&(offset as u64).to_le_bytes());
        out.extend_from_slice(&(size as u64).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // sh_link
        out.extend_from_slice(&0u32.to_le_bytes()); // sh_info
        out.extend_from_slice(&1u64.to_le_bytes()); // sh_addralign
        out.extend_from_slice(&0u64.to_le_bytes()); // sh_entsize
    };
    header(0, 0, 0, 0);
    for (i, (_, data)) in sections.iter().enumerate() {
        header(names[i], 1, offsets[i], data.len()); // SHT_PROGBITS
    }
    header(shstrtab_name, 3, shstrtab_offset, shstrtab.len()); // SHT_STRTAB
    out
}

/// A `debug_symbols.obj` shaped like forc's: a DWARF 5 unit whose line
/// table has the implicit column-0 row at address 0, rows at instruction
/// indices 3 (`src/main.sw` in the working directory `/proj`) and 4
/// (`a.sw` in the relative directory `lib`), and its end-of-sequence
/// address at 6.
fn dwarf_object() -> Vec<u8> {
    use gimli::write::{Address, DwarfUnit, EndianVec, LineProgram, LineString, Sections};
    use gimli::{Encoding, Format, LineEncoding, LittleEndian};

    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 5,
        address_size: 8,
    };
    let mut dwarf = DwarfUnit::new(encoding);
    let s = |v: &str| LineString::String(v.as_bytes().to_vec());
    let mut program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        s("/proj"),
        None,
        s("src/main.sw"),
        None,
    );
    let main = program.add_file(s("src/main.sw"), program.default_directory(), None);
    let lib = program.add_directory(s("lib"));
    let a = program.add_file(s("a.sw"), lib, None);

    program.begin_sequence(Some(Address::Constant(0)));
    for (address, file, line, column) in [(0, main, 1, 0), (3, main, 5, 9), (4, a, 2, 1)] {
        let row = program.row();
        row.address_offset = address;
        row.file = file;
        row.line = line;
        row.column = column;
        program.generate_row();
    }
    program.end_sequence(6);
    dwarf.unit.line_program = program;

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    dwarf.write(&mut sections).expect("DWARF writes");
    let mut out = Vec::new();
    sections
        .for_each(|id, data| -> Result<(), ()> {
            if !data.slice().is_empty() {
                out.push((id.name(), data.slice().to_vec()));
            }
            Ok(())
        })
        .unwrap();
    elf_object(&out)
}

// ---------------------------------------------------------------------------
// JSON source map
// ---------------------------------------------------------------------------

/// `first` is the entry with the lowest instruction index (indices are
/// numbers, not strings), and `entries` lists them in index order.
#[test]
fn entries_are_ordered_by_instruction_index() {
    let json = json_map(
        &["/p/main.sw"],
        &[],
        &[("20", 0, 7, 1), ("3", 0, 4, 5), ("100", 0, 9, 2)],
    );
    let info = ForcDebugInfo::from_json(&json).unwrap();
    assert_eq!(info.first(), Some(&loc("/p/main.sw", 4, 5)));
    let indices: Vec<usize> = info.entries().map(|(i, _)| i).collect();
    assert_eq!(indices, vec![3, 20, 100]);
}

/// `paths` lists each source file once, in the order the entries reach it.
#[test]
fn paths_lists_each_file_once() {
    let json = json_map(
        &["/p/main.sw", "/p/lib.sw"],
        &[],
        &[
            ("1", 0, 1, 1),
            ("2", 1, 1, 1),
            ("3", 0, 2, 1),
            ("4", 1, 2, 1),
        ],
    );
    let info = ForcDebugInfo::from_json(&json).unwrap();
    assert_eq!(
        info.paths(),
        vec![Path::new("/p/main.sw"), Path::new("/p/lib.sw")]
    );
}

/// Absolute paths and relative project paths are kept as written; a
/// dependency path (listed in `dependency_paths`) is resolved under
/// `~/.forc`, where forc keeps dependency sources.
#[test]
fn dependency_paths_resolve_under_forc_home() {
    let dep = "std-0.70.1/src/lib.sw";
    let json = json_map(
        &["/p/src/main.sw", "src/util.sw", dep],
        &[dep],
        &[("1", 0, 1, 1), ("2", 1, 1, 1), ("3", 2, 1, 1)],
    );
    let info = ForcDebugInfo::from_json(&json).unwrap();
    assert_eq!(
        info.lookup(1).unwrap().path,
        PathBuf::from("/p/src/main.sw")
    );
    assert_eq!(info.lookup(2).unwrap().path, PathBuf::from("src/util.sw"));
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("HOME (or USERPROFILE) is set");
    assert_eq!(info.lookup(3).unwrap().path, home.join(".forc").join(dep));
}

/// A map entry naming a path index past `paths`, or keyed by something that
/// is not an instruction index, makes the map invalid.
#[test]
fn malformed_json_maps_are_rejected() {
    let bad_path = json_map(&["/p/main.sw"], &[], &[("1", 1, 1, 1)]);
    assert!(ForcDebugInfo::from_json(&bad_path).is_err());
    let bad_key = json_map(&["/p/main.sw"], &[], &[("start", 0, 1, 1)]);
    assert!(ForcDebugInfo::from_json(&bad_key).is_err());
}

// ---------------------------------------------------------------------------
// DWARF line table
// ---------------------------------------------------------------------------

/// The DWARF line table is read as exact per-instruction entries: the
/// implicit column-0 row and the end-of-sequence address map nothing, and
/// file names are resolved against their directory and then the working
/// directory.
#[test]
fn dwarf_line_table_maps_instruction_indices() {
    let info = ForcDebugInfo::from_dwarf_object(&dwarf_object()).expect("object parses");
    let entries: Vec<(usize, SourceLoc)> = info.entries().map(|(i, l)| (i, l.clone())).collect();
    assert_eq!(
        entries,
        vec![
            (3, loc("/proj/src/main.sw", 5, 9)),
            (4, loc("/proj/lib/a.sw", 2, 1)),
        ]
    );
    assert!(info.lookup(0).is_none(), "the implicit row is dropped");
    assert!(
        info.lookup(6).is_none(),
        "the end of the sequence maps nothing"
    );
}

// ---------------------------------------------------------------------------
// Loading and discovery
// ---------------------------------------------------------------------------

/// `load` reads either form, telling them apart by content, and rejects
/// debug symbols that map no instruction.
#[test]
fn load_reads_either_form_and_rejects_empty_maps() {
    let dir = tempfile::tempdir().unwrap();
    let json = dir.path().join("app-debug_symbols.json");
    std::fs::write(&json, json_map(&["/p/main.sw"], &[], &[("2", 0, 3, 4)])).unwrap();
    let info = ForcDebugInfo::load(&json).expect("the JSON map loads");
    assert_eq!(info.lookup(2), Some(&loc("/p/main.sw", 3, 4)));

    let obj = dir.path().join("debug_symbols.obj");
    std::fs::write(&obj, dwarf_object()).unwrap();
    let info = ForcDebugInfo::load(&obj).expect("the DWARF object loads");
    assert_eq!(info.lookup(3), Some(&loc("/proj/src/main.sw", 5, 9)));

    let empty = dir.path().join("empty.json");
    std::fs::write(&empty, json_map(&[], &[], &[])).unwrap();
    assert!(ForcDebugInfo::load(&empty).is_err());
}

/// `discover` finds the debug symbols forc wrote next to `<name>.bin`,
/// preferring the complete JSON map over the DWARF object, and never
/// takes a directory for them.
#[test]
fn discover_prefers_the_json_map() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("app.bin");
    std::fs::write(&bin, [0u8; 4]).unwrap();
    assert_eq!(ForcDebugInfo::discover(&bin), None);

    let obj = dir.path().join("debug_symbols.obj");
    std::fs::write(&obj, b"obj").unwrap();
    std::fs::create_dir(dir.path().join("app-debug_symbols.json")).unwrap();
    assert_eq!(ForcDebugInfo::discover(&bin), Some(obj.clone()));

    let json = dir.path().join("debug_symbols.json");
    std::fs::write(&json, b"{}").unwrap();
    assert_eq!(ForcDebugInfo::discover(&bin), Some(json));

    let named = dir.path().join("app-debug_symbols.obj");
    std::fs::write(&named, b"obj").unwrap();
    std::fs::remove_file(dir.path().join("debug_symbols.json")).unwrap();
    assert_eq!(ForcDebugInfo::discover(&bin), Some(named));
}
