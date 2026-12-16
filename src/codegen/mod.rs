pub mod verilog;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::ir::DesignIr;

/// Emits every module in `design` as `("<ModuleName>.v", verilog_content)`,
/// preserving dependency order (leaf submodules first, top module last).
pub fn emit_design(design: &DesignIr) -> Vec<(String, String)> {
    design
        .modules
        .iter()
        .map(|m| (format!("{}.v", m.name), verilog::emit_module(m)))
        .collect()
}

/// Writes emitted Verilog-2001 files (and optional `filelist.f`) into `out_dir`.
///
/// - When `single_file` is `true`, all modules are concatenated (separated by a
///   blank line) into `<out_dir>/<top>.v`.
/// - When `single_file` is `false`, each module is written to
///   `<out_dir>/<ModuleName>.v`.
/// - When `write_filelist` is `true`, `<out_dir>/filelist.f` is written listing
///   the generated `.v` file(s) in dependency order.
pub fn write_output(
    design: &DesignIr,
    out_dir: &Path,
    single_file: bool,
    write_filelist: bool,
) -> io::Result<Vec<PathBuf>> {
    fs::create_dir_all(out_dir)?;

    let emitted = emit_design(design);
    let mut written = Vec::new();

    if single_file {
        let file_name = format!("{}.v", design.top);
        let path = out_dir.join(&file_name);
        let combined = emitted
            .iter()
            .map(|(_, content)| content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, combined)?;
        written.push(path);

        if write_filelist {
            let fl_path = out_dir.join("filelist.f");
            fs::write(&fl_path, format!("{file_name}\n"))?;
            written.push(fl_path);
        }
    } else {
        let mut filelist_entries = Vec::with_capacity(emitted.len());
        for (file_name, content) in emitted {
            let path = out_dir.join(&file_name);
            fs::write(&path, content)?;
            written.push(path);
            filelist_entries.push(file_name);
        }

        if write_filelist {
            let fl_path = out_dir.join("filelist.f");
            let fl_content = if filelist_entries.is_empty() {
                String::new()
            } else {
                format!("{}\n", filelist_entries.join("\n"))
            };
            fs::write(&fl_path, fl_content)?;
            written.push(fl_path);
        }
    }

    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::analyze_design;
    use crate::diag::DiagnosticBag;
    use crate::elaborate::elaborate_program;
    use crate::loader::load_from_str;
    use crate::span::SourceMap;
    use std::collections::HashMap;

    fn build_hier_design() -> DesignIr {
        let src = r#"
module Child<W: usize = 8>(
    d: in  UInt<W>,
    q: out UInt<W>,
) {
    q = d;
}

module Parent(
    a: in  UInt<8>,
    b: in  UInt<16>,
    x: out UInt<8>,
    y: out UInt<16>,
) {
    inst u8  = Child<8>(d = a, q = x);
    inst u16 = Child<16>(d = b, q = y);
}
"#;
        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("hier.shdl", src, &HashMap::new(), &mut sm, &mut diags);
        assert!(!diags.has_errors(), "{}", diags.render_all(&sm));
        let design = elaborate_program(&prog, &sm, None, &mut diags).expect("elaborate");
        analyze_design(&design, &mut diags);
        assert!(!diags.has_errors(), "{}", diags.render_all(&sm));
        design
    }

    #[test]
    fn write_output_multi_file_and_filelist() {
        let design = build_hier_design();
        let dir = tempfile::tempdir().expect("tempdir");

        let paths = write_output(&design, dir.path(), false, true).expect("write_output");
        assert_eq!(paths.len(), 3);

        let fl = fs::read_to_string(dir.path().join("filelist.f")).expect("read filelist");
        let lines: Vec<&str> = fl.lines().collect();
        assert_eq!(lines, vec!["Child.v", "Parent.v"]);

        for fname in &lines {
            let text = fs::read_to_string(dir.path().join(fname)).expect("read module .v");
            assert!(text.contains("endmodule\n"));
        }

        let child_v = fs::read_to_string(dir.path().join("Child.v")).expect("read Child.v");
        assert!(child_v.contains("module Child #(\n    parameter W = 8\n) ("));
        assert!(child_v.contains("input  wire [W-1:0] d,"));
        assert!(child_v.contains("output wire [W-1:0] q"));

        let parent_v = fs::read_to_string(dir.path().join("Parent.v")).expect("read Parent.v");
        assert!(parent_v.contains("    Child #(\n        .W (8)\n    ) u8 ("));
        assert!(parent_v.contains("    Child #(\n        .W (16)\n    ) u16 ("));
    }

    #[test]
    fn write_output_single_file_and_filelist() {
        let design = build_hier_design();
        let dir = tempfile::tempdir().expect("tempdir");

        let paths = write_output(&design, dir.path(), true, true).expect("write_output");
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], dir.path().join("Parent.v"));
        assert_eq!(paths[1], dir.path().join("filelist.f"));

        let fl = fs::read_to_string(&paths[1]).expect("read filelist");
        assert_eq!(fl, "Parent.v\n");

        let combined = fs::read_to_string(&paths[0]).expect("read combined Parent.v");
        let pos_child = combined.find("module Child #(").expect("Child");
        let pos_parent = combined.find("module Parent (").expect("Parent");
        assert!(pos_child < pos_parent);
        assert_eq!(combined.matches("endmodule\n").count(), 2);
    }
}
