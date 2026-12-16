use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use simhdl::{codegen, compile_file, CompileOptions};

#[derive(Parser)]
#[command(
    name = "simhdl",
    version,
    about = "SimHDL to readable Verilog-2001 compiler"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Parse, elaborate, and run all static checks without writing Verilog
    Check {
        /// Entry `.shdl` source file
        entry: PathBuf,
        /// Optional top module name override
        #[arg(long)]
        top: Option<String>,
    },
    /// Compile and emit readable Verilog-2001 files
    Build {
        /// Entry `.shdl` source file
        entry: PathBuf,
        /// Output directory for generated `.v` files
        #[arg(short, long, default_value = "build")]
        out: PathBuf,
        /// Optional top module name override
        #[arg(long)]
        top: Option<String>,
        /// Emit all modules into a single `<Top>.v` file
        #[arg(long)]
        single_file: bool,
        /// Also write `filelist.f` in dependency order
        #[arg(long)]
        filelist: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.cmd {
        Command::Check { entry, top } => {
            let opts = CompileOptions { top };
            let result = compile_file(&entry, &opts);

            if !result.diagnostics.items().is_empty() {
                eprint!("{}", result.diagnostics.render_all(&result.source_map));
            }

            if result.diagnostics.has_errors() {
                return ExitCode::FAILURE;
            }

            let Some(design) = result.design else {
                return ExitCode::FAILURE;
            };

            println!(
                "ok: checked {} ({} module(s))",
                design.top,
                design.modules.len()
            );
            ExitCode::SUCCESS
        }
        Command::Build {
            entry,
            out,
            top,
            single_file,
            filelist,
        } => {
            let opts = CompileOptions { top };
            let result = compile_file(&entry, &opts);

            if !result.diagnostics.items().is_empty() {
                eprint!("{}", result.diagnostics.render_all(&result.source_map));
            }

            if result.diagnostics.has_errors() {
                return ExitCode::FAILURE;
            }

            let Some(design) = result.design else {
                return ExitCode::FAILURE;
            };

            match codegen::write_output(&design, &out, single_file, filelist) {
                Ok(paths) => {
                    for path in paths {
                        println!("{}", path.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: failed to write output to `{}`: {err}", out.display());
                    ExitCode::FAILURE
                }
            }
        }
    }
}
