mod env_check;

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
        other => {
            eprintln!("error: unknown xtask command `{other}`");
            print_usage();
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <COMMAND>");
    eprintln!("Commands:");
    eprintln!("  check-env [--simulate-missing <tool>]  Verify nightly, thumbv6m-none-eabi, llvm-tools, and cargo-llvm-cov");
}
