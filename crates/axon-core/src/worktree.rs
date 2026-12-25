//! Git worktrees for named agents: each job works on a branch and in a
//! folder of its own, so the project's checkout is never touched.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// Where a project's worktrees go, in its top folder.
const FOLDER: &str = ".axon/worktrees";

/// The worktrees agents work in now; two jobs never share one.
pub(crate) type InUse = Arc<Mutex<BTreeSet<PathBuf>>>;

/// The worktree of one job. Dropping it lets another job use it; its files
/// stay.
#[derive(Debug)]
pub(crate) struct Worktree {
    /// Its name and, for a new one, its branch.
    pub(crate) name: String,
    /// The branch checked out in it, or the commit without one.
    pub(crate) branch: String,
    /// Its top folder.
    path: PathBuf,
    /// The folder the agent works in: the one in it that is the agent's
    /// folder in the project.
    pub(crate) cwd: PathBuf,
    /// The commit it was made from, shortened.
    pub(crate) base: String,
    /// The project had changes not committed, which it doesn't have.
    pub(crate) left_out: bool,
    /// The project's top folder.
    project: PathBuf,
    /// Made for this job, so it may go if the job changes nothing.
    new: bool,
    in_use: InUse,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        self.in_use.lock().expect("in use lock").remove(&self.path);
    }
}

impl Worktree {
    /// Make a worktree for a job of `agent` in the project that `folder` is
    /// in, on a new branch from its current commit: `<agent>-1`, or the
    /// next number that's free.
    pub(crate) fn create(folder: &Path, agent: &str, in_use: &InUse) -> Result<Self, String> {
        let (project, prefix) = project(folder)?;
        let base = git(&project, &["rev-parse", "--short", "HEAD"])
            .map_err(|_| format!("{} has no commit to start from", project.display()))?;
        let changes = git(&project, &["status", "--porcelain", "--untracked-files=no"])?;
        let folder = project.join(FOLDER);
        ignore(&project)?;
        fs::create_dir_all(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let taken = |name: &str| {
            let branch = format!("refs/heads/{name}");
            folder.join(name).exists()
                || git(&project, &["show-ref", "--verify", "--quiet", &branch]).is_ok()
        };
        let name = (1..)
            .map(|n| format!("{agent}-{n}"))
            .find(|name| !taken(name))
            .expect("a free number");
        let path = folder.join(&name);
        let to = path.to_string_lossy();
        git(
            &project,
            &["worktree", "add", "--quiet", "-b", &name, &to, "HEAD"],
        )?;
        let worktree = Self {
            branch: name.clone(),
            name,
            cwd: path.join(prefix),
            path,
            base,
            left_out: !changes.is_empty(),
            project,
            new: true,
            in_use: Arc::clone(in_use),
        };
        worktree.take()
    }

    /// Go on in the worktree `name`, which an earlier job left.
    pub(crate) fn open(folder: &Path, name: &str, in_use: &InUse) -> Result<Self, String> {
        let (project, prefix) = project(folder)?;
        let worktrees = project.join(FOLDER);
        let names = left(&worktrees);
        if !names.iter().any(|left| left == name) {
            return Err(match names.is_empty() {
                true => format!("no worktree {name}; there are none"),
                false => format!("no worktree {name}; there are {}", names.join(", ")),
            });
        }
        let path = worktrees.join(name);
        // A folder that isn't a worktree would answer for the project.
        let (top, _) = self::project(&path)?;
        if top != path.canonicalize().map_err(|e| e.to_string())? {
            return Err(format!("{} isn't a git worktree", path.display()));
        }
        let head = git(&project, &["rev-parse", "HEAD"])?;
        let base = git(&path, &["merge-base", "HEAD", &head])?;
        let worktree = Self {
            name: name.into(),
            branch: branch(&path)?,
            cwd: path.join(prefix),
            base: git(&path, &["rev-parse", "--short", &base])?,
            path,
            left_out: false,
            project,
            new: false,
            in_use: Arc::clone(in_use),
        };
        worktree.take()
    }

    /// Mark it in use; an error if another job has it.
    fn take(mut self) -> Result<Self, String> {
        let free = self
            .in_use
            .lock()
            .expect("in use lock")
            .insert(self.path.clone());
        if !free {
            // Not this job's to let go of.
            self.in_use = InUse::default();
            return Err(format!("another subagent is working in {}", self.name));
        }
        Ok(self)
    }

    /// Where a job just started works, for the model that started it.
    pub(crate) fn place(&self) -> String {
        let left_out = match self.left_out {
            true => " (the project's uncommitted changes aren't in it)",
            false => "",
        };
        format!(
            " in the worktree {}, from commit {}{left_out}",
            self.name, self.base
        )
    }

    /// What the agent is told of it, after its system prompt.
    pub(crate) fn prompt(&self) -> String {
        format!(
            "You work in a git worktree of the project {}, made for this task: the folder {}, on \
             the branch {}, from commit {}. Change files only there, never in the project's own \
             folder. Commit your work to this branch as you go, with short, clear messages. \
             Don't switch branches or merge, and push only if the task says so, only this branch.",
            self.project.display(),
            self.cwd.display(),
            self.branch,
            self.base
        )
    }

    /// The job ended: where its work is, for its report. A new worktree
    /// without any change is removed, with its branch.
    pub(crate) fn finish(&self) -> String {
        match self.work() {
            Ok(None) if self.new && self.remove().is_ok() => {
                "[It changed nothing, so its worktree was removed.]".into()
            }
            Ok(None) => format!(
                "[Its worktree {} has no changes: {}]",
                self.name,
                self.path.display()
            ),
            Ok(Some(work)) => format!(
                "[Its work is on the branch {}, from {}: {work}. The worktree: {}]",
                branch(&self.path).unwrap_or_else(|_| self.branch.clone()),
                self.base,
                self.path.display()
            ),
            Err(error) => format!(
                "[Its worktree is {}; git couldn't tell what changed: {error}]",
                self.path.display()
            ),
        }
    }

    /// The commits and uncommitted files in it, in words; None without any.
    fn work(&self) -> Result<Option<String>, String> {
        let range = format!("{}..HEAD", self.base);
        let commits = git(&self.path, &["rev-list", "--count", &range])?;
        let files = git(&self.path, &["status", "--porcelain"])?;
        let files = files.lines().count();
        let mut parts = Vec::new();
        match commits.as_str() {
            "0" => {}
            "1" => parts.push("1 commit".to_string()),
            commits => parts.push(format!("{commits} commits")),
        }
        match files {
            0 => {}
            1 => parts.push("1 file not committed".into()),
            files => parts.push(format!("{files} files not committed")),
        }
        Ok((!parts.is_empty()).then(|| parts.join(", ")))
    }

    /// Neither step is forced: git refuses if there's work after all.
    fn remove(&self) -> Result<(), String> {
        let path = self.path.to_string_lossy();
        git(&self.project, &["worktree", "remove", &path])?;
        git(&self.project, &["branch", "--quiet", "-d", &self.branch])?;
        Ok(())
    }
}

/// The top folder of the git project `folder` is in, and where in it
/// `folder` is.
fn project(folder: &Path) -> Result<(PathBuf, PathBuf), String> {
    let top = git(folder, &["rev-parse", "--show-toplevel"])
        .map_err(|e| format!("{} needs to be in a git project: {e}", folder.display()))?;
    let prefix = git(folder, &["rev-parse", "--show-prefix"])?;
    let top = Path::new(&top)
        .canonicalize()
        .map_err(|e| format!("{top}: {e}"))?;
    Ok((top, prefix.into()))
}

/// The branch checked out in `path`, or its commit without one.
fn branch(path: &Path) -> Result<String, String> {
    match git(path, &["branch", "--show-current"])?.as_str() {
        "" => git(path, &["rev-parse", "--short", "HEAD"]),
        branch => Ok(branch.to_string()),
    }
}

/// The names of the worktrees in `folder`.
fn left(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Keep the worktrees out of the project's `git status`, through its own
/// `info/exclude`, unless they're ignored already.
fn ignore(project: &Path) -> Result<(), String> {
    let inside = format!("{FOLDER}/x");
    if git(project, &["check-ignore", "--quiet", &inside]).is_ok() {
        return Ok(());
    }
    let exclude = project.join(git(project, &["rev-parse", "--git-path", "info/exclude"])?);
    let failed = |e: std::io::Error| format!("{}: {e}", exclude.display());
    if let Some(folder) = exclude.parent() {
        fs::create_dir_all(folder).map_err(failed)?;
    }
    let ended = match fs::read_to_string(&exclude) {
        Ok(text) => text.is_empty() || text.ends_with('\n'),
        Err(_) => true,
    };
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)
        .map_err(failed)?;
    let start = if ended { "" } else { "\n" };
    writeln!(file, "{start}/{FOLDER}/").map_err(failed)
}

/// Run git in `dir`: what it printed, trimmed, or why it failed.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args).stdin(Stdio::null());
    // Set when axon runs from a git hook; they'd point git elsewhere.
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        command.env_remove(var);
    }
    let output = command
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let error = error.trim();
        return Err(match error.is_empty() {
            true => format!("git {} failed", args.first().unwrap_or(&"")),
            false => error.to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Run git in `dir` as a test user; what it printed.
    pub(crate) fn run(dir: &Path, args: &[&str]) -> String {
        let user = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git(dir, &[&user, args].concat()).unwrap()
    }

    /// A project with one commit: `notes.txt` and `sub/a.txt`.
    pub(crate) fn repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        run(dir.path(), &["init", "--quiet", "-b", "main"]);
        fs::write(dir.path().join("notes.txt"), "milk\n").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/a.txt"), "a\n").unwrap();
        run(dir.path(), &["add", "."]);
        run(dir.path(), &["commit", "--quiet", "-m", "first"]);
        dir
    }

    #[test]
    fn a_job_works_on_its_own_branch_and_the_checkout_stays_as_it_was() {
        let repo = repo();
        let in_use = InUse::default();
        fs::write(repo.path().join("notes.txt"), "mine\n").unwrap();

        let job = Worktree::create(repo.path(), "coder", &in_use).unwrap();

        assert_eq!(
            (job.name.as_str(), job.branch.as_str()),
            ("coder-1", "coder-1")
        );
        assert!(job.left_out, "the change to notes.txt isn't in it");
        assert_eq!(
            fs::read_to_string(job.cwd.join("notes.txt")).unwrap(),
            "milk\n"
        );
        fs::write(job.cwd.join("new.txt"), "x\n").unwrap();
        run(&job.cwd, &["add", "new.txt"]);
        run(&job.cwd, &["commit", "--quiet", "-m", "second"]);
        fs::write(job.cwd.join("more.txt"), "x\n").unwrap();
        let done = job.finish();
        assert!(
            done.starts_with(&format!(
                "[Its work is on the branch coder-1, from {}: 1 commit, 1 file not committed. ",
                job.base
            )),
            "{done}"
        );

        // The project: same branch, only its own change, nothing of the job's.
        assert_eq!(run(repo.path(), &["branch", "--show-current"]), "main");
        assert_eq!(run(repo.path(), &["status", "--porcelain"]), "M notes.txt");
        assert!(!repo.path().join("new.txt").exists());

        // The next job gets the next number.
        let next = Worktree::create(repo.path(), "coder", &in_use).unwrap();
        assert_eq!(next.name, "coder-2");
        let exclude = fs::read_to_string(repo.path().join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches("/.axon/worktrees/").count(), 1);
    }

    #[test]
    fn a_worktree_without_changes_goes_with_its_branch() {
        let repo = repo();
        let job = Worktree::create(repo.path(), "coder", &InUse::default()).unwrap();
        let path = job.path.clone();

        assert_eq!(
            job.finish(),
            "[It changed nothing, so its worktree was removed.]"
        );

        assert!(!path.exists());
        assert_eq!(run(repo.path(), &["branch", "--list", "coder-1"]), "");
    }

    #[test]
    fn a_later_job_goes_on_in_a_worktree_but_not_while_another_works_in_it() {
        let repo = repo();
        let in_use = InUse::default();
        let open = |name| Worktree::open(repo.path(), name, &in_use);
        assert_eq!(
            open("coder-1").unwrap_err(),
            "no worktree coder-1; there are none"
        );
        let first = Worktree::create(repo.path(), "coder", &in_use).unwrap();
        fs::write(first.cwd.join("new.txt"), "x\n").unwrap();
        assert_eq!(
            open("coder-1").unwrap_err(),
            "another subagent is working in coder-1"
        );
        assert!(open("coder-1").is_err(), "refusing it doesn't free it");
        drop(first);

        let again = open("coder-1").unwrap();

        assert_eq!(again.branch, "coder-1");
        assert!(again.cwd.join("new.txt").exists());
        assert!(again.finish().contains("1 file not committed"));
        fs::remove_file(again.cwd.join("new.txt")).unwrap();
        assert!(again.finish().contains("has no changes"));
        assert!(again.path.exists(), "only a new one is removed");
        assert_eq!(
            open("../..").unwrap_err(),
            "no worktree ../..; there are coder-1"
        );
    }

    #[test]
    fn an_agent_whose_folder_is_inside_the_project_works_in_the_same_one() {
        let repo = repo();
        let sub = repo.path().join("sub");
        let job = Worktree::create(&sub, "coder", &InUse::default()).unwrap();
        assert!(job.cwd.join("a.txt").exists(), "{}", job.cwd.display());
        assert!(repo.path().join(".axon/worktrees/coder-1").exists());
    }

    #[test]
    fn a_folder_without_git_or_commits_is_an_error() {
        let dir = TempDir::new().unwrap();
        let create = || Worktree::create(dir.path(), "coder", &InUse::default()).unwrap_err();
        assert!(create().contains("needs to be in a git project"));
        run(dir.path(), &["init", "--quiet"]);
        assert!(create().ends_with("has no commit to start from"));
    }
}
