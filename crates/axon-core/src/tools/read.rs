//! `read_file`: a range of lines from a text file.

use std::borrow::Cow;
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::{MAX_FILE_BYTES, Seen, cut_chars, optional_usize, read_text, required_str};
use crate::jail;

const MAX_LINES: usize = 2000;
const MAX_BYTES: usize = 32 * 1024;
const MAX_LINE_CHARS: usize = 2000;

pub(super) fn run(cwd: &Path, args: &Value) -> Result<(String, Seen), String> {
    let path = required_str(args, "path")?;
    let offset = optional_usize(args, "offset")?.unwrap_or(1).max(1);
    let limit = optional_usize(args, "limit")?
        .unwrap_or(MAX_LINES)
        .clamp(1, MAX_LINES);

    let file = jail::resolve(cwd, path)?;
    let (len, over) = super::over_cap(&file, path)?;
    if over {
        // The file is read only to hash it, which records what the model has
        // seen so edit_file and write_file still accept a change; none of it
        // is returned.
        let bytes = fs::read(&file).map_err(|e| format!("{path}: {e}"))?;
        let text =
            String::from_utf8(bytes).map_err(|_| format!("{path}: not a UTF-8 text file"))?;
        return Ok((
            format!(
                "{path}: {len} bytes is over the {MAX_FILE_BYTES} byte cap, so it is not \
                 shown; view parts of it with run_command (head, tail, sed, grep); \
                 edit_file still works on it"
            ),
            Seen::new(&file, &text),
        ));
    }
    let text = read_text(&file, path)?;

    let lines: Vec<&str> = text.lines().collect();
    let first = offset - 1;
    if offset > 1 && first >= lines.len() {
        return Err(format!(
            "{path}: offset {offset} is past the last line ({})",
            lines.len()
        ));
    }

    let mut out = String::new();
    let mut shown = 0;
    for line in lines.iter().skip(first).take(limit) {
        let line = cut(line);
        if out.len() + line.len() + 1 > MAX_BYTES {
            break;
        }
        out.push_str(&line);
        out.push('\n');
        shown += 1;
    }
    let last = first + shown;
    if last < lines.len() {
        out.push_str(&format!(
            "[showing lines {offset}-{last} of {}; use offset {} to read more]\n",
            lines.len(),
            last + 1
        ));
    }
    Ok((out, Seen::new(&file, &text)))
}

/// `line`, or its first `MAX_LINE_CHARS` chars and a note saying it was cut.
fn cut(line: &str) -> Cow<'_, str> {
    match cut_chars(line, MAX_LINE_CHARS) {
        Some(head) => format!(
            "{head}… [line cut at {MAX_LINE_CHARS} chars; {} bytes in all]",
            line.len()
        )
        .into(),
        None => line.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{hash, write};
    use serde_json::json;
    use std::collections::HashMap;
    use std::fs;
    use tempfile::TempDir;

    fn dir_with(name: &str, contents: &[u8]) -> TempDir {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(name), contents).unwrap();
        dir
    }

    fn read(dir: &TempDir, args: Value) -> Result<String, String> {
        run(&dir.path().canonicalize().unwrap(), &args).map(|(output, _)| output)
    }

    #[test]
    fn reads_the_whole_file() {
        let dir = dir_with("a.txt", b"one\ntwo\n");

        assert_eq!(
            read(&dir, json!({"path": "a.txt"})),
            Ok("one\ntwo\n".into())
        );
    }

    #[test]
    fn offset_and_limit_select_lines_and_note_the_rest() {
        let dir = dir_with("a.txt", b"1\n2\n3\n4\n");

        assert_eq!(
            read(&dir, json!({"path": "a.txt", "offset": 2, "limit": 2})),
            Ok("2\n3\n[showing lines 2-3 of 4; use offset 4 to read more]\n".into())
        );
    }

    #[test]
    fn long_files_are_capped() {
        let contents: String = (1..=3000).map(|n| format!("{n}\n")).collect();
        let dir = dir_with("a.txt", contents.as_bytes());

        let out = read(&dir, json!({"path": "a.txt"})).unwrap();
        assert_eq!(out.lines().count(), MAX_LINES + 1);
        assert!(out.ends_with("[showing lines 1-2000 of 3000; use offset 2001 to read more]\n"));
    }

    #[test]
    fn output_is_capped_in_bytes() {
        let line = "x".repeat(1000);
        let contents: String = (0..100).map(|_| format!("{line}\n")).collect();
        let dir = dir_with("a.txt", contents.as_bytes());

        let out = read(&dir, json!({"path": "a.txt"})).unwrap();
        assert!(out.len() <= MAX_BYTES + 100);
        assert!(
            out.contains("use offset 33 to read more"),
            "{}",
            &out[out.len() - 80..]
        );
    }

    #[test]
    fn errors_name_the_problem() {
        let dir = dir_with("bin", &[0xff, 0xfe]);

        assert_eq!(read(&dir, json!({})), Err("path is required".into()));
        assert!(
            read(&dir, json!({"path": "bin"}))
                .unwrap_err()
                .contains("not a UTF-8")
        );
        assert!(read(&dir, json!({"path": "../x"})).is_err());
        assert!(
            read(&dir, json!({"path": "bin", "offset": "2"}))
                .unwrap_err()
                .contains("offset")
        );
    }

    #[test]
    fn an_empty_file_reads_as_empty() {
        let dir = dir_with("a.txt", b"");

        assert_eq!(read(&dir, json!({"path": "a.txt"})), Ok(String::new()));
        assert_eq!(
            read(&dir, json!({"path": "a.txt", "offset": 2})),
            Err("a.txt: offset 2 is past the last line (0)".into())
        );
    }

    #[test]
    fn limit_zero_reads_one_line() {
        let dir = dir_with("a.txt", b"1\n2\n");

        assert_eq!(
            read(&dir, json!({"path": "a.txt", "limit": 0})),
            Ok("1\n[showing lines 1-1 of 2; use offset 2 to read more]\n".into())
        );
    }

    #[test]
    fn long_lines_are_cut_in_place() {
        let long = format!("{}é", "x".repeat(MAX_LINE_CHARS - 1));
        let dir = dir_with("a.txt", format!("{long}tail\nnext\n").as_bytes());

        assert_eq!(
            read(&dir, json!({"path": "a.txt"})),
            Ok(format!(
                "{long}… [line cut at 2000 chars; {} bytes in all]\nnext\n",
                long.len() + 4
            ))
        );
    }

    #[test]
    fn files_over_the_cap_show_a_notice_and_no_content() {
        let dir = dir_with("big.log", &vec![b'x'; MAX_FILE_BYTES as usize + 1]);

        let (out, _) = run(
            &dir.path().canonicalize().unwrap(),
            &json!({"path": "big.log"}),
        )
        .unwrap();

        assert_eq!(
            out,
            format!(
                "big.log: {} bytes is over the {MAX_FILE_BYTES} byte cap, so it is not \
                 shown; view parts of it with run_command (head, tail, sed, grep); \
                 edit_file still works on it",
                MAX_FILE_BYTES + 1
            )
        );
        // Not even with a range: no line of it is shown.
        let (ranged, _) = run(
            &dir.path().canonicalize().unwrap(),
            &json!({"path": "big.log", "offset": 5}),
        )
        .unwrap();
        assert_eq!(ranged, out);
    }

    #[test]
    fn a_big_file_is_recorded_as_read_so_it_can_still_be_edited() {
        let dir = TempDir::new().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let text = format!("needle{}\n", "x".repeat(MAX_FILE_BYTES as usize));
        fs::write(cwd.join("big.log"), &text).unwrap();

        let (_, seen) = run(&cwd, &json!({"path": "big.log"})).unwrap();
        assert_eq!(seen.hash, hash(&text));

        // The record is what edit_file checks against.
        let seen_map = HashMap::from([(seen.target.clone(), seen.hash)]);
        let write = write::edit_file(
            &cwd,
            &json!({"path": "big.log", "old_string": "needle", "new_string": "haystack"}),
        )
        .unwrap();
        assert_eq!(write.check(&seen_map), Ok(()));
        assert_eq!(write.apply(), Ok("wrote big.log".into()));
        assert!(
            fs::read_to_string(cwd.join("big.log"))
                .unwrap()
                .starts_with("haystack")
        );
    }

    #[test]
    fn offset_past_the_end_is_an_error() {
        let dir = dir_with("a.txt", b"1\n");

        assert!(
            read(&dir, json!({"path": "a.txt", "offset": 5}))
                .unwrap_err()
                .contains("past the last line")
        );
    }
}
