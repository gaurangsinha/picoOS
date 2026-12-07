use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::mcdc_ast;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricCount {
    pub count: u64,
    pub covered: u64,
}

impl MetricCount {
    pub fn add(&mut self, other: Self) {
        self.count += other.count;
        self.covered += other.covered;
    }

    pub fn is_full(self) -> bool {
        self.covered == self.count
    }

    pub fn format_cell(self) -> String {
        let pct = if self.count == 0 {
            100.0
        } else {
            (self.covered as f64 / self.count as f64) * 100.0
        };
        format!("{}/{} ({:.2}%)", self.covered, self.count, pct)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateCoverageSummary {
    pub krate: String,
    pub files: usize,
    pub lines: MetricCount,
    pub regions: MetricCount,
    pub functions: MetricCount,
    pub branches: MetricCount,
    pub diagnostics: Vec<String>,
}

impl CrateCoverageSummary {
    pub fn passed(&self) -> bool {
        self.files > 0
            && self.lines.count > 0
            && self.lines.is_full()
            && self.regions.is_full()
            && self.functions.is_full()
            && self.branches.is_full()
    }
}

#[derive(Deserialize)]
struct LlvmCovExport {
    data: Vec<ExportData>,
}

#[derive(Deserialize)]
struct ExportData {
    files: Vec<FileCoverage>,
}

#[derive(Deserialize)]
struct FileCoverage {
    filename: String,
    summary: FileSummary,
    #[serde(default)]
    branches: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    segments: Vec<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct FileSummary {
    lines: RawMetricCount,
    regions: RawMetricCount,
    functions: RawMetricCount,
    branches: RawMetricCount,
}

#[derive(Deserialize)]
struct RawMetricCount {
    count: u64,
    covered: u64,
}

impl From<RawMetricCount> for MetricCount {
    fn from(raw: RawMetricCount) -> Self {
        Self {
            count: raw.count,
            covered: raw.covered,
        }
    }
}

pub fn run_mcdc(workspace_root: &Path, selected_crates: &[&str]) -> Result<(), String> {
    println!("==> [1/3] Running AST structural MC/DC check...");
    mcdc_ast::run_ast_check(workspace_root, selected_crates)?;

    println!("==> [2/3] Running cargo +nightly llvm-cov --branch...");
    let report_path = temp_report_path();
    if report_path.exists() {
        let _ = fs::remove_file(&report_path);
    }

    let mut cov_cmd = Command::new("cargo");
    cov_cmd
        .current_dir(workspace_root)
        .args([
            "+nightly",
            "llvm-cov",
            "--branch",
            "--json",
            "--output-path",
        ])
        .arg(&report_path);
    for krate in selected_crates {
        cov_cmd.args(["-p", krate]);
    }

    let cov_status = cov_cmd
        .status()
        .map_err(|e| format!("failed to execute `cargo +nightly llvm-cov`: {e}"))?;
    if !cov_status.success() {
        let _ = fs::remove_file(&report_path);
        return Err(format!(
            "`cargo +nightly llvm-cov --branch` failed with status {cov_status}"
        ));
    }

    let json_text = fs::read_to_string(&report_path).map_err(|e| {
        format!(
            "failed to read coverage JSON {}: {e}",
            report_path.display()
        )
    })?;
    let _ = fs::remove_file(&report_path);

    let (summaries, failures) =
        analyze_coverage_report(&json_text, workspace_root, selected_crates)?;
    print_summary_table(&summaries);

    if !failures.is_empty() {
        for msg in &failures {
            eprintln!("error: {msg}");
        }
        return Err(format!(
            "MC/DC coverage gate failed ({} issue(s))",
            failures.len()
        ));
    }

    println!("==> [3/3] Checking thumbv6m-none-eabi cross-compilation...");
    let mut cross_cmd = Command::new("cargo");
    cross_cmd
        .current_dir(workspace_root)
        .args(["check", "--target", "thumbv6m-none-eabi"]);
    for krate in selected_crates {
        cross_cmd.args(["-p", krate]);
    }
    let cross_status = cross_cmd
        .status()
        .map_err(|e| format!("failed to execute `cargo check --target thumbv6m-none-eabi`: {e}"))?;
    if !cross_status.success() {
        return Err(format!(
            "`cargo check --target thumbv6m-none-eabi` failed with status {cross_status}"
        ));
    }

    println!(
        "100.00% MC/DC gate passed across {} core crate(s).",
        selected_crates.len()
    );
    Ok(())
}

fn temp_report_path() -> PathBuf {
    let pid = std::process::id();
    std::env::temp_dir().join(format!("pico_os_llvm_cov_{pid}.json"))
}

pub fn analyze_coverage_report(
    json_text: &str,
    workspace_root: &Path,
    selected_crates: &[&str],
) -> Result<(Vec<CrateCoverageSummary>, Vec<String>), String> {
    let parsed: LlvmCovExport =
        serde_json::from_str(json_text).map_err(|e| format!("invalid llvm-cov JSON: {e}"))?;
    let first_data = parsed
        .data
        .first()
        .ok_or_else(|| "llvm-cov JSON `data` array is empty".to_string())?;

    let normalized_root = workspace_root.to_string_lossy().replace('\\', "/");
    let mut summaries = Vec::with_capacity(selected_crates.len());
    let mut failures = Vec::new();

    for &krate in selected_crates {
        let marker = format!("crates/{krate}/src/");
        let mut summary = CrateCoverageSummary {
            krate: krate.to_string(),
            files: 0,
            lines: MetricCount::default(),
            regions: MetricCount::default(),
            functions: MetricCount::default(),
            branches: MetricCount::default(),
            diagnostics: Vec::new(),
        };

        for file in &first_data.files {
            let norm_file = file.filename.replace('\\', "/");
            if !file_matches_crate(&norm_file, &normalized_root, &marker) {
                continue;
            }
            summary.files += 1;
            let lines: MetricCount = file.summary.lines.covered_and_count();
            let regions: MetricCount = file.summary.regions.covered_and_count();
            let functions: MetricCount = file.summary.functions.covered_and_count();
            let branches: MetricCount = file.summary.branches.covered_and_count();

            summary.lines.add(lines);
            summary.regions.add(regions);
            summary.functions.add(functions);
            summary.branches.add(branches);

            let display_file = norm_file
                .strip_prefix(&normalized_root)
                .map(|s| s.trim_start_matches('/'))
                .unwrap_or(&norm_file);

            if !branches.is_full() {
                collect_uncovered_branches(display_file, &file.branches, &mut summary.diagnostics);
            }
            if !lines.is_full() || !regions.is_full() {
                collect_uncovered_segments(display_file, &file.segments, &mut summary.diagnostics);
            }
        }

        if !summary.passed() {
            if summary.files == 0 || summary.lines.count == 0 {
                failures.push(format!(
                    "{krate}: no executable source coverage data recorded"
                ));
            } else {
                failures.push(format!(
                    "{krate}: coverage below 100.00% (lines {}, regions {}, functions {}, branches {})",
                    summary.lines.format_cell(),
                    summary.regions.format_cell(),
                    summary.functions.format_cell(),
                    summary.branches.format_cell()
                ));
            }
            failures.extend(summary.diagnostics.iter().cloned());
        }

        summaries.push(summary);
    }

    Ok((summaries, failures))
}

impl RawMetricCount {
    fn covered_and_count(&self) -> MetricCount {
        MetricCount {
            count: self.count,
            covered: self.covered,
        }
    }
}

fn file_matches_crate(norm_file: &str, norm_root: &str, crate_marker: &str) -> bool {
    let expected_abs = format!("{}/{}", norm_root.trim_end_matches('/'), crate_marker);
    norm_file.starts_with(&expected_abs) || norm_file.starts_with(crate_marker)
}

fn collect_uncovered_branches(
    file: &str,
    branches: &[Vec<serde_json::Value>],
    out: &mut Vec<String>,
) {
    for b in branches {
        let Some(l1) = b.first().and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(c1) = b.get(1).and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(l2) = b.get(2).and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(c2) = b.get(3).and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(true_cnt) = b.get(4).and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(false_cnt) = b.get(5).and_then(|v| v.as_u64()) else {
            continue;
        };
        if true_cnt == 0 || false_cnt == 0 {
            out.push(format!(
                "  {file}:{l1}:{c1}..{l2}:{c2}: uncovered branch (true={true_cnt}, false={false_cnt})"
            ));
        }
    }
}

fn collect_uncovered_segments(
    file: &str,
    segments: &[Vec<serde_json::Value>],
    out: &mut Vec<String>,
) {
    for seg in segments {
        let Some(line) = seg.first().and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(col) = seg.get(1).and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(count) = seg.get(2).and_then(|v| v.as_u64()) else {
            continue;
        };
        let has_count = seg.get(3).and_then(|v| v.as_bool()).unwrap_or(false);
        let is_entry = seg.get(4).and_then(|v| v.as_bool()).unwrap_or(false);
        if has_count && is_entry && count == 0 {
            out.push(format!("  {file}:{line}:{col}: uncovered region/line"));
        }
    }
}

fn print_summary_table(summaries: &[CrateCoverageSummary]) {
    println!(
        "{:<18} {:>5}  {:<17} {:<17} {:<17} {:<17} Status",
        "Crate", "Files", "Lines", "Regions", "Functions", "Branches"
    );
    for s in summaries {
        let status = if s.passed() { "PASS" } else { "FAIL" };
        println!(
            "{:<18} {:>5}  {:<17} {:<17} {:<17} {:<17} {}",
            s.krate,
            s.files,
            s.lines.format_cell(),
            s.regions.format_cell(),
            s.functions.format_cell(),
            s.branches.format_cell(),
            status
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_coverage_report_passes() {
        let json = r#"{
            "data": [{
                "files": [{
                    "filename": "/repo/crates/pico-exec/src/lib.rs",
                    "branches": [[6, 5, 6, 17, 2, 1, 0, 0, 4]],
                    "segments": [[5, 1, 3, true, true, false]],
                    "summary": {
                        "lines": {"count": 3, "covered": 3},
                        "regions": {"count": 4, "covered": 4},
                        "functions": {"count": 1, "covered": 1},
                        "branches": {"count": 2, "covered": 2}
                    }
                }]
            }]
        }"#;

        let (summaries, failures) =
            analyze_coverage_report(json, Path::new("/repo"), &["pico-exec"]).unwrap();
        assert!(failures.is_empty(), "unexpected failures: {failures:?}");
        assert_eq!(summaries.len(), 1);
        assert!(summaries[0].passed());
    }

    #[test]
    fn uncovered_branch_report_fails_with_exact_location() {
        let json = r#"{
            "data": [{
                "files": [{
                    "filename": "/repo/crates/pico-exec/src/lib.rs",
                    "branches": [[6, 5, 6, 17, 2, 0, 0, 0, 4]],
                    "segments": [[6, 21, 0, true, true, false]],
                    "summary": {
                        "lines": {"count": 3, "covered": 3},
                        "regions": {"count": 4, "covered": 3},
                        "functions": {"count": 1, "covered": 1},
                        "branches": {"count": 2, "covered": 1}
                    }
                }]
            }]
        }"#;

        let (summaries, failures) =
            analyze_coverage_report(json, Path::new("/repo"), &["pico-exec"]).unwrap();
        assert!(!summaries[0].passed());
        assert!(!failures.is_empty());
        let joined = failures.join("\n");
        assert!(joined.contains("crates/pico-exec/src/lib.rs:6:5..6:17"));
        assert!(joined.contains("false=0"));
        assert!(joined.contains("crates/pico-exec/src/lib.rs:6:21: uncovered region/line"));
    }

    #[test]
    fn missing_crate_files_in_report_fails() {
        let json = r#"{"data":[{"files":[]}]}"#;
        let (summaries, failures) =
            analyze_coverage_report(json, Path::new("/repo"), &["pico-pipe"]).unwrap();
        assert!(!summaries[0].passed());
        assert!(failures[0].contains("no executable source coverage data"));
    }
}
