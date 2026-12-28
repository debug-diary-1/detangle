//! The project's own workspace packages, for imports of them before an
//! install has linked them into `node_modules` (a fresh clone): which
//! directory an import of a package would be linked to, by the rules of the
//! package manager the project uses.
//!
//! - pnpm (a `pnpm-lock.yaml` with `importers`): the links the lockfile
//!   records, which are the ones `pnpm install` makes: a workspace package is
//!   linked into the `node_modules` of each package that declares it.
//! - pnpm without a lockfile, and Yarn Plug'n'Play or Yarn's pnpm linker: a
//!   workspace package is linked where a package declares it.
//! - pnpm with public hoisting (`publicHoistPattern`, `shamefullyHoist`):
//!   the workspace packages whose names match are linked into the root's
//!   `node_modules` as well.
//! - npm, Yarn's `node_modules` linker, Yarn classic and Bun: every workspace
//!   package is linked into the workspace root's `node_modules`, and the root
//!   package itself when a workspace package depends on it.
//!
//! A workspace root is any directory with a pnpm-workspace.yaml or a
//! package.json with `workspaces`, at, above or below the project root.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

/// The workspace roots found so far. Everything is read on first use, so a
/// project whose imports all resolve never pays for it.
#[derive(Default)]
pub struct Workspaces {
    /// The workspace roots at or above a directory, nearest first.
    above: RwLock<HashMap<PathBuf, Arc<Vec<Arc<Root>>>>>,
    /// Whether a directory is a workspace root, and its links if so. Each
    /// is read by one thread, while any other that asks waits for it.
    roots: RwLock<HashMap<PathBuf, Arc<Once>>>,
    /// Whether the directory a link points at is there.
    there: RwLock<HashMap<PathBuf, bool>>,
    /// Whether one that was asked about isn't.
    missing: AtomicBool,
    /// The package a directory's files can import by its own name: the name
    /// and directory of the nearest package.json, if it has `exports`.
    own: RwLock<HashMap<PathBuf, Option<Arc<Own>>>>,
    /// What the package.json in a directory declares (`None` without one).
    declared: RwLock<HashMap<PathBuf, Option<Arc<Declared>>>>,
}

/// The packages a package.json declares, each with whether its version is
/// one that comes from the registry.
type Declared = HashMap<String, bool>;

/// A package that has `exports`: its name and its directory.
type Own = (String, PathBuf);

/// A directory's workspace root, once read: `None` when it isn't one.
type Once = OnceLock<Option<Arc<Root>>>;

/// By the directory whose `node_modules` holds the link: package name → the
/// package's directory.
type Links = HashMap<PathBuf, HashMap<String, PathBuf>>;

/// One workspace root's links, as an install would make them.
struct Root {
    dir: PathBuf,
    links: Links,
    /// Every linked name, to answer quickly for the npm packages.
    names: HashSet<String>,
    /// The root's packages by name, for the links the lockfile names by
    /// package (`workspace:*`: an empty path in `links`). Finding them
    /// reads every directory the root's patterns cover, so they are found
    /// when an import asks for such a link, which few projects' do.
    named: OnceLock<HashMap<String, PathBuf>>,
}

impl Workspaces {
    /// The directory an import of package `pkg` from file `from` would find
    /// through a `node_modules` link once the project is installed.
    pub fn linked(&self, from: &Path, pkg: &str) -> Option<PathBuf> {
        self.link(from, pkg).map(|(dir, _)| dir)
    }

    /// `linked`, and whether a nearer link to a directory that isn't there
    /// was passed over for it.
    pub fn link(&self, from: &Path, pkg: &str) -> Option<(PathBuf, bool)> {
        let dir = from.parent()?;
        let roots = self.above(dir);
        // Node looks in each ancestor's node_modules, nearest first.
        let mut links = roots
            .iter()
            .filter(|r| r.names.contains(pkg))
            .flat_map(|r| dir.ancestors().take_while(|d| d.starts_with(&r.dir)).filter_map(|d| r.target(d, pkg)));
        let nearest = links.next()?;
        // A link to a directory that isn't there is no package to Node,
        // which goes on up; when no link further up has one, the nearest
        // stands: the import fails until its directory is made.
        if self.is_dir(nearest) {
            return Some((nearest.clone(), false));
        }
        Some(links.find(|target| self.is_dir(target)).map_or((nearest.clone(), false), |further| (further.clone(), true)))
    }

    /// Whether `link`, asked before, passed over a nearer link for `pkg`.
    pub fn further_up(&self, from: &Path, pkg: &str) -> bool {
        self.missing.load(Ordering::Relaxed) && self.link(from, pkg).is_some_and(|(_, further_up)| further_up)
    }

    /// Whether `target`, where a link points, is a directory: asked of the
    /// disk once, as every import of the package asks it.
    fn is_dir(&self, target: &Path) -> bool {
        if let Some(there) = self.there.read().unwrap().get(target) {
            return *there;
        }
        *self.there.write().unwrap().entry(target.to_path_buf()).or_insert_with(|| {
            let there = target.is_dir();
            // Under the lock: who is told that one is missing finds this set.
            self.missing.fetch_or(!there, Ordering::Relaxed);
            there
        })
    }

    /// The directory of the package `from` is a file of, when `pkg` is that
    /// package's own name and it has `exports`: Node's self-reference, which
    /// takes the nearest package.json and no other.
    pub fn own(&self, from: &Path, pkg: &str) -> Option<PathBuf> {
        let nearest = self.own_above(from.parent()?);
        nearest.as_deref().filter(|(name, _)| name == pkg).map(|(_, dir)| dir.clone())
    }

    /// The name and directory of the nearest package.json at or above `dir`,
    /// if it has `exports`: read once, for every directory below it.
    fn own_above(&self, dir: &Path) -> Option<Arc<Own>> {
        if let Some(known) = self.own.read().unwrap().get(dir) {
            return known.clone();
        }
        let file = dir.join("package.json");
        let found = if file.is_file() {
            read_json(&file).and_then(|json| {
                json.get("exports").filter(|e| !e.is_null())?;
                Some(Arc::new((json.get("name")?.as_str()?.to_string(), dir.to_path_buf())))
            })
        } else {
            dir.parent().and_then(|parent| self.own_above(parent))
        };
        self.own.write().unwrap().entry(dir.to_path_buf()).or_insert(found).clone()
    }

    /// Whether `pkg` is a package that an install brings for `from` from the
    /// registry: the nearest package.json above it that declares `pkg` (or
    /// its `@types` package) gives a version, not a directory.
    pub fn declares(&self, from: &Path, pkg: &str) -> bool {
        let types = match pkg.strip_prefix('@') {
            Some(scoped) => format!("@types/{}", scoped.replacen('/', "__", 1)),
            None => format!("@types/{pkg}"),
        };
        let found = from.ancestors().skip(1).find_map(|d| {
            let declared = self.declared_in(d)?;
            declared.get(pkg).or_else(|| declared.get(&types)).copied()
        });
        found == Some(true)
    }

    /// Whether a package.json above `from` declares `pkg`, in any way.
    pub fn names(&self, from: &Path, pkg: &str) -> bool {
        from.ancestors().skip(1).any(|dir| self.declared_in(dir).is_some_and(|declared| declared.contains_key(pkg)))
    }

    /// The packages the package.json in `dir` declares.
    pub fn named_in(&self, dir: &Path) -> Vec<String> {
        self.declared_in(dir).map(|declared| declared.keys().cloned().collect()).unwrap_or_default()
    }

    fn declared_in(&self, dir: &Path) -> Option<Arc<Declared>> {
        if let Some(declared) = self.declared.read().unwrap().get(dir) {
            return declared.clone();
        }
        let declared = read_json(&dir.join("package.json")).map(|json| {
            let sections = DECLARED.iter().chain(&["peerDependencies"]).filter_map(|k| json.get(k)?.as_object());
            Arc::new(sections.flatten().filter_map(|(name, version)| Some((name.clone(), from_registry(version.as_str()?)))).collect::<Declared>())
        });
        self.declared.write().unwrap().entry(dir.to_path_buf()).or_insert(declared).clone()
    }

    /// The directory that `dir/node_modules/pkg` is a link to once the
    /// project is installed: only where an install puts the link in that
    /// very `node_modules`.
    pub fn linked_in(&self, dir: &Path, pkg: &str) -> Option<PathBuf> {
        self.above(dir).iter().find_map(|r| r.target(dir, pkg)).cloned()
    }

    fn above(&self, dir: &Path) -> Arc<Vec<Arc<Root>>> {
        let cached = self.above.read().unwrap().get(dir).cloned();
        cached.unwrap_or_else(|| {
            let found: Vec<Arc<Root>> = dir.ancestors().filter_map(|d| self.root(d)).collect();
            self.above.write().unwrap().entry(dir.to_path_buf()).or_insert(Arc::new(found)).clone()
        })
    }

    fn root(&self, dir: &Path) -> Option<Arc<Root>> {
        let known = self.roots.read().unwrap().get(dir).cloned();
        let root = known.unwrap_or_else(|| self.roots.write().unwrap().entry(dir.to_path_buf()).or_default().clone());
        root.get_or_init(|| Root::load(dir).map(Arc::new)).clone()
    }
}

/// The package.json sections whose packages an install links for a
/// workspace package.
const DECLARED: [&str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];

/// Whether a dependency's version in package.json is one an install takes
/// from the registry: a range, a tag, an alias or an entry of the
/// workspace's catalog, not a directory or a workspace package.
fn from_registry(version: &str) -> bool {
    const LOCAL: [&str; 7] = ["workspace:", "link:", "file:", "portal:", ".", "/", "~/"];
    !LOCAL.iter().any(|prefix| version.starts_with(prefix))
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

impl Root {
    fn load(dir: &Path) -> Option<Root> {
        let lock = dir.join("pnpm-lock.yaml");
        let pnpm = dir.join("pnpm-workspace.yaml").is_file();
        let lock_text = std::fs::read_to_string(&lock).ok();
        let mut links = match lock_text.as_deref().and_then(|t| pnpm_links(dir, t)) {
            // (Entries the lockfile names by package rather than by
            // directory stay so until one is asked for: `Root::target`.)
            Some(links) => links,
            None => {
                // Every directory above a file is asked: most have no
                // package.json, and most of those say nothing of workspaces
                // (a key can only be written otherwise with an escape).
                let text = std::fs::read_to_string(dir.join("package.json")).ok();
                if !pnpm && text.as_deref().is_none_or(|t| !t.contains("workspaces") && !t.contains('\\')) {
                    return None;
                }
                let pkg: Option<Value> = text.and_then(|t| serde_json::from_str(&t).ok());
                if !pnpm && pkg.as_ref().is_none_or(|p| p.get("workspaces").is_none()) {
                    return None;
                }
                let members = members(dir);
                let by_name: HashMap<String, PathBuf> = members.iter().filter_map(|(d, p)| Some((p.get("name")?.as_str()?.to_string(), d.clone()))).collect();
                if pnpm || lock.is_file() || yarn_is_strict(dir) {
                    // Linked where declared: by each member, and by the root.
                    let mut links = HashMap::new();
                    for (d, p) in members.iter().map(|(d, p)| (d.as_path(), Some(p))).chain([(dir, pkg.as_ref())]) {
                        let declared = DECLARED
                            .iter()
                            .filter_map(|k| p?.get(k)?.as_object())
                            .flat_map(|deps| deps.keys())
                            .filter_map(|name| Some((name.clone(), by_name.get(name)?.clone())));
                        links.insert(d.to_path_buf(), declared.collect());
                    }
                    links
                } else {
                    // The root package is linked too once a member depends on it.
                    let mut by_name = by_name;
                    if let Some(name) = pkg.as_ref().and_then(|p| p.get("name")?.as_str())
                        && members.iter().any(|(_, p)| DECLARED.iter().any(|k| p.get(k).is_some_and(|deps| deps.get(name).is_some())))
                    {
                        by_name.entry(name.to_string()).or_insert_with(|| dir.to_path_buf());
                    }
                    HashMap::from([(dir.to_path_buf(), by_name)])
                }
            }
        };
        if pnpm || lock_text.is_some() {
            hoist_publicly(dir, lock_text.as_deref(), &mut links);
        }
        links.retain(|_, l| !l.is_empty());
        let names = links.values().flat_map(|l| l.keys().cloned()).collect();
        Some(Root { dir: dir.to_path_buf(), links, names, named: OnceLock::new() })
    }

    /// What an install links `pkg` to in the `node_modules` of `dir`. A link
    /// the lockfile names by package is to the root's package of that name,
    /// if there is one.
    fn target(&self, dir: &Path, pkg: &str) -> Option<&PathBuf> {
        let target = self.links.get(dir)?.get(pkg)?;
        if !target.as_os_str().is_empty() {
            return Some(target);
        }
        let named = |(dir, package): (PathBuf, Value)| Some((package.get("name")?.as_str()?.to_string(), dir));
        self.named.get_or_init(|| members(&self.dir).into_iter().filter_map(named).collect()).get(pkg)
    }
}

/// pnpm's public hoisting: with `publicHoistPattern` or `shamefullyHoist`
/// (pnpm-workspace.yaml, or `public-hoist-pattern[]` and `shamefully-hoist`
/// in .npmrc), pnpm links every workspace package whose name matches into
/// the root's `node_modules`, declared or not. That is
/// `hoistWorkspacePackages`, which is on unless set to false since pnpm 9
/// (lockfile 9). A name the root's `node_modules` gets something else for
/// is left out: one the root declares, or one the lockfile has an npm
/// package for (pnpm hoists that one).
fn hoist_publicly(dir: &Path, lock: Option<&str>, links: &mut Links) {
    let unquote = |s: &str| s.trim().trim_matches(|c| c == '\'' || c == '"').to_string();
    let (mut patterns, mut workspace_packages, mut hoisted_linker): (Vec<String>, Option<bool>, bool) = (vec![], None, false);
    let mut set = |key: &str, value: &str| match key {
        "shamefully-hoist" | "shamefullyHoist" if value == "true" => patterns.push("*".to_string()),
        "public-hoist-pattern" | "public-hoist-pattern[]" | "publicHoistPattern" if !value.is_empty() => patterns.push(value.to_string()),
        "hoist-workspace-packages" | "hoistWorkspacePackages" => workspace_packages = Some(value == "true"),
        "node-linker" | "nodeLinker" => hoisted_linker = value == "hoisted",
        _ => {}
    };
    for line in std::fs::read_to_string(dir.join(".npmrc")).unwrap_or_default().lines() {
        if let Some((key, value)) = line.split_once('=').filter(|_| !line.trim_start().starts_with(['#', ';'])) {
            set(key.trim(), &unquote(value));
        }
    }
    // The settings are top-level keys; a list is in block or flow style.
    let mut list = String::new();
    for line in std::fs::read_to_string(dir.join("pnpm-workspace.yaml")).unwrap_or_default().lines() {
        let code = line.split(" #").next().unwrap_or("").trim_end();
        if let Some(item) = code.trim_start().strip_prefix('-').filter(|_| !list.is_empty()) {
            set(&list, &unquote(item));
        } else if let Some((key, value)) = code.split_once(':').filter(|_| !code.starts_with([' ', '#'])) {
            list = if value.trim().is_empty() { key.to_string() } else { String::new() };
            for item in value.trim().trim_start_matches('[').trim_end_matches(']').split(',') {
                set(key, &unquote(item));
            }
        } else if !code.trim().is_empty() {
            list.clear();
        }
    }
    let since_pnpm_9 = lock.is_none_or(|l| {
        let version = l.split_once("lockfileVersion").map_or("", |(_, rest)| rest.trim_start_matches(|c: char| !c.is_ascii_digit()));
        version.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse::<u32>().ok()).is_none_or(|n| n >= 9)
    });
    if patterns.is_empty() || hoisted_linker || !workspace_packages.unwrap_or(since_pnpm_9) {
        return;
    }
    // pnpm's patterns: `*` is any run of characters, `!` leaves a name out.
    let matches = |pattern: &str, name: &str| {
        let mut parts = pattern.split('*');
        let first = parts.next().unwrap_or("");
        let Some(mut rest) = name.strip_prefix(first) else { return false };
        let mut parts = parts.peekable();
        while let Some(part) = parts.next() {
            match (parts.peek().is_some(), rest.find(part)) {
                (false, _) => return rest.ends_with(part),
                (true, Some(at)) => rest = &rest[at + part.len()..],
                (true, None) => return false,
            }
        }
        rest.is_empty()
    };
    let hoisted = |name: &str| {
        let (leave, take): (Vec<&String>, Vec<&String>) = patterns.iter().partition(|p| p.starts_with('!'));
        take.iter().any(|p| matches(p, name)) && !leave.iter().any(|p| matches(&p[1..], name))
    };
    let root = read_json(&dir.join("package.json"));
    let declared = |name: &str| DECLARED.iter().any(|k| root.as_ref().and_then(|p| p.get(k)?.get(name)).is_some());
    let installed = |name: &str| lock.is_some_and(|l| [format!("\n  {name}@"), format!("\n  '{name}@"), format!("\n  /{name}@"), format!("\n  /{name}/"), format!("\"{name}@")].iter().any(|key| l.contains(key)));
    for (member, package) in members(dir) {
        if let Some(name) = package.get("name").and_then(Value::as_str).filter(|n| hoisted(n) && !declared(n) && !installed(n)) {
            links.entry(dir.to_path_buf()).or_default().entry(name.to_string()).or_insert(member);
        }
    }
}

/// Whether Yarn (2 and later, which have a .yarnrc.yml) links only declared
/// packages: Plug'n'Play, the default, and the pnpm linker.
fn yarn_is_strict(dir: &Path) -> bool {
    let Ok(rc) = std::fs::read_to_string(dir.join(".yarnrc.yml")) else { return false };
    let linker = rc.lines().find_map(|l| l.strip_prefix("nodeLinker:")).map(|v| v.trim().trim_matches(|c| c == '\'' || c == '"'));
    linker != Some("node-modules")
}

/// The workspace packages of the root at `dir`: each directory its patterns
/// match that has a package.json, with that package.json.
fn members(dir: &Path) -> Vec<(PathBuf, Value)> {
    let patterns = crate::groups::workspace_patterns(dir, false);
    let matcher = crate::groups::workspaces_of(&patterns);
    let mut dirs = vec![];
    for p in patterns.iter().filter(|p| !p.starts_with('!')) {
        let p = p.trim_start_matches("./").trim_end_matches('/').trim_end_matches("/package.json");
        expand(dir, &p.split('/').collect::<Vec<_>>(), &mut dirs);
    }
    dirs.sort();
    dirs.dedup();
    dirs.into_iter()
        .filter(|d| {
            let rel = d.strip_prefix(dir).unwrap_or(d).to_string_lossy().replace('\\', "/");
            d != dir && matcher.is_match(&format!("{rel}/package.json"))
        })
        .filter_map(|d| read_json(&d.join("package.json")).map(|p| (d, p)))
        .collect()
}

/// The directories under `dir` that the pattern's segments lead to.
fn expand(dir: &Path, segments: &[&str], out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = segments.split_first() else {
        if dir.join("package.json").is_file() {
            out.push(dir.to_path_buf());
        }
        return;
    };
    let subdirs = |dir: &Path| -> Vec<(String, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
        entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
            .filter(|(name, _)| name != "node_modules" && name != ".git")
            .collect()
    };
    if *first == "**" {
        expand(dir, rest, out);
        for (_, sub) in subdirs(dir) {
            expand(&sub, segments, out);
        }
    } else if first.contains(['*', '?', '[', '{']) {
        let Ok(glob) = globset::Glob::new(first) else { return };
        let glob = glob.compile_matcher();
        for (name, sub) in subdirs(dir) {
            if glob.is_match(&name) {
                expand(&sub, rest, out);
            }
        }
    } else {
        expand(&dir.join(first), rest, out);
    }
}

/// The `link:` dependencies in the `importers` sections of a pnpm-lock.yaml
/// at `dir`: for each importer, the packages pnpm links into its
/// `node_modules` from a local directory. `None` without such a section (the
/// lockfile of a project that isn't a workspace, or one that can't be read).
/// pnpm 11 and later write a document for pnpm's own dependencies before the
/// project's, and lockfile 13 writes the project's as JSON, with the
/// importers under `projects`.
fn pnpm_links(dir: &Path, lock: &str) -> Option<Links> {
    let mut links = Links::new();
    let mut found = false;
    for doc in lock.split("\n---") {
        let doc = doc.trim_start_matches("---").trim_start();
        found |= if doc.starts_with('{') { json_importers(dir, doc, &mut links).is_some() } else { yaml_importers(dir, doc, &mut links) };
    }
    found.then_some(links)
}

/// Records what the lockfile resolved `name` to for `importer`: a directory
/// (`link:../dir`; a bare `link:` is the importer's own, for a package that
/// depends on itself), or, in lockfile 13, the workspace package of that name
/// (`workspace:*`), marked by an empty path until the packages are known.
fn link(links: &mut Links, importer: &Path, name: &str, version: &str) {
    let target = match version.strip_prefix("link:") {
        Some(target) => normalize(&importer.join(target)),
        None if version.starts_with("workspace:") => PathBuf::new(),
        None => return,
    };
    links.entry(importer.to_path_buf()).or_default().insert(name.to_string(), target);
}

fn json_importers(dir: &Path, doc: &str, links: &mut Links) -> Option<()> {
    // A YAML flow mapping may have trailing commas, which JSON doesn't.
    let mut doc = doc.to_string();
    json_strip_comments::strip(&mut doc).ok()?;
    let lock: Value = serde_json::from_str(&doc).ok()?;
    // Lockfile 13 calls the importers `projects`.
    for (importer, sections) in lock.get("importers").or_else(|| lock.get("projects"))?.as_object()? {
        let importer = normalize(&dir.join(importer));
        for deps in DECLARED.iter().filter_map(|k| sections.get(k)?.as_object()) {
            for (name, dep) in deps {
                if let Some(version) = dep.as_str().or_else(|| dep.get("version")?.as_str()) {
                    link(links, &importer, name, version);
                }
            }
        }
    }
    Some(())
}

/// Whether the document has an `importers` section.
fn yaml_importers(dir: &Path, doc: &str, links: &mut Links) -> bool {
    let unquote = |s: &str| s.trim().trim_matches(|c| c == '\'' || c == '"').to_string();
    let (mut found, mut inside) = (false, false);
    let (mut importer, mut section, mut name) = (PathBuf::new(), false, String::new());
    for line in doc.lines() {
        let text = line.trim_start();
        let indent = line.len() - text.len();
        if indent == 0 && !text.is_empty() {
            inside = text.trim_end() == "importers:";
            found |= inside;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = text.split_once(':') else { continue };
        match indent {
            2 => importer = normalize(&dir.join(unquote(key))),
            4 => section = DECLARED.contains(&key),
            // Lockfile 5: `name: link:../dir`; 6 and later: `name:` with a
            // `version: link:../dir` under it.
            6 => name = unquote(key),
            8 if key == "version" => {}
            _ => continue,
        }
        if section {
            // A link to the importer itself is quoted: `version: 'link:'`.
            link(links, &importer, &name, &unquote(value));
        }
    }
    found
}

/// `a/b/../c` → `a/c`, without touching the disk.
pub(crate) fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a `Workspaces` read stays as read: the scan makes a new one with
    /// each resolver, which is when a directory that came later is seen.
    #[test]
    fn a_link_is_followed_as_the_disk_was_when_first_asked() {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |rel: &str, body: &str| {
            std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
            std::fs::write(dir.join(rel), body).unwrap();
        };
        // The app's own link points at a directory a build makes; the root's at one that is there.
        write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      lib:\n        specifier: workspace:*\n        version: link:packages/lib\n\n  packages/app:\n    dependencies:\n      lib:\n        specifier: workspace:*\n        version: link:../built\n");
        write("packages/lib/package.json", r#"{ "name": "lib" }"#);
        let from = dir.join("packages/app/src/a.ts");
        let old = Workspaces::default();
        assert_eq!(old.link(&from, "lib"), Some((dir.join("packages/lib"), true)));
        write("packages/built/package.json", r#"{ "name": "lib" }"#);
        assert_eq!(old.link(&from, "lib"), Some((dir.join("packages/lib"), true)));
        assert_eq!(Workspaces::default().link(&from, "lib"), Some((dir.join("packages/built"), false)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A package.json is only parsed when it can have `workspaces`.
    #[test]
    fn a_root_is_a_package_json_with_workspaces_however_written() {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, package, root) in [
            ("plain", r#"{ "name": "a", "keywords": ["monorepo"] }"#, false),
            ("named", r#"{ "name": "workspaces" }"#, false),
            ("root", r#"{ "workspaces": ["packages/*"] }"#, true),
            ("escaped", r#"{ "work\u0073paces": ["packages/*"] }"#, true),
        ] {
            std::fs::create_dir_all(dir.join(name).join("packages/lib")).unwrap();
            std::fs::write(dir.join(name).join("package.json"), package).unwrap();
            std::fs::write(dir.join(name).join("packages/lib/package.json"), r#"{ "name": "lib" }"#).unwrap();
            let linked = Workspaces::default().linked(&dir.join(name).join("src/a.ts"), "lib");
            assert_eq!(linked, root.then(|| dir.join(name).join("packages/lib")), "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A file imports by its own name the package of the nearest
    /// package.json, which is read once for the directories below it.
    #[test]
    fn a_package_is_its_own_by_the_nearest_package_json() {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |rel: &str, body: &str| {
            std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
            std::fs::write(dir.join(rel), body).unwrap();
        };
        write("package.json", r#"{ "name": "root", "exports": "./index.js" }"#);
        write("packages/a/package.json", r#"{ "name": "a", "exports": { ".": "./index.js" } }"#);
        write("packages/a/src/deep/x.ts", "");
        write("packages/b/package.json", r#"{ "name": "b" }"#);
        write("packages/b/src/x.ts", "");
        let w = Workspaces::default();
        for _ in 0..2 {
            assert_eq!(w.own(&dir.join("packages/a/src/deep/x.ts"), "a"), Some(dir.join("packages/a")));
            assert_eq!(w.own(&dir.join("packages/a/src/y.ts"), "a"), Some(dir.join("packages/a")));
            assert_eq!(w.own(&dir.join("packages/a/src/y.ts"), "root"), None);
            // Without `exports` a package doesn't import itself, and the one above isn't asked.
            assert_eq!((w.own(&dir.join("packages/b/src/x.ts"), "b"), w.own(&dir.join("packages/b/src/x.ts"), "root")), (None, None));
            assert_eq!(w.own(&dir.join("packages/x.ts"), "root"), Some(dir.clone()));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A link the lockfile names by package (`workspace:*`) is to the root's
    /// package of that name, which is looked for when an import asks for
    /// such a link: not for an npm package, nor for a link to a directory.
    #[test]
    fn a_link_named_by_package_is_found_when_asked_for() {
        let dir = std::env::temp_dir().join(format!("detangle-workspace-named-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), text).unwrap();
        };
        write("pnpm-workspace.yaml", "packages:\n  - 'packages/**'\n");
        write("package.json", "{}");
        for (at, name) in [("packages/app", "app"), ("packages/deep/lib", "@p/lib"), ("packages/other", "@p/other"), ("packages/twice/a", "twice"), ("packages/twice/b", "twice")] {
            write(&format!("{at}/package.json"), &format!(r#"{{ "name": "{name}" }}"#));
        }
        std::fs::create_dir_all(dir.join("packages/gone")).unwrap();
        let lock = r#"{ "lockfileVersion": "13.0", "projects": {
            ".": { "devDependencies": { "@p/other": "workspace:*", "nowhere": "workspace:*" } },
            "packages/app": { "dependencies": { "@p/lib": "workspace:^", "twice": "workspace:*", "nowhere": "workspace:*", "@p/other": "link:../other", "left-pad": "1.3.0" } },
            "packages/gone": { "dependencies": { "nowhere": "workspace:*" } } } }"#;
        write("pnpm-lock.yaml", &format!("---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {{}}\n\n---\n{lock}\n"));
        let ws = Workspaces::default();
        let (app, gone, top) = (dir.join("packages/app/src/a.ts"), dir.join("packages/gone/g.ts"), dir.join("t.ts"));
        let root = ws.root(&dir).unwrap();
        assert_eq!(ws.linked(&app, "left-pad"), None);
        assert_eq!(ws.linked(&app, "@p/other"), Some(dir.join("packages/other")));
        assert_eq!(ws.linked(&top, "left-pad"), None);
        assert!(root.named.get().is_none());
        // The package of that name; the last by directory when two have it; none for a name no package has, here or further up.
        assert_eq!(ws.linked(&app, "@p/lib"), Some(dir.join("packages/deep/lib")));
        assert!(root.named.get().is_some());
        assert_eq!(ws.linked(&app, "twice"), Some(dir.join("packages/twice/b")));
        assert_eq!(ws.linked(&top, "@p/other"), Some(dir.join("packages/other")));
        assert_eq!((ws.linked(&app, "nowhere"), ws.linked(&gone, "nowhere"), ws.linked(&top, "nowhere")), (None, None, None));
        assert_eq!((ws.linked_in(&dir.join("packages/app"), "@p/lib"), ws.linked_in(&dir.join("packages/gone"), "nowhere")), (Some(dir.join("packages/deep/lib")), None));
        assert_eq!(ws.linked(&gone, "@p/other"), Some(dir.join("packages/other")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pnpm_lockfile_links() {
        let dir = Path::new("/r");
        let v9 = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    devDependencies:\n      '@p/other':\n        specifier: workspace:*\n        version: link:packages/other\n      typescript:\n        specifier: ^5\n        version: 5.9.3\n\n  packages/app:\n    dependencies:\n      '@p/lib':\n        specifier: workspace:*\n        version: link:../lib\n\npackages:\n\n  typescript@5.9.3:\n    resolution: {integrity: x}\n";
        let v5 = "lockfileVersion: 5.4\n\nimporters:\n\n  .:\n    specifiers:\n      '@p/other': workspace:*\n    devDependencies:\n      '@p/other': link:packages/other\n\n  packages/app:\n    specifiers:\n      '@p/lib': workspace:*\n      left-pad: 1.3.0\n    dependencies:\n      '@p/lib': link:../lib\n      left-pad: 1.3.0\n\npackages:\n\n  /left-pad/1.3.0:\n    dev: false\n";
        // pnpm 11 and later: a document for pnpm's own dependencies comes first.
        let v9_two = format!("---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {{}}\n\npackages:\n\n  a@1.0.0:\n    resolution: {{integrity: x}}\n\n---\n{v9}");
        // A lockfile written as JSON.
        let json = r#"{ "lockfileVersion": "13.0", "importers": { ".": { "devDependencies": { "@p/other": { "specifier": "workspace:*", "version": "link:packages/other" } } }, "packages/app": { "dependencies": { "@p/lib": "link:../lib", "left-pad": { "specifier": "1.3.0", "version": "1.3.0", }, }, }, } }"#;
        let projects = json.replace("importers", "projects");
        let json_two = format!("---\nlockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies: {{}}\n\n---\n{projects}\n");
        for lock in [v9, v5, &v9_two, json, &json_two] {
            let links = pnpm_links(dir, lock).unwrap();
            // Compared as paths: the links have the platform's separators.
            let mut flat: Vec<(PathBuf, String, PathBuf)> = links.iter().flat_map(|(d, l)| l.iter().map(|(n, t)| (d.clone(), n.clone(), t.clone()))).collect();
            flat.sort();
            let want = [("/r", "@p/other", "/r/packages/other"), ("/r/packages/app", "@p/lib", "/r/packages/lib")];
            assert_eq!(flat, want.map(|(a, b, c)| (PathBuf::from(a), b.to_string(), PathBuf::from(c))));
        }
        // A package that depends on itself: the link is to its own directory.
        let own = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    devDependencies:\n      self:\n        specifier: workspace:^\n        version: 'link:'\n\n  packages/app:\n    dependencies:\n      app:\n        specifier: workspace:*\n        version: 'link:'\n";
        let links = pnpm_links(dir, own).unwrap();
        assert_eq!((links[dir]["self"].as_path(), links[Path::new("/r/packages/app")]["app"].as_path()), (dir, Path::new("/r/packages/app")));
        assert!(pnpm_links(dir, "lockfileVersion: '9.0'\n\ndependencies:\n  a:\n    specifier: 1\n    version: 1.0.0\n").is_none());
    }
}
