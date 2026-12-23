//! Unpacks an Xbox 360 XEX2 binary (such as `xam.xex`) into a flat virtual-memory PE image
//! and emits symbol metadata + Ghidra/IDA helper scripts for C decompilation.
//!
//! Usage: unpack_xex <input.xex> <output_dir>
//! Note: The output contains console image data — keep <output_dir> outside the repository.

use byteorder::{BigEndian, ByteOrder, LittleEndian};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use xenon_emu::kernel::exports::{get_xam_name, get_xboxkrnl_name};
use xenon_emu::loader::pe::PeSection;
use xenon_emu::loader::{PeImage, XexFile};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportEntry {
    ordinal: u32,
    address: u32,
    name: String,
    source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportEntry {
    library: String,
    ordinal: u16,
    address: u32,
    kind: &'static str,
    name: String,
}

fn read_be_u32(image: &[u8], image_base: u32, vaddr: u32) -> Option<u32> {
    let off = vaddr.checked_sub(image_base)? as usize;
    image.get(off..off + 4).map(BigEndian::read_u32)
}

fn read_le_u32(image: &[u8], image_base: u32, vaddr: u32) -> Option<u32> {
    let off = vaddr.checked_sub(image_base)? as usize;
    image.get(off..off + 4).map(LittleEndian::read_u32)
}

fn read_le_u16(image: &[u8], image_base: u32, vaddr: u32) -> Option<u16> {
    let off = vaddr.checked_sub(image_base)? as usize;
    image.get(off..off + 2).map(LittleEndian::read_u16)
}

fn read_cstr(image: &[u8], image_base: u32, vaddr: u32, max_len: usize) -> Option<String> {
    let off = vaddr.checked_sub(image_base)? as usize;
    let slice = image.get(off..image.len().min(off + max_len))?;
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8(slice[..end].to_vec()).ok()
}

fn resolve_known_export(module_name: &str, ordinal: u16) -> Option<&'static str> {
    let lower = module_name.to_ascii_lowercase();
    if lower.contains("xam") {
        get_xam_name(ordinal)
    } else if lower.contains("xboxkrnl") {
        get_xboxkrnl_name(ordinal)
    } else {
        None
    }
}

fn sanitize_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, ch) in s.chars().enumerate() {
        let valid = ch.is_ascii_alphanumeric() || ch == '_';
        if i == 0 && ch.is_ascii_digit() {
            out.push('_');
        }
        out.push(if valid { ch } else { '_' });
    }
    if out.is_empty() {
        "_unnamed".to_string()
    } else {
        out
    }
}

fn extract_pe_name_map(
    image: &[u8],
    image_base: u32,
    exports_by_name_off: Option<u32>,
) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let Some(off) = exports_by_name_off else {
        return map;
    };
    let dir = image_base.wrapping_add(off);
    let Some(names_count) = read_le_u32(image, image_base, dir + 0x18) else {
        return map;
    };
    let Some(func_tbl_rel) = read_le_u32(image, image_base, dir + 0x1C) else {
        return map;
    };
    let Some(name_tbl_rel) = read_le_u32(image, image_base, dir + 0x20) else {
        return map;
    };
    let Some(ord_tbl_rel) = read_le_u32(image, image_base, dir + 0x24) else {
        return map;
    };

    let func_tbl = dir.wrapping_add(func_tbl_rel);
    let name_tbl = dir.wrapping_add(name_tbl_rel);
    let ord_tbl = dir.wrapping_add(ord_tbl_rel);

    for i in 0..names_count.min(8192) {
        let Some(name_rel) = read_le_u32(image, image_base, name_tbl + 4 * i) else {
            break;
        };
        let Some(ord_idx) = read_le_u16(image, image_base, ord_tbl + 2 * i) else {
            break;
        };
        let Some(fn_rva) = read_le_u32(image, image_base, func_tbl + 4 * ord_idx as u32) else {
            continue;
        };
        if let Some(name) = read_cstr(image, image_base, dir.wrapping_add(name_rel), 256) {
            if !name.is_empty() && fn_rva != 0 {
                map.entry(image_base.wrapping_add(fn_rva)).or_insert(name);
            }
        }
    }
    map
}

/// Reads `xex2_export_table` (matching `ModuleExports::by_ordinal` in `src/kernel/modules.rs`)
/// and enriches names from `xex.exports_by_name` and the canonical ordinal tables.
fn extract_xex_exports(xex: &XexFile, image: &[u8], module_hint: &str) -> Vec<ExportEntry> {
    let pe_names = extract_pe_name_map(image, xex.image_base, xex.exports_by_name);
    let mut exports = Vec::new();
    let mut seen_addr = HashMap::new();

    if xex.export_table != 0 {
        let t = xex.export_table;
        if let (Some(tbl_base_hi), Some(count), Some(ord_base)) = (
            read_be_u32(image, xex.image_base, t + 0x20),
            read_be_u32(image, xex.image_base, t + 0x24),
            read_be_u32(image, xex.image_base, t + 0x28),
        ) {
            let base_vaddr = tbl_base_hi << 16;
            for idx in 0..count.min(16384) {
                let Some(rel) = read_be_u32(image, xex.image_base, t + 0x2C + 4 * idx) else {
                    break;
                };
                if rel == 0 {
                    continue;
                }
                let ordinal = ord_base.wrapping_add(idx);
                let address = base_vaddr.wrapping_add(rel);
                let known = u16::try_from(ordinal)
                    .ok()
                    .and_then(|o| resolve_known_export(module_hint, o))
                    .map(str::to_string);
                let pe_name = pe_names.get(&address).cloned();
                let name = known
                    .or(pe_name)
                    .unwrap_or_else(|| format!("{}_ord_{:04X}", sanitize_ident(module_hint), ordinal));
                seen_addr.insert(address, exports.len());
                exports.push(ExportEntry {
                    ordinal,
                    address,
                    name,
                    source: "xex2_export_table",
                });
            }
        }
    }

    // Add any named PE exports not already present in the XEX ordinal table.
    let mut extra: Vec<(u32, String)> = pe_names
        .into_iter()
        .filter(|(addr, _)| !seen_addr.contains_key(addr))
        .collect();
    extra.sort_by_key(|(addr, _)| *addr);
    for (address, name) in extra {
        exports.push(ExportEntry {
            ordinal: 0,
            address,
            name,
            source: "pe_export_dir",
        });
    }

    exports
}

/// Reads all import records across `xex.import_libraries` (matching `XexFile::setup_imports`).
fn extract_xex_imports(xex: &XexFile, image: &[u8]) -> Vec<ImportEntry> {
    let mut imports = Vec::new();
    for lib in &xex.import_libraries {
        let is_hle_kernel = lib.name.eq_ignore_ascii_case("xboxkrnl.exe")
            || lib.name.eq_ignore_ascii_case("xam.xex");
        let mut last_desc: Option<u16> = None;

        for &record_addr in &lib.import_table {
            let Some(record_val) = read_be_u32(image, xex.image_base, record_addr) else {
                continue;
            };
            let record_type = (record_val >> 24) & 0xFF;
            let raw_ord = (record_val & 0xFFFF) as u16;

            let (kind, ordinal) = if record_type == 1 {
                let ord = if is_hle_kernel {
                    last_desc.take().unwrap_or(raw_ord)
                } else {
                    raw_ord
                };
                ("thunk", ord)
            } else {
                if is_hle_kernel {
                    last_desc = Some(raw_ord);
                }
                ("slot", raw_ord)
            };

            let lib_stem = lib.name.split('.').next().unwrap_or(&lib.name);
            let sym = resolve_known_export(&lib.name, ordinal)
                .map(str::to_string)
                .unwrap_or_else(|| format!("ord_{:04X}", ordinal));
            let prefix = if kind == "thunk" { "imp" } else { "imp_slot" };
            let name = format!("{}_{}_{}", prefix, sanitize_ident(lib_stem), sanitize_ident(&sym));

            imports.push(ImportEntry {
                library: lib.name.clone(),
                ordinal,
                address: record_addr,
                kind,
                name,
            });
        }
    }
    imports
}

fn is_executable_addr(sections: &[PeSection], image_base: u32, addr: u32) -> bool {
    if sections.is_empty() {
        return true;
    }
    let Some(rva) = addr.checked_sub(image_base) else {
        return false;
    };
    sections.iter().any(|s| {
        let size = s.virtual_size.max(s.raw_data_size);
        let exec = (s.characteristics & 0x2000_0000) != 0 || s.name.eq_ignore_ascii_case(".text");
        exec && rva >= s.virtual_address && rva < s.virtual_address.saturating_add(size)
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_symbols_json(
    input_name: &str,
    xex: &XexFile,
    sections: &[PeSection],
    exports: &[ExportEntry],
    imports: &[ImportEntry],
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "{{");
    let _ = writeln!(s, "  \"source_file\": {},", json_escape(input_name));
    let _ = writeln!(
        s,
        "  \"original_pe_name\": {},",
        xex.original_pe_name.as_deref().map(json_escape).unwrap_or_else(|| "null".into())
    );
    let _ = writeln!(s, "  \"arch\": \"PowerPC:BE:64:default\",");
    let _ = writeln!(s, "  \"image_base\": \"0x{:08X}\",", xex.image_base);
    let _ = writeln!(s, "  \"load_address\": \"0x{:08X}\",", xex.load_address);
    let _ = writeln!(s, "  \"image_size\": \"0x{:08X}\",", xex.image_size);
    let _ = writeln!(s, "  \"entry_point\": \"0x{:08X}\",", xex.entry_point);
    let _ = writeln!(s, "  \"is_dll\": {},", xex.is_dll());

    let _ = writeln!(s, "  \"sections\": [");
    for (i, sec) in sections.iter().enumerate() {
        let comma = if i + 1 < sections.len() { "," } else { "" };
        let vaddr = xex.image_base.wrapping_add(sec.virtual_address);
        let _ = writeln!(
            s,
            "    {{\"name\": {}, \"vaddr\": \"0x{:08X}\", \"rva\": \"0x{:08X}\", \"virtual_size\": \"0x{:08X}\", \"characteristics\": \"0x{:08X}\", \"read\": {}, \"write\": {}, \"exec\": {}}}{}",
            json_escape(&sec.name),
            vaddr,
            sec.virtual_address,
            sec.virtual_size,
            sec.characteristics,
            (sec.characteristics & 0x4000_0000) != 0,
            (sec.characteristics & 0x8000_0000) != 0,
            (sec.characteristics & 0x2000_0000) != 0,
            comma
        );
    }
    let _ = writeln!(s, "  ],");

    let _ = writeln!(s, "  \"exports\": [");
    for (i, exp) in exports.iter().enumerate() {
        let comma = if i + 1 < exports.len() { "," } else { "" };
        let is_func = is_executable_addr(sections, xex.image_base, exp.address);
        let _ = writeln!(
            s,
            "    {{\"ordinal\": {}, \"address\": \"0x{:08X}\", \"name\": {}, \"is_function\": {}, \"source\": {}}}{}",
            exp.ordinal,
            exp.address,
            json_escape(&exp.name),
            is_func,
            json_escape(exp.source),
            comma
        );
    }
    let _ = writeln!(s, "  ],");

    let _ = writeln!(s, "  \"imports\": [");
    for (i, imp) in imports.iter().enumerate() {
        let comma = if i + 1 < imports.len() { "," } else { "" };
        let _ = writeln!(
            s,
            "    {{\"library\": {}, \"ordinal\": {}, \"address\": \"0x{:08X}\", \"kind\": {}, \"name\": {}}}{}",
            json_escape(&imp.library),
            imp.ordinal,
            imp.address,
            json_escape(imp.kind),
            json_escape(&imp.name),
            comma
        );
    }
    let _ = writeln!(s, "  ],");

    let _ = writeln!(s, "  \"resources\": [");
    for (i, res) in xex.resources.iter().enumerate() {
        let comma = if i + 1 < xex.resources.len() { "," } else { "" };
        let rname = String::from_utf8_lossy(res.name_bytes());
        let _ = writeln!(
            s,
            "    {{\"name\": {}, \"address\": \"0x{:08X}\", \"size\": \"0x{:08X}\"}}{}",
            json_escape(&rname),
            res.address,
            res.size,
            comma
        );
    }
    let _ = writeln!(s, "  ]");
    let _ = writeln!(s, "}}");
    s
}

fn render_ghidra_apply_script(stem: &str, json_filename: &str) -> String {
    format!(
        r#"# Ghidra Jython script to apply Xbox 360 XEX2 sections, entry point, exports, and imports.
# Load `{stem}_unpacked.bin` as Raw Binary (PowerPC:BE:64:default) at the image_base shown in
# `{json_filename}`, then run this script from Script Manager or `analyzeHeadless ... -postScript`.
import json
import os
from ghidra.program.model.symbol import SourceType

def run():
    script_dir = os.path.dirname(sourceFile.getAbsolutePath())
    meta_path = os.path.join(script_dir, "{json_filename}")
    with open(meta_path, "r") as f:
        meta = json.load(f)

    addr_factory = currentProgram.getAddressFactory()
    mem = currentProgram.getMemory()
    sym_table = currentProgram.getSymbolTable()

    def to_addr(hex_str):
        return addr_factory.getDefaultAddressSpace().getAddress(int(hex_str, 16))

    # Update memory block permissions for known PE sections when they match Ghidra blocks.
    for sec in meta.get("sections", []):
        vaddr = to_addr(sec["vaddr"])
        blk = mem.getBlock(vaddr)
        if blk is not None:
            blk.setRead(bool(sec["read"]))
            blk.setWrite(bool(sec["write"]))
            blk.setExecute(bool(sec["exec"]))

    entry_val = int(meta["entry_point"], 16)
    if entry_val != 0:
        entry_addr = to_addr(meta["entry_point"])
        sym_table.createLabel(entry_addr, "{stem}_entry", SourceType.USER_DEFINED)
        disassemble(entry_addr)
        createFunction(entry_addr, "{stem}_entry")

    applied_exports = 0
    for exp in meta.get("exports", []):
        addr = to_addr(exp["address"])
        name = exp["name"]
        sym_table.createLabel(addr, name, SourceType.USER_DEFINED)
        if exp.get("is_function", False):
            disassemble(addr)
            if getFunctionAt(addr) is None:
                createFunction(addr, name)
            else:
                getFunctionAt(addr).setName(name, SourceType.USER_DEFINED)
        applied_exports += 1

    applied_imports = 0
    for imp in meta.get("imports", []):
        addr = to_addr(imp["address"])
        name = imp["name"]
        sym_table.createLabel(addr, name, SourceType.USER_DEFINED)
        if imp["kind"] == "thunk":
            disassemble(addr)
            if getFunctionAt(addr) is None:
                createFunction(addr, name)
            else:
                getFunctionAt(addr).setName(name, SourceType.USER_DEFINED)
        applied_imports += 1

    println("[+] Applied %d exports and %d imports from %s" % (applied_exports, applied_imports, meta_path))

run()
"#
    )
}

fn render_ghidra_decompile_c_script(stem: &str) -> String {
    format!(
        r#"# Ghidra Jython script to export all functions in the current Program to `{stem}_decompiled.c`.
# Run after `{stem}_ghidra_apply.py` and Ghidra auto-analysis.
import os
from ghidra.app.decompiler import DecompInterface
from ghidra.util.task import ConsoleTaskMonitor

def run():
    script_dir = os.path.dirname(sourceFile.getAbsolutePath())
    out_path = os.path.join(script_dir, "{stem}_decompiled.c")

    ifc = DecompInterface()
    ifc.openProgram(currentProgram)
    monitor = ConsoleTaskMonitor()

    fm = currentProgram.getFunctionManager()
    funcs = list(fm.getFunctions(True))
    count = 0

    with open(out_path, "w") as out:
        out.write("// Decompiled from %s (%d functions)\n\n" % (currentProgram.getName(), len(funcs)))
        for fn in funcs:
            if monitor.isCancelled():
                break
            if fn.isExternal() or fn.isThunk():
                continue
            res = ifc.decompileFunction(fn, 60, monitor)
            if res and res.decompileCompleted() and res.getDecompiledFunction() is not None:
                c_code = res.getDecompiledFunction().getC()
                out.write("// Function: %s @ %s\n" % (fn.getName(), fn.getEntryPoint()))
                out.write(c_code)
                out.write("\n")
                count += 1
            else:
                out.write("// [FAILED] %s @ %s: %s\n\n" % (
                    fn.getName(), fn.getEntryPoint(), res.getErrorMessage() if res else "unknown"
                ))

    ifc.dispose()
    println("[+] Exported %d decompiled C functions to %s" % (count, out_path))

run()
"#
    )
}

fn render_ida_apply_script(stem: &str, json_filename: &str) -> String {
    format!(
        r#"# IDAPython script to apply `{json_filename}` exports and imports in IDA Pro.
import json
import os
import ida_funcs
import ida_name

def main():
    here = os.path.dirname(os.path.abspath(__file__))
    meta_path = os.path.join(here, "{json_filename}")
    with open(meta_path, "r") as f:
        meta = json.load(f)

    entry = int(meta["entry_point"], 16)
    if entry:
        ida_funcs.add_func(entry)
        ida_name.set_name(entry, "{stem}_entry", ida_name.SN_NOWARN)

    for exp in meta.get("exports", []):
        ea = int(exp["address"], 16)
        if exp.get("is_function", False):
            ida_funcs.add_func(ea)
        ida_name.set_name(ea, str(exp["name"]), ida_name.SN_NOWARN)

    for imp in meta.get("imports", []):
        ea = int(imp["address"], 16)
        if imp["kind"] == "thunk":
            ida_funcs.add_func(ea)
        ida_name.set_name(ea, str(imp["name"]), ida_name.SN_NOWARN)

    print("[+] Applied %d exports and %d imports" % (len(meta.get("exports", [])), len(meta.get("imports", []))))

if __name__ == "__main__":
    main()
"#
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: unpack_xex <input.xex> <output_dir>");
        std::process::exit(2);
    }

    let input_path = Path::new(&args[1]);
    let output_dir = Path::new(&args[2]);
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module");

    let raw = fs::read(input_path)?;
    let xex = XexFile::parse(&raw)?;
    xex.print_summary();

    let decrypted = xex.decrypt_image_payload(&raw)?;
    let image = xex.decompress_image(&decrypted)?;

    let sections = match PeImage::parse(&image) {
        Ok(pe) => {
            println!("[+] Parsed {} PE sections.", pe.sections.len());
            pe.sections
        }
        Err(e) => {
            eprintln!("[!] Warning: PE header parse skipped ({}); continuing with flat image.", e);
            Vec::new()
        }
    };

    let module_hint = xex.original_pe_name.as_deref().unwrap_or(stem);
    let exports = extract_xex_exports(&xex, &image, module_hint);
    let imports = extract_xex_imports(&xex, &image);

    let mut lib_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for imp in &imports {
        *lib_counts.entry(&imp.library).or_insert(0) += 1;
    }
    println!("[+] Extracted {} exports and {} import records:", exports.len(), imports.len());
    for (lib, cnt) in lib_counts {
        println!("    - {}: {} records", lib, cnt);
    }

    fs::create_dir_all(output_dir)?;

    let bin_name = format!("{}_unpacked.bin", stem);
    let json_name = format!("{}_symbols.json", stem);
    let ghidra_apply_name = format!("{}_ghidra_apply.py", stem);
    let ghidra_decomp_name = format!("{}_ghidra_decompile_c.py", stem);
    let ida_apply_name = format!("{}_ida_apply.py", stem);

    fs::write(output_dir.join(&bin_name), &image)?;
    fs::write(
        output_dir.join(&json_name),
        render_symbols_json(
            input_path.file_name().and_then(|s| s.to_str()).unwrap_or(stem),
            &xex,
            &sections,
            &exports,
            &imports,
        ),
    )?;
    fs::write(
        output_dir.join(&ghidra_apply_name),
        render_ghidra_apply_script(stem, &json_name),
    )?;
    fs::write(
        output_dir.join(&ghidra_decomp_name),
        render_ghidra_decompile_c_script(stem),
    )?;
    fs::write(
        output_dir.join(&ida_apply_name),
        render_ida_apply_script(stem, &json_name),
    )?;

    println!("\n[+] Wrote outputs to {}:", output_dir.display());
    println!("    - {} (load as PowerPC:BE:64:default @ 0x{:08X})", bin_name, xex.image_base);
    println!("    - {}", json_name);
    println!("    - {}", ghidra_apply_name);
    println!("    - {}", ghidra_decomp_name);
    println!("    - {}", ida_apply_name);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_xex(image_base: u32, export_table: u32, import_libraries: Vec<xenon_emu::loader::xex::ImportLibrary>) -> XexFile {
        XexFile {
            magic: *b"XEX2",
            module_flags: 0x8,
            pe_offset: 0,
            security_offset: 0,
            optional_headers: HashMap::new(),
            original_pe_name: Some("xam.dll".into()),
            execution_info: None,
            entry_point: image_base + 0x1000,
            image_base,
            load_address: image_base,
            image_size: 0x10000,
            session_key: [0; 16],
            encryption_type: 0,
            compression_type: 0,
            window_size: 0,
            first_block_size: 0,
            first_block_hash: [0; 20],
            basic_blocks: Vec::new(),
            import_libraries,
            pe_sections: Vec::new(),
            resources: Vec::new(),
            export_table,
            exports_by_name: None,
        }
    }

    #[test]
    fn parses_xex2_export_table_and_skips_zero_slots() {
        let base = 0x8170_0000u32;
        let tbl_off = 0x200usize;
        let mut image = vec![0u8; 0x1000];
        // image_base >> 16, count = 3, ordinal_base = 1
        BigEndian::write_u32(&mut image[tbl_off + 0x20..tbl_off + 0x24], base >> 16);
        BigEndian::write_u32(&mut image[tbl_off + 0x24..tbl_off + 0x28], 3);
        BigEndian::write_u32(&mut image[tbl_off + 0x28..tbl_off + 0x2C], 1);
        // ord 1 -> offset 0x400, ord 2 -> 0 (unused), ord 3 -> offset 0x500
        BigEndian::write_u32(&mut image[tbl_off + 0x2C..tbl_off + 0x30], 0x400);
        BigEndian::write_u32(&mut image[tbl_off + 0x30..tbl_off + 0x34], 0);
        BigEndian::write_u32(&mut image[tbl_off + 0x34..tbl_off + 0x38], 0x500);

        let xex = minimal_xex(base, base + tbl_off as u32, Vec::new());
        let exports = extract_xex_exports(&xex, &image, "xam.dll");

        assert_eq!(exports.len(), 2);
        assert_eq!(exports[0].ordinal, 1);
        assert_eq!(exports[0].address, base + 0x400);
        assert_eq!(exports[0].name, "NetDll_WSAStartup");
        assert_eq!(exports[1].ordinal, 3);
        assert_eq!(exports[1].address, base + 0x500);
        assert_eq!(exports[1].name, "NetDll_socket");
    }

    #[test]
    fn parses_import_descriptor_and_thunk_pairs() {
        let base = 0x8170_0000u32;
        let mut image = vec![0u8; 0x1000];
        let slot_addr = base + 0x100;
        let thunk_addr = base + 0x200;
        // Type 0 descriptor for xboxkrnl ordinal 0x0019 (ExTerminateThread), then Type 1 thunk
        BigEndian::write_u32(&mut image[0x100..0x104], 0x0000_0019);
        BigEndian::write_u32(&mut image[0x200..0x204], 0x0100_0000);

        let libs = vec![xenon_emu::loader::xex::ImportLibrary {
            name: "xboxkrnl.exe".into(),
            version: 0,
            min_version: 0,
            import_table: vec![slot_addr, thunk_addr],
        }];
        let xex = minimal_xex(base, 0, libs);
        let imports = extract_xex_imports(&xex, &image);

        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].kind, "slot");
        assert_eq!(imports[0].ordinal, 0x0019);
        assert_eq!(imports[0].name, "imp_slot_xboxkrnl_ExTerminateThread");
        assert_eq!(imports[1].kind, "thunk");
        assert_eq!(imports[1].ordinal, 0x0019);
        assert_eq!(imports[1].name, "imp_xboxkrnl_ExTerminateThread");
    }
}
