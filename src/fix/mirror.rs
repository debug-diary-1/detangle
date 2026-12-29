//! A private copy of a project for `detangle fix --dry-run` to plan in, so
//! that a dry run never writes to the project itself.
//!
//! The copy holds the whole repository the project is in (up to the
//! directory with `.git`; the project root when there is none), so what the
//! project reads above its root (a base tsconfig, a workspace's hoisted
//! packages, ignore files) is there too. Files are hard links where the
//! file system allows it and copies otherwise; `fix` replaces a file it
//! rewrites rather than writing into it, so a link never changes the
//! original. Installed packages are not copied: each entry of a
//! `node_modules` directory is a link to the original, and a link to a
//! workspace package points at that package's copy.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

/// Above this size a file that can't be hard-linked and doesn't look like
/// code is copied as an empty file: only its being there can matter.
const COPY_WHOLE: u64 = 1 << 20;

const CODE: &[&str] = &[
    "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "json", "jsonc", "json5", "vue", "svelte", "astro", "mdx", "md", "toml", "yaml", "yml",
    "css", "scss", "sass", "less", "html", "graphql", "gql",
];

/// More files and directories than this is not a project to copy for a
/// look (a home directory under version control, say).
const MOST: usize = 500_000;

pub struct Mirror {
    /// The directory made for this copy; removed when the mirror is dropped.
    dir: PathBuf,
    /// What was copied, and where to.
    base: PathBuf,
    copy: PathBuf,
}

impl Mirror {
    /// Copies the repository around `root` (a canonical path) into a new
    /// directory under `parent`.
    pub fn of(root: &Path, parent: &Path) -> Result<Mirror> {
        let base = root.ancestors().find(|d| d.join(".git").exists()).unwrap_or(root).to_path_buf();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            // It holds source: for the owner only.
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let dir = (0u32..)
            .find_map(|n| {
                let dir = parent.join(format!("dry-run-{}-{n}", std::process::id()));
                match builder.create(&dir) {
                    Ok(()) => Some(Ok(dir)),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => None,
                    Err(e) => Some(Err(e)),
                }
            })
            .expect("an unbounded range")
            .with_context(|| format!("making a directory for the dry run in {}", parent.display()))?;
        // Canonical, like every path the scan hands out.
        let dir = dunce::canonicalize(&dir).unwrap_or(dir);
        let copy = dir.join(base.file_name().unwrap_or_else(|| "project".as_ref()));
        let mirror = Mirror { dir, base, copy };
        mirror.tree(&mirror.base, &mirror.copy, false, &mut 0).with_context(|| format!("copying {} for the dry run", mirror.base.display()))?;
        Ok(mirror)
    }

    /// Where `path` of the original is in the copy (itself, outside of what was copied).
    pub fn map(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.base) {
            Ok(rel) => self.copy.join(rel),
            Err(_) => path.to_path_buf(),
        }
    }

    /// What was copied, and where its copy is.
    pub fn moved(&self) -> (PathBuf, PathBuf) {
        (self.base.clone(), self.copy.clone())
    }

    /// `text` with paths in the copy written as the originals.
    pub fn unmap(&self, text: &str) -> String {
        text.replace(&*self.copy.to_string_lossy(), &self.base.to_string_lossy())
    }

    /// `packages`: `src` holds installed packages (`node_modules`, or a
    /// scope directory in it).
    fn tree(&self, src: &Path, dst: &Path, packages: bool, made: &mut usize) -> Result<()> {
        std::fs::create_dir(dst).with_context(|| format!("creating {}", dst.display()))?;
        for entry in std::fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
            let entry = entry?;
            *made += 1;
            if *made > MOST {
                anyhow::bail!("more than {MOST} files and directories: too many to copy for a dry run");
            }
            let (name, kind) = (entry.file_name(), entry.file_type()?);
            let (s, d) = (entry.path(), dst.join(&name));
            if s == self.dir {
                // The cache directory is inside the repository: the copy
                // is not part of what it copies.
                continue;
            }
            if kind.is_symlink() {
                // To the same place, or to its copy; one that leads nowhere is left out.
                if let Ok(target) = dunce::canonicalize(&s) {
                    let inside = target.strip_prefix(&self.base).is_ok_and(|rel| rel.components().all(|c| c != Component::Normal("node_modules".as_ref())));
                    let to = if inside { self.map(&target) } else { target.clone() };
                    link(&to, &d, target.is_dir())?;
                }
            } else if kind.is_dir() {
                if packages && name.to_string_lossy().starts_with('@') {
                    self.tree(&s, &d, true, made)?;
                } else if packages {
                    // The scan's cache of the original is not this copy's to write.
                    if name != ".cache" {
                        link(&s, &d, true)?;
                    }
                } else if name == ".git" {
                    // Only its being there matters: it makes ignore files apply.
                    std::fs::create_dir(&d)?;
                } else {
                    self.tree(&s, &d, name == "node_modules", made)?;
                }
            } else if kind.is_file() {
                file(&s, &d)?;
            }
        }
        Ok(())
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        // Links are removed, not followed.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn file(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    let code = src.extension().and_then(|e| e.to_str()).is_some_and(|e| CODE.contains(&e.to_ascii_lowercase().as_str()));
    if !code && std::fs::metadata(src).is_ok_and(|m| m.len() > COPY_WHOLE) {
        std::fs::write(dst, "").with_context(|| format!("writing {}", dst.display()))?;
        return Ok(());
    }
    std::fs::copy(src, dst).with_context(|| format!("copying {}", src.display()))?;
    Ok(())
}

#[cfg(unix)]
fn link(to: &Path, at: &Path, _dir: bool) -> Result<()> {
    std::os::unix::fs::symlink(to, at).with_context(|| format!("linking {}", at.display()))
}

/// Windows lets only some users make symbolic links. A directory gets a
/// junction then, which anyone may make; a file is linked or copied.
#[cfg(windows)]
fn link(to: &Path, at: &Path, dir: bool) -> Result<()> {
    if dir {
        if std::os::windows::fs::symlink_dir(to, at).is_ok() {
            return Ok(());
        }
        return junction(to, at).with_context(|| format!("linking {} to {} for the dry run", at.display(), to.display()));
    }
    if std::os::windows::fs::symlink_file(to, at).is_ok() {
        return Ok(());
    }
    file(to, at)
}

/// Makes the directory `at` a junction to the directory `to`, an absolute
/// path on a local drive. Asked of the file system itself: no command
/// line, which a directory's name could be written to break out of.
#[cfg(windows)]
fn junction(to: &Path, at: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut std::ffi::c_void,
            code: u32,
            input: *const std::ffi::c_void,
            input_len: u32,
            output: *mut std::ffi::c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    /// The most a reparse point holds.
    const MOST_BYTES: usize = 16 * 1024;

    let invalid = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, what.to_string());
    let shown: Vec<u16> = to.as_os_str().encode_wide().collect();
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    let shown = shown.strip_prefix(verbatim.as_slice()).unwrap_or(&shown);
    // A drive's path, `C:\…`: a junction can't lead to another machine.
    if shown.len() < 3 || shown[1] != u16::from(b':') || shown[2] != u16::from(b'\\') {
        return Err(invalid("not a path on a local drive"));
    }
    // The name the system follows, and the one it shows.
    let target: Vec<u16> = r"\??\".encode_utf16().chain(shown.iter().copied()).collect();
    let (target_bytes, shown_bytes) = (target.len() * 2, shown.len() * 2);
    // Both names, each closed with a NUL, after their four offsets and lengths.
    let data_len = 8 + target_bytes + 2 + shown_bytes + 2;
    if 8 + data_len > MOST_BYTES {
        return Err(invalid("the path is too long for a junction"));
    }
    let mut buffer: Vec<u8> = Vec::with_capacity(8 + data_len);
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buffer.extend((data_len as u16).to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend((target_bytes as u16).to_le_bytes());
    buffer.extend((target_bytes as u16 + 2).to_le_bytes());
    buffer.extend((shown_bytes as u16).to_le_bytes());
    for unit in target.iter().chain(&[0]).chain(shown).chain(&[0]) {
        buffer.extend(unit.to_le_bytes());
    }

    std::fs::create_dir(at)?;
    let set = (|| {
        let dir = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(at)?;
        let mut returned = 0u32;
        // SAFETY: `dir` is an open handle for the length of the call, and
        // `buffer` is `buffer.len()` readable bytes; nothing is written
        // back but `returned`, which outlives the call.
        let ok = unsafe {
            DeviceIoControl(
                dir.as_raw_handle().cast(),
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr().cast(),
                buffer.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    })();
    if set.is_err() {
        let _ = std::fs::remove_dir(at);
    }
    set
}

/// A directory this module made for a copy: `dry-run-<pid>-<n>`.
fn ours(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix("dry-run-").and_then(|rest| rest.split_once('-')).is_some_and(|(pid, n)| digits(pid) && digits(n))
}

/// Removes what dry runs that were killed left in `parent`, a day later.
/// For detangle's own directory only: in one shared with other programs,
/// a name is no proof of whose a directory is.
pub fn sweep(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > 24 * 60 * 60));
        if old && ours(&e.file_name().to_string_lossy()) && e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_the_repository_and_links_packages() {
        let top = std::env::temp_dir().join(format!("detangle-mirror-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let repo = top.join("repo");
        let put = |rel: &str, text: &str| {
            let p = repo.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put(".git/HEAD", "ref: refs/heads/main");
        put("tsconfig.base.json", "{}");
        put("packages/app/package.json", "{}");
        put("packages/app/src/a.ts", "export const a = 1;");
        put("packages/lib/index.ts", "export const lib = 1;");
        put("node_modules/left-pad/index.js", "module.exports = 1;");
        put("node_modules/@types/node/index.d.ts", "");
        put("node_modules/.cache/detangle/scan", "cache");
        let repo = dunce::canonicalize(&repo).unwrap();
        #[cfg(unix)]
        {
            std::fs::create_dir_all(repo.join("node_modules/@acme")).unwrap();
            std::os::unix::fs::symlink("../../packages/lib", repo.join("node_modules/@acme/lib")).unwrap();
        }
        let scratch = top.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let m = Mirror::of(&repo.join("packages/app"), &scratch).unwrap();
        let app = m.map(&repo.join("packages/app"));
        assert!(app.starts_with(dunce::canonicalize(&scratch).unwrap()) && app.ends_with("repo/packages/app"));
        assert_eq!(std::fs::read_to_string(app.join("src/a.ts")).unwrap(), "export const a = 1;");
        // What the project reads above its root is there, and so is the mark of a repository.
        assert!(m.map(&repo.join("tsconfig.base.json")).is_file() && m.map(&repo.join(".git")).is_dir());
        assert!(!m.map(&repo.join(".git/HEAD")).exists());
        // An installed package is the original; the original's scan cache is not shared.
        let pad = m.map(&repo.join("node_modules/left-pad"));
        assert_eq!(dunce::canonicalize(&pad).unwrap(), repo.join("node_modules/left-pad"));
        assert_eq!(dunce::canonicalize(m.map(&repo.join("node_modules/@types/node"))).unwrap(), repo.join("node_modules/@types/node"));
        assert!(!m.map(&repo.join("node_modules/.cache")).exists());
        // A workspace package's link leads to the package's copy.
        #[cfg(unix)]
        assert_eq!(dunce::canonicalize(m.map(&repo.join("node_modules/@acme/lib"))).unwrap(), m.map(&repo.join("packages/lib")));
        // Replacing a file of the copy, the way `fix` writes, leaves the original as it was.
        super::super::write(&app.join("src/a.ts"), Some("changed")).unwrap();
        super::super::write(&app.join("src/new.ts"), Some("new")).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("packages/app/src/a.ts")).unwrap(), "export const a = 1;");
        assert!(!repo.join("packages/app/src/new.ts").exists());
        assert_eq!(m.unmap(&format!("in {}", app.join("x.ts").display())), format!("in {}", repo.join("packages/app").join("x.ts").display()));
        // A copy kept inside the repository doesn't copy itself.
        let inner = repo.join("cache");
        std::fs::create_dir_all(&inner).unwrap();
        let nested = Mirror::of(&repo.join("packages/app"), &inner).unwrap();
        assert!(nested.map(&repo.join("cache")).is_dir());
        assert_eq!(std::fs::read_dir(nested.map(&repo.join("cache"))).unwrap().count(), 0);
        drop(nested);
        std::fs::remove_dir_all(&inner).unwrap();
        // Dropped, the copy is gone and the packages it linked to are not.
        let dir = m.dir.clone();
        drop(m);
        assert!(!dir.exists());
        assert!(repo.join("node_modules/left-pad/index.js").is_file());
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn sweeps_only_what_it_named() {
        assert!(ours("dry-run-4242-0") && ours("dry-run-1-12"));
        assert!(!ours("dry-run-important-backup") && !ours("dry-run-4242") && !ours("dry-run-4242-") && !ours("dry-run--0") && !ours("dry-run-4242-0-old"));
    }

    /// A junction is made for a name a command line would have run.
    #[cfg(windows)]
    #[test]
    fn a_junction_leads_to_the_directory_whatever_its_name() {
        let top = dunce::canonicalize(std::env::temp_dir()).unwrap().join(format!("detangle-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let to = top.join("pad&echo hi%PATH%^");
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("index.js"), "exports.pad = 1;").unwrap();
        let at = top.join("link&to");
        junction(&to, &at).unwrap();
        assert_eq!(std::fs::read_to_string(at.join("index.js")).unwrap(), "exports.pad = 1;");
        assert_eq!(dunce::canonicalize(&at).unwrap(), to);
        // Removed, the junction goes and what it led to stays.
        std::fs::remove_dir_all(&at).unwrap();
        assert!(to.join("index.js").is_file());
        assert!(junction(Path::new(r"\\server\share\x"), &top.join("far")).is_err());
        let _ = std::fs::remove_dir_all(&top);
    }
}
