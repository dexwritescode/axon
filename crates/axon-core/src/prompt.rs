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

/// `system` followed by the working directory's AGENTS.md, if it has one
/// with any text.
pub(crate) fn with_instructions(system: String, cwd: &Path) -> io::Result<String> {
    let text = match std::fs::read_to_string(cwd.join(INSTRUCTIONS)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(system),
        Err(e) => return Err(e),
    };
    match text.trim() {
        "" => Ok(system),
        text => Ok(format!(
            "{system}\n\n# Project instructions ({INSTRUCTIONS})\n\n{text}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_md_follows_axons_own_prompt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(INSTRUCTIONS), "\nRun the tests.\n\n").unwrap();

        let prompt = with_instructions(system(dir.path()), dir.path()).unwrap();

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
        assert_eq!(with_instructions("P".into(), dir.path()).unwrap(), "P");

        std::fs::write(dir.path().join(INSTRUCTIONS), " \n\n").unwrap();
        assert_eq!(with_instructions("P".into(), dir.path()).unwrap(), "P");
    }
}
