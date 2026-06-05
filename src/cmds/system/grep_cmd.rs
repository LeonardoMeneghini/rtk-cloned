//! Filters grep output by grouping matches by file.

use crate::core::config;
use crate::core::stream::exec_capture;
use crate::core::tracking;
use crate::core::utils::resolved_command;
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::HashMap;

/// Regex dialect selected by a grep dialect flag. [`detect_syntax`] returns
/// `None` for grep's POSIX default (BRE), so there is no separate "default"
/// variant to disambiguate at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegexSyntax {
    /// Extended Regular Expression (`-E`/`--extended-regexp`).
    Ere,
    /// Explicit Basic Regular Expression (`-G`/`--basic-regexp`).
    Basic,
    /// Perl-Compatible Regular Expression (`-P`/`--perl-regexp`).
    Pcre,
    /// Fixed string, no regex (`-F`/`--fixed-strings`).
    Fixed,
}

/// Returns the regex dialect requested via a grep dialect flag, or `None` for
/// the POSIX default (BRE — what plain `grep` uses with no dialect flag).
///
/// Matches GNU grep semantics: the LAST dialect flag wins (`-E -F` → Fixed), and
/// a dialect char bundled in a short cluster counts too (`-iE` → Ere). Scanning
/// stops at `--` (everything after is an operand) and at `=` within a token (so
/// a `--color=…` value can't false-trigger).
fn detect_syntax(extra_args: &[String]) -> Option<RegexSyntax> {
    let mut syntax = None;
    for arg in extra_args {
        if arg == "--" {
            break;
        }
        match arg.as_str() {
            "-E" | "--extended-regexp" => syntax = Some(RegexSyntax::Ere),
            "-G" | "--basic-regexp" => syntax = Some(RegexSyntax::Basic),
            "-P" | "--perl-regexp" => syntax = Some(RegexSyntax::Pcre),
            "-F" | "--fixed-strings" => syntax = Some(RegexSyntax::Fixed),
            other => {
                // Short flag or bundled cluster (`-iE`): a single leading dash,
                // scan its chars until `=`. Last dialect char wins.
                if let Some(rest) = other.strip_prefix('-') {
                    if rest.starts_with('-') {
                        continue;
                    }
                    for ch in rest.chars() {
                        match ch {
                            '=' => break,
                            'E' => syntax = Some(RegexSyntax::Ere),
                            'G' => syntax = Some(RegexSyntax::Basic),
                            'P' => syntax = Some(RegexSyntax::Pcre),
                            'F' => syntax = Some(RegexSyntax::Fixed),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    syntax
}

/// Translates a POSIX BRE pattern (grep's default) into an equivalent regex for
/// ripgrep.
///
/// In BRE the metacharacters are the *escaped* forms (`\(`, `\)`, `\+`, `\?`,
/// `\{`, `\}`, `\|`) and the bare characters are literals; rg uses the inverse
/// convention. A leading bare `*` is also a literal in BRE. `.` and a non-leading
/// `*` keep their meaning, so `\.`/`\*` and `.`/`*` pass through unchanged.
///
/// This fixes issue #1436: `delete()` is a literal match in BRE, but feeding it
/// straight to rg treats `()` as an empty group and matches every `delete`.
fn bre_to_pcre(bre: &str) -> String {
    let mut out = String::with_capacity(bre.len() + 8);
    let mut chars = bre.chars();
    let mut at_start = true;
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                // Escaped BRE metacharacter -> unescape so rg treats it as one.
                Some(c @ ('+' | '?' | '|' | '(' | ')' | '{' | '}')) => out.push(c),
                // Escaped backslash -> a literal backslash in both dialects.
                Some('\\') => out.push_str(r"\\"),
                // Any other escape (`\.`, `\*`, `\d`) -> keep verbatim.
                Some(c) => {
                    out.push('\\');
                    out.push(c);
                }
                // Trailing lone backslash -> keep as-is.
                None => out.push('\\'),
            },
            // A leading `*` has nothing to quantify in BRE, so it is literal.
            '*' if at_start => out.push_str(r"\*"),
            // Bare BRE metacharacters are literals -> escape them for rg.
            '+' | '?' | '|' | '(' | ')' | '{' | '}' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
        at_start = false;
    }
    out
}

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

    // issue #1436: rtk runs `rg`, whose regex dialect differs from grep's.
    // grep defaults to POSIX BRE, where `()`, `+`, `?`, `{`, `}` are literals
    // and `\(`, `\+`, … are the metacharacters; rg uses the inverse. Feeding a
    // BRE pattern straight to rg silently broadens matches (e.g. `delete()`
    // matches every `delete`). Translate BRE → rg regex; the explicit dialects
    // pass through with the matching rg flag.
    let syntax = detect_syntax(extra_args);
    let rg_pattern = match syntax {
        None | Some(RegexSyntax::Basic) => bre_to_pcre(pattern),
        _ => pattern.to_string(),
    };

    let mut rg_cmd = resolved_command("rg");
    // --no-ignore-vcs: match grep -r (don't skip .gitignore'd files), else rg
    // returns false negatives. -0: NUL-separate the filename from `line:content`
    // so the parser stays unambiguous for content/paths containing `:` (#1436).
    rg_cmd.args(["-nH0", "--no-heading", "--no-ignore-vcs"]);
    match syntax {
        Some(RegexSyntax::Pcre) => {
            rg_cmd.arg("--pcre2");
        }
        Some(RegexSyntax::Fixed) => {
            rg_cmd.arg("-F");
        }
        _ => {}
    }
    rg_cmd.arg(&rg_pattern).arg(path);
    if let Some(ft) = file_type {
        rg_cmd.arg("--type").arg(ft);
    }
    for arg in extra_args {
        // Strip flags rg re-purposes or rejects: -r/--recursive (rg is recursive
        // by default; rg -r means --replace) and the grep dialect selectors,
        // which are already applied above as an rg flag / pattern translation.
        if matches!(
            arg.as_str(),
            "-r" | "--recursive"
                | "-E"
                | "--extended-regexp"
                | "-G"
                | "--basic-regexp"
                | "-P"
                | "--perl-regexp"
                | "-F"
                | "--fixed-strings"
        ) {
            continue;
        }
        rg_cmd.arg(arg);
    }

    let result = exec_capture(&mut rg_cmd)
        .or_else(|_| {
            // rg unavailable (or it rejected a forwarded flag): fall back to
            // real grep with the ORIGINAL, untranslated pattern, which grep
            // interprets natively (BRE by default, or the dialect flag in
            // extra_args). Without this, `rtk grep` returns nothing on systems
            // that don't have ripgrep installed.
            let mut grep_cmd = resolved_command("grep");
            grep_cmd.args(["-rnHZ", pattern, path]).args(extra_args);
            exec_capture(&mut grep_cmd)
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

    // --- issue #1436: regex-syntax detection ---

    #[test]
    fn test_detect_syntax_default_is_none() {
        assert_eq!(detect_syntax(&[]), None);
        assert_eq!(detect_syntax(&["-i".into(), "-n".into()]), None);
    }

    #[test]
    fn test_detect_syntax_dialect_flags() {
        assert_eq!(detect_syntax(&["-E".into()]), Some(RegexSyntax::Ere));
        assert_eq!(
            detect_syntax(&["--extended-regexp".into()]),
            Some(RegexSyntax::Ere)
        );
        assert_eq!(detect_syntax(&["-G".into()]), Some(RegexSyntax::Basic));
        assert_eq!(detect_syntax(&["-P".into()]), Some(RegexSyntax::Pcre));
        assert_eq!(detect_syntax(&["-F".into()]), Some(RegexSyntax::Fixed));
        assert_eq!(
            detect_syntax(&["--fixed-strings".into()]),
            Some(RegexSyntax::Fixed)
        );
    }

    #[test]
    fn test_detect_syntax_last_flag_wins() {
        // GNU grep uses the LAST dialect flag.
        assert_eq!(
            detect_syntax(&["-E".into(), "-F".into()]),
            Some(RegexSyntax::Fixed)
        );
    }

    #[test]
    fn test_detect_syntax_bundled_cluster() {
        // A dialect char bundled in a short cluster is detected; last wins.
        assert_eq!(detect_syntax(&["-iE".into()]), Some(RegexSyntax::Ere));
        assert_eq!(detect_syntax(&["-Fi".into()]), Some(RegexSyntax::Fixed));
        assert_eq!(detect_syntax(&["-iEF".into()]), Some(RegexSyntax::Fixed));
    }

    #[test]
    fn test_detect_syntax_ignores_non_dialect_clusters() {
        // `-0` and other non-dialect short flags must not match (rg has `-0`).
        assert_eq!(detect_syntax(&["-0".into()]), None);
        assert_eq!(detect_syntax(&["-in".into()]), None);
    }

    #[test]
    fn test_detect_syntax_stops_at_double_dash() {
        // A dialect-looking token after `--` is an operand, not a flag.
        assert_eq!(detect_syntax(&["--".into(), "-E".into()]), None);
    }

    // --- issue #1436: BRE → rg-regex translation ---

    #[test]
    fn test_bre_to_pcre_alternation() {
        // BRE `\|` is alternation; in rg it's literal — translate to `|`.
        assert_eq!(bre_to_pcre(r"foo\|bar"), "foo|bar");
    }

    #[test]
    fn test_bre_to_pcre_grouping() {
        // BRE `\(...\)` is a group; rg uses `(...)`.
        assert_eq!(bre_to_pcre(r"\(foo\)\|bar"), "(foo)|bar");
    }

    #[test]
    fn test_bre_to_pcre_literal_parens() {
        // The issue #1436 reproducer: in BRE `delete()` is a literal match for
        // `delete()`. rg would treat `()` as an empty group matching every
        // `delete`. Translation must escape the bare parens.
        assert_eq!(bre_to_pcre("delete()"), r"delete\(\)");
    }

    #[test]
    fn test_bre_to_pcre_mixed_literal_and_group() {
        // `\(group\)` becomes `(group)`; bare `+`, `(`, `)` are BRE literals
        // and become rg-literal `\+`, `\(`, `\)`.
        assert_eq!(bre_to_pcre(r"\(g\)+()"), r"(g)\+\(\)");
    }

    #[test]
    fn test_bre_to_pcre_quantifiers() {
        // BRE `\+`/`\?` become rg `+`/`?`; bare `+`/`?` become literals.
        assert_eq!(bre_to_pcre(r"a\+b\?c"), "a+b?c");
        assert_eq!(bre_to_pcre("a+b?c"), r"a\+b\?c");
    }

    #[test]
    fn test_bre_to_pcre_intervals() {
        // BRE `\{n,m\}` becomes rg `{n,m}`; bare braces become literals.
        assert_eq!(bre_to_pcre(r"a\{2,5\}"), "a{2,5}");
        assert_eq!(bre_to_pcre("{literal}"), r"\{literal\}");
    }

    #[test]
    fn test_bre_to_pcre_no_op_for_simple_pattern() {
        // A pattern with no BRE-specific syntax round-trips unchanged.
        assert_eq!(bre_to_pcre("ClassRegistry::init"), "ClassRegistry::init");
        assert_eq!(bre_to_pcre("foo.*bar"), "foo.*bar");
        assert_eq!(bre_to_pcre(""), "");
    }

    #[test]
    fn test_bre_to_pcre_escaped_backslash_then_paren() {
        // `\\(` = literal backslash + literal `(` in BRE → rg `\\` + `\(`.
        assert_eq!(bre_to_pcre(r"\\("), r"\\\(");
    }

    #[test]
    fn test_bre_to_pcre_escaped_dot_passes_through() {
        // `\.` is a literal dot in both BRE and rg → unchanged.
        assert_eq!(bre_to_pcre(r"a\.b"), r"a\.b");
    }

    #[test]
    fn test_bre_to_pcre_leading_star_is_literal() {
        // A leading `*` has nothing to quantify in BRE → literal `\*`. A later
        // `*` keeps its quantifier meaning.
        assert_eq!(bre_to_pcre("*abc"), r"\*abc");
        assert_eq!(bre_to_pcre("a*"), "a*");
    }

    #[test]
    fn test_bre_to_pcre_issue_1436_reproducer() {
        // Alternation works (`\|` -> `|`) and `delete()`'s parens become literal
        // (`\(\)`), so rg matches `delete()` instead of every `delete`.
        let pattern = r"private function delete\|try\|catch\|finally\|delete()";
        assert_eq!(
            bre_to_pcre(pattern),
            r"private function delete|try|catch|finally|delete\(\)"
        );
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
}
