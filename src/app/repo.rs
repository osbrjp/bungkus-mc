//! The git branch and status shown on a session card (issue #110).
//!
//! Read with `git --no-optional-locks status --porcelain=v2 --branch`
//! (fixed argv) in the folder a session works in, on a background thread;
//! `--no-optional-locks` keeps mc from taking the index lock an agent's
//! own git command may need.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::model::Model;
use crate::ui::sanitise::{sanitise, truncate};

/// How often a folder is read again when nothing says it changed, or when
/// its card is not on screen. A `git status` of a large repository costs
/// over 100 ms of CPU, so reading every folder on every scan keeps half a
/// core busy with a few dozen sessions.
const REPO_EVERY: Duration = Duration::from_mins(1);

/// Longest branch name kept, in characters.
const BRANCH_MAX: usize = 64;

/// What a session card says about its folder's repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    /// The branch, sanitised; `detached` without one.
    pub branch: String,
    /// Files with staged, unstaged, unmerged or untracked changes.
    pub changed: usize,
    /// Commits the branch has that its upstream lacks.
    pub ahead: u32,
    /// Commits the upstream has that the branch lacks.
    pub behind: u32,
}

impl Status {
    /// Parses `git status --porcelain=v2 --branch` output; `None` when it
    /// names no branch line.
    #[must_use]
    pub(crate) fn parse(output: &str) -> Option<Self> {
        let mut status = Self {
            branch: String::new(),
            changed: 0,
            ahead: 0,
            behind: 0,
        };
        let mut seen = false;
        for line in output.lines() {
            if let Some(head) = line.strip_prefix("# branch.head ") {
                seen = true;
                status.branch = if head == "(detached)" {
                    "detached".to_owned()
                } else {
                    sanitise(head, BRANCH_MAX)
                };
            } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
                let mut counts = ab.split_whitespace().map(|n| n[1..].parse().unwrap_or(0));
                status.ahead = counts.next().unwrap_or(0);
                status.behind = counts.next().unwrap_or(0);
            } else if !line.starts_with('#') && !line.is_empty() {
                status.changed += 1;
            }
        }
        seen.then_some(status)
    }

    /// Reads the status of the repository `dir` is in; `None` when it is
    /// not in one or `git` is missing.
    #[must_use]
    pub(crate) fn read(dir: &Path) -> Option<Self> {
        let args = [
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ]
        .map(OsStr::new);
        Self::parse(&super::git(dir, &args)?)
    }

    /// Returns the card line within `width` columns: the branch (cut short
    /// first), then `clean` or the number of changed files, then `↑n` /
    /// `↓n` against the upstream.
    #[must_use]
    pub(crate) fn label(&self, width: usize) -> String {
        let changes = match self.changed {
            0 => "clean".to_owned(),
            n => format!("{n} changed"),
        };
        let count = |arrow: char, n: u32| match n {
            0 => String::new(),
            n => format!(" {arrow}{n}"),
        };
        let tail = format!(
            " · {changes}{}{}",
            count('↑', self.ahead),
            count('↓', self.behind)
        );
        let room = width.saturating_sub(tail.chars().count());
        format!("{}{tail}", truncate(&self.branch, room))
    }
}

impl Model {
    /// Returns the session folders whose git status is to be read now,
    /// sorted, and notes the time for each.
    ///
    /// A folder never read is due. One of the selected project is due when
    /// one of its sessions wrote output since the last read, and every
    /// [`REPO_EVERY`] otherwise (an edit made outside mc). Any other folder
    /// is due after [`REPO_EVERY`], and only when one of its sessions wrote
    /// output meanwhile; a stopped session's folder waits until its project
    /// is selected.
    pub(crate) fn repos_due(&mut self) -> Vec<PathBuf> {
        let shown: HashSet<usize> = self.project_cards().into_iter().collect();
        let mut due = Vec::new();
        let mut folders = HashSet::new();
        for (i, card) in self.cards.iter().enumerate() {
            let folder = card.folder();
            let is_due = self.repos_at.get(&folder).is_none_or(|&at| {
                let old = self.now >= at + REPO_EVERY;
                let wrote = card.pty.as_ref().and_then(|p| p.last_output);
                let active = wrote.is_some_and(|wrote| wrote > at);
                if shown.contains(&i) {
                    active || old
                } else {
                    active && old
                }
            });
            if is_due {
                due.push(folder.clone());
            }
            folders.insert(folder);
        }
        due.sort();
        due.dedup();
        self.repos_at.retain(|folder, _| folders.contains(folder));
        self.repos.retain(|folder, _| folders.contains(folder));
        let now = self.now;
        self.repos_at
            .extend(due.iter().map(|folder| (folder.clone(), now)));
        due
    }

    /// Takes over the statuses a scan read; a folder that is in no
    /// repository any more loses its status, the others keep theirs.
    pub(crate) fn set_repos(&mut self, read: Vec<(PathBuf, Option<Status>)>) {
        self.repo_scan = false;
        for (folder, status) in read {
            match status {
                Some(status) => self.repos.insert(folder, status),
                None => self.repos.remove(&folder),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::app::AppEvent;
    use crate::app::model::tests::{sample, with_session};
    use crate::app::sessions::State;
    use crate::term::PtyEvent;

    #[test]
    fn a_folder_is_read_only_when_its_status_can_have_changed() {
        let mut m = sample(&["a", "b"]);
        let (a, _wa) = with_session(&mut m, "in a");
        m.select_project(&m.projects[1].path.clone());
        let (b, _wb) = with_session(&mut m, "in b");
        m.select_project(&m.projects[0].path.clone());
        let (in_a, in_b) = (m.projects[0].path.clone(), m.projects[1].path.clone());
        let write = |m: &mut Model, id| {
            m.update(AppEvent::Pty(PtyEvent::Output(id, b"x".to_vec())));
        };
        let t0 = m.now;
        assert_eq!(m.repos_due(), [in_a.clone(), in_b.clone()], "never read");
        assert!(m.repos_due().is_empty(), "nothing happened");
        write(&mut m, a);
        write(&mut m, b);
        m.now = Instant::now();
        assert_eq!(
            m.repos_due(),
            std::slice::from_ref(&in_a),
            "on screen and active"
        );
        m.now = t0 + REPO_EVERY * 2;
        assert_eq!(m.repos_due(), [in_a.clone(), in_b.clone()], "both are old");
        m.now += REPO_EVERY;
        m.cards[1].state = State::Stopped;
        assert_eq!(m.repos_due(), [in_a], "b is quiet and off screen");
        m.select_project(&in_b);
        assert_eq!(m.repos_due(), [in_b], "b came on screen");
    }

    #[test]
    fn a_partial_scan_keeps_the_other_folders_statuses() {
        let status = |branch: &str| Status::parse(&format!("# branch.head {branch}\n"));
        let mut m = sample(&["a"]);
        m.set_repos(vec![("/a".into(), status("x")), ("/b".into(), status("y"))]);
        m.set_repos(vec![("/a".into(), None)]);
        assert_eq!(m.repos.keys().collect::<Vec<_>>(), [Path::new("/b")]);
    }

    #[test]
    fn parses_branch_counts_and_changes_and_fits_the_label() {
        let dirty = "# branch.oid abc\n# branch.head i110-20261001-1600\n\
                     # branch.upstream origin/x\n# branch.ab +2 -1\n\
                     1 .M N... 100644 100644 100644 a b src/app.rs\n? new.txt\n";
        let cases = [
            (dirty, 40, "i110-20261001-1600 · 2 changed ↑2 ↓1"),
            (dirty, 30, "i110-202610… · 2 changed ↑2 ↓1"),
            ("# branch.head main\n", 40, "main · clean"),
            (
                "# branch.head (detached)\n? x\n",
                40,
                "detached · 1 changed",
            ),
            ("# branch.head a\u{1b}]0;x\u{7}b\n", 40, "ab · clean"),
        ];
        for (output, width, want) in cases {
            let status = Status::parse(output).unwrap();
            assert_eq!(status.label(width), want, "{output:?}");
        }
        assert_eq!(Status::parse("fatal: not a git repository\n"), None);
    }
}
