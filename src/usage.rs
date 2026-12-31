// How often each action was run, by the sentence the keys list has for it, for the list to put the
// most used first: in a file of the state directory, for every repository together.

use std::{fs, io, path::Path};

use rustc_hash::FxHashMap;

const FILE: &str = "action-counts";

// shortcut: never forgets, so habits that changed take a while to show; halve the counts once they
// grow big if that bothers
#[derive(Debug, Default)]
pub struct Usage {
    // of the runs of the app before this one
    before: FxHashMap<String, usize>,
    // since it started
    now: FxHashMap<String, usize>,
}

impl Usage {
    pub fn read(state_dir: Option<&Path>) -> Self {
        Usage {
            before: state_dir.map(read_counts).unwrap_or_default(),
            now: FxHashMap::default(),
        }
    }

    pub fn count(&mut self, action: &str) {
        *self.now.entry(action.into()).or_default() += 1;
    }

    pub fn of(&self, action: &str) -> usize {
        let of = |counts: &FxHashMap<String, usize>| counts.get(action).copied().unwrap_or(0);
        of(&self.before).saturating_add(of(&self.now))
    }

    // Adds those since the app started to the file, as another app may have meanwhile.
    pub fn keep(&self, state_dir: &Path) -> io::Result<()> {
        if self.now.is_empty() {
            return Ok(());
        }
        let mut counts = read_counts(state_dir);
        for (action, count) in &self.now {
            let kept = counts.entry(action.clone()).or_default();
            *kept = kept.saturating_add(*count);
        }
        let mut lines: Vec<String> = (counts.iter())
            .map(|(action, count)| format!("{count}\t{action}\n"))
            .collect();
        lines.sort();
        let file = state_dir.join(FILE);
        fs::create_dir_all(state_dir)
            .and_then(|()| fs::write(&file, lines.concat()))
            .map_err(|err| {
                let why = format!("Failed to keep how often actions run in {file:?}: {err}");
                io::Error::new(err.kind(), why)
            })
    }
}

// Those in the file; without one, or a line that isn't one of a count, none.
fn read_counts(state_dir: &Path) -> FxHashMap<String, usize> {
    fs::read_to_string(state_dir.join(FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(count, action)| Some((action.to_string(), count.parse().ok()?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_counts_add_up_over_runs_and_apps() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("spoon");
        // nothing run, nothing written
        Usage::read(Some(&state)).keep(&state).unwrap();
        assert!(!state.exists());
        // two apps open at once
        let [mut a, mut b] = [(); 2].map(|()| Usage::read(Some(&state)));
        a.count("Push");
        a.count("Push");
        b.count("Push");
        b.count("Pull");
        assert_eq!(a.of("Push"), 2);
        a.keep(&state).unwrap();
        b.keep(&state).unwrap();
        let mut file = fs::read_to_string(state.join(FILE)).unwrap();
        file += "not a count\nmany\tFetch\n";
        fs::write(state.join(FILE), file).unwrap();
        let read = Usage::read(Some(&state));
        let counts = ["Push", "Pull", "Fetch"].map(|action| read.of(action));
        assert_eq!(counts, [3, 1, 0]);
    }
}
