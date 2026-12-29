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

/// Where the journal of a project lives.
pub struct Place {
    pub path: PathBuf,
    /// In `fix`'s own directory under the user's cache directory, rather
    /// than in the project.
    pub private: bool,
}

/// `fix`'s directory in the user's cache directory, if there is one.
pub fn cache_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute());
    let cache = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else {
        var("XDG_CACHE_HOME").or_else(|| var("HOME").map(|h| h.join(".cache")))
    };
    cache.map(|dir| dir.join("detangle"))
}

/// Where the journal of the project at `root` lives: in the user's cache
/// directory, else in the project. Never somewhere another user can write
/// (`trusted_dir`, `trusted_file`): the journal says which files to write
/// on the next run.
pub fn location(root: &Path) -> Place {
    // The same place whatever the project holds at the moment: not in
    // node_modules, which an install replaces and which comes and goes.
    let root = &dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    match cache_dir() {
        Some(dir) => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            root.hash(&mut h);
            Place { path: dir.join(format!("fix-progress-{:016x}.jsonl", h.finish())), private: true }
        }
        None => Place { path: root.join(".detangle-fix-progress.jsonl"), private: false },
    }
}

/// What is wrong with the owner or the mode of something only the current
/// user should be able to write, if anything.
#[cfg(unix)]
fn not_mine(m: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` only reads the process's credentials; it cannot fail.
    let me = unsafe { libc::geteuid() };
    if m.uid() != me {
        return Some(format!("it belongs to another user (uid {})", m.uid()));
    }
    (m.mode() & 0o022 != 0).then(|| format!("other users can write to it (mode {:o})", m.mode() & 0o7777))
}

/// Makes the directory `fix` keeps its progress in, for the owner only, and
/// refuses one that someone else owns or can write to: they could put a
/// journal there, and a journal says which files to write. A symlink to a
/// directory is as good as what it points to.
///
/// Windows: no check. `%LOCALAPPDATA%` is inside the user's profile, which
/// other users can't write to unless its permissions were changed by hand.
pub fn trusted_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        let m = std::fs::metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
        if let Some(why) = not_mine(&m) {
            anyhow::bail!(
                "`detangle fix` keeps its progress in {}, but {why}, so what is in it can't be trusted.
                 Make the directory yours alone (`chmod go-w` on a directory you own), or set XDG_CACHE_HOME to one that is",
                dir.display()
            );
        }
    }
    Ok(())
}

/// Opens an existing journal for reading, refusing one that someone else
/// could have written: a symlink, a file of another user, or one others can
/// write to. Checked on the open file, so it can't be swapped in between.
fn open_trusted(path: &Path) -> Result<Option<std::fs::File>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let refuse = |why: &str| {
        anyhow::anyhow!(
            "{} is the progress of an interrupted `detangle fix` and says which files to write, but {why}, so it can't be trusted.
             Delete it and run `detangle fix` again",
            path.display()
        )
    };
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // What O_NOFOLLOW says about a symlink.
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::EMLINK) => return Err(refuse("it is a symbolic link")),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    #[cfg(unix)]
    {
        let m = file.metadata().with_context(|| format!("reading {}", path.display()))?;
        if !m.is_file() {
            return Err(refuse("it is not a regular file"));
        }
        if let Some(why) = not_mine(&m) {
            return Err(refuse(&why));
        }
    }
    let _ = refuse;
    Ok(Some(file))
}

/// A journalled path stays inside the project.
pub fn inside(path: &str) -> bool {
    use std::path::Component;
    !path.is_empty() && Path::new(path).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

pub fn load(path: &Path) -> Result<Option<Loaded>> {
    // Bytes, not a string: a write cut short can end inside a character.
    let Some(mut file) = open_trusted(path)? else { return Ok(None) };
    let mut bytes = vec![];
    std::io::Read::read_to_end(&mut file, &mut bytes).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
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
pub fn lock(place: &Place) -> Result<std::fs::File> {
    let journal = &place.path;
    if let Some(dir) = journal.parent() {
        if place.private {
            trusted_dir(dir)?;
        } else {
            // The project itself: who can write there can change the code
            // the checks run, journal or no journal.
            std::fs::create_dir_all(dir)?;
        }
    }
    let mut name = journal.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let path = journal.with_file_name(name);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(&path).with_context(|| format!("opening {}", path.display()))?;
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
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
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
        let before = location(&dir).path;
        std::fs::create_dir_all(dir.join("node_modules/.cache/detangle")).unwrap();
        assert_eq!(location(&dir).path, before);
        assert!(!before.starts_with(dir.join("node_modules")));
        // Holding the lock, a second one for the project is refused.
        let journal = Place { path: dir.join("lock-test/j.jsonl"), private: true };
        let held = lock(&journal).unwrap();
        assert!(lock(&journal).unwrap_err().to_string().contains("another `detangle fix`"));
        drop(held);
        lock(&journal).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A journal says which files to write: one that another user could
    /// have put there, or changed, is refused rather than followed.
    #[cfg(unix)]
    #[test]
    fn refuses_a_journal_or_a_directory_others_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let dir = std::env::temp_dir().join(format!("detangle-journal-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let place = Place { path: dir.join("cache/detangle/j.jsonl"), private: true };
        let own = place.path.parent().unwrap().to_path_buf();
        // The directory is made for the owner only, whatever the umask.
        drop(lock(&place).unwrap());
        assert_eq!(std::fs::metadata(&own).unwrap().permissions().mode() & 0o777, 0o700);
        let header = Header { version: 1, dry_run: false, only: vec![], checks: vec![] };
        drop(Journal::open(&place.path, &header, None).unwrap());
        assert!(load(&place.path).unwrap().is_some());

        // A directory others can write to.
        for open in [0o777, 0o770, 0o720] {
            mode(&own, open);
            let e = lock(&place).unwrap_err().to_string();
            assert!(e.contains("other users can write to it") && e.contains("can't be trusted"), "{e}");
        }
        mode(&own, 0o700);
        // Reached through a symlink, it is still the directory it is.
        let link = dir.join("link");
        std::os::unix::fs::symlink(&own, &link).unwrap();
        let through = Place { path: link.join("j.jsonl"), private: true };
        drop(lock(&through).unwrap());
        mode(&own, 0o777);
        assert!(lock(&through).is_err());
        mode(&own, 0o700);

        // A journal others can write to.
        mode(&place.path, 0o666);
        let e = load(&place.path).err().expect("refused").to_string();
        assert!(e.contains("other users can write to it") && e.contains("Delete it"), "{e}");
        mode(&place.path, 0o600);
        // A journal that is a symlink, even to a file of one's own.
        let real = own.join("real.jsonl");
        std::fs::rename(&place.path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &place.path).unwrap();
        let e = load(&place.path).err().expect("refused").to_string();
        assert!(e.contains("symbolic link"), "{e}");
        // And it is not written through either.
        assert!(Journal::open(&place.path, &header, Some(&Loaded::default())).is_err());
        // The project's own directory isn't held to that: only the file is.
        let shared = dir.join("project");
        std::fs::create_dir_all(&shared).unwrap();
        mode(&shared, 0o777);
        let inside = Place { path: shared.join("j.jsonl"), private: false };
        drop(lock(&inside).unwrap());
        mode(&shared, 0o755);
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
