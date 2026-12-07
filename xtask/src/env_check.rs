use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
    pub hint: Option<&'static str>,
}

pub trait EnvProbe {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String>;
    fn file_exists(&self, path: &std::path::Path) -> bool;
}

pub struct SystemProbe {
    pub simulate_missing: Option<String>,
}

impl SystemProbe {
    fn is_simulated_missing(&self, tool_key: &str) -> bool {
        match &self.simulate_missing {
            Some(s) => s.eq_ignore_ascii_case(tool_key),
            None => false,
        }
    }
}

impl EnvProbe for SystemProbe {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        if program == "rustc" && self.is_simulated_missing("rustc") {
            return Err("simulated missing rustc".to_string());
        }
        if program == "cargo"
            && args.contains(&"llvm-cov")
            && self.is_simulated_missing("cargo-llvm-cov")
        {
            return Err("simulated missing cargo-llvm-cov".to_string());
        }
        if program == "cargo" && self.is_simulated_missing("cargo") {
            return Err("simulated missing cargo".to_string());
        }
        if program.ends_with("llvm-cov") && self.is_simulated_missing("llvm-cov") {
            return Err("simulated missing llvm-cov".to_string());
        }
        if program == "rustup" {
            if args.contains(&"target") && self.is_simulated_missing("thumbv6m-none-eabi") {
                return Ok(String::new());
            }
            if args.contains(&"component") && self.is_simulated_missing("llvm-tools-preview") {
                return Ok(String::new());
            }
        }

        let output = Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("failed to execute `{program}`: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!(
                    "`{program} {}` exited with {}",
                    args.join(" "),
                    output.status
                )
            } else {
                stderr
            });
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn file_exists(&self, path: &std::path::Path) -> bool {
        if path.ends_with("llvm-cov") && self.is_simulated_missing("llvm-cov") {
            return false;
        }
        path.is_file()
    }
}

pub fn check_all(probe: &dyn EnvProbe) -> Vec<CheckResult> {
    let mut results = Vec::new();

    // 1. rustc +nightly
    let rustc_res = match probe.run("rustc", &["+nightly", "--version"]) {
        Ok(v) if v.contains("nightly") => CheckResult {
            name: "rustc +nightly",
            ok: true,
            detail: v,
            hint: None,
        },
        Ok(v) => CheckResult {
            name: "rustc +nightly",
            ok: false,
            detail: format!("unexpected version: {v}"),
            hint: Some("rustup toolchain install nightly"),
        },
        Err(e) => CheckResult {
            name: "rustc +nightly",
            ok: false,
            detail: e,
            hint: Some("rustup toolchain install nightly --component rustfmt --component clippy --component llvm-tools-preview --target thumbv6m-none-eabi"),
        },
    };
    results.push(rustc_res);

    // 2. cargo +nightly
    let cargo_res = match probe.run("cargo", &["+nightly", "--version"]) {
        Ok(v) => CheckResult {
            name: "cargo +nightly",
            ok: true,
            detail: v,
            hint: None,
        },
        Err(e) => CheckResult {
            name: "cargo +nightly",
            ok: false,
            detail: e,
            hint: Some("rustup toolchain install nightly"),
        },
    };
    results.push(cargo_res);

    // 3. thumbv6m-none-eabi target
    let target_res = match probe.run(
        "rustup",
        &["target", "list", "--toolchain", "nightly", "--installed"],
    ) {
        Ok(out) if out.lines().any(|l| l.trim() == "thumbv6m-none-eabi") => CheckResult {
            name: "thumbv6m-none-eabi",
            ok: true,
            detail: "installed (nightly)".to_string(),
            hint: None,
        },
        Ok(_) => CheckResult {
            name: "thumbv6m-none-eabi",
            ok: false,
            detail: "target not installed for nightly".to_string(),
            hint: Some("rustup target add thumbv6m-none-eabi --toolchain nightly"),
        },
        Err(e) => CheckResult {
            name: "thumbv6m-none-eabi",
            ok: false,
            detail: e,
            hint: Some("rustup target add thumbv6m-none-eabi --toolchain nightly"),
        },
    };
    results.push(target_res);

    // 4. llvm-tools-preview component
    let comp_res = match probe.run(
        "rustup",
        &["component", "list", "--toolchain", "nightly", "--installed"],
    ) {
        Ok(out) => {
            let found = out
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("llvm-tools"));
            match found {
                Some(line) => CheckResult {
                    name: "llvm-tools-preview",
                    ok: true,
                    detail: line.to_string(),
                    hint: None,
                },
                None => CheckResult {
                    name: "llvm-tools-preview",
                    ok: false,
                    detail: "component not installed for nightly".to_string(),
                    hint: Some("rustup component add llvm-tools-preview --toolchain nightly"),
                },
            }
        }
        Err(e) => CheckResult {
            name: "llvm-tools-preview",
            ok: false,
            detail: e,
            hint: Some("rustup component add llvm-tools-preview --toolchain nightly"),
        },
    };
    results.push(comp_res);

    // 5. llvm-cov binary (in nightly sysroot or PATH)
    let llvm_cov_res = find_and_check_llvm_cov(probe);
    results.push(llvm_cov_res);

    // 6. cargo-llvm-cov
    let cargo_llvm_cov_res = match probe.run("cargo", &["+nightly", "llvm-cov", "--version"]) {
        Ok(v) => CheckResult {
            name: "cargo-llvm-cov",
            ok: true,
            detail: v,
            hint: None,
        },
        Err(e) => CheckResult {
            name: "cargo-llvm-cov",
            ok: false,
            detail: e,
            hint: Some("cargo install cargo-llvm-cov --locked"),
        },
    };
    results.push(cargo_llvm_cov_res);

    results
}

fn find_and_check_llvm_cov(probe: &dyn EnvProbe) -> CheckResult {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let (Ok(sysroot), Ok(vv)) = (
        probe.run("rustc", &["+nightly", "--print", "sysroot"]),
        probe.run("rustc", &["+nightly", "-vV"]),
    ) {
        if let Some(host) = vv
            .lines()
            .find_map(|l| l.strip_prefix("host:"))
            .map(str::trim)
        {
            let bin_name = if cfg!(windows) {
                "llvm-cov.exe"
            } else {
                "llvm-cov"
            };
            candidates.push(
                PathBuf::from(sysroot)
                    .join("lib")
                    .join("rustlib")
                    .join(host)
                    .join("bin")
                    .join(bin_name),
            );
        }
    }

    for candidate in candidates {
        if probe.file_exists(&candidate) {
            let path_str = candidate.to_string_lossy().to_string();
            if let Ok(ver) = probe.run(&path_str, &["--version"]) {
                let first_line = ver.lines().next().unwrap_or("present").trim().to_string();
                return CheckResult {
                    name: "llvm-cov",
                    ok: true,
                    detail: format!("{first_line} ({path_str})"),
                    hint: None,
                };
            }
        }
    }

    match probe.run("llvm-cov", &["--version"]) {
        Ok(ver) => CheckResult {
            name: "llvm-cov",
            ok: true,
            detail: ver.lines().next().unwrap_or("present").trim().to_string(),
            hint: None,
        },
        Err(e) => CheckResult {
            name: "llvm-cov",
            ok: false,
            detail: format!("llvm-cov not found in nightly sysroot or PATH ({e})"),
            hint: Some("rustup component add llvm-tools-preview --toolchain nightly"),
        },
    }
}

pub fn run_check_env(simulate_missing: Option<String>) -> Result<(), String> {
    let probe = SystemProbe { simulate_missing };
    let results = check_all(&probe);

    println!("picoOS environment check:");
    let mut failures = 0usize;
    for r in &results {
        if r.ok {
            println!("  [OK]   {:<20} {}", r.name, r.detail);
        } else {
            failures += 1;
            println!("  [MISS] {:<20} {}", r.name, r.detail);
            if let Some(hint) = r.hint {
                println!("         fix: {hint}");
            }
        }
    }

    if failures > 0 {
        Err(format!("{failures} required environment check(s) failed"))
    } else {
        println!("All environment checks passed.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;

    struct MockProbe {
        outputs: BTreeMap<String, Result<String, String>>,
        existing_files: Vec<PathBuf>,
    }

    impl MockProbe {
        fn healthy() -> Self {
            let mut outputs = BTreeMap::new();
            outputs.insert(
                "rustc +nightly --version".into(),
                Ok("rustc 1.99.0-nightly (abc 2026-12-01)".into()),
            );
            outputs.insert(
                "cargo +nightly --version".into(),
                Ok("cargo 1.99.0-nightly (def 2026-12-01)".into()),
            );
            outputs.insert(
                "rustup target list --toolchain nightly --installed".into(),
                Ok("aarch64-apple-darwin\nthumbv6m-none-eabi\n".into()),
            );
            outputs.insert(
                "rustup component list --toolchain nightly --installed".into(),
                Ok("clippy-aarch64-apple-darwin\nllvm-tools-aarch64-apple-darwin\n".into()),
            );
            outputs.insert(
                "rustc +nightly --print sysroot".into(),
                Ok("/mock/sysroot".into()),
            );
            outputs.insert(
                "rustc +nightly -vV".into(),
                Ok("rustc 1.99.0-nightly\nhost: aarch64-apple-darwin\n".into()),
            );
            let llvm_cov_path =
                PathBuf::from("/mock/sysroot/lib/rustlib/aarch64-apple-darwin/bin/llvm-cov");
            outputs.insert(
                format!("{} --version", llvm_cov_path.display()),
                Ok("LLVM version 21.0.0".into()),
            );
            outputs.insert(
                "cargo +nightly llvm-cov --version".into(),
                Ok("cargo-llvm-cov 0.6.20".into()),
            );
            Self {
                outputs,
                existing_files: vec![llvm_cov_path],
            }
        }
    }

    impl EnvProbe for MockProbe {
        fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
            let key = if args.is_empty() {
                program.to_string()
            } else {
                format!("{program} {}", args.join(" "))
            };
            self.outputs
                .get(&key)
                .cloned()
                .unwrap_or_else(|| Err(format!("missing mock command: {key}")))
        }

        fn file_exists(&self, path: &Path) -> bool {
            self.existing_files.iter().any(|p| p == path)
        }
    }

    #[test]
    fn healthy_env_passes_all_checks() {
        let probe = MockProbe::healthy();
        let results = check_all(&probe);
        assert_eq!(results.len(), 6);
        assert!(results.iter().all(|r| r.ok));
    }

    #[test]
    fn missing_target_reports_remediation_hint() {
        let mut probe = MockProbe::healthy();
        probe.outputs.insert(
            "rustup target list --toolchain nightly --installed".into(),
            Ok("aarch64-apple-darwin\n".into()),
        );
        let results = check_all(&probe);
        let target = results
            .iter()
            .find(|r| r.name == "thumbv6m-none-eabi")
            .unwrap();
        assert!(!target.ok);
        assert!(target
            .hint
            .unwrap()
            .contains("rustup target add thumbv6m-none-eabi"));
    }

    #[test]
    fn missing_cargo_llvm_cov_reports_install_hint() {
        let mut probe = MockProbe::healthy();
        probe.outputs.insert(
            "cargo +nightly llvm-cov --version".into(),
            Err("no such command: `llvm-cov`".into()),
        );
        let results = check_all(&probe);
        let cov = results.iter().find(|r| r.name == "cargo-llvm-cov").unwrap();
        assert!(!cov.ok);
        assert!(cov.hint.unwrap().contains("cargo install cargo-llvm-cov"));
    }

    #[test]
    fn missing_llvm_tools_and_llvm_cov_reports_hints() {
        let mut probe = MockProbe::healthy();
        probe.outputs.insert(
            "rustup component list --toolchain nightly --installed".into(),
            Ok("rustfmt-aarch64-apple-darwin\n".into()),
        );
        probe.existing_files.clear();
        let results = check_all(&probe);
        let comp = results
            .iter()
            .find(|r| r.name == "llvm-tools-preview")
            .unwrap();
        let bin = results.iter().find(|r| r.name == "llvm-cov").unwrap();
        assert!(!comp.ok);
        assert!(!bin.ok);
        assert!(comp.hint.unwrap().contains("llvm-tools-preview"));
        assert!(bin.hint.unwrap().contains("llvm-tools-preview"));
    }
}
