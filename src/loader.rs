use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::ast::{BundleDecl, ConstDecl, EnumDecl, FileAst, ModuleDecl, TopItem};
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::elaborate::eval::ConstVal;
use crate::parser::parse_str;
use crate::span::{FileId, SourceMap, Span};

#[derive(Debug)]
pub struct LoadedProgram {
    pub entry_file: Option<FileId>,
    pub files: Vec<(FileId, FileAst)>,
    pub data_imports: HashMap<FileId, HashMap<String, ConstVal>>,
    pub consts: HashMap<String, (FileId, ConstDecl)>,
    pub enums: HashMap<String, (FileId, EnumDecl)>,
    pub bundles: HashMap<String, (FileId, BundleDecl)>,
    pub modules: HashMap<String, (FileId, ModuleDecl)>,
}

impl LoadedProgram {
    fn empty() -> Self {
        Self {
            entry_file: None,
            files: Vec::new(),
            data_imports: HashMap::new(),
            consts: HashMap::new(),
            enums: HashMap::new(),
            bundles: HashMap::new(),
            modules: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum NormalizedPath {
    Disk(PathBuf),
    Virtual(String),
}

enum FileBackend {
    Disk,
    Memory(HashMap<String, String>),
}

impl FileBackend {
    fn resolve_entry(&self, entry: &Path) -> (NormalizedPath, PathBuf) {
        match self {
            FileBackend::Disk => {
                let display = normalize_disk_lexical(entry);
                let key = disk_key(&display);
                (key, display)
            }
            FileBackend::Memory(_) => {
                let norm = normalize_virtual_path(&entry.to_string_lossy());
                let display = PathBuf::from(&norm);
                (NormalizedPath::Virtual(norm), display)
            }
        }
    }

    fn resolve_import(&self, current_display: &Path, import_path: &str) -> (NormalizedPath, PathBuf) {
        match self {
            FileBackend::Disk => {
                let base = current_display.parent().unwrap_or_else(|| Path::new(""));
                let joined = base.join(import_path);
                let display = normalize_disk_lexical(&joined);
                let key = disk_key(&display);
                (key, display)
            }
            FileBackend::Memory(_) => {
                let current_str = current_display.to_string_lossy();
                let joined = match current_str.rsplit_once('/') {
                    Some((dir, _)) if !dir.is_empty() => format!("{dir}/{import_path}"),
                    _ => import_path.to_string(),
                };
                let norm = normalize_virtual_path(&joined);
                let display = PathBuf::from(&norm);
                (NormalizedPath::Virtual(norm), display)
            }
        }
    }

    fn read_to_string(&self, key: &NormalizedPath, display: &Path) -> Result<String, String> {
        match (self, key) {
            (FileBackend::Disk, _) => {
                std::fs::read_to_string(display).map_err(|e| e.to_string())
            }
            (FileBackend::Memory(map), NormalizedPath::Virtual(vpath)) => map
                .get(vpath)
                .cloned()
                .ok_or_else(|| format!("virtual file not found: `{vpath}`")),
            (FileBackend::Memory(_), NormalizedPath::Disk(_)) => {
                unreachable!("disk key used with memory backend")
            }
        }
    }
}

fn normalize_disk_lexical(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => parts.push(comp),
            },
            _ => parts.push(comp),
        }
    }
    if parts.is_empty() {
        PathBuf::from(".")
    } else {
        parts.iter().collect()
    }
}

fn disk_key(path: &Path) -> NormalizedPath {
    match std::fs::canonicalize(path) {
        Ok(canon) => NormalizedPath::Disk(canon),
        Err(_) => NormalizedPath::Disk(normalize_disk_lexical(path)),
    }
}

fn normalize_virtual_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else {
                        parts.push("..");
                    }
                } else {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

struct Loader<'a> {
    backend: FileBackend,
    sm: &'a mut SourceMap,
    diags: &'a mut DiagnosticBag,
    visiting: Vec<(NormalizedPath, PathBuf)>,
    visited: HashSet<NormalizedPath>,
    files: Vec<(FileId, FileAst)>,
    data_imports: HashMap<FileId, HashMap<String, ConstVal>>,
    alias_spans: HashMap<(FileId, String), Span>,
}

impl<'a> Loader<'a> {
    fn new(backend: FileBackend, sm: &'a mut SourceMap, diags: &'a mut DiagnosticBag) -> Self {
        Self {
            backend,
            sm,
            diags,
            visiting: Vec::new(),
            visited: HashSet::new(),
            files: Vec::new(),
            data_imports: HashMap::new(),
            alias_spans: HashMap::new(),
        }
    }

    fn load_shdl(
        &mut self,
        key: NormalizedPath,
        display: PathBuf,
        import_span: Option<Span>,
    ) -> Option<FileId> {
        if let Some(pos) = self.visiting.iter().position(|(k, _)| k == &key) {
            let mut chain: Vec<String> = self.visiting[pos..]
                .iter()
                .map(|(_, p)| p.display().to_string())
                .collect();
            chain.push(display.display().to_string());
            let span = import_span.unwrap_or_default();
            self.diags.push(
                Diagnostic::error(
                    "E012",
                    format!("import cycle detected: {}", chain.join(" -> ")),
                    span,
                )
                .with_primary_label("cyclic import here"),
            );
            return None;
        }

        if self.visited.contains(&key) {
            return None;
        }

        let src = match self.backend.read_to_string(&key, &display) {
            Ok(s) => s,
            Err(err) => {
                let span = import_span.unwrap_or_default();
                self.diags.push(
                    Diagnostic::error(
                        "E013",
                        format!("failed to read `{}`: {err}", display.display()),
                        span,
                    )
                    .with_primary_label("could not open file"),
                );
                return None;
            }
        };

        self.visiting.push((key.clone(), display.clone()));

        let fid = self.sm.add_file(display.clone(), &src);
        let ast = parse_str(fid, &src, self.diags);

        for imp in &ast.imports {
            let ext = Path::new(&imp.path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());

            match ext.as_deref() {
                Some("shdl") => {
                    if imp.alias.is_some() {
                        self.diags.push(
                            Diagnostic::error(
                                "E010",
                                format!(
                                    "SimHDL import `{}` cannot have an `as` alias",
                                    imp.path
                                ),
                                imp.span,
                            )
                            .with_primary_label("remove the `as` alias for `.shdl` imports"),
                        );
                        continue;
                    }
                    let (imp_key, imp_display) = self.backend.resolve_import(&display, &imp.path);
                    self.load_shdl(imp_key, imp_display, Some(imp.span));
                }
                Some("json") => {
                    self.load_data_import(fid, &display, imp, DataFormat::Json);
                }
                Some("toml") => {
                    self.load_data_import(fid, &display, imp, DataFormat::Toml);
                }
                _ => {
                    self.diags.push(
                        Diagnostic::error(
                            "E010",
                            format!(
                                "unsupported import extension in `{}` (expected `.shdl`, `.json`, or `.toml`)",
                                imp.path
                            ),
                            imp.span,
                        )
                        .with_primary_label("unsupported file extension"),
                    );
                }
            }
        }

        self.visiting.pop();
        self.visited.insert(key);
        self.files.push((fid, ast));
        Some(fid)
    }

    fn load_data_import(
        &mut self,
        current_fid: FileId,
        current_display: &Path,
        imp: &crate::ast::ImportDecl,
        format: DataFormat,
    ) {
        let format_name = match format {
            DataFormat::Json => "JSON",
            DataFormat::Toml => "TOML",
        };
        let Some(alias) = &imp.alias else {
            self.diags.push(
                Diagnostic::error(
                    "E010",
                    format!("{format_name} import `{}` requires an `as <alias>` clause", imp.path),
                    imp.span,
                )
                .with_primary_label("missing `as <alias>`"),
            );
            return;
        };

        if let Some(&prev_span) = self.alias_spans.get(&(current_fid, alias.clone())) {
            self.diags.push(
                Diagnostic::error(
                    "E011",
                    format!("duplicate data import alias `{alias}`"),
                    imp.span,
                )
                .with_primary_label("duplicate alias here")
                .with_secondary_label(prev_span, "first imported here"),
            );
            return;
        }
        self.alias_spans
            .insert((current_fid, alias.clone()), imp.span);

        let (imp_key, imp_display) = self.backend.resolve_import(current_display, &imp.path);
        let content = match self.backend.read_to_string(&imp_key, &imp_display) {
            Ok(c) => c,
            Err(err) => {
                self.diags.push(
                    Diagnostic::error(
                        "E013",
                        format!("failed to read `{}`: {err}", imp_display.display()),
                        imp.span,
                    )
                    .with_primary_label("could not open data file"),
                );
                return;
            }
        };

        let val = match format {
            DataFormat::Json => match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(v) => ConstVal::from_json(v, imp.span, self.diags),
                Err(err) => {
                    self.diags.push(
                        Diagnostic::error(
                            "E010",
                            format!("failed to parse JSON file `{}`: {err}", imp.path),
                            imp.span,
                        )
                        .with_primary_label("invalid JSON syntax"),
                    );
                    None
                }
            },
            DataFormat::Toml => match toml::from_str::<toml::Value>(&content) {
                Ok(v) => ConstVal::from_toml(v, imp.span, self.diags),
                Err(err) => {
                    self.diags.push(
                        Diagnostic::error(
                            "E010",
                            format!("failed to parse TOML file `{}`: {err}", imp.path),
                            imp.span,
                        )
                        .with_primary_label("invalid TOML syntax"),
                    );
                    None
                }
            },
        };

        if let Some(cv) = val {
            self.data_imports
                .entry(current_fid)
                .or_default()
                .insert(alias.clone(), cv);
        }
    }

    fn report_duplicate(
        diags: &mut DiagnosticBag,
        message: String,
        dup_span: Span,
        orig_span: Span,
    ) {
        diags.push(
            Diagnostic::error("E011", message, dup_span)
                .with_primary_label("duplicate definition here")
                .with_secondary_label(orig_span, "originally defined here"),
        );
    }

    fn finish(self, entry_file: Option<FileId>) -> LoadedProgram {
        let Some(entry_file) = entry_file else {
            return LoadedProgram::empty();
        };

        let mut consts: HashMap<String, (FileId, ConstDecl)> = HashMap::new();
        let mut enums: HashMap<String, (FileId, EnumDecl)> = HashMap::new();
        let mut bundles: HashMap<String, (FileId, BundleDecl)> = HashMap::new();
        let mut modules: HashMap<String, (FileId, ModuleDecl)> = HashMap::new();

        for (fid, ast) in &self.files {
            for item in &ast.items {
                match item {
                    TopItem::Const(c) => {
                        if let Some((_, orig)) = consts.get(&c.name) {
                            Self::report_duplicate(
                                self.diags,
                                format!("duplicate const definition `{}`", c.name),
                                c.span,
                                orig.span,
                            );
                        } else {
                            consts.insert(c.name.clone(), (*fid, c.clone()));
                        }
                    }
                    TopItem::Enum(e) => {
                        if let Some((_, orig)) = enums.get(&e.name) {
                            Self::report_duplicate(
                                self.diags,
                                format!("duplicate enum definition `{}`", e.name),
                                e.span,
                                orig.span,
                            );
                        } else if let Some((_, orig)) = bundles.get(&e.name) {
                            Self::report_duplicate(
                                self.diags,
                                format!(
                                    "duplicate type definition `{}` (conflicts with bundle)",
                                    e.name
                                ),
                                e.span,
                                orig.span,
                            );
                        } else {
                            enums.insert(e.name.clone(), (*fid, e.clone()));
                        }
                    }
                    TopItem::Bundle(b) => {
                        if let Some((_, orig)) = bundles.get(&b.name) {
                            Self::report_duplicate(
                                self.diags,
                                format!("duplicate bundle definition `{}`", b.name),
                                b.span,
                                orig.span,
                            );
                        } else if let Some((_, orig)) = enums.get(&b.name) {
                            Self::report_duplicate(
                                self.diags,
                                format!(
                                    "duplicate type definition `{}` (conflicts with enum)",
                                    b.name
                                ),
                                b.span,
                                orig.span,
                            );
                        } else {
                            bundles.insert(b.name.clone(), (*fid, b.clone()));
                        }
                    }
                    TopItem::Module(m) => {
                        if let Some((_, orig)) = modules.get(&m.name) {
                            Self::report_duplicate(
                                self.diags,
                                format!("duplicate module definition `{}`", m.name),
                                m.span,
                                orig.span,
                            );
                        } else {
                            modules.insert(m.name.clone(), (*fid, m.clone()));
                        }
                    }
                }
            }
        }

        LoadedProgram {
            entry_file: Some(entry_file),
            files: self.files,
            data_imports: self.data_imports,
            consts,
            enums,
            bundles,
            modules,
        }
    }
}

#[derive(Clone, Copy)]
enum DataFormat {
    Json,
    Toml,
}

pub fn load_file(
    entry: &Path,
    sm: &mut SourceMap,
    diags: &mut DiagnosticBag,
) -> LoadedProgram {
    let mut loader = Loader::new(FileBackend::Disk, sm, diags);
    let (key, display) = loader.backend.resolve_entry(entry);
    let entry_fid = loader.load_shdl(key, display, None);
    loader.finish(entry_fid)
}

pub fn load_from_str(
    name: &str,
    src: &str,
    extra_files: &HashMap<String, String>,
    sm: &mut SourceMap,
    diags: &mut DiagnosticBag,
) -> LoadedProgram {
    let mut mem = HashMap::with_capacity(extra_files.len() + 1);
    for (k, v) in extra_files {
        mem.insert(normalize_virtual_path(k), v.clone());
    }
    mem.insert(normalize_virtual_path(name), src.to_string());

    let mut loader = Loader::new(FileBackend::Memory(mem), sm, diags);
    let (entry_key, entry_display) = loader.backend.resolve_entry(Path::new(name));
    let entry_fid = loader.load_shdl(entry_key, entry_display, None);
    loader.finish(entry_fid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn disk_multi_file_with_json_and_toml_imports() {
        let dir = tempfile::tempdir().unwrap();
        let sub_dir = dir.path().join("sub");
        fs::create_dir(&sub_dir).unwrap();

        fs::write(
            sub_dir.join("handshake.shdl"),
            r#"
            bundle Handshake<W: usize = 8> {
                valid: out Bool,
                ready: in  Bool,
                data:  out UInt<W>,
            }
            "#,
        )
        .unwrap();

        fs::write(
            dir.path().join("fir_cfg.json"),
            r#"{"channels": 4, "coeffs": [2, -12, 7]}"#,
        )
        .unwrap();

        fs::write(
            dir.path().join("chip.toml"),
            "enable_debug = true\nwidth = 16\n",
        )
        .unwrap();

        let top_path = dir.path().join("top.shdl");
        fs::write(
            &top_path,
            r#"
            import "./sub/handshake.shdl";
            import "./fir_cfg.json" as cfg;
            import "./chip.toml" as chip;

            const NUM_CH: usize = cfg.channels;
            module Top(clk: in Clock) {}
            "#,
        )
        .unwrap();

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_file(&top_path, &mut sm, &mut diags);

        assert!(
            !diags.has_errors(),
            "unexpected errors:\n{}",
            diags.render_all(&sm)
        );
        assert_eq!(prog.files.len(), 2);
        assert!(prog.bundles.contains_key("Handshake"));
        assert!(prog.modules.contains_key("Top"));
        assert!(prog.consts.contains_key("NUM_CH"));

        let entry_fid = prog.entry_file.expect("entry_file should be Some");
        let entry_data = prog.data_imports.get(&entry_fid).unwrap();
        assert!(entry_data.contains_key("cfg"));
        assert!(entry_data.contains_key("chip"));
        if let ConstVal::Object(obj) = &entry_data["cfg"] {
            assert_eq!(obj["channels"], ConstVal::Int(4));
        } else {
            panic!("expected cfg object");
        }
        if let ConstVal::Object(obj) = &entry_data["chip"] {
            assert_eq!(obj["enable_debug"], ConstVal::Bool(true));
            assert_eq!(obj["width"], ConstVal::Int(16));
        } else {
            panic!("expected chip object");
        }
    }

    #[test]
    fn disk_diamond_import_loads_common_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("common.shdl"),
            "const SHARED: usize = 8;\nenum State { Idle = 0, Run = 1 }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("a.shdl"),
            "import \"./common.shdl\";\nmodule ModA() {}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.shdl"),
            "import \"./common.shdl\";\nmodule ModB() {}\n",
        )
        .unwrap();
        let top_path = dir.path().join("top.shdl");
        fs::write(
            &top_path,
            "import \"./a.shdl\";\nimport \"./b.shdl\";\nmodule Top() {}\n",
        )
        .unwrap();

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_file(&top_path, &mut sm, &mut diags);

        assert!(
            !diags.has_errors(),
            "diamond import should succeed:\n{}",
            diags.render_all(&sm)
        );
        assert_eq!(prog.files.len(), 4);
        assert!(prog.consts.contains_key("SHARED"));
        assert!(prog.enums.contains_key("State"));
        assert!(prog.modules.contains_key("ModA"));
        assert!(prog.modules.contains_key("ModB"));
        assert!(prog.modules.contains_key("Top"));
    }

    #[test]
    fn disk_import_cycle_emits_e012() {
        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.shdl");
        let b_path = dir.path().join("b.shdl");
        fs::write(&a_path, "import \"./b.shdl\";\nmodule ModA() {}\n").unwrap();
        fs::write(&b_path, "import \"./a.shdl\";\nmodule ModB() {}\n").unwrap();

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let _prog = load_file(&a_path, &mut sm, &mut diags);

        assert!(diags.has_errors());
        assert!(diags.items().iter().any(|d| d.code == "E012"));
        let rendered = diags.render_all(&sm);
        assert!(rendered.contains("E012"));
        assert!(rendered.contains("import cycle detected"));
    }

    #[test]
    fn disk_missing_imported_file_emits_e013() {
        let dir = tempfile::tempdir().unwrap();
        let top_path = dir.path().join("top.shdl");
        fs::write(&top_path, "import \"./does_not_exist.shdl\";\nmodule Top() {}\n").unwrap();

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let _prog = load_file(&top_path, &mut sm, &mut diags);

        assert!(diags.has_errors());
        assert_eq!(diags.items()[0].code, "E013");
        let rendered = diags.render_all(&sm);
        assert!(rendered.contains("top.shdl:1:1"));
    }

    #[test]
    fn disk_missing_entry_file_emits_e013_and_renders_without_panic() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no_such_entry.shdl");

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_file(&missing, &mut sm, &mut diags);

        assert!(prog.entry_file.is_none());
        assert!(prog.files.is_empty());
        assert!(diags.has_errors());
        assert_eq!(diags.items()[0].code, "E013");
        let rendered = diags.render_all(&sm);
        assert!(rendered.contains("error[E013]"));
        assert!(rendered.contains("no_such_entry.shdl"));
    }

    #[test]
    fn disk_duplicate_module_across_files_emits_e011_with_dual_spans() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("sub.shdl"), "module Dup() {}\n").unwrap();
        let top_path = dir.path().join("top.shdl");
        fs::write(
            &top_path,
            "import \"./sub.shdl\";\nmodule Dup() {}\n",
        )
        .unwrap();

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let _prog = load_file(&top_path, &mut sm, &mut diags);

        assert!(diags.has_errors());
        let dup_diag = diags
            .items()
            .iter()
            .find(|d| d.code == "E011")
            .expect("expected E011 diagnostic");
        assert_eq!(dup_diag.labels.len(), 2);
        assert!(dup_diag.labels[0].primary);
        assert!(!dup_diag.labels[1].primary);
        let rendered = diags.render_all(&sm);
        assert!(rendered.contains("top.shdl"));
        assert!(rendered.contains("sub.shdl"));
    }

    #[test]
    fn import_extension_and_alias_validation() {
        let mut extra = HashMap::new();
        extra.insert("sub.shdl".to_string(), "module Sub() {}\n".to_string());
        extra.insert("a.json".to_string(), r#"{"x": 1}"#.to_string());
        extra.insert("b.toml".to_string(), "y = 2\n".to_string());

        let src = r#"
            import "./sub.shdl" as s;
            import "./a.json";
            import "./b.toml";
            import "./foo.yaml" as y;
            import "./a.json" as cfg;
            import "./b.toml" as cfg;
            module Top() {}
        "#;

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let _prog = load_from_str("top.shdl", src, &extra, &mut sm, &mut diags);

        let codes: Vec<&str> = diags.items().iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E010", "E010", "E010", "E010", "E011"]);
    }

    #[test]
    fn load_from_str_resolves_relative_shdl_and_json() {
        let mut extra = HashMap::new();
        extra.insert(
            "sub.shdl".to_string(),
            "const SUB_VAL: usize = 12;\nmodule Sub() {}\n".to_string(),
        );
        extra.insert(
            "cfg.json".to_string(),
            r#"{"depth": 16, "taps": [1, -3, 5]}"#.to_string(),
        );

        let src = r#"
            import "./sub.shdl";
            import "./cfg.json" as cfg;

            module Top() {}
        "#;

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("top.shdl", src, &extra, &mut sm, &mut diags);

        assert!(
            !diags.has_errors(),
            "unexpected errors:\n{}",
            diags.render_all(&sm)
        );
        assert_eq!(prog.files.len(), 2);
        assert!(prog.consts.contains_key("SUB_VAL"));
        assert!(prog.modules.contains_key("Sub"));
        assert!(prog.modules.contains_key("Top"));

        let entry_fid = prog.entry_file.expect("entry_file should be Some");
        let data = prog.data_imports.get(&entry_fid).unwrap();
        let cfg = data.get("cfg").unwrap();
        if let ConstVal::Object(map) = cfg {
            assert_eq!(map["depth"], ConstVal::Int(16));
            assert_eq!(
                map["taps"],
                ConstVal::Array(vec![
                    ConstVal::Int(1),
                    ConstVal::Int(-3),
                    ConstVal::Int(5),
                ])
            );
        } else {
            panic!("expected cfg object");
        }
    }

    #[test]
    fn load_from_str_handles_nested_virtual_paths_and_malformed_data() {
        let mut extra = HashMap::new();
        extra.insert(
            "./dir/sub/leaf.shdl".to_string(),
            "import \"../../common.shdl\";\nmodule Leaf() {}\n".to_string(),
        );
        extra.insert(
            "common.shdl".to_string(),
            "const C: usize = 4;\n".to_string(),
        );
        extra.insert("dir/bad.json".to_string(), "{ not valid json".to_string());
        extra.insert("dir/bad.toml".to_string(), "x = [".to_string());

        let src = r#"
            import "./sub/leaf.shdl";
            import "./bad.json" as j;
            import "./bad.toml" as t;
            module Root() {}
        "#;

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("dir/root.shdl", src, &extra, &mut sm, &mut diags);

        assert_eq!(prog.files.len(), 3);
        assert!(prog.consts.contains_key("C"));
        assert!(prog.modules.contains_key("Leaf"));
        assert!(prog.modules.contains_key("Root"));

        let codes: Vec<&str> = diags.items().iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E010", "E010"]);
    }

    #[test]
    fn empty_shdl_json_toml_files() {
        let mut extra = HashMap::new();
        extra.insert("empty.shdl".to_string(), "".to_string());
        extra.insert("empty.json".to_string(), "".to_string());
        extra.insert("empty.toml".to_string(), "".to_string());

        let src = r#"
            import "./empty.shdl";
            import "./empty.json" as ej;
            import "./empty.toml" as et;
            module Top() {}
        "#;

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str("top.shdl", src, &extra, &mut sm, &mut diags);

        assert_eq!(prog.files.len(), 2);
        // Empty JSON fails to parse (E010); empty TOML parses as an empty table.
        let codes: Vec<&str> = diags.items().iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E010"]);
        let entry_fid = prog.entry_file.unwrap();
        let data = prog.data_imports.get(&entry_fid).unwrap();
        assert!(!data.contains_key("ej"));
        assert_eq!(
            data.get("et"),
            Some(&ConstVal::Object(std::collections::BTreeMap::new()))
        );
    }

    #[test]
    fn windows_backslash_virtual_paths_and_self_cycle_and_missing_data() {
        let mut extra = HashMap::new();
        extra.insert(
            r"dir\sub\leaf.shdl".to_string(),
            "import \"..\\\\..\\\\common.shdl\";\nmodule Leaf() {}\n".to_string(),
        );
        extra.insert(
            "common.shdl".to_string(),
            "const SHARED_K: usize = 9;\n".to_string(),
        );

        let src = r#"
            import ".\\sub\\leaf.shdl";
            import ".\\root.shdl";
            import ".\\missing.json" as mj;
            import ".\\missing.toml" as mt;
            module Root() {}
        "#;

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let prog = load_from_str(r"dir\root.shdl", src, &extra, &mut sm, &mut diags);

        assert_eq!(prog.files.len(), 3);
        assert!(prog.consts.contains_key("SHARED_K"));
        assert!(prog.modules.contains_key("Leaf"));
        assert!(prog.modules.contains_key("Root"));

        let codes: Vec<&str> = diags.items().iter().map(|d| d.code).collect();
        assert_eq!(codes, vec!["E012", "E013", "E013"]);
    }

    #[test]
    fn enum_and_bundle_cross_kind_collision_emits_e011() {
        let src = r#"
            enum SharedType { A = 0, B = 1 }
            bundle SharedType { v: out Bool }

            bundle OtherType { v: out Bool }
            enum OtherType { X = 0, Y = 1 }
        "#;

        let mut sm = SourceMap::new();
        let mut diags = DiagnosticBag::new();
        let _prog = load_from_str("types.shdl", src, &HashMap::new(), &mut sm, &mut diags);

        let e011s: Vec<_> = diags.items().iter().filter(|d| d.code == "E011").collect();
        assert_eq!(e011s.len(), 2);
        for d in e011s {
            assert_eq!(d.labels.len(), 2);
            assert!(d.labels[0].primary);
            assert!(!d.labels[1].primary);
        }
    }
}
