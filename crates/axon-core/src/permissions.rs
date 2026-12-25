//! Allow and deny rules for the tool calls that ask first: file writes and
//! commands. A guard against honest mistakes, not a sandbox: a command can
//! hide what it runs (a script, a variable), and no pattern sees through that.

use std::fmt;
use std::str::FromStr;

use axon_protocol::{Change, PermissionMode};
use globset::{Glob, GlobBuilder, GlobMatcher};

/// The tools a rule can name: the ones that ask.
const RULED: [&str; 3] = ["run_command", "write_file", "edit_file"];

/// A profile's allow and deny rules, and the mode a session starts in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Permissions {
    pub allow: Vec<Rule>,
    pub deny: Vec<Rule>,
    pub mode: PermissionMode,
}

/// The rules that would let calls like `change` to `tool` run without
/// asking, for the user to add with "always": for a command, its first
/// word and the next one unless it's a flag (`cargo test *`), for each
/// part no allow rule (nor one of `added`) lets run; for a file, that file.
/// None for a command whose text doesn't show what it runs, nor for an MCP
/// tool, which no rule can name.
pub(crate) fn always(
    permissions: &Permissions,
    tool: &str,
    change: &Change,
    added: &[Rule],
) -> Vec<Rule> {
    let parse = |text: String| text.parse::<Rule>().ok();
    match change {
        Change::RunCommand { command, .. } => {
            let Split::Parts(parts) = split(command) else {
                return Vec::new();
            };
            let mut rules: Vec<Rule> = Vec::new();
            for part in &parts {
                let allowed = permissions
                    .allow
                    .iter()
                    .chain(added)
                    .chain(&rules)
                    .any(|rule| rule.tool == tool && rule.matches(part));
                if allowed {
                    continue;
                }
                let mut words = part.split_whitespace();
                let mut prefix = words.next().unwrap_or_default().to_string();
                if let Some(next) = words.next().filter(|word| !word.starts_with('-')) {
                    prefix = format!("{prefix} {next}");
                }
                let text = format!("{tool}({} *)", globset::escape(&prefix));
                match parse(text) {
                    Some(rule) => rules.push(rule),
                    None => return Vec::new(),
                }
            }
            rules
        }
        Change::WriteFile { path, .. } => parse(format!("{tool}({})", globset::escape(path)))
            .into_iter()
            .collect(),
        Change::CallTool { .. } => Vec::new(),
    }
}

/// Whether `mode` runs `change` without asking, when no rule decides it.
pub(crate) fn runs_unasked(mode: PermissionMode, change: &Change) -> bool {
    match mode {
        PermissionMode::Ask => false,
        PermissionMode::AcceptEdits => matches!(change, Change::WriteFile { .. }),
        PermissionMode::Auto => true,
    }
}

/// What the rules say about a call.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Decision {
    /// Refused without asking, naming the rule.
    Deny(Rule),
    /// Runs without asking.
    Allow,
    /// No rule decides it: the user is asked.
    Ask,
}

impl Permissions {
    /// Deny rules first, then allow rules and the session's `added` ones;
    /// `tool` is the name the model called, `change` what the call would do.
    pub(crate) fn decide(&self, tool: &str, change: &Change, added: &[Rule]) -> Decision {
        let allow: Vec<&Rule> = self.allow.iter().chain(added).collect();
        match change {
            Change::RunCommand { command, .. } => {
                let split = split(command);
                let parts = match &split {
                    Split::Parts(parts) | Split::Unsafe(parts) => parts,
                };
                let matching = |part: &str, rule: &&Rule| rule.tool == tool && rule.matches(part);
                if let Some(rule) = parts
                    .iter()
                    .find_map(|part| self.deny.iter().find(|rule| matching(part, rule)))
                {
                    return Decision::Deny(rule.clone());
                }
                match split {
                    Split::Parts(parts)
                        if parts
                            .iter()
                            .all(|part| allow.iter().any(|rule| matching(part, rule))) =>
                    {
                        Decision::Allow
                    }
                    _ => Decision::Ask,
                }
            }
            Change::WriteFile { path, .. } => {
                let applies = |rule: &&Rule| rule.tool == tool && rule.matches(path);
                if let Some(rule) = self.deny.iter().find(applies) {
                    Decision::Deny(rule.clone())
                } else if allow.iter().any(applies) {
                    Decision::Allow
                } else {
                    Decision::Ask
                }
            }
            Change::CallTool { .. } => Decision::Ask,
        }
    }
}

/// A tool name, optionally with a pattern: `run_command(cargo test*)`,
/// `write_file(docs/**)`, or a bare `run_command`.
#[derive(Debug, Clone)]
pub struct Rule {
    text: String,
    tool: String,
    /// None matches every call of the tool.
    pattern: Option<GlobMatcher>,
    /// For a command pattern ending in ` *`, the command without
    /// arguments, which it matches too: `cargo test *` matches `cargo test`.
    bare: Option<String>,
}

impl Rule {
    fn matches(&self, target: &str) -> bool {
        match &self.pattern {
            None => true,
            Some(pattern) => pattern.is_match(target) || self.bare.as_deref() == Some(target),
        }
    }
}

impl PartialEq for Rule {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// A rule that can't be read.
#[derive(Debug, thiserror::Error, PartialEq)]
#[error("{rule}: {reason}")]
pub struct BadRule {
    rule: String,
    reason: String,
}

impl FromStr for Rule {
    type Err = BadRule;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bad = |reason: String| BadRule {
            rule: text.into(),
            reason,
        };
        let (tool, pattern) = match text.split_once('(') {
            None => (text.trim(), None),
            Some((tool, rest)) => {
                let pattern = rest
                    .strip_suffix(')')
                    .ok_or_else(|| bad("missing the closing )".into()))?;
                (tool.trim(), Some(pattern))
            }
        };
        if !RULED.contains(&tool) {
            return Err(bad(format!(
                "rules can name only the tools that ask: {}",
                RULED.join(", ")
            )));
        }
        let pattern = match pattern {
            None => None,
            Some("") => return Err(bad("empty pattern; leave out the () for every call".into())),
            // A command: `*` matches anything, spaces and slashes too.
            Some(pattern) if tool == "run_command" => Some(
                Glob::new(pattern)
                    .map_err(|e| bad(e.kind().to_string()))?
                    .compile_matcher(),
            ),
            // A path: `*` stays in one folder, `**` crosses them.
            Some(pattern) => Some(
                GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| bad(e.kind().to_string()))?
                    .compile_matcher(),
            ),
        };
        let bare = pattern
            .as_ref()
            .filter(|_| tool == "run_command")
            .and_then(|pattern| pattern.glob().glob().strip_suffix(" *"))
            .filter(|bare| !bare.contains(['*', '?', '[', '{', '\\']))
            .map(String::from);
        Ok(Self {
            text: text.into(),
            tool: tool.into(),
            pattern,
            bare,
        })
    }
}

/// A command line split into the commands it runs.
#[derive(Debug, PartialEq)]
enum Split {
    Parts(Vec<String>),
    /// What it runs can't be read from the text (`$(...)`, `sh -c`, a
    /// redirection into a file...): no rule can allow it. The parts are a
    /// best guess, for the deny rules.
    Unsafe(Vec<String>),
}

/// Split `command` on `&&`, `||`, `;`, `|`, `&` and newlines outside quotes.
/// Redirections to or from `/dev/null` touch nothing, so they're left out.
fn split(command: &str) -> Split {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut unsafe_ = false;
    let mut chars = command.chars().peekable();
    // The quote we're inside, if any.
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') | (Some('"'), '"') => {
                quote = None;
                part.push(c);
            }
            (Some('\''), _) => part.push(c),
            (_, '\\') => {
                part.push(c);
                if let Some(next) = chars.next() {
                    part.push(next);
                }
            }
            // Expanded at run time, even inside double quotes.
            (_, '$' | '`') => {
                unsafe_ = true;
                part.push(c);
            }
            (Some(_), _) => part.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                part.push(c);
            }
            (None, ';' | '\n' | '|' | '&') => {
                // `2>&1` and `>&2` move a stream; they don't split.
                if c == '&' && part.ends_with('>') {
                    part.push(c);
                    continue;
                }
                if chars.peek() == Some(&c) && c != ';' && c != '\n' {
                    chars.next();
                }
                parts.push(std::mem::take(&mut part));
            }
            (None, '>' | '<') if let Some(length) = null_target(c, chars.clone()) => {
                chars.by_ref().take(length).for_each(drop);
                // The stream's number: `2>`, but not `a2>`.
                let word = part.trim_end_matches(|c: char| c.is_ascii_digit());
                if word.is_empty() || word.ends_with(char::is_whitespace) {
                    part.truncate(word.len());
                }
            }
            (None, '>') => {
                // Into a file, unless it's `>&N` (handled above).
                if chars.peek() != Some(&'&') {
                    unsafe_ = true;
                }
                part.push(c);
            }
            (None, '<' | '(' | ')') => {
                unsafe_ = true;
                part.push(c);
            }
            (None, _) => part.push(c),
        }
    }
    if quote.is_some() {
        unsafe_ = true;
    }
    parts.push(part);
    let parts: Vec<String> = parts
        .iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.iter().any(|part| runs_text(part)) {
        unsafe_ = true;
    }
    match unsafe_ {
        true => Split::Unsafe(parts),
        false => Split::Parts(parts),
    }
}

/// The characters after the redirection `arrow` (`>` or `<`) up to the end
/// of its target, if that is `/dev/null`.
fn null_target(arrow: char, rest: impl Iterator<Item = char>) -> Option<usize> {
    let rest: String = rest.collect();
    let target = match arrow {
        '>' => rest.strip_prefix('>').unwrap_or(&rest),
        _ => &rest,
    };
    let after = target
        .trim_start_matches([' ', '\t'])
        .strip_prefix("/dev/null")?;
    let ends = after.is_empty() || after.starts_with([' ', '\t', '\n', ';', '|', '&', '<', '>']);
    ends.then(|| rest.chars().count() - after.chars().count())
}

/// Whether `part` runs a string as a command: `sh -c`, `eval` and the like.
fn runs_text(part: &str) -> bool {
    let mut words = part.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let program = first.rsplit('/').next().unwrap_or(first);
    match program {
        "eval" | "exec" | "source" | "." | "xargs" => true,
        "sh" | "bash" | "zsh" | "dash" | "fish" => {
            words.any(|word| word.starts_with('-') && word.contains('c'))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_mode_runs_what_no_rule_decides_or_asks() {
        let write = Change::WriteFile {
            path: "a.txt".into(),
            old_text: None,
            new_text: "A".into(),
        };
        let call = Change::CallTool {
            tool: "open_app".into(),
            args: "{}".into(),
        };
        let runs = |mode| [&write, &command("ls"), &call].map(|change| runs_unasked(mode, change));
        assert_eq!(runs(PermissionMode::Ask), [false, false, false]);
        assert_eq!(runs(PermissionMode::AcceptEdits), [true, false, false]);
        assert_eq!(runs(PermissionMode::Auto), [true, true, true]);
    }

    fn rules(texts: &[&str]) -> Vec<Rule> {
        texts.iter().map(|text| text.parse().unwrap()).collect()
    }

    fn permissions(allow: &[&str], deny: &[&str]) -> Permissions {
        Permissions {
            allow: rules(allow),
            deny: rules(deny),
            ..Permissions::default()
        }
    }

    fn command(text: &str) -> Change {
        Change::RunCommand {
            command: text.into(),
            background: false,
        }
    }

    fn write(path: &str) -> Change {
        Change::WriteFile {
            path: path.into(),
            old_text: None,
            new_text: String::new(),
        }
    }

    fn parts(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| text.to_string()).collect()
    }

    #[test]
    fn a_rule_is_a_tool_that_asks_with_an_optional_pattern() {
        assert!("run_command".parse::<Rule>().is_ok());
        assert!("run_command(cargo test*)".parse::<Rule>().is_ok());
        assert!("edit_file(src/**/*.rs)".parse::<Rule>().is_ok());

        let error = "read_file(*)".parse::<Rule>().unwrap_err().to_string();
        assert_eq!(
            error,
            "read_file(*): rules can name only the tools that ask: run_command, write_file, edit_file"
        );
        let error = "run_command(cargo".parse::<Rule>().unwrap_err().to_string();
        assert_eq!(error, "run_command(cargo: missing the closing )");
        assert!("write_file()".parse::<Rule>().is_err());
        assert!("write_file([)".parse::<Rule>().is_err());
    }

    #[test]
    fn commands_split_on_operators_outside_quotes() {
        assert_eq!(
            split("cargo fmt && cargo test || echo no; git status | head\nls & true"),
            Split::Parts(parts(&[
                "cargo fmt",
                "cargo test",
                "echo no",
                "git status",
                "head",
                "ls",
                "true"
            ]))
        );
        assert_eq!(
            split(r#"git commit -m "fix; tidy | all" && echo 'a && b'"#),
            Split::Parts(parts(&[
                r#"git commit -m "fix; tidy | all""#,
                "echo 'a && b'"
            ]))
        );
        assert_eq!(
            split("cargo test 2>&1 | tail -5"),
            Split::Parts(parts(&["cargo test 2>&1", "tail -5"]))
        );
        assert_eq!(split(r"echo a\;b"), Split::Parts(parts(&[r"echo a\;b"])));
    }

    #[test]
    fn redirections_to_and_from_dev_null_are_left_out() {
        for (command, expected) in [
            ("ls a 2>/dev/null | head", &["ls a", "head"][..]),
            ("pwd 2> /dev/null; ls", &["pwd", "ls"]),
            ("make >/dev/null 2>&1", &["make  2>&1"]),
            ("make >>/dev/null&&ls", &["make", "ls"]),
            ("make &>/dev/null", &["make"]),
            ("</dev/null axon 2>/dev/null", &["axon"]),
            ("ls a2>/dev/null", &["ls a2"]),
            ("echo '2>/dev/null'", &["echo '2>/dev/null'"]),
        ] {
            assert_eq!(split(command), Split::Parts(parts(expected)), "{command}");
        }
        for command in [
            "ls >/dev/nullx",
            "ls >/dev/null/../x",
            "ls >/dev/null\"x\"",
            "ls >/dev/null\\x",
            "ls 2>/dev/null >out.txt",
            "ls <<</dev/null",
            "ls >|/dev/null",
            "ls 2>/dev/null $(rm x)",
        ] {
            assert!(matches!(split(command), Split::Unsafe(_)), "{command}");
        }
        let p = permissions(&["run_command(git *)"], &["run_command(git push)"]);
        assert_eq!(
            p.decide("run_command", &command("git push 2>/dev/null"), &[]),
            Decision::Deny("run_command(git push)".parse().unwrap())
        );
    }

    #[test]
    fn commands_whose_text_hides_what_runs_are_unsafe() {
        for command in [
            "cargo test $(rm -rf ~)",
            "cargo test `whoami`",
            "echo \"$HOME\"",
            "cargo test > out.txt",
            "cat < secrets",
            "diff <(ls a) <(ls b)",
            "sh -c 'git push'",
            "bash -lc 'git push'",
            "/bin/zsh -c ls",
            "eval git push",
            "find . | xargs rm",
            "echo 'unclosed",
            "(cd x && rm y)",
        ] {
            assert!(matches!(split(command), Split::Unsafe(_)), "{command}");
        }
        assert!(matches!(split("echo '$HOME'"), Split::Parts(_)));
        assert!(matches!(split("sh script.sh"), Split::Parts(_)));
    }

    #[test]
    fn a_command_is_allowed_only_if_every_part_is() {
        let p = permissions(
            &["run_command(cargo test*)", "run_command(git status)"],
            &[],
        );

        assert_eq!(
            p.decide("run_command", &command("cargo test -p core"), &[]),
            Decision::Allow
        );
        assert_eq!(
            p.decide("run_command", &command("git status && cargo test"), &[]),
            Decision::Allow
        );
        assert_eq!(
            p.decide("run_command", &command("cargo test && rm -rf target"), &[]),
            Decision::Ask
        );
        assert_eq!(
            p.decide("run_command", &command("git status -s"), &[]),
            Decision::Ask
        );
        // The prefix matches, but what runs can't be read: no rule allows it.
        assert_eq!(
            p.decide("run_command", &command("cargo test $(rm -rf ~)"), &[]),
            Decision::Ask
        );
    }

    #[test]
    fn any_denied_part_denies_and_deny_wins_over_allow() {
        let p = permissions(&["run_command"], &["run_command(git push*)"]);

        assert_eq!(
            p.decide("run_command", &command("git add a && git push origin"), &[]),
            Decision::Deny("run_command(git push*)".parse().unwrap())
        );
        // Deny still reads what it can of an unsafe command.
        assert_eq!(
            p.decide("run_command", &command("git push > log.txt"), &[]),
            Decision::Deny("run_command(git push*)".parse().unwrap())
        );
        assert_eq!(
            p.decide("run_command", &command("git pull"), &[]),
            Decision::Allow
        );
    }

    #[test]
    fn a_pattern_ending_in_space_star_matches_the_bare_command_but_not_a_longer_word() {
        let p = permissions(&["run_command(cargo test *)", "run_command(ls*)"], &[]);
        let decide = |text| p.decide("run_command", &command(text), &[]);

        assert_eq!(decide("cargo test"), Decision::Allow);
        assert_eq!(decide("cargo test -p core"), Decision::Allow);
        assert_eq!(decide("cargo testx"), Decision::Ask);
        // Without the space, `*` takes any letters: the profile's choice.
        assert_eq!(decide("lsof"), Decision::Allow);
    }

    #[test]
    fn rules_added_in_the_session_allow_but_deny_still_wins() {
        let p = permissions(&[], &["run_command(git push*)"]);
        let added = rules(&["run_command(git *)"]);

        assert_eq!(
            p.decide("run_command", &command("git status"), &added),
            Decision::Allow
        );
        assert_eq!(
            p.decide("run_command", &command("git push"), &added),
            Decision::Deny("run_command(git push*)".parse().unwrap())
        );
    }

    #[test]
    fn always_suggests_a_prefix_for_each_part_not_yet_allowed_or_a_file() {
        let p = permissions(&["run_command(cd *)"], &[]);
        let texts = |tool: &str, change: &Change, added: &[Rule]| {
            always(&p, tool, change, added)
                .iter()
                .map(Rule::to_string)
                .collect::<Vec<_>>()
        };
        let run = |text| texts("run_command", &command(text), &[]);

        assert_eq!(run("cargo test -p core"), ["run_command(cargo test *)"]);
        assert_eq!(run("ls -la"), ["run_command(ls *)"]);
        assert_eq!(run("ls"), ["run_command(ls *)"]);
        // `cd` is allowed already; the same prefix twice is one rule.
        assert_eq!(
            run("cd x && git add a && git add b | wc -l"),
            ["run_command(git add *)", "run_command(wc *)"]
        );
        assert!(run("cargo test $(rm -rf ~)").is_empty());
        let added = rules(&["run_command(git add *)"]);
        assert_eq!(
            texts("run_command", &command("git add a && git status"), &added),
            ["run_command(git status *)"]
        );
        assert_eq!(
            texts("edit_file", &write("src/main.rs"), &[]),
            ["edit_file(src/main.rs)"]
        );
        // A glob character in a path matches only itself.
        let odd = always(&p, "write_file", &write("app/[id].tsx"), &[]);
        assert_eq!(
            permissions(&[], &[]).decide("write_file", &write("app/[id].tsx"), &odd),
            Decision::Allow
        );
        assert_eq!(
            permissions(&[], &[]).decide("write_file", &write("app/i.tsx"), &odd),
            Decision::Ask
        );
        let call = Change::CallTool {
            tool: "open_app".into(),
            args: "{}".into(),
        };
        assert!(texts("open_app", &call, &[]).is_empty());
    }

    #[test]
    fn path_rules_match_the_path_and_the_tool_they_name() {
        let p = permissions(
            &["write_file(docs/**)", "edit_file(src/*.rs)"],
            &["write_file(docs/secret.md)"],
        );

        assert_eq!(
            p.decide("write_file", &write("docs/a/b.md"), &[]),
            Decision::Allow
        );
        assert_eq!(
            p.decide("write_file", &write("docs/secret.md"), &[]),
            Decision::Deny("write_file(docs/secret.md)".parse().unwrap())
        );
        assert_eq!(
            p.decide("edit_file", &write("src/lib.rs"), &[]),
            Decision::Allow
        );
        // `*` stays in one folder.
        assert_eq!(
            p.decide("edit_file", &write("src/a/lib.rs"), &[]),
            Decision::Ask
        );
        // A write_file rule says nothing about edit_file.
        assert_eq!(
            p.decide("edit_file", &write("docs/a.md"), &[]),
            Decision::Ask
        );
        // Nor does a write rule about commands.
        assert_eq!(
            p.decide("run_command", &command("docs/a.md"), &[]),
            Decision::Ask
        );
    }

    #[test]
    fn without_rules_everything_asks() {
        let p = Permissions::default();
        assert_eq!(p.decide("run_command", &command("ls"), &[]), Decision::Ask);
        assert_eq!(p.decide("write_file", &write("a"), &[]), Decision::Ask);
    }
}
