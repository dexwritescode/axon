//! `grep`: search file contents with a regex, respecting `.gitignore`.

use std::fs;
use std::path::Path;

use regex::RegexBuilder;
use serde_json::Value;

use super::walk::{Glob, listing, relative, walk};
use super::{MAX_FILE_BYTES, cut_chars, optional_bool, optional_str, required_str};
use crate::jail;

const MAX_RESULTS: usize = 200;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_LINE_CHARS: usize = 300;
/// How many skipped files the note names before an ellipsis.
const MAX_SKIPPED_SHOWN: usize = 5;

enum Output {
    Lines,
    Count,
    Files,
}

pub(super) fn run(cwd: &Path, args: &Value) -> Result<String, String> {
    let pattern = required_str(args, "pattern")?;
    let path = optional_str(args, "path")?.unwrap_or(".");
    let glob = optional_str(args, "glob")?.map(Glob::new).transpose()?;
    let ignore_case = optional_bool(args, "ignore_case")?.unwrap_or(false);
    let output = match optional_str(args, "output")?.unwrap_or("lines") {
        "lines" => Output::Lines,
        "count" => Output::Count,
        "files" => Output::Files,
        other => return Err(format!("output must be lines, count or files, not {other}")),
    };
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| format!("invalid pattern: {e}"))?;

    let root = jail::resolve(cwd, path)?;
    let mut results = Vec::new();
    let mut bytes = 0;
    let mut skipped = Vec::new();
    let mut stopped = false;
    for entry in walk(&root, None) {
        // Either budget is spent: reading the rest of the tree would be work
        // thrown away.
        if stopped {
            break;
        }
        let entry = match entry {
            // A path we cannot read is not worth stopping the search for.
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = relative(cwd, entry.path());
        if glob.as_ref().is_some_and(|glob| !glob.matches(&rel)) {
            continue;
        }
        // A file over the cap is not searched, and is named at the end.
        let size = match fs::metadata(entry.path()) {
            Ok(meta) => meta.len(),
            Err(_) => continue,
        };
        if size > MAX_FILE_BYTES {
            skipped.push(rel);
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let mut matches = text
            .lines()
            .enumerate()
            .filter(|(_, line)| regex.is_match(line));
        match output {
            Output::Lines => {
                for (n, line) in matches {
                    let line = format!("{rel}:{}: {}", n + 1, clip(line));
                    if !add(&mut results, &mut bytes, line) {
                        stopped = true;
                        break;
                    }
                }
            }
            Output::Count => match matches.count() {
                0 => {}
                count => {
                    if !add(&mut results, &mut bytes, format!("{rel}: {count}")) {
                        stopped = true;
                        break;
                    }
                }
            },
            Output::Files => {
                if matches.next().is_some() && !add(&mut results, &mut bytes, rel) {
                    stopped = true;
                }
            }
        }
    }
    let mut out = listing(
        &results,
        MAX_RESULTS,
        "(no matches)",
        "narrow the pattern, path or glob",
    );
    if stopped {
        out.push_str(&format!(
            "[output capped at {MAX_RESULTS} results or {MAX_OUTPUT_BYTES} bytes; narrow the pattern, path or glob]\n"
        ));
    }
    if !skipped.is_empty() {
        out.push_str(&skip_note(&skipped));
    }
    Ok(out)
}

/// The files skipped for size, named so `(no matches)` cannot be read as
/// "it is not there". At most `MAX_SKIPPED_SHOWN` of them are named.
fn skip_note(skipped: &[String]) -> String {
    let mut names: Vec<String> = skipped.iter().take(MAX_SKIPPED_SHOWN).cloned().collect();
    if skipped.len() > MAX_SKIPPED_SHOWN {
        names.push("…".into());
    }
    let how_many = if skipped.len() == 1 {
        "1 file".into()
    } else {
        format!("{} files", skipped.len())
    };
    format!(
        "[skipped {how_many} over the {MAX_FILE_BYTES} byte cap: {}; take part of \
         it with run_command]\n",
        names.join(", ")
    )
}

/// Push `line`, or `false` — and leave `results` alone — when the 200 results
/// or the byte budget would be passed.
fn add(results: &mut Vec<String>, bytes: &mut usize, line: String) -> bool {
    if results.len() >= MAX_RESULTS || *bytes + line.len() + 1 > MAX_OUTPUT_BYTES {
        return false;
    }
    *bytes += line.len() + 1;
    results.push(line);
    true
}

fn clip(line: &str) -> String {
    match cut_chars(line, MAX_LINE_CHARS) {
        Some(head) => format!("{head}…"),
        None => line.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn tree() -> TempDir {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::write(root.join("README.md"), "struct in prose\n").unwrap();
        fs::write(root.join("src/a.rs"), "struct A;\nfn a() {}\nstruct B;\n").unwrap();
        fs::write(root.join("src/b.rs"), "fn b() {}\nSTRUCT shouting\n").unwrap();
        fs::write(root.join("src/bin.dat"), [0xff, 0xfe, b's']).unwrap();
        fs::write(root.join("target/gen.rs"), "struct Gen;\n").unwrap();
        fs::write(root.join(".git/config"), "struct\n").unwrap();
        dir
    }

    fn grep(dir: &TempDir, args: Value) -> Result<String, String> {
        run(&dir.path().canonicalize().unwrap(), &args)
    }

    #[test]
    fn lines_show_path_and_line_number_skipping_ignored_and_binary() {
        let dir = tree();

        assert_eq!(
            grep(&dir, json!({"pattern": "struct"})),
            Ok(
                "README.md:1: struct in prose\nsrc/a.rs:1: struct A;\nsrc/a.rs:3: struct B;\n"
                    .into()
            )
        );
    }

    #[test]
    fn count_and_files_summarise_per_file() {
        let dir = tree();

        assert_eq!(
            grep(&dir, json!({"pattern": "struct", "output": "count"})),
            Ok("README.md: 1\nsrc/a.rs: 2\n".into())
        );
        assert_eq!(
            grep(&dir, json!({"pattern": "struct", "output": "files"})),
            Ok("README.md\nsrc/a.rs\n".into())
        );
    }

    #[test]
    fn path_glob_and_case_narrow_the_search() {
        let dir = tree();

        assert_eq!(
            grep(
                &dir,
                json!({"pattern": "struct", "glob": "*.rs", "ignore_case": true, "output": "files"})
            ),
            Ok("src/a.rs\nsrc/b.rs\n".into())
        );
        assert_eq!(
            grep(&dir, json!({"pattern": "fn", "path": "src/b.rs"})),
            Ok("src/b.rs:1: fn b() {}\n".into())
        );
    }

    #[test]
    fn long_lines_many_results_and_too_many_bytes_are_capped() {
        let dir = TempDir::new().unwrap();
        let long = "x".repeat(MAX_LINE_CHARS + 50);
        let text = format!("{long}\n").repeat(MAX_RESULTS + 5);
        fs::write(dir.path().join("big.txt"), text).unwrap();

        let out = grep(&dir, json!({"pattern": "x"})).unwrap();
        let mut lines = out.lines();
        assert_eq!(
            lines.next(),
            Some(format!("big.txt:1: {}…", "x".repeat(MAX_LINE_CHARS)).as_str())
        );
        assert_eq!(
            lines.last(),
            Some("[output capped at 200 results or 32768 bytes; narrow the pattern, path or glob]")
        );
    }

    #[test]
    fn the_byte_cap_stops_the_search_early() {
        let dir = TempDir::new().unwrap();
        // Short lines, plenty of them: the cap fills inside a.txt, so b.txt and
        // c.txt are never read at all.
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(
                dir.path().join(name),
                (0..MAX_RESULTS + 5)
                    .map(|n| format!("{n}: needle\n"))
                    .collect::<String>(),
            )
            .unwrap();
        }

        let out = grep(&dir, json!({"pattern": "needle"})).unwrap();
        assert!(
            out.len() <= MAX_OUTPUT_BYTES + MAX_LINE_CHARS,
            "{}",
            out.len()
        );
        assert!(out.starts_with("a.txt:1: 0: needle\n"), "{out}");
        assert!(
            !out.contains("b.txt") && !out.contains("c.txt"),
            "the search walked on past the cap:\n{out}"
        );
        assert!(out.ends_with(
            "[output capped at 200 results or 32768 bytes; narrow the pattern, path or glob]\n"
        ));
    }

    #[test]
    fn the_byte_cap_alone_stops_a_file_with_few_matches() {
        let dir = TempDir::new().unwrap();
        let long = "needle".to_string() + &"x".repeat(MAX_LINE_CHARS);
        // 108 lines over the byte cap, well under the 200 results.
        fs::write(
            dir.path().join("a.txt"),
            std::iter::repeat_n(format!("{long}\n"), MAX_RESULTS / 2 + 8).collect::<String>(),
        )
        .unwrap();

        let out = grep(&dir, json!({"pattern": "needle"})).unwrap();
        assert!(
            out.len() <= MAX_OUTPUT_BYTES + MAX_LINE_CHARS,
            "{}",
            out.len()
        );
        assert!(out.ends_with(
            "[output capped at 200 results or 32768 bytes; narrow the pattern, path or glob]\n"
        ));
    }

    #[test]
    fn files_over_the_cap_are_skipped_and_named() {
        let dir = TempDir::new().unwrap();
        // Over the cap, and the needle is on line 1: it is skipped, not read.
        let text = format!("needle\n{}\n", "x".repeat(MAX_FILE_BYTES as usize));
        fs::write(dir.path().join("big.log"), text).unwrap();
        fs::write(dir.path().join("small.txt"), "needle\n").unwrap();

        assert_eq!(
            grep(&dir, json!({"pattern": "needle"})).unwrap(),
            "small.txt:1: needle\n\
             [skipped 1 file over the 1048576 byte cap: big.log; take part of it with run_command]\n"
        );
    }

    #[test]
    fn skipping_is_named_even_without_matches() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("big.log"),
            format!("{}\n", "x".repeat(MAX_FILE_BYTES as usize)),
        )
        .unwrap();

        assert_eq!(
            grep(&dir, json!({"pattern": "needle"})).unwrap(),
            "(no matches)\n\
             [skipped 1 file over the 1048576 byte cap: big.log; take part of it with run_command]\n"
        );
        // A search of the big file alone still says it was skipped.
        assert_eq!(
            grep(&dir, json!({"pattern": "needle", "path": "big.log"})).unwrap(),
            "(no matches)\n\
             [skipped 1 file over the 1048576 byte cap: big.log; take part of it with run_command]\n"
        );
    }

    #[test]
    fn at_most_five_skipped_files_are_named() {
        let dir = TempDir::new().unwrap();
        for n in 0..7 {
            fs::write(
                dir.path().join(format!("f{n}.log")),
                "x".repeat(MAX_FILE_BYTES as usize + 1),
            )
            .unwrap();
        }

        assert!(
            grep(&dir, json!({"pattern": "needle"}))
                .unwrap()
                .ends_with("[skipped 7 files over the 1048576 byte cap: f0.log, f1.log, f2.log, f3.log, f4.log, …; take part of it with run_command]\n")
        );
    }

    #[test]
    fn no_matches_and_bad_arguments() {
        let dir = tree();

        assert_eq!(
            grep(&dir, json!({"pattern": "nothing here"})),
            Ok("(no matches)\n".into())
        );
        assert!(
            grep(&dir, json!({"pattern": "("}))
                .unwrap_err()
                .starts_with("invalid pattern")
        );
        assert!(
            grep(&dir, json!({"pattern": "x", "output": "all"}))
                .unwrap_err()
                .starts_with("output must be")
        );
        assert!(
            grep(&dir, json!({"pattern": "x", "path": ".."}))
                .unwrap_err()
                .contains("outside")
        );
        assert_eq!(grep(&dir, json!({})), Err("pattern is required".into()));
    }
}
