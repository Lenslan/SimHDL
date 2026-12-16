pub mod analyze;
pub mod ast;
pub mod codegen;
pub mod diag;
pub mod elaborate;
pub mod ir;
pub mod lexer;
pub mod loader;
pub mod parser;
pub mod span;

use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct CompileOptions {
    pub top: Option<String>,
}

pub struct CompileResult {
    pub design: Option<ir::DesignIr>,
    pub source_map: span::SourceMap,
    pub diagnostics: diag::DiagnosticBag,
}

/// Compiles a `.shdl` entry file from disk through load -> elaborate -> static analysis.
///
/// `CompileResult::design` is `Some` if and only if no error diagnostics were emitted
/// (warnings still yield `Some(design)` so callers can emit Verilog while reporting warnings).
pub fn compile_file(path: &Path, opts: &CompileOptions) -> CompileResult {
    let mut source_map = span::SourceMap::new();
    let mut diagnostics = diag::DiagnosticBag::new();
    let program = loader::load_file(path, &mut source_map, &mut diagnostics);
    run_pipeline(&program, source_map, diagnostics, opts)
}

/// Compiles an in-memory `.shdl` source string through load -> elaborate -> static analysis.
///
/// `CompileResult::design` is `Some` if and only if no error diagnostics were emitted.
pub fn compile_str(name: &str, src: &str, opts: &CompileOptions) -> CompileResult {
    let mut source_map = span::SourceMap::new();
    let mut diagnostics = diag::DiagnosticBag::new();
    let extra = HashMap::new();
    let program = loader::load_from_str(name, src, &extra, &mut source_map, &mut diagnostics);
    run_pipeline(&program, source_map, diagnostics, opts)
}

fn run_pipeline(
    program: &loader::LoadedProgram,
    source_map: span::SourceMap,
    mut diagnostics: diag::DiagnosticBag,
    opts: &CompileOptions,
) -> CompileResult {
    let design = if diagnostics.has_errors() {
        None
    } else {
        match elaborate::elaborate_program(program, &source_map, opts.top.as_deref(), &mut diagnostics)
        {
            Some(design) if !diagnostics.has_errors() => {
                analyze::analyze_design(&design, &mut diagnostics);
                if diagnostics.has_errors() {
                    None
                } else {
                    Some(design)
                }
            }
            _ => None,
        }
    };

    CompileResult {
        design,
        source_map,
        diagnostics,
    }
}

