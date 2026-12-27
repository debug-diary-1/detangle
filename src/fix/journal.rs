//! The progress of a `detangle fix` run, written as it goes so that a run
//! that is interrupted (killed, timed out, the machine went away) continues
//! where it stopped instead of starting over.
//!
//! One JSON object per line, appended: what each touched file held before,
//! every change that passed the graph test, every rejection, and how many
//! of the changes the project's checks have passed with. A file's original
//! contents are recorded before it is first written, so whatever state the
//! tree was left in, it can be put back.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Header {
    pub version: u32,
    /// A dry run journals only to put the files back if it is interrupted.
    #[serde(default)]
    pub dry_run: bool,
    pub only: Vec<String>,
    /// The check commands, in order.
    pub checks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rewrite {
    pub kind: String,
    pub key: String,
    pub summary: String,
    /// Paths relative to the root; `None` deletes.
    pub writes: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rejection {
    pub kind: String,
    pub summary: String,
    pub files: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Event {
    Header(Header),
    /// A file as it was before `fix` touched it.
    Original { path: String, contents: Option<String> },
    /// Contents about to be written, by hash: lets a later run tell its own
    /// writes from someone else's edits.
    Trying { files: Vec<(String, Option<u64>)> },
    Applied(Rewrite),
    Rejected { key: String, shown: Option<Rejection> },
    /// The first `n` applied changes pass the checks together.
    Good { n: usize },
    /// The first `n` applied changes fail a check.
    Bad { n: usize, check: String, tail: String },
    /// Applied changes from `len` on were undone.
    Truncated { len: usize },
    /// The checks passed on the untouched tree, each in this many ms.
    Baseline { ms: Vec<u64> },
}

pub fn hash(contents: Option<&str>) -> Option<u64> {
    contents.map(|c| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        c.hash(&mut h);
        h.finish()
    })
}

/// What an interrupted run left behind.
#[derive(Default)]
pub struct Loaded {
    pub header: Option<Header>,
    pub originals: Vec<(String, Option<String>)>,
    /// Every content `fix` wrote or meant to write, per file.
    pub written: HashMap<String, HashSet<Option<u64>>>,
    pub applied: Vec<Rewrite>,
    pub rejected: Vec<(String, Option<Rejection>)>,
    pub good: usize,
    pub bad: Option<(usize, String, String)>,
    pub baseline: Option<Vec<u64>>,
}

pub struct Journal {
    path: PathBuf,
    file: std::fs::File,
    recorded: HashSet<String>,
}

/// Where the journal of the project at `root` lives: in the user's cache
/// directory, else in the project. Never somewhere another user can write:
/// the journal says which files to write on the next run.
pub fn location(root: &Path) -> PathBuf {
    // The same place whatever the project holds at the moment: not in
    // node_modules, which an install replaces and which comes and goes.
    let root = &dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute());
    let cache = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else {
        var("XDG_CACHE_HOME").or_else(|| var("HOME").map(|h| h.join(".cache")))
    };
    match cache {
        Some(dir) => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            root.hash(&mut h);
            dir.join("detangle").join(format!("fix-progress-{:016x}.jsonl", h.finish()))
        }
        None => root.join(".detangle-fix-progress.jsonl"),
    }
}

/// A journalled path stays inside the project.
pub fn inside(path: &str) -> bool {
    use std::path::Component;
    !path.is_empty() && Path::new(path).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

pub fn load(path: &Path) -> Result<Option<Loaded>> {
    // Bytes, not a string: a write cut short can end inside a character.
    let text = match std::fs::read(path) {
        Ok(t) => String::from_utf8_lossy(&t).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut l = Loaded::default();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // A run killed mid-write leaves a torn line: what it described
        // hadn't happened yet.
        let Ok(e) = serde_json::from_str::<Event>(line) else { continue };
        match e {
            Event::Header(h) => l.header = Some(h),
            Event::Original { path, contents } => {
                l.written.entry(path.clone()).or_default().insert(hash(contents.as_deref()));
                l.originals.push((path, contents));
            }
            Event::Trying { files } => {
                for (p, h) in files {
                    l.written.entry(p).or_default().insert(h);
                }
            }
            Event::Applied(r) => l.applied.push(r),
            Event::Rejected { key, shown } => l.rejected.push((key, shown)),
            Event::Good { n } => {
                l.good = n;
                if l.bad.as_ref().is_some_and(|b| b.0 <= n) {
                    l.bad = None;
                }
            }
            Event::Bad { n, check, tail } => l.bad = Some((n, check, tail)),
            Event::Truncated { len } => {
                l.applied.truncate(len);
                l.good = l.good.min(len);
                l.bad = None;
            }
            Event::Baseline { ms } => l.baseline = Some(ms),
        }
    }
    Ok(l.header.is_some().then_some(l))
}

/// Holds the project for one run: a lock on a file beside the journal,
/// which the system releases when the run ends, however it ends.
pub fn lock(journal: &Path) -> Result<std::fs::File> {
    if let Some(dir) = journal.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = journal.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let path = journal.with_file_name(name);
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!("another `detangle fix` is running on this project; wait for it to finish"),
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

impl Journal {
    /// Opens the journal for appending; a new one starts with `header`.
    pub fn open(path: &Path, header: &Header, resumed: Option<&Loaded>) -> Result<Journal> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if resumed.is_none() {
            // Whatever is there has no header a run could continue from (one
            // cut short, say): the new journal starts clean. Removed rather
            // than cut to nothing, which a file open for appending refuses
            // on Windows.
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("removing {}", path.display())),
                _ => {}
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true).truncate(false);
        // It holds source: for the owner only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path).with_context(|| format!("opening {}", path.display()))?;
        // One that was already there too.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let mut j = Journal { path: path.to_path_buf(), file, recorded: HashSet::new() };
        match resumed {
            Some(l) => {
                j.recorded = l.originals.iter().map(|(p, _)| p.clone()).collect();
                // Ends a torn last line, if there is one.
                if std::fs::read(path).is_ok_and(|b| b.last().is_some_and(|c| *c != b'\n')) {
                    j.file.write_all(b"\n")?;
                }
            }
            None => j.append(&Event::Header(header.clone()))?,
        }
        Ok(j)
    }

    fn append(&mut self, e: &Event) -> Result<()> {
        let mut line = serde_json::to_string(e)?;
        line.push('\n');
        self.file.write_all(line.as_bytes()).with_context(|| format!("writing {}", self.path.display()))?;
        self.file.flush()?;
        Ok(())
    }

    /// Call before writing `files` (relative path, new contents, and a way to
    /// read what is there now).
    pub fn trying(&mut self, files: &[(String, Option<&str>)], current: impl Fn(&str) -> Option<String>) -> Result<()> {
        for (p, _) in files {
            if self.recorded.insert(p.clone()) {
                let contents = current(p);
                self.append(&Event::Original { path: p.clone(), contents })?;
            }
        }
        self.append(&Event::Trying { files: files.iter().map(|(p, c)| (p.clone(), hash(*c))).collect() })
    }

    pub fn applied(&mut self, r: Rewrite) -> Result<()> {
        self.append(&Event::Applied(r))
    }

    pub fn rejected(&mut self, key: &str, shown: Option<Rejection>) -> Result<()> {
        self.append(&Event::Rejected { key: key.to_string(), shown })
    }

    pub fn good(&mut self, n: usize) -> Result<()> {
        self.append(&Event::Good { n })
    }

    pub fn bad(&mut self, n: usize, check: &str, tail: &str) -> Result<()> {
        self.append(&Event::Bad { n, check: check.to_string(), tail: tail.to_string() })
    }

    pub fn truncated(&mut self, len: usize) -> Result<()> {
        self.append(&Event::Truncated { len })
    }

    pub fn baseline(&mut self, ms: Vec<u64>) -> Result<()> {
        self.append(&Event::Baseline { ms })
    }

    /// The run is over and the tree is in its final state.
    pub fn finish(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_journal_is_in_one_place_whether_or_not_packages_are_installed() {
        let dir = std::env::temp_dir().join(format!("detangle-journal-place-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let before = location(&dir);
        std::fs::create_dir_all(dir.join("node_modules/.cache/detangle")).unwrap();
        assert_eq!(location(&dir), before);
        assert!(!before.starts_with(dir.join("node_modules")));
        // Holding the lock, a second one for the project is refused.
        let journal = dir.join("lock-test/j.jsonl");
        let held = lock(&journal).unwrap();
        assert!(lock(&journal).unwrap_err().to_string().contains("another `detangle fix`"));
        drop(held);
        lock(&journal).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn starts_clean_over_a_header_cut_short() {
        let dir = std::env::temp_dir().join(format!("detangle-journal-header-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("j.jsonl");
        std::fs::write(&path, "{\"header\":{\"version\":1,\"dry").unwrap();
        assert!(load(&path).unwrap().is_none());
        let header = Header { version: 1, dry_run: false, only: vec![], checks: vec!["t".into()] };
        let mut j = Journal::open(&path, &header, None).unwrap();
        j.trying(&[("a.ts".into(), Some("new"))], |_| Some("old".into())).unwrap();
        drop(j);
        let l = load(&path).unwrap().expect("a header that reads");
        assert_eq!(l.originals, vec![("a.ts".to_string(), Some("old".to_string()))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_past_a_record_cut_short_even_inside_a_character() {
        let dir = std::env::temp_dir().join(format!("detangle-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("j.jsonl");
        let header = Header { version: 1, dry_run: false, only: vec![], checks: vec!["t".into()] };
        let mut j = Journal::open(&path, &header, None).unwrap();
        j.trying(&[("a.ts".into(), Some("é"))], |_| Some("old".into())).unwrap();
        drop(j);
        // A record that stops in the middle of `é`.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"original\":{\"path\":\"b.ts\",\"contents\":\"\xc3");
        std::fs::write(&path, &bytes).unwrap();
        let l = load(&path).unwrap().unwrap();
        assert_eq!(l.originals, vec![("a.ts".to_string(), Some("old".to_string()))]);
        // Continuing appends after it, and the next load still reads everything.
        let mut j = Journal::open(&path, &header, Some(&l)).unwrap();
        j.good(1).unwrap();
        drop(j);
        let l = load(&path).unwrap().unwrap();
        assert_eq!((l.originals.len(), l.good), (1, 1));
        assert!(inside("src/a.ts") && !inside("/etc/passwd") && !inside("../a.ts") && !inside(""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
