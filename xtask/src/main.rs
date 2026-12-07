mod env_check;
mod mcdc;
mod mcdc_ast;
mod uf2;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_usage();
        return ExitCode::from(2);
    };

    match cmd.as_str() {
        "check-env" => {
            let mut simulate_missing = std::env::var("PICO_XTASK_SIMULATE_MISSING").ok();
            while let Some(arg) = args.next() {
                if arg == "--simulate-missing" {
                    let Some(val) = args.next() else {
                        eprintln!("error: --simulate-missing requires a tool name");
                        return ExitCode::from(2);
                    };
                    simulate_missing = Some(val);
                } else {
                    eprintln!("error: unknown argument `{arg}`");
                    print_usage();
                    return ExitCode::from(2);
                }
            }
            if let Err(err) = env_check::run_check_env(simulate_missing) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        "ast-check" => {
            let selected = match parse_crate_args(args) {
                Ok(c) => c,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return ExitCode::from(2);
                }
            };
            let root = workspace_root();
            if let Err(err) = mcdc_ast::run_ast_check(&root, &selected) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        "mcdc" => {
            let selected = match parse_crate_args(args) {
                Ok(c) => c,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return ExitCode::from(2);
                }
            };
            let root = workspace_root();
            if let Err(err) = mcdc::run_mcdc(&root, &selected) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        "uf2" => {
            let mut opts = uf2::Uf2Options::default();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--release" => opts.release = true,
                    "--deploy" => opts.deploy = true,
                    "--volume" => {
                        let Some(v) = args.next() else {
                            eprintln!("error: --volume requires a directory path");
                            return ExitCode::from(2);
                        };
                        opts.volume = PathBuf::from(v);
                    }
                    "--max-sram" => {
                        let Some(val) = args.next() else {
                            eprintln!("error: --max-sram requires a byte count");
                            return ExitCode::from(2);
                        };
                        let Ok(bytes) = val.parse::<usize>() else {
                            eprintln!("error: invalid --max-sram byte count `{val}`");
                            return ExitCode::from(2);
                        };
                        opts.max_sram_bytes = bytes;
                    }
                    other => {
                        eprintln!("error: unknown argument `{other}`");
                        print_usage();
                        return ExitCode::from(2);
                    }
                }
            }
            let root = workspace_root();
            if let Err(err) = uf2::run_uf2(&root, &opts) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("error: unknown xtask command `{other}`");
            print_usage();
            ExitCode::from(2)
        }
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_crate_args(mut args: impl Iterator<Item = String>) -> Result<Vec<&'static str>, String> {
    let mut selected = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "-p" || arg == "--package" {
            let Some(name) = args.next() else {
                return Err(format!("{arg} requires a core crate name"));
            };
            let Some(&known) = mcdc_ast::CORE_CRATES.iter().find(|&&c| c == name) else {
                return Err(format!(
                    "unknown or non-core crate `{name}` (expected one of: {})",
                    mcdc_ast::CORE_CRATES.join(", ")
                ));
            };
            if !selected.contains(&known) {
                selected.push(known);
            }
        } else {
            return Err(format!("unknown argument `{arg}`"));
        }
    }
    if selected.is_empty() {
        Ok(mcdc_ast::CORE_CRATES.to_vec())
    } else {
        Ok(selected)
    }
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <COMMAND>");
    eprintln!("Commands:");
    eprintln!("  check-env [--simulate-missing <tool>]  Verify nightly, thumbv6m-none-eabi, llvm-tools, and cargo-llvm-cov");
    eprintln!("  ast-check [-p <core-crate>...]         Verify AST structural MC/DC rules across core OS crates");
    eprintln!("  mcdc [-p <core-crate>...]              Run AST check + 100% llvm-cov --branch + thumbv6m check");
    eprintln!("  uf2 [--release] [--deploy] [--volume <dir>]  Build firmware/pico-w-bsp UF2 image and check SRAM");
}
