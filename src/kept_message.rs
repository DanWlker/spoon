// The commit message typed and not committed, kept over quitting: in the state directory, as the
// files in `.git` aren't spoon's to write.

use std::{
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
};

// A folder for each repository, named by its path, holds the message.
const FOLDER: &str = "commit-messages";
const FILE: &str = "COMMIT_MESSAGE";

fn file(state_dir: &Path, repository: &Path) -> PathBuf {
    let names = repository.components().filter_map(|part| match part {
        Component::Normal(name) => Some(OsString::from(name)),
        _ => None,
    });
    let mut file = state_dir.join(FOLDER);
    file.extend(names);
    file.join(FILE)
}

pub fn read(state_dir: &Path, repository: &Path) -> Option<String> {
    fs::read_to_string(file(state_dir, repository)).ok()
}

// Keeps `message` in place of the one kept before; none forgets that one.
pub fn keep(state_dir: &Path, repository: &Path, message: Option<&str>) -> io::Result<()> {
    let file = file(state_dir, repository);
    let result = match message {
        Some(message) => fs::create_dir_all(file.parent().expect("in a folder"))
            .and_then(|()| fs::write(&file, message)),
        None => match fs::remove_file(&file) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        },
    };
    result.map_err(|err| {
        let action = message.map_or("forget", |_| "keep");
        let why = format!("Failed to {action} the commit message in {file:?}: {err}");
        io::Error::new(err.kind(), why)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_keep_a_message_for_each_repository() {
        let dir = tempfile::tempdir().unwrap();
        let (state, a, nested) = (dir.path(), Path::new("/x/a"), Path::new("/x/a/b"));
        // none kept yet, not even the folder
        keep(state, a, None).unwrap();
        assert_eq!(fs::read_dir(state).unwrap().count(), 0);
        keep(state, a, Some("one\n\ntwo")).unwrap();
        keep(state, nested, Some("other")).unwrap();
        assert_eq!(read(state, a).as_deref(), Some("one\n\ntwo"));
        keep(state, a, None).unwrap();
        assert_eq!(read(state, a), None);
        assert_eq!(read(state, nested).as_deref(), Some("other"));
        // a file in the way
        let blocked = state.join("file");
        fs::write(&blocked, "").unwrap();
        let err = keep(&blocked, a, Some("one")).unwrap_err();
        assert!(err.to_string().contains("keep the commit message"), "{err}");
    }
}
