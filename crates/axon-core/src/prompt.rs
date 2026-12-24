//! The system prompt sent before the history on every request.

use std::io;
use std::path::Path;

/// The file in the working directory whose text joins the system prompt.
pub(crate) const INSTRUCTIONS: &str = "AGENTS.md";

pub(crate) fn system(cwd: &Path) -> String {
    format!(
        "You are Axon, a coding agent working in {}.\n\
         Use the tools to look at files instead of guessing; paths are relative to that directory.\n\
         Use grep and find to locate things instead of reading every file.\n\
         When you have what you need, answer without calling more tools.",
        cwd.display()
    )
}

/// `system` followed by the user's instructions file, `user`, and then the
/// working directory's AGENTS.md, each only if it's there with any text.
/// An error names the file that couldn't be read.
pub(crate) fn with_instructions(
    system: String,
    user: Option<&Path>,
    cwd: &Path,
) -> Result<String, String> {
    let mut prompt = system;
    if let Some(text) = user.map(read).transpose()?.flatten() {
        prompt = format!("{prompt}\n\n# User instructions (~/.axon/{INSTRUCTIONS})\n\n{text}");
    }
    if let Some(text) = read(&cwd.join(INSTRUCTIONS))? {
        prompt = format!("{prompt}\n\n# Project instructions ({INSTRUCTIONS})\n\n{text}");
    }
    Ok(prompt)
}

/// The trimmed text of `path`; None if it's missing or empty.
fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_string()).filter(|text| !text.is_empty())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_md_follows_axons_own_prompt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(INSTRUCTIONS), "\nRun the tests.\n\n").unwrap();

        let prompt = with_instructions(system(dir.path()), None, dir.path()).unwrap();

        assert_eq!(
            prompt,
            format!(
                "{}\n\n# Project instructions (AGENTS.md)\n\nRun the tests.",
                system(dir.path())
            )
        );
    }

    #[test]
    fn a_missing_or_empty_agents_md_leaves_the_prompt_alone() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            with_instructions("P".into(), None, dir.path()).unwrap(),
            "P"
        );

        std::fs::write(dir.path().join(INSTRUCTIONS), " \n\n").unwrap();
        assert_eq!(
            with_instructions("P".into(), None, dir.path()).unwrap(),
            "P"
        );
    }

    #[test]
    fn the_users_instructions_come_before_the_projects() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.md");
        std::fs::write(&user, "Be brief.\n").unwrap();
        std::fs::write(dir.path().join(INSTRUCTIONS), "Run the tests.").unwrap();

        assert_eq!(
            with_instructions("P".into(), Some(&user), dir.path()).unwrap(),
            "P\n\n# User instructions (~/.axon/AGENTS.md)\n\nBe brief.\
             \n\n# Project instructions (AGENTS.md)\n\nRun the tests."
        );
    }

    #[test]
    fn a_missing_or_empty_user_file_adds_nothing_and_an_unreadable_one_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.md");
        assert_eq!(
            with_instructions("P".into(), Some(&user), dir.path()).unwrap(),
            "P"
        );

        std::fs::write(&user, "\n \n").unwrap();
        assert_eq!(
            with_instructions("P".into(), Some(&user), dir.path()).unwrap(),
            "P"
        );

        std::fs::remove_file(&user).unwrap();
        std::fs::create_dir(&user).unwrap();
        let error = with_instructions("P".into(), Some(&user), dir.path()).unwrap_err();
        assert!(error.starts_with(&user.display().to_string()), "{error}");
    }
}
