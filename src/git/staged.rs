// What is staged that is likely a mistake to commit.

use std::path::Path;

use super::{git_output_bytes_until, task::objects_named, text_from_git, GITLINK};
use crate::background::Cancel;

// A file bigger than this is warned about, as GitHub does; from 100 MB on it refuses it.
const LARGE_FILE: u64 = 50 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StagedRisks {
    // the files with conflict markers left in their changes
    pub markers: Vec<String>,
    // the files big enough to be a mistake, with their sizes
    pub large: Vec<(String, u64)>,
}

impl StagedRisks {
    // Of what is staged compared to `base`, HEAD when None. Nothing git can't tell is a risk.
    pub fn of(path: &Path, base: Option<&str>, cancel: &Cancel) -> Self {
        StagedRisks {
            markers: marked(path, base, cancel),
            large: large(path, base, cancel),
        }
    }

    pub fn warnings(&self) -> Vec<String> {
        let markers = self.markers.first().map(|first| {
            let more = and_more(self.markers.len());
            format!("Conflict markers are left in {first}{more}.")
        });
        let large = self.large.first().map(|(first, size)| {
            let (more, size) = (and_more(self.large.len()), size / 1024 / 1024);
            format!("{first} ({size} MB){more} stays in the history once committed.")
        });
        markers.into_iter().chain(large).collect()
    }
}

fn and_more(count: usize) -> String {
    match count {
        0 | 1 => String::new(),
        n => format!(" and {} more", n - 1),
    }
}

// The files whose staged changes have a marker, and which still have one: not a conflict committed
// before being resolved now, nor a file with one in it already, like a test's, changed elsewhere.
// shortcut: markers of git's own length only, read conflict-marker-size when one is missed
fn marked(path: &Path, base: Option<&str>, cancel: &Cancel) -> Vec<String> {
    const MARKER: &str = "^(<<<<<<<|>>>>>>>) ";
    let changed = format!("-G{MARKER}");
    let args = [
        "diff",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--diff-filter=d",
        "--name-only",
        "-z",
        &changed,
    ];
    let changed = names(path, &[&args[..], base.as_slice()].concat(), cancel);
    if changed.is_empty() {
        return vec![];
    }
    // literal, a name can look like a pattern
    let mut args = vec!["--literal-pathspecs", "grep", "--cached", "-I", "-l", "-z"];
    args.extend(["--no-color", "--full-name", "-E", "-e", MARKER, "--"]);
    args.extend(changed.iter().map(String::as_str));
    names(path, &args, cancel)
}

fn names(path: &Path, args: &[&str], cancel: &Cancel) -> Vec<String> {
    let out = git_output_bytes_until(path, args, cancel).unwrap_or_default();
    let out = text_from_git(&out);
    out.split_terminator('\0').map(String::from).collect()
}

fn large(path: &Path, base: Option<&str>, cancel: &Cancel) -> Vec<(String, u64)> {
    let args = [
        "diff",
        "--cached",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "--diff-filter=d",
        "-z",
    ];
    let fields = names(path, &[&args[..], base.as_slice()].concat(), cancel);
    // ":<old mode> <mode> <old object> <object> <status>", then the path
    let files: Vec<(&str, &str)> = fields
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|[entry, path]| {
            let mut entry = entry.split(' ').skip(1);
            let (mode, object) = (entry.next()?, entry.nth(1)?);
            (mode != GITLINK).then_some((path.as_str(), object))
        })
        .collect();
    let objects: Vec<&str> = files.iter().map(|(_, object)| *object).collect();
    let sizes = objects_named(path, &objects, "%(objectsize)");
    files
        .iter()
        .zip(sizes)
        .filter_map(|((path, _), size)| Some((path.to_string(), size.parse().ok()?)))
        .filter(|(_, size)| *size > LARGE_FILE)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::git::{git, GitRepository};

    #[test]
    fn test_risks_of_what_is_staged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        // its colors would be in the names
        git(path, &["config", "color.ui", "always"]);
        let write = |file: &str, text: &str| std::fs::write(path.join(file), text).unwrap();
        let conflict = "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> feat\n";
        // in them before: one is resolved, the other changed elsewhere
        write("resolved", conflict);
        write("test", &format!("top\n1\n2\n3\n4\n{conflict}"));
        repo.add(&["."]);
        repo.commit("first", "2024-01-01");
        write("resolved", "a\n");
        write("test", &format!("changed\n1\n2\n3\n4\n{conflict}"));
        write("a [b]*", conflict);
        write("shift", "a <<<<<<< b\n");
        // sparse, so it takes no room
        let big = std::fs::File::create(path.join("big")).unwrap();
        big.set_len(LARGE_FILE + 1).unwrap();
        repo.add(&["."]);
        write("unstaged", conflict);
        let risks = StagedRisks::of(path, None, &Cancel::default());
        assert_eq!(risks.markers, ["a [b]*"]);
        assert_eq!(risks.large, [("big".to_string(), LARGE_FILE + 1)]);
        assert_eq!(
            risks.warnings(),
            [
                "Conflict markers are left in a [b]*.",
                "big (50 MB) stays in the history once committed.",
            ]
        );
        // amending, what the last commit has is committed too
        repo.commit("second", "2024-01-02");
        let of = |base| StagedRisks::of(path, base, &Cancel::default());
        assert_eq!(of(None), StagedRisks::default());
        assert_eq!(of(Some("HEAD^")), risks);
        // before the first commit
        git(path, &["checkout", "-q", "--orphan", "new"]);
        assert_eq!(of(None).large.len(), 1);
    }
}
