// The messages of commits in the encoding of `i18n.commitEncoding`: git records it in the commit
// and converts what it shows, but takes a message, and writes the ones it prepares, as they are.

use std::path::Path;

use encoding_rs::{Encoding, UTF_8};

use super::{git_bytes, git_output, text_from_git};

fn commit_encoding(path: &Path) -> Option<String> {
    let name = git_output(path, &["config", "--get", "i18n.commitEncoding"]).ok()?;
    Some(name.trim().to_string()).filter(|name| !name.is_empty())
}

// `message` as `git commit` in the repository at `path` takes it; the error names what can't be
// written, as git would record a wrong character without a word.
pub(super) fn encode_message(path: &Path, message: &str) -> Result<Vec<u8>, String> {
    match commit_encoding(path) {
        // the same in every encoding git can use
        Some(name) if !message.is_ascii() => encode(message, &name),
        _ => Ok(git_bytes(message).into_owned()),
    }
}

// A message git prepared, or the template of the config: UTF-8 where it reads as it, like a name
// of a branch git put in it, else in the encoding of the commits.
pub(super) fn decode_message(path: &Path, bytes: &[u8]) -> String {
    let decoded = || {
        let encoding = Encoding::for_label(commit_encoding(path)?.as_bytes())?;
        encoding.decode_without_bom_handling_and_without_replacement(bytes)
    };
    match std::str::from_utf8(bytes) {
        Ok(_) => text_from_git(bytes),
        Err(_) => decoded().map_or_else(|| text_from_git(bytes), |text| text.into_owned()),
    }
}

fn encode(message: &str, name: &str) -> Result<Vec<u8>, String> {
    let label = name.to_ascii_lowercase();
    let encoding = Encoding::for_label(label.as_bytes())
        // not UTF-16, which commits can't be in, nor ASCII, read as Windows-1252 by the crate
        .filter(|e| e.output_encoding() == *e && !label.contains("ascii"))
        .ok_or_else(|| format!("Can't write the message in {name} (i18n.commitEncoding)"))?;
    if encoding == UTF_8 {
        return Ok(git_bytes(message).into_owned());
    }
    // the crate reads latin1 and the like as the Windows encodings extending them, with characters
    // git's have no place for, like €
    let is_extended = encoding.name().starts_with("windows-")
        && !["125", "874"].iter().any(|page| label.contains(page));
    let encoded = |text: &str| {
        let (bytes, _, unmappable) = encoding.encode(text);
        let extra = is_extended && bytes.iter().any(|b| (0x80..=0x9F).contains(b));
        (!unmappable && !extra).then(|| bytes.into_owned())
    };
    encoded(message).ok_or_else(|| {
        let missing = message.chars().find(|c| encoded(&c.to_string()).is_none());
        let missing = missing.map(String::from).unwrap_or_default();
        format!("{name} (i18n.commitEncoding) has no “{missing}”, take it out of the message")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        git::{run_task, GitCommand, GitTask, Repository},
        test_support::git::{git, GitRepository},
    };

    fn commit(path: &Path, message: &str) -> Result<(), String> {
        let task = GitTask {
            commands: vec![GitCommand::Commit.args(["--quiet", "--allow-empty", "--file=-"])],
            input: Some(message.into()),
            ..Default::default()
        };
        run_task(path, &task)
    }

    // git reads the message back as it was typed, in each encoding; one it can't be written in
    // makes no commit.
    #[test]
    fn test_commit_in_the_encoding_of_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        repo.commit("init", "2024-01-01");
        let shown = || git(path, &["log", "-1", "--encoding=UTF-8", "--format=%B"]);
        for (encoding, message) in [
            ("latin1", "naïve café"),
            ("ISO-8859-1", "naïve"),
            ("ISO-8859-2", "żółw"),
            ("ISO-8859-15", "5 €"),
            ("windows-1252", "5 €"),
            ("KOI8-R", "привет"),
            ("Shift_JIS", "日本語"),
            ("EUC-KR", "한국어"),
            ("GBK", "中文"),
            ("utf8", "naïve 😀"),
        ] {
            git(path, &["config", "i18n.commitEncoding", encoding]);
            commit(path, message).unwrap();
            assert_eq!(shown().trim(), message, "{encoding}");
        }
        git(path, &["config", "i18n.commitEncoding", "latin1"]);
        commit(path, "é").unwrap();
        let bytes = super::super::git_output_bytes(path, &["cat-file", "commit", "HEAD"]).unwrap();
        assert!(bytes.ends_with(b"\n\n\xe9\n"), "{bytes:?}");
        for (encoding, message, said) in [
            ("latin1", "5 €", "€"),
            ("latin1", "naïve 😀", "😀"),
            ("US-ASCII", "é", "US-ASCII"),
            ("UTF-16", "é", "UTF-16"),
            ("bogus", "é", "bogus"),
        ] {
            git(path, &["config", "i18n.commitEncoding", encoding]);
            let err = commit(path, message).unwrap_err();
            assert!(err.contains(said), "{err}");
            assert_eq!(shown().trim(), "é");
        }
        // what every encoding has is committed in any
        commit(path, "plain").unwrap();
        assert_eq!(shown().trim(), "plain");
    }

    // The messages git prepares, and the template, are in the encoding too; a prepared one was
    // left out of the message box.
    #[test]
    fn test_prepared_messages_in_the_encoding_of_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a"), "a\n").unwrap();
        repo.add(&["a"]);
        repo.commit("init", "2024-01-01");
        std::fs::write(path.join("a"), "b\n").unwrap();
        repo.add(&["a"]);
        git(path, &["config", "i18n.commitEncoding", "latin1"]);
        commit(path, "café").unwrap();
        std::fs::write(path.join("tpl"), b"Pourquoi \xe9: \n").unwrap();
        git(path, &["config", "commit.template", "tpl"]);

        git(path, &["revert", "--no-commit", "HEAD"]);
        let repository = Repository::load(path, Default::default(), None).unwrap();
        let prepared = repository.prepared_message().unwrap();
        assert!(prepared.starts_with("Revert \"café\""), "{prepared}");
        let template = repository.commit_template().unwrap();
        assert_eq!(template.message, "Pourquoi é: \n");
        // git's own bytes for a branch's name, whatever the encoding
        assert_eq!(decode_message(path, "é".as_bytes()), "é");
    }

    // A stash is kept as UTF-8, as `git stash list` shows its message without converting it.
    #[test]
    fn test_stash_message_reads_the_same_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = GitRepository::new(path);
        repo.init();
        std::fs::write(path.join("a"), "a\n").unwrap();
        repo.add(&["a"]);
        repo.commit("init", "2024-01-01");
        std::fs::write(path.join("a"), "b\n").unwrap();
        git(path, &["config", "i18n.commitEncoding", "latin1"]);
        let args = ["push", "--quiet", "-m", "été"];
        let task = GitTask::new(GitCommand::Stash, &args, String::new(), String::new());
        run_task(path, &task).unwrap();
        let shown = git(
            path,
            &["stash", "list", "--encoding=UTF-8", "--format=%gs|%s"],
        );
        let (listed, subject) = shown.trim().split_once('|').unwrap();
        assert!(listed.ends_with(": été") && listed == subject, "{shown}");
    }
}
