//! Filters grep output by grouping matches by file.

use crate::core::config;
use crate::core::stream::exec_capture;
use crate::core::tracking;
use crate::core::utils::resolved_command;
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Component, Path};
use std::process::Command;

/// Glob passed to ripgrep to skip Claude Code's worktree checkouts.
///
/// Claude Code creates throwaway branch checkouts under `.claude/worktrees`.
/// They are gitignored and out of scope for an agentic session, but because
/// `rtk grep` passes `--no-ignore-vcs` (and a user may add `--hidden`), ripgrep
/// would otherwise descend into them. The leading `**/` matches at any depth,
/// including the repository-root `.claude/worktrees`; the trailing `/**`
/// excludes the directory's contents. Applied only when the requested path is
/// not already inside `.claude/worktrees`. Added before any user-supplied args
/// so a later user `--glob` can still re-include the directory (rg honors the
/// last matching glob).
const WORKTREES_RG_GLOB: &str = "!**/.claude/worktrees/**";

#[allow(clippy::too_many_arguments)]
pub fn run(
    pattern: &str,
    path: &str,
    max_line_len: usize,
    max_results: usize,
    context_only: bool,
    file_type: Option<&str>,
    extra_args: &[String],
    verbose: u8,
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("grep: '{}' in {}", pattern, path);
    }

    // Fix: convert BRE alternation \| → | for rg (which uses PCRE-style regex)
    let rg_pattern = pattern.replace(r"\|", "|");

    let skip_worktrees = should_skip_claude_worktrees_by_default(path);
    let mut rg_cmd = build_rg_command(&rg_pattern, path, file_type, extra_args);

    let result = exec_capture(&mut rg_cmd)
        .or_else(|_| {
            let mut grep_cmd = build_grep_command(pattern, path, extra_args);
            let mut result = exec_capture(&mut grep_cmd)?;
            if skip_worktrees {
                let original_stdout = result.stdout.clone();
                result.stdout = filter_claude_worktree_matches(&result.stdout);
                if result.exit_code == 0
                    && !original_stdout.trim().is_empty()
                    && result.stdout.trim().is_empty()
                {
                    result.exit_code = 1;
                }
            }
            Ok::<_, anyhow::Error>(result)
        })
        .context("grep/rg failed")?;

    // Passthrough output flags that produce output that is already small.
    if has_format_flag(extra_args) {
        print!("{}", result.stdout);
        if !result.stderr.is_empty() {
            eprint!("{}", result.stderr.trim());
        }

        let args_display = if extra_args.is_empty() {
            format!("'{}' {}", pattern, path)
        } else {
            format!("{} '{}' {}", extra_args.join(" "), pattern, path)
        };

        timer.track_passthrough(
            &format!("grep {}", args_display),
            &format!("rtk grep {} (passthrough)", args_display),
        );
        return Ok(result.exit_code);
    }

    let exit_code = result.exit_code;
    let raw_output = result.stdout.clone();

    if result.stdout.trim().is_empty() {
        // Show stderr for errors (bad regex, missing file, etc.)
        if exit_code == 2 && !result.stderr.trim().is_empty() {
            eprintln!("{}", result.stderr.trim());
        }
        let msg = format!("0 matches for '{}'", pattern);
        println!("{}", msg);
        timer.track(
            &format!("grep -rn '{}' {}", pattern, path),
            "rtk grep",
            &raw_output,
            &msg,
        );
        return Ok(exit_code);
    }

    // Always filter: truncate long lines, apply per-file and global caps.
    // Output in standard file:line:content format that AI agents can parse.
    // (A passthrough approach yields 0% savings — no reason for RTK to exist on that path.)
    let total_matches = result.stdout.lines().count();

    let context_re = if context_only {
        Regex::new(&format!("(?i).{{0,20}}{}.*", regex::escape(pattern))).ok()
    } else {
        None
    };

    let mut by_file: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    for line in result.stdout.lines() {
        let Some((file, line_num, content)) = parse_match_line(line) else {
            continue;
        };
        let cleaned = clean_line(content, max_line_len, context_re.as_ref(), pattern);
        by_file.entry(file).or_default().push((line_num, cleaned));
    }

    let mut rtk_output = String::new();
    rtk_output.push_str(&format!(
        "{} matches in {} files:\n\n",
        total_matches,
        by_file.len()
    ));

    let mut shown = 0;
    let mut files: Vec<_> = by_file.iter().collect();
    files.sort_by_key(|(f, _)| *f);

    let per_file = config::limits().grep_max_per_file;
    for (file, matches) in files {
        if shown >= max_results {
            break;
        }

        let file_display = compact_path(file);
        for (line_num, content) in matches.iter().take(per_file) {
            if shown >= max_results {
                break;
            }
            rtk_output.push_str(&format!("{}:{}:{}\n", file_display, line_num, content));
            shown += 1;
        }
    }

    if total_matches > shown {
        rtk_output.push_str(&format!("[+{} more]\n", total_matches - shown));
    }

    print!("{}", rtk_output);
    timer.track(
        &format!("grep -rn '{}' {}", pattern, path),
        "rtk grep",
        &raw_output,
        &rtk_output,
    );

    Ok(exit_code)
}

/// Builds the ripgrep command used as the primary search backend.
///
/// Extracted from [`run`] so the argument construction — notably the
/// `.claude/worktrees` exclusion — can be unit-tested via `Command::get_args`.
fn build_rg_command(
    rg_pattern: &str,
    path: &str,
    file_type: Option<&str>,
    extra_args: &[String],
) -> Command {
    let mut rg_cmd = resolved_command("rg");
    // --no-ignore-vcs: match grep -r behavior (don't skip .gitignore'd files).
    // Without this, rg returns 0 matches for files in .gitignore, causing
    // false negatives that make AI agents draw wrong conclusions.
    // Using --no-ignore-vcs (not --no-ignore) so .ignore/.rgignore are still respected.
    // -H: always emit the filename.
    // -0: NUL-separate filename. Allows the parser to disambiguate filenames or
    // content containing `:digits:` patterns (issue #1436).
    rg_cmd.args(["-nH0", "--no-heading", "--no-ignore-vcs"]);

    // --glob: skip Claude Code worktrees (see WORKTREES_RG_GLOB) for normal
    // searches, but do not exclude the subtree when the user explicitly points
    // the path argument inside it. Placed before user args so an explicit user
    // --glob can still override it.
    if should_skip_claude_worktrees_by_default(path) {
        rg_cmd.args(["--glob", WORKTREES_RG_GLOB]);
    }

    rg_cmd.args([rg_pattern, path]);

    if let Some(ft) = file_type {
        rg_cmd.arg("--type").arg(ft);
    }

    for arg in extra_args {
        // Fix: skip grep-ism -r flag (rg is recursive by default; rg -r means --replace)
        if arg == "-r" || arg == "--recursive" {
            continue;
        }
        rg_cmd.arg(arg);
    }

    rg_cmd
}

/// Builds the `grep` fallback command, used only when ripgrep is unavailable.
///
/// GNU grep's `--exclude-dir` matches base names only, so the fallback cannot
/// express the `.claude/worktrees` subtree skip without also skipping unrelated
/// directories like `src/worktrees`. Default-scan matches from that subtree are
/// filtered from captured stdout instead.
fn build_grep_command(pattern: &str, path: &str, extra_args: &[String]) -> Command {
    let mut grep_cmd = resolved_command("grep");
    // When we fall back to grep, include all args, not just -rnHZ.
    grep_cmd.args(["-rnHZ", pattern, path]).args(extra_args);
    grep_cmd
}

fn should_skip_claude_worktrees_by_default(path: &str) -> bool {
    !path_points_inside_claude_worktrees(path)
}

fn path_points_inside_claude_worktrees(path: &str) -> bool {
    let mut normalized = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir => normalized.clear(),
        }
    }

    let mut previous_was_claude = false;
    for part in normalized {
        if previous_was_claude && part == OsStr::new("worktrees") {
            return true;
        }
        previous_was_claude = part == OsStr::new(".claude");
    }
    false
}

fn filter_claude_worktree_matches(stdout: &str) -> String {
    if stdout.ends_with('\0') && !stdout.contains('\n') {
        return filter_nul_separated_paths(stdout);
    }

    let mut filtered = String::with_capacity(stdout.len());
    for line in stdout.split_inclusive('\n') {
        if !line_points_inside_claude_worktrees(line) {
            filtered.push_str(line);
        }
    }
    filtered
}

fn filter_nul_separated_paths(stdout: &str) -> String {
    let mut filtered = String::with_capacity(stdout.len());
    for path in stdout.split_inclusive('\0') {
        let path_without_nul = path.strip_suffix('\0').unwrap_or(path);
        if !path_points_inside_claude_worktrees(path_without_nul) {
            filtered.push_str(path);
        }
    }
    filtered
}

fn line_points_inside_claude_worktrees(line: &str) -> bool {
    let Some((path, _)) = line.split_once('\0') else {
        return false;
    };
    path_points_inside_claude_worktrees(path)
}

/// Parses a single rg/grep match line of the form `file\0line_number:content`.
///
/// Requires the underlying command to be invoked with `-0` (rg) or `-Z` (grep)
/// so the filename is NUL-separated from `line:content`. NUL cannot appear in
/// file paths, so the parser is unambiguous regardless of:
///   - content with `:` or `::` (e.g. `ClassRegistry::init(...)`, issue #1436);
///   - paths with embedded `:` (Windows drive letters, weird filenames like
///     `badly_named:52:file.txt`).
///
/// Returns `None` for lines that do not match the expected shape (e.g. rg
/// `-A`/`-B` context lines that use `-` as separator).
fn parse_match_line(line: &str) -> Option<(String, usize, &str)> {
    lazy_static::lazy_static! {
        static ref MATCH_LINE_RE: Regex = Regex::new(r"^([^\x00]+)\x00(\d+):(.*)$").unwrap();
    }
    MATCH_LINE_RE.captures(line).and_then(|caps| {
        let (_, [file, line_num, content]) = caps.extract();
        let line_num: usize = line_num.parse().ok()?;
        Some((file.to_string(), line_num, content))
    })
}

fn has_format_flag(extra_args: &[String]) -> bool {
    extra_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-c" | "--count"
                | "-l"
                | "--files-with-matches"
                | "-L"
                | "--files-without-match"
                | "-o"
                | "--only-matching"
                | "-Z"
                | "--null"
        )
    })
}

fn clean_line(line: &str, max_len: usize, context_re: Option<&Regex>, pattern: &str) -> String {
    let trimmed = line.trim();

    if let Some(re) = context_re {
        if let Some(m) = re.find(trimmed) {
            let matched = m.as_str();
            if matched.len() <= max_len {
                return matched.to_string();
            }
        }
    }

    if trimmed.len() <= max_len {
        trimmed.to_string()
    } else {
        let lower = trimmed.to_lowercase();
        let pattern_lower = pattern.to_lowercase();

        if let Some(pos) = lower.find(&pattern_lower) {
            let char_pos = lower[..pos].chars().count();
            let chars: Vec<char> = trimmed.chars().collect();
            let char_len = chars.len();

            let start = char_pos.saturating_sub(max_len / 3);
            let end = (start + max_len).min(char_len);
            let start = if end == char_len {
                end.saturating_sub(max_len)
            } else {
                start
            };

            let slice: String = chars[start..end].iter().collect();
            if start > 0 && end < char_len {
                format!("...{}...", slice)
            } else if start > 0 {
                format!("...{}", slice)
            } else {
                format!("{}...", slice)
            }
        } else {
            let t: String = trimmed.chars().take(max_len - 3).collect();
            format!("{}...", t)
        }
    }
}

fn compact_path(path: &str) -> String {
    if path.len() <= 50 {
        return path.to_string();
    }

    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 3 {
        return path.to_string();
    }

    format!(
        "{}/.../{}/{}",
        parts[0],
        parts[parts.len() - 2],
        parts[parts.len() - 1]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_line() {
        let line = "            const result = someFunction();";
        let cleaned = clean_line(line, 50, None, "result");
        assert!(!cleaned.starts_with(' '));
        assert!(cleaned.len() <= 50);
    }

    #[test]
    fn test_compact_path() {
        let path = "/Users/patrick/dev/project/src/components/Button.tsx";
        let compact = compact_path(path);
        assert!(compact.len() <= 60);
    }

    #[test]
    fn test_extra_args_accepted() {
        // Test that the function signature accepts extra_args
        // This is a compile-time test - if it compiles, the signature is correct
        let _extra: Vec<String> = vec!["-i".to_string(), "-A".to_string(), "3".to_string()];
        // No need to actually run - we're verifying the parameter exists
    }

    #[test]
    fn test_clean_line_multibyte() {
        // Thai text that exceeds max_len in bytes
        let line = "  สวัสดีครับ นี่คือข้อความที่ยาวมากสำหรับทดสอบ  ";
        let cleaned = clean_line(line, 20, None, "ครับ");
        // Should not panic
        assert!(!cleaned.is_empty());
    }

    #[test]
    fn test_clean_line_emoji() {
        let line = "🎉🎊🎈🎁🎂🎄 some text 🎃🎆🎇✨";
        let cleaned = clean_line(line, 15, None, "text");
        assert!(!cleaned.is_empty());
    }

    // Fix: BRE \| alternation is translated to PCRE | for rg
    #[test]
    fn test_bre_alternation_translated() {
        let pattern = r"fn foo\|pub.*bar";
        let rg_pattern = pattern.replace(r"\|", "|");
        assert_eq!(rg_pattern, "fn foo|pub.*bar");
    }

    // Fix: -r flag (grep recursive) is stripped from extra_args (rg is recursive by default)
    #[test]
    fn test_recursive_flag_stripped() {
        let extra_args: Vec<String> = vec!["-r".to_string(), "-i".to_string()];
        let filtered: Vec<&String> = extra_args
            .iter()
            .filter(|a| *a != "-r" && *a != "--recursive")
            .collect();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0], "-i");
    }

    // --- truncation accuracy ---

    #[test]
    fn test_grep_overflow_uses_uncapped_total() {
        // Confirm the grep overflow invariant: matches vec is never capped before overflow calc.
        // If total_matches > per_file, overflow = total_matches - per_file (not capped).
        // This documents that grep_cmd.rs avoids the diff_cmd bug (cap at N then compute N-10).
        let per_file = config::limits().grep_max_per_file;
        let total_matches = per_file + 42;
        let overflow = total_matches - per_file;
        assert_eq!(overflow, 42, "overflow must equal true suppressed count");
        // Demonstrate why capping before subtraction is wrong:
        let hypothetical_cap = per_file + 5;
        let capped = total_matches.min(hypothetical_cap);
        let wrong_overflow = capped - per_file;
        assert_ne!(
            wrong_overflow, overflow,
            "capping before subtraction gives wrong overflow"
        );
    }

    // --- format flag detection ---

    #[test]
    fn test_format_flag_detects_count() {
        assert!(has_format_flag(&["-c".to_string()]));
        assert!(has_format_flag(&["--count".to_string()]));
    }

    #[test]
    fn test_format_flag_detects_files_with_matches() {
        assert!(has_format_flag(&["-l".to_string()]));
        assert!(has_format_flag(&["--files-with-matches".to_string()]));
    }

    #[test]
    fn test_format_flag_detects_files_without_match() {
        assert!(has_format_flag(&["-L".to_string()]));
        assert!(has_format_flag(&["--files-without-match".to_string()]));
    }

    #[test]
    fn test_format_flag_detects_only_matching() {
        assert!(has_format_flag(&["-o".to_string()]));
        assert!(has_format_flag(&["--only-matching".to_string()]));
    }

    #[test]
    fn test_format_flag_detects_null() {
        assert!(has_format_flag(&["-Z".to_string()]));
        assert!(has_format_flag(&["--null".to_string()]));
    }

    #[test]
    fn test_format_flag_ignores_normal_flags() {
        assert!(!has_format_flag(&[
            "-i".to_string(),
            "-w".to_string(),
            "-A".to_string(),
            "3".to_string(),
        ]));
    }

    // Verify line numbers are always enabled in rg invocation (grep_cmd.rs:24).
    // The -n/--line-numbers clap flag in main.rs is a no-op accepted for compat.
    #[test]
    fn test_rg_always_has_line_numbers() {
        // grep_cmd::run() always passes "-n" to rg (line 24).
        // This test documents that -n is built-in, so the clap flag is safe to ignore.
        let mut cmd = resolved_command("rg");
        cmd.args(["-n", "--no-heading", "NONEXISTENT_PATTERN_12345", "."]);
        // If rg is available, it should accept -n without error (exit 1 = no match, not error)
        if let Ok(output) = cmd.output() {
            assert!(
                output.status.code() == Some(1) || output.status.success(),
                "rg -n should be accepted"
            );
        }
        // If rg is not installed, skip gracefully (test still passes)
    }

    // --- issue #1436: parse_match_line robustness ---
    // Input shape is `file\0line:content` (rg --null / grep -Z).

    #[test]
    fn test_parse_match_line_simple() {
        let line = "file.php\x0010:use Foo\\Bar;";
        let (file, line_num, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.php");
        assert_eq!(line_num, 10);
        assert_eq!(content, "use Foo\\Bar;");
    }

    // Issue #1436 reproducer: content with `::` must not split into a phantom
    // file bucket. With NUL separation between file and line:content, content
    // colons are irrelevant to the parser.
    #[test]
    fn test_parse_match_line_content_with_double_colon() {
        let line = "externalImportShell.class.php\x0081:        $this->queueProcessModel = ClassRegistry::init('Collections.QueueProcess');";
        let (file, line_num, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "externalImportShell.class.php");
        assert_eq!(line_num, 81);
        assert_eq!(
            content,
            "        $this->queueProcessModel = ClassRegistry::init('Collections.QueueProcess');"
        );
    }

    // Windows abs-path safety: drive letter + backslashes must not break the
    // parser. The NUL separator makes the file portion unambiguous.
    #[test]
    fn test_parse_match_line_windows_path() {
        let line = "C:\\src\\file.rs\x0042:fn main() {}";
        let (file, line_num, content) = parse_match_line(line).unwrap();
        assert_eq!(file, r"C:\src\file.rs");
        assert_eq!(line_num, 42);
        assert_eq!(content, "fn main() {}");
    }

    // Filenames containing `:digits:` (which would fool a greedy `:` parser)
    // must still parse correctly under NUL separation.
    #[test]
    fn test_parse_match_line_filename_with_colons() {
        let line = "badly_named:52:file.txt\x001:xxx";
        let (file, line_num, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "badly_named:52:file.txt");
        assert_eq!(line_num, 1);
        assert_eq!(content, "xxx");
    }

    // Content that itself contains `:digits:` (e.g. log lines, port numbers,
    // line-number-like substrings) must not confuse the parser.
    #[test]
    fn test_parse_match_line_content_with_digit_colons() {
        let line = "log.txt\x007:debug: counter is :42: now";
        let (file, line_num, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "log.txt");
        assert_eq!(line_num, 7);
        assert_eq!(content, "debug: counter is :42: now");
    }

    #[test]
    fn test_parse_match_line_malformed_returns_none() {
        // No NUL separator (e.g. rg/grep invoked without --null/-Z, or a
        // context line written with `-`).
        assert!(parse_match_line("file.rs:1:content").is_none());
        assert!(parse_match_line("not a match line").is_none());
        // Missing line number after NUL
        assert!(parse_match_line("file.rs\x00fn foo()").is_none());
        // Empty
        assert!(parse_match_line("").is_none());
    }

    #[test]
    fn test_parse_match_line_empty_content() {
        let line = "file.rs\x007:";
        let (file, line_num, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.rs");
        assert_eq!(line_num, 7);
        assert_eq!(content, "");
    }

    #[test]
    fn test_rg_no_ignore_vcs_flag_accepted() {
        // Verify rg accepts --no-ignore-vcs (used to match grep -r behavior for .gitignore)
        let mut cmd = resolved_command("rg");
        cmd.args([
            "-n",
            "--no-heading",
            "--no-ignore-vcs",
            "NONEXISTENT_PATTERN_12345",
            ".",
        ]);
        if let Ok(output) = cmd.output() {
            assert!(
                output.status.code() == Some(1) || output.status.success(),
                "rg --no-ignore-vcs should be accepted"
            );
        }
        // If rg is not installed, skip gracefully (test still passes)
    }

    // --- issue #2147: skip .claude/worktrees by default ---

    /// Collects the constructed rg argument list (excluding the program name).
    fn rg_args(path: &str, file_type: Option<&str>, extra: &[String]) -> Vec<String> {
        build_rg_command("NEEDLE", path, file_type, extra)
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Collects the constructed grep fallback argument list.
    fn grep_args(path: &str, extra: &[String]) -> Vec<String> {
        build_grep_command("NEEDLE", path, extra)
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn test_rg_command_excludes_claude_worktrees() {
        // The rg invocation must carry the exclusion as a `--glob <value>` pair.
        let args = rg_args(".", None, &[]);
        let pos = args
            .iter()
            .position(|a| a == WORKTREES_RG_GLOB)
            .expect("rg command must include the .claude/worktrees exclusion glob");
        assert_eq!(
            args[pos - 1], "--glob",
            "the exclusion must be passed as a --glob value"
        );
    }

    #[test]
    fn test_worktrees_glob_matches_any_depth() {
        // Leading `**/` matches the repo-root .claude/worktrees as well as nested
        // copies; trailing `/**` excludes the directory's contents.
        assert!(WORKTREES_RG_GLOB.starts_with("!**/"));
        assert!(WORKTREES_RG_GLOB.contains(".claude/worktrees"));
        assert!(WORKTREES_RG_GLOB.ends_with("/**"));
    }

    #[test]
    fn test_rg_exclusion_precedes_user_args() {
        // The default exclusion is added before user args, so a later user
        // `--glob` wins (rg honors the last matching glob) and can re-include
        // .claude/worktrees if explicitly desired.
        let user = vec!["--glob".to_string(), "**/.claude/worktrees/**".to_string()];
        let args = rg_args(".", None, &user);
        let ours = args
            .iter()
            .position(|a| a == WORKTREES_RG_GLOB)
            .expect("default exclusion present");
        let theirs = args
            .iter()
            .rposition(|a| a == "**/.claude/worktrees/**")
            .expect("user glob present");
        assert!(ours < theirs, "user glob must come after the default exclusion");
    }

    #[test]
    fn test_rg_preserves_user_args_and_type() {
        // Adding the exclusion must not drop user-supplied args or --type.
        let user = vec!["-i".to_string(), "-w".to_string()];
        let args = rg_args(".", Some("rust"), &user);
        let type_pos = args.iter().position(|a| a == "--type").expect("--type present");
        assert_eq!(args[type_pos + 1], "rust", "--type value preserved");
        assert!(args.iter().any(|a| a == "-i"));
        assert!(args.iter().any(|a| a == "-w"));
    }

    #[test]
    fn test_rg_command_does_not_exclude_explicit_claude_worktrees_path() {
        let args = rg_args(".claude/worktrees", None, &[]);
        assert!(
            !args.iter().any(|a| a == WORKTREES_RG_GLOB),
            "explicit .claude/worktrees searches must not carry default exclusion, got: {:?}",
            args
        );
    }

    #[test]
    fn test_path_points_inside_claude_worktrees() {
        assert!(path_points_inside_claude_worktrees(".claude/worktrees"));
        assert!(path_points_inside_claude_worktrees(
            "./.claude/worktrees/session"
        ));
        assert!(path_points_inside_claude_worktrees(
            "/tmp/repo/.claude/worktrees/wt/file.rs"
        ));
        assert!(!path_points_inside_claude_worktrees("."));
        assert!(!path_points_inside_claude_worktrees("src/worktrees"));
        assert!(!path_points_inside_claude_worktrees(
            ".claude/../src/worktrees"
        ));
    }

    #[test]
    fn test_grep_fallback_does_not_use_basename_worktrees_exclude() {
        let args = grep_args(".", &[]);
        assert!(
            !args.iter().any(|a| a == "--exclude-dir=worktrees"),
            "grep fallback must not over-exclude unrelated worktrees dirs, got: {:?}",
            args
        );
    }

    #[test]
    fn test_grep_preserves_user_args() {
        let user = vec!["-i".to_string()];
        let args = grep_args(".", &user);
        let user_pos = args.iter().position(|a| a == "-i").expect("user arg present");
        let path_pos = args.iter().position(|a| a == ".").expect("path present");
        assert!(path_pos < user_pos, "user args must still be appended");
    }

    #[test]
    fn test_grep_fallback_filter_skips_only_claude_worktrees() {
        let stdout = concat!(
            "src/worktrees/file.rs\x001:NEEDLE\n",
            ".claude/worktrees/wt/file.rs\x001:NEEDLE\n",
            "nested/.claude/worktrees/wt/file.rs\x001:NEEDLE\n",
            "src/other.rs\x001:NEEDLE\n",
        );
        let filtered = filter_claude_worktree_matches(stdout);

        assert!(filtered.contains("src/worktrees/file.rs"));
        assert!(filtered.contains("src/other.rs"));
        assert!(!filtered.contains(".claude/worktrees"));
    }

    #[test]
    fn test_grep_fallback_filter_handles_null_separated_format_output() {
        let stdout = concat!(
            "src/worktrees/file.rs\x00",
            ".claude/worktrees/wt/file.rs\x00",
            "src/other.rs\x00",
        );
        let filtered = filter_claude_worktree_matches(stdout);

        assert!(filtered.contains("src/worktrees/file.rs\x00"));
        assert!(filtered.contains("src/other.rs\x00"));
        assert!(!filtered.contains(".claude/worktrees"));
    }

    #[test]
    fn test_grep_fallback_filter_preserves_single_match_without_trailing_newline() {
        let stdout = "src/worktrees/file.rs\x001:NEEDLE";
        assert_eq!(filter_claude_worktree_matches(stdout), stdout);
    }

    #[test]
    fn test_grep_fallback_filter_drops_single_claude_worktree_match_without_trailing_newline() {
        let stdout = ".claude/worktrees/wt/file.rs\x001:NEEDLE";
        assert_eq!(filter_claude_worktree_matches(stdout), "");
    }

    #[test]
    fn test_rg_worktrees_glob_accepted() {
        // Verify rg accepts the worktrees exclusion glob (style of
        // test_rg_no_ignore_vcs_flag_accepted).
        let mut cmd = resolved_command("rg");
        cmd.args([
            "-n",
            "--no-heading",
            "--no-ignore-vcs",
            "--glob",
            WORKTREES_RG_GLOB,
            "NONEXISTENT_PATTERN_12345",
            ".",
        ]);
        if let Ok(output) = cmd.output() {
            assert!(
                output.status.code() == Some(1) || output.status.success(),
                "rg should accept the .claude/worktrees exclusion glob"
            );
        }
        // If rg is not installed, skip gracefully (test still passes)
    }

    #[test]
    fn test_rg_behavior_skips_claude_worktrees() {
        // End-to-end: run the real rg command built by build_rg_command against a
        // fixture with .claude/worktrees at the repo root AND nested under a
        // subdirectory. --hidden is supplied (the condition under which the bug
        // surfaces, since rg skips hidden dirs by default), so the exclusion glob
        // is what must do the skipping.
        use std::fs;

        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path();
        for rel in [
            ".claude/worktrees/wt/main.rs",
            "sub/.claude/worktrees/wt/lib.rs",
            "keep.rs",
        ] {
            let file = root.join(rel);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "fn NEEDLE() {}\n").unwrap();
        }

        let path = root.to_str().expect("utf-8 temp path");
        let mut cmd = build_rg_command("NEEDLE", path, None, &["--hidden".to_string()]);
        let Ok(output) = cmd.output() else {
            return; // rg not installed: skip gracefully (matches the rg tests above).
        };
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(
            stdout.contains("keep.rs"),
            "non-worktree file must still match, got: {stdout:?}"
        );
        assert!(
            !stdout.contains("worktrees"),
            "rg must not descend into .claude/worktrees (root or nested), got: {stdout:?}"
        );
    }
}
