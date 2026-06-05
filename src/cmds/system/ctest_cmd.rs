//! Compact CTest output while preserving failing-test details.

use anyhow::Result;
use regex::Regex;
use std::cmp::Ordering;
use std::ffi::OsString;
use std::sync::OnceLock;

use crate::core::runner::{self, RunOptions};
use crate::core::utils::{resolved_command, strip_ansi};

const MAX_SLOWEST: usize = 3;

#[derive(Debug, Clone)]
struct TestCase {
    name: String,
    status: String,
    duration: f64,
    line_index: usize,
}

#[derive(Debug, Clone, Copy)]
struct CtestSummary {
    failed: usize,
    total: usize,
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    if should_passthrough(args) {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        return runner::run_passthrough("ctest", &os_args, verbose);
    }

    let mut cmd = resolved_command("ctest");
    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: ctest {}", args.join(" "));
    }

    runner::run_filtered(
        cmd,
        "ctest",
        &args.join(" "),
        filter_ctest_output,
        RunOptions::with_tee("ctest"),
    )
}

fn should_passthrough(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-h" | "--help"
                | "--version"
                | "-N"
                | "-V"
                | "-VV"
                | "--verbose"
                | "--extra-verbose"
                | "--debug"
                | "--show-only"
                | "--print-labels"
        ) || arg.starts_with("--show-only=")
    })
}

pub(crate) fn filter_ctest_output(output: &str) -> String {
    let clean = strip_ansi(output);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("No tests were found") {
        return "ctest: no tests found".to_string();
    }

    let lines: Vec<&str> = clean.lines().collect();
    let tests = parse_tests(&lines);
    let summary = lines.iter().find_map(|line| parse_summary(line));
    let total_time = lines.iter().find_map(|line| parse_total_time(line));

    if tests.is_empty() && summary.is_none() {
        return trimmed.to_string();
    }

    let failed_tests: Vec<&TestCase> = tests.iter().filter(|test| test.is_failure()).collect();
    if failed_tests.is_empty() && summary.map_or(0, |s| s.failed) == 0 {
        return format_success(&tests, summary, total_time);
    }

    format_failure(&lines, &tests, summary, total_time)
}

impl TestCase {
    fn is_failure(&self) -> bool {
        !self.status.eq_ignore_ascii_case("passed")
    }
}

fn parse_tests(lines: &[&str]) -> Vec<TestCase> {
    lines
        .iter()
        .enumerate()
        .filter_map(|(line_index, line)| parse_test_line(line, line_index))
        .collect()
}

fn parse_test_line(line: &str, line_index: usize) -> Option<TestCase> {
    static TEST_RE: OnceLock<Regex> = OnceLock::new();
    let re = TEST_RE.get_or_init(|| {
        Regex::new(
            r"^\s*\d+/\d+\s+Test\s+#\d+:\s+(.+?)\s+\.{2,}\s*(?:\*{3})?\s*([A-Za-z][A-Za-z ]*?)\s+([\d.]+)\s+sec\s*$",
        )
        .expect("invalid ctest result regex")
    });

    let caps = re.captures(line.trim_end())?;
    Some(TestCase {
        name: caps.get(1)?.as_str().trim().to_string(),
        status: caps.get(2)?.as_str().trim().to_string(),
        duration: caps.get(3)?.as_str().parse().ok()?,
        line_index,
    })
}

fn parse_summary(line: &str) -> Option<CtestSummary> {
    static SUMMARY_RE: OnceLock<Regex> = OnceLock::new();
    let re = SUMMARY_RE.get_or_init(|| {
        Regex::new(r"^\s*\d+%\s+tests passed,\s+(\d+)\s+tests failed out of\s+(\d+)")
            .expect("invalid ctest summary regex")
    });

    let caps = re.captures(line)?;
    Some(CtestSummary {
        failed: caps.get(1)?.as_str().parse().ok()?,
        total: caps.get(2)?.as_str().parse().ok()?,
    })
}

fn parse_total_time(line: &str) -> Option<f64> {
    static TIME_RE: OnceLock<Regex> = OnceLock::new();
    let re = TIME_RE.get_or_init(|| {
        Regex::new(r"^\s*Total Test time \(real\)\s+=\s+([\d.]+)\s+sec")
            .expect("invalid ctest time regex")
    });

    re.captures(line)?.get(1)?.as_str().parse().ok()
}

fn format_success(tests: &[TestCase], summary: Option<CtestSummary>, total_time: Option<f64>) -> String {
    let total = summary.map_or(tests.len(), |s| s.total);
    let passed = if tests.is_empty() { total } else { tests.len() };
    let mut out = format!("ctest: {passed}/{total} passed{}", format_meta(total_time));

    let slowest = slowest_tests(tests);
    if !slowest.is_empty() {
        out.push_str("\nslowest:");
        for test in slowest {
            out.push_str(&format!("\n  {} {}", test.name, format_seconds(test.duration)));
        }
    }

    out
}

fn format_failure(
    lines: &[&str],
    tests: &[TestCase],
    summary: Option<CtestSummary>,
    total_time: Option<f64>,
) -> String {
    let failed_tests: Vec<&TestCase> = tests.iter().filter(|test| test.is_failure()).collect();
    let failed = summary.map_or(failed_tests.len(), |s| s.failed);
    let total = summary.map_or(tests.len(), |s| s.total);
    let passed = tests
        .iter()
        .filter(|test| !test.is_failure())
        .count()
        .max(total.saturating_sub(failed));

    let mut out = format!("ctest: {passed}/{total} passed, {failed} failed{}", format_meta(total_time));
    if !failed_tests.is_empty() {
        out.push_str("\nfailed:");
        for test in &failed_tests {
            out.push_str(&format!(
                "\n  {} ({}, {})",
                test.name,
                test.status,
                format_seconds(test.duration)
            ));
        }
    }

    let details = failure_details(lines, &failed_tests);
    if !details.is_empty() {
        out.push_str("\n\n");
        out.push_str(&details.join("\n\n"));
    }

    out
}

fn format_meta(total_time: Option<f64>) -> String {
    total_time
        .map(|seconds| format!(" ({})", format_seconds(seconds)))
        .unwrap_or_default()
}

fn format_seconds(seconds: f64) -> String {
    format!("{seconds:.2} sec")
}

fn slowest_tests(tests: &[TestCase]) -> Vec<&TestCase> {
    let mut slowest: Vec<&TestCase> = tests.iter().collect();
    slowest.sort_by(|a, b| {
        b.duration
            .partial_cmp(&a.duration)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    slowest.truncate(MAX_SLOWEST);
    slowest
}

fn failure_details(lines: &[&str], failed_tests: &[&TestCase]) -> Vec<String> {
    let mut blocks: Vec<String> = failed_tests
        .iter()
        .filter_map(|test| collect_failure_block(lines, test.line_index))
        .collect();

    if let Some(section) = collect_failed_section(lines) {
        blocks.push(section);
    }

    blocks
}

fn collect_failure_block(lines: &[&str], start: usize) -> Option<String> {
    let mut block = Vec::new();
    let mut index = start;

    while index < lines.len() {
        let line = lines[index];
        if index != start && is_ctest_boundary(line) {
            break;
        }
        block.push(line.trim_end().to_string());
        index += 1;
    }

    trim_blank_edges(&mut block);
    (!block.is_empty()).then(|| block.join("\n"))
}

fn collect_failed_section(lines: &[&str]) -> Option<String> {
    let start = lines
        .iter()
        .position(|line| line.trim() == "The following tests FAILED:")?;
    let mut block: Vec<String> = lines[start..]
        .iter()
        .map(|line| line.trim_end().to_string())
        .collect();

    trim_blank_edges(&mut block);
    (!block.is_empty()).then(|| block.join("\n"))
}

fn is_ctest_boundary(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("Start ")
        || parse_test_line(line, 0).is_some()
        || parse_summary(line).is_some()
        || parse_total_time(line).is_some()
        || trimmed == "The following tests FAILED:"
}

fn trim_blank_edges(lines: &mut Vec<String>) {
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_all_pass_output_to_summary_and_slowest_tests() {
        let output = r#"Test project /tmp/build
    Start 1: fast_case
1/3 Test #1: fast_case ........................   Passed    0.01 sec
    Start 2: slow_case
2/3 Test #2: slow_case ........................   Passed    1.20 sec
    Start 3: medium_case
3/3 Test #3: medium_case ......................   Passed    0.30 sec

100% tests passed, 0 tests failed out of 3

Total Test time (real) =   1.51 sec
"#;

        let filtered = filter_ctest_output(output);

        assert!(filtered.contains("ctest: 3/3 passed (1.51 sec)"));
        assert!(filtered.contains("slow_case 1.20 sec"));
        assert!(filtered.contains("medium_case 0.30 sec"));
        assert!(!filtered.contains("Start 1"));
        assert!(!filtered.contains("Test #1"));
    }

    #[test]
    fn preserves_failure_output_and_drops_passing_noise() {
        let output = r#"Test project /tmp/build
    Start 1: passing_case
1/2 Test #1: passing_case .....................   Passed    0.01 sec
    Start 2: failing_case
2/2 Test #2: failing_case .....................***Failed    0.02 sec
expected: 42
actual:   41

50% tests passed, 1 tests failed out of 2

Total Test time (real) =   0.03 sec

The following tests FAILED:
	  2 - failing_case (Failed)
Errors while running CTest
Use "--rerun-failed --output-on-failure" to re-run the failed cases verbosely.
"#;

        let filtered = filter_ctest_output(output);

        assert!(filtered.contains("ctest: 1/2 passed, 1 failed (0.03 sec)"));
        assert!(filtered.contains("failing_case (Failed, 0.02 sec)"));
        assert!(filtered.contains("expected: 42"));
        assert!(filtered.contains("The following tests FAILED:"));
        assert!(!filtered.contains("passing_case .....................   Passed"));
    }

    #[test]
    fn passes_unknown_output_through() {
        let output = "ctest custom output\nwith no recognizable summary\n";
        assert_eq!(filter_ctest_output(output), output.trim());
    }

    #[test]
    fn verbose_flags_passthrough() {
        assert!(should_passthrough(&["-V".to_string()]));
        assert!(should_passthrough(&["--show-only=json-v1".to_string()]));
        assert!(!should_passthrough(&["--output-on-failure".to_string()]));
    }
}
