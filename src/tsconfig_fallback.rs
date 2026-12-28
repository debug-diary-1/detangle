//! A tsconfig that can't be loaded as a whole, because an `extends` entry
//! names a package that isn't installed (or a file that doesn't exist).
//! The resolver then fails for every file it governs, and resolution falls
//! back to ignoring tsconfigs, which would also drop the file's own `paths`
//! and `baseUrl`. TypeScript reports the missing base and still applies
//! them; this keeps them too.
//!
//! A base in one of the project's own workspace packages is a special case:
//! it is in the repository, only not linked into node_modules before an
//! install. It is read from the package's directory, so the `paths` and
//! `baseUrl` it declares apply as they do once the project is installed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

use serde_json::Value;

use crate::stamps::resolve_extends;

/// TypeScript's template for the directory of the tsconfig being loaded.
const CONFIG_DIR: &str = "${configDir}";

/// `paths` patterns with their targets, in the tsconfig's order.
type Paths = Vec<(String, Vec<String>)>;

/// The directory of the project's own workspace package with this name.
pub type Workspace<'a> = &'a dyn Fn(&str) -> Option<PathBuf>;

pub struct Fallback {
    /// The tsconfig that failed to load, or that doesn't list the file.
    pub tsconfig: PathBuf,
    /// The `extends` entries that can't be found, with the tsconfig naming
    /// each: in its own chain, or in that of a project it `references`.
    pub missing: Vec<(PathBuf, String)>,
    /// The `extends` entries that aren't installed and were read from a
    /// workspace package, with that package's directory.
    pub workspace: Vec<(String, PathBuf)>,
    /// `paths` patterns and their targets, which resolve against `paths_base`.
    paths: Paths,
    paths_base: PathBuf,
    base_url: Option<PathBuf>,
    /// The files the tsconfig names, when it failed to load.
    roots: Option<Roots>,
}

/// `paths` (with the directory they're relative to) and `baseUrl` (absolute).
#[derive(Default)]
struct Found {
    paths: Option<(Paths, PathBuf)>,
    base_url: Option<PathBuf>,
}

/// What the tsconfigs say and where their `extends` entries point, as first
/// read. Every loader here follows the same chains from each tsconfig, and
/// the tsconfigs of a project mostly share their bases, so each file was
/// read and parsed many times over. The scan forgets it all with each new
/// resolver (`forget`), which is also when it reads a changed tsconfig
/// again: nothing here is older than the resolver that asks.
#[derive(Default)]
struct Seen {
    /// Counts the times all was forgotten: what was read from the disk
    /// before that is not kept after it.
    generation: u64,
    /// A tsconfig's contents, by path: `None` when it can't be read.
    json: std::collections::HashMap<PathBuf, Option<Arc<Value>>>,
    /// Where an `extends` entry of a tsconfig in a directory points on the
    /// disk, when a file is there.
    bases: std::collections::HashMap<(PathBuf, String), Option<PathBuf>>,
}

static SEEN: LazyLock<RwLock<Seen>> = LazyLock::new(RwLock::default);

/// Forgets every tsconfig read so far: the next one to ask reads the disk.
pub fn forget() {
    let mut seen = SEEN.write().unwrap();
    *seen = Seen { generation: seen.generation + 1, ..Seen::default() };
}

fn read(path: &Path) -> Option<Arc<Value>> {
    let generation = {
        let seen = SEEN.read().unwrap();
        if let Some(json) = seen.json.get(path) {
            return json.clone();
        }
        seen.generation
    };
    let json = parse(path).map(Arc::new);
    let mut seen = SEEN.write().unwrap();
    if seen.generation == generation {
        seen.json.insert(path.to_path_buf(), json.clone());
    }
    json
}

fn parse(path: &Path) -> Option<Value> {
    let mut text = std::fs::read_to_string(path).ok()?;
    json_strip_comments::strip(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

/// The file an `extends` entry of a tsconfig in `dir` names, when it is there.
fn extended_file(dir: &Path, spec: &str) -> Option<PathBuf> {
    let generation = {
        let seen = SEEN.read().unwrap();
        if let Some(found) = seen.bases.get(&(dir.to_path_buf(), spec.to_string())) {
            return found.clone();
        }
        seen.generation
    };
    let found = resolve_extends(dir, spec).filter(|p| p.is_file());
    let mut seen = SEEN.write().unwrap();
    if seen.generation == generation {
        seen.bases.insert((dir.to_path_buf(), spec.to_string()), found.clone());
    }
    found
}

/// Where an `extends` entry points.
enum Base {
    /// As TypeScript finds it: a file, or a package in node_modules.
    Found(PathBuf),
    /// Not installed, but in the workspace package with this directory.
    Workspace(PathBuf, PathBuf),
    Missing,
}

/// Whether `spec` is a name, which `paths`, `baseUrl` and `node_modules`
/// are for: not a relative path and not a rooted one. `/src/a` is rooted on
/// every platform; Windows calls a path absolute only with a drive.
pub fn is_name(spec: &str) -> bool {
    !(spec.starts_with(['.', '/']) || Path::new(spec).is_absolute())
}

fn base(dir: &Path, spec: &str, workspace: Workspace) -> Base {
    if let Some(found) = extended_file(dir, spec) {
        return Base::Found(found);
    }
    if !is_name(spec) {
        return Base::Missing;
    }
    let name = crate::scan::package_name(spec);
    let Some(package) = workspace(name) else { return Base::Missing };
    // As for an installed package: the file, with `.json`, or its tsconfig.json.
    let p = package.join(spec[name.len()..].trim_start_matches('/'));
    let json = PathBuf::from(format!("{}.json", p.display()));
    match [p.clone(), json, p.join("tsconfig.json")].into_iter().find(|c| c.is_file()) {
        Some(found) => Base::Workspace(found, package),
        None => Base::Missing,
    }
}

/// The file of a workspace package that an `extends` entry of a tsconfig in
/// `dir` is read from, when it isn't installed.
pub fn workspace_base(dir: &Path, spec: &str, workspace: Workspace) -> Option<PathBuf> {
    match base(dir, spec, workspace) {
        Base::Workspace(file, _) => Some(file),
        _ => None,
    }
}

/// The bases of `json` that can be read, the last `extends` entry first.
fn bases(json: &Value, dir: &Path, workspace: Workspace) -> Vec<PathBuf> {
    extends_of(json)
        .into_iter()
        .rev()
        .filter_map(|s| match base(dir, s, workspace) {
            Base::Found(p) | Base::Workspace(p, _) => Some(p),
            Base::Missing => None,
        })
        .collect()
}

fn extends_of(json: &Value) -> Vec<&str> {
    match json.get("extends") {
        Some(Value::String(s)) => vec![s],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    }
}

/// The tsconfig's own options, else the ones it inherits from the bases that
/// do load (a later `extends` entry overrides an earlier one).
fn options(path: &Path, depth: usize, workspace: Workspace) -> Found {
    let Some(json) = read(path) else { return Found::default() };
    let dir = path.parent().unwrap_or(Path::new("."));
    let co = json.get("compilerOptions");
    let mut found = Found {
        paths: co.and_then(|c| c.get("paths")).and_then(Value::as_object).map(|o| {
            let paths = o
                .iter()
                .map(|(k, v)| (k.clone(), v.as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(String::from)).collect()).unwrap_or_default()))
                .collect();
            (paths, dir.to_path_buf())
        }),
        base_url: co.and_then(|c| c.get("baseUrl")).and_then(Value::as_str).map(|b| dir.join(b)),
    };
    if depth < 8 {
        for base in bases(&json, dir, workspace) {
            if found.paths.is_some() && found.base_url.is_some() {
                break;
            }
            let inherited = options(&base, depth + 1, workspace);
            found.paths = found.paths.or(inherited.paths);
            found.base_url = found.base_url.or(inherited.base_url);
        }
    }
    found
}

/// A compiler option as the tsconfig sets it, else as the first base (last
/// `extends` entry first) that sets it does.
pub fn compiler_option(path: &Path, name: &str) -> Option<Value> {
    // The first config to set it, in that order, however long the chain.
    // Each config is read once: coming to it again (a base many extend, or
    // configs that extend each other) can't find what the first visit didn't.
    fn go(path: &Path, name: &str, seen: &mut std::collections::HashSet<PathBuf>) -> Option<Value> {
        if !seen.insert(path.to_path_buf()) {
            return None;
        }
        let json = read(path)?;
        if let Some(v) = json.get("compilerOptions").and_then(|c| c.get(name)) {
            return Some(v.clone());
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        extends_of(&json).into_iter().rev().filter_map(|s| resolve_extends(dir, s)).filter(|p| p.is_file()).find_map(|b| go(&b, name, seen))
    }
    go(&dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()), name, &mut Default::default())
}

/// `compilerOptions.customConditions` of the tsconfig, else of the first base
/// (last `extends` entry first) that sets it: TypeScript replaces rather than
/// merges them. A base in a workspace package that isn't installed is read
/// from the package's directory, as for `paths`.
pub fn custom_conditions(path: &Path, workspace: Workspace) -> Vec<String> {
    fn go(path: &Path, depth: usize, workspace: Workspace) -> Option<Vec<String>> {
        let json = read(path)?;
        let own = json.get("compilerOptions").and_then(|c| c.get("customConditions")).and_then(Value::as_array);
        if let Some(a) = own {
            return Some(a.iter().filter_map(|c| c.as_str().map(String::from)).collect());
        }
        if depth >= 8 {
            return None;
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        bases(&json, dir, workspace).into_iter().find_map(|b| go(&b, depth + 1, workspace))
    }
    go(path, 0, workspace).unwrap_or_default()
}

/// What the resolver couldn't load, reached from a tsconfig through `extends`
/// and `references` (a solution-style tsconfig owns no files and hands each
/// to a referenced project).
#[derive(Default)]
struct Unloaded {
    seen: Vec<PathBuf>,
    /// The `extends` entries that can't be found, with the tsconfig naming each.
    missing: Vec<(PathBuf, String)>,
    /// Those found in a workspace package instead, with its directory.
    workspace: Vec<(String, PathBuf)>,
}

fn unloaded(path: &Path, depth: usize, out: &mut Unloaded, workspace: Workspace) {
    let seen = &mut out.seen;
    if depth > 8 || seen.iter().any(|p| p == path) {
        return;
    }
    seen.push(path.to_path_buf());
    let Some(json) = read(path) else { return };
    let dir = path.parent().unwrap_or(Path::new("."));
    for spec in extends_of(&json) {
        match base(dir, spec, workspace) {
            Base::Found(base) => unloaded(&base, depth + 1, out, workspace),
            Base::Workspace(base, package) => {
                if !out.workspace.iter().any(|(s, _)| s == spec) {
                    out.workspace.push((spec.to_string(), package));
                }
                unloaded(&base, depth + 1, out, workspace);
            }
            Base::Missing => out.missing.push((path.to_path_buf(), spec.to_string())),
        }
    }
    let references = json.get("references").and_then(Value::as_array).into_iter().flatten();
    for r in references.filter_map(|r| r.get("path")).filter_map(Value::as_str) {
        let p = dir.join(r);
        let p = if p.is_dir() { p.join("tsconfig.json") } else { p };
        if p.is_file() {
            unloaded(&p, depth + 1, out, workspace);
        }
    }
}

impl Fallback {
    /// `None` when the tsconfig can't be read, or nothing is missing from it.
    pub fn load(tsconfig: &Path, workspace: Workspace) -> Option<Fallback> {
        let mut out = Unloaded::default();
        unloaded(tsconfig, 0, &mut out, workspace);
        if out.missing.is_empty() && out.workspace.is_empty() {
            return None;
        }
        let mut fallback = Fallback::with(tsconfig, options(tsconfig, 0, workspace), out.missing, out.workspace);
        fallback.roots = Some(Roots::load(tsconfig, workspace));
        Some(fallback)
    }

    /// Whether the tsconfig, which failed to load, would govern `file` if it
    /// loaded: a TypeScript or JavaScript file that its `files`, `include`
    /// and `exclude` name, as the resolver decides for a tsconfig that loads.
    pub fn governs(&self, file: &Path) -> bool {
        let source = file.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"));
        source && self.roots.as_ref().is_some_and(|r| r.contains(file))
    }

    /// The `paths` and `baseUrl` of a tsconfig that loads, for a file its
    /// `files` and `include` don't name: TypeScript compiles what the named
    /// files import as well, with the same options. `None` when the tsconfig
    /// sets neither.
    pub fn unlisted(tsconfig: &Path, workspace: Workspace) -> Option<Fallback> {
        let found = options(tsconfig, 0, workspace);
        (found.paths.is_some() || found.base_url.is_some()).then(|| Fallback::with(tsconfig, found, vec![], vec![]))
    }

    fn with(tsconfig: &Path, mut found: Found, missing: Vec<(PathBuf, String)>, workspace: Vec<(String, PathBuf)>) -> Fallback {
        // `${configDir}` is the directory of the tsconfig that is loaded,
        // also in a base that declares it.
        let config_dir = tsconfig.parent().unwrap_or(Path::new(".")).to_string_lossy().into_owned();
        let in_config_dir = |p: &Path| p.to_str().and_then(|s| s.split_once(CONFIG_DIR)).map(|(_, rest)| PathBuf::from(format!("{config_dir}{rest}")));
        if let Some(b) = found.base_url.as_deref().and_then(in_config_dir) {
            found.base_url = Some(b);
        }
        let (mut paths, defined_in) = found.paths.unwrap_or_default();
        for target in paths.iter_mut().flat_map(|(_, targets)| targets) {
            if let Some(rest) = target.strip_prefix(CONFIG_DIR) {
                *target = format!("{config_dir}{rest}");
            }
        }
        // As in TypeScript: `paths` are relative to `baseUrl` when there is
        // one, else to the tsconfig that declares them.
        let paths_base = found.base_url.clone().unwrap_or(defined_in);
        Fallback { tsconfig: tsconfig.to_path_buf(), missing, workspace, paths, paths_base, base_url: found.base_url, roots: None }
    }

    /// Where a bare `spec` may live, in the order TypeScript tries: the
    /// targets of the best-matching `paths` pattern (an exact pattern, else
    /// the longest prefix before `*`), then `baseUrl`. Where the `*` matches
    /// nothing (`@kit` under `"@kit*": ["kit*"]`), the resolver, for a
    /// tsconfig that loads, takes it out of the target: `kit`. So do these,
    /// which stand in for it, unless `strict`: TypeScript itself then leaves
    /// the target as written, `kit*`, which names no file. TypeScript also
    /// leaves out `baseUrl` once a pattern matched, there or not; the
    /// resolver doesn't, and `then_base` is as it has it.
    pub fn candidates(&self, spec: &str, strict: bool, then_base: bool) -> Vec<PathBuf> {
        if !is_name(spec) {
            return vec![];
        }
        let mut best: Option<(usize, &[String], &str)> = None;
        for (pat, targets) in &self.paths {
            match pat.split_once('*') {
                None if pat == spec => {
                    best = Some((usize::MAX, targets, ""));
                    break;
                }
                Some((pre, suf))
                    if spec.len() >= pre.len() + suf.len()
                        && spec.starts_with(pre)
                        && spec.ends_with(suf)
                        && best.is_none_or(|(len, _, _)| pre.len() > len) =>
                {
                    best = Some((pre.len(), targets, &spec[pre.len()..spec.len() - suf.len()]));
                }
                _ => {}
            }
        }
        let base = self.base_url.as_ref().filter(|_| then_base || best.is_none());
        let mut out: Vec<PathBuf> = best
            .map(|(_, targets, star)| targets.iter().map(|t| self.paths_base.join(if strict && star.is_empty() { t.clone() } else { t.replacen('*', star, 1) })).collect())
            .unwrap_or_default();
        out.extend(base.map(|b| b.join(spec)));
        out
    }

    /// What's missing, for a note: `"x" (in tsconfig.base.json), "y"`.
    fn missing_text(&self, root: &Path) -> String {
        self.missing
            .iter()
            .map(|(file, spec)| if *file == self.tsconfig { format!("\"{spec}\"") } else { format!("\"{spec}\" (in {})", rel(root, file)) })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Fallback {
    /// The bases read from workspace packages, for a note:
    /// `"@acme/tsconfig/base.json" isn't installed, so it was read from packages/tsconfig`.
    fn workspace_text(&self, root: &Path) -> String {
        let mut dirs: Vec<String> = self.workspace.iter().map(|(_, dir)| rel(root, dir)).collect();
        dirs.sort();
        dirs.dedup();
        let specs = self.workspace.iter().map(|(spec, _)| format!("\"{spec}\"")).collect::<Vec<_>>().join(", ");
        format!("{specs} isn't installed, so it was read from {} in this workspace", dirs.join(", "))
    }
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// One note per set of missing bases, naming the tsconfigs they break, and
/// one per set of bases read from workspace packages.
pub fn notes<'a>(root: &Path, fallbacks: impl Iterator<Item = &'a Fallback>) -> Vec<String> {
    let mut by_missing: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut by_workspace: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for f in fallbacks {
        let (map, text) = if f.missing.is_empty() { (&mut by_workspace, f.workspace_text(root)) } else { (&mut by_missing, f.missing_text(root)) };
        map.entry(text).or_default().push(rel(root, &f.tsconfig));
    }
    // Shallowest first, so the project's own tsconfig leads.
    let who = |mut names: Vec<String>, own: &str| {
        names.sort_by_key(|n| (n.matches('/').count(), n.clone()));
        match names.as_slice() {
            [one] => format!("imports resolve with {one}'s {own}`paths` and `baseUrl` only"),
            [first, rest @ ..] => format!(
                "{first} and {} other {} resolve imports with their {own}`paths` and `baseUrl` only",
                rest.len(),
                if rest.len() == 1 { "tsconfig" } else { "tsconfigs" }
            ),
            [] => unreachable!(),
        }
    };
    let missing = by_missing.into_iter().map(|(missing, names)| format!("tsconfig `extends` {missing} can't be found (is it installed?); {}", who(names, "own ")));
    let workspace = by_workspace.into_iter().map(|(bases, names)| format!("tsconfig `extends` {bases}; {}", who(names, "")));
    missing.chain(workspace).collect()
}

/// The names TypeScript tries, in its order, for an import written with a
/// TypeScript or JavaScript extension: it takes the extension off and tries
/// the ones of the same family, whichever of them was written. So `./a.ts`
/// is also `a.d.ts`, and `./a.d.ts` is also `a.ts`. A `.mts` or `.cts` name
/// stays in its own family. Empty for any other name.
pub fn substituted(spec: &str) -> Vec<String> {
    family(spec).map(|(stem, tried)| tried.iter().map(|e| format!("{stem}{e}")).collect()).unwrap_or_default()
}

/// `spec` without its extension, and the extensions TypeScript tries for it.
fn family(spec: &str) -> Option<(&str, &'static [&'static str])> {
    const FAMILIES: [(&[&str], &[&str]); 4] = [
        (&[".d.ts", ".ts", ".js"], &[".ts", ".tsx", ".d.ts", ".js", ".jsx"]),
        (&[".tsx", ".jsx"], &[".tsx", ".ts", ".d.ts", ".jsx", ".js"]),
        (&[".d.mts", ".mts", ".mjs"], &[".mts", ".d.mts", ".mjs"]),
        (&[".d.cts", ".cts", ".cjs"], &[".cts", ".d.cts", ".cjs"]),
    ];
    FAMILIES.iter().find_map(|(written, tried)| written.iter().find_map(|e| spec.strip_suffix(e)).map(|stem| (stem, *tried)))
}

/// The files a tsconfig names with `files`, `include` and `exclude`: the
/// roots of its TypeScript program. Files the program reaches only through
/// imports aren't known here.
pub struct Roots {
    /// `allowJs` or `checkJs`: without one, JavaScript files aren't in it.
    pub allow_js: bool,
    /// It has neither `files` nor `include`, and names what is below it for that.
    pub unnamed: bool,
    files: Vec<String>,
    include: Option<Patterns>,
    exclude: Option<Patterns>,
    /// The directories (or files) that `files` and `include` name before
    /// any wildcard: every root file is under one.
    pub under: Vec<PathBuf>,
    /// Whether each of `under` is written with its parts as its `/`
    /// separate them (`as_written`): a file written so is under one by
    /// its text alone.
    as_written: bool,
}

/// The text of a path whose parts are, one for one, what its `/` separate:
/// on Unix, with no `//`, no `.` after the first part and no `/` at the
/// end. One such path is under another, part by part, when its text starts
/// with the other's and goes on with a `/` (`below`). `None` for any
/// other, which `Path::starts_with` has to read.
fn as_written(path: &Path) -> Option<&[u8]> {
    let text = path.as_os_str().as_encoded_bytes();
    // After a `/`: the end, another `/`, or a `.` on its own.
    let odd = |at: usize| match &text[at + 1..] {
        [] => at > 0,
        [b'/', ..] | [b'.'] | [b'.', b'/', ..] => true,
        _ => false,
    };
    (cfg!(unix) && !text.is_empty() && !(0..text.len()).any(|at| text[at] == b'/' && odd(at))).then_some(text)
}

/// `Path::starts_with` for two paths as `as_written` gives them.
fn below(file: &[u8], dir: &[u8]) -> bool {
    file.starts_with(dir) && (file.len() == dir.len() || dir.ends_with(b"/") || file[dir.len()] == b'/')
}

/// Whether `file` is `dir` or under it, as `Path::starts_with` says: from
/// the text of the two where that tells.
pub fn is_under(file: &Path, dir: &Path) -> bool {
    match (as_written(file), as_written(dir)) {
        (Some(file), Some(dir)) => below(file, dir),
        _ => file.starts_with(dir),
    }
}

/// The patterns of an `include` or an `exclude`. Most are of a few plain
/// shapes, which say what they match without a compiled matcher: a project
/// has a tsconfig in most packages, each is asked about every file near it,
/// and compiling its patterns costs more than reading it.
struct Patterns {
    plain: Vec<Plain>,
    /// The patterns of any other shape, if there are any.
    other: Option<globset::GlobSet>,
}

/// A pattern that is a path up to its one wildcard: what it matches, as the
/// glob it is written as does (a `*` stays within a path segment).
#[derive(Debug, PartialEq)]
enum Plain {
    /// No wildcard: that very path.
    Path(String),
    /// `dir/**/*end` (`deep`) or `dir/*end`, then `/**/*` (`below`) for
    /// everything under the directories it names. `dir` has the `/`.
    Wild { dir: String, deep: bool, end: String, below: bool },
}

impl Plain {
    /// What a glob reads as other than itself.
    const SPECIAL: [char; 8] = ['*', '?', '[', ']', '{', '}', ',', '\\'];

    fn new(pattern: &str) -> Option<Plain> {
        let Some(wildcard) = pattern.find(Self::SPECIAL) else { return Some(Plain::Path(pattern.to_string())) };
        let slash = pattern[..wildcard].rfind('/')?;
        let (dir, rest) = (&pattern[..slash + 1], &pattern[slash..]);
        let (rest, deep) = match rest.strip_prefix("/**/*") {
            Some(rest) => (rest, true),
            None => (rest.strip_prefix("/*")?, false),
        };
        let (end, below) = match rest.strip_suffix("/**/*") {
            Some(end) => (end, true),
            None => (rest, false),
        };
        let literal = !end.contains(Self::SPECIAL) && !end.contains('/');
        literal.then(|| Plain::Wild { dir: dir.to_string(), deep, end: end.to_string(), below })
    }

    /// `path` has forward slashes, on Windows too.
    fn is_match(&self, path: &str) -> bool {
        match self {
            Plain::Path(p) => p == path,
            Plain::Wild { dir, deep, end, below } => {
                let Some(rest) = path.strip_prefix(dir.as_str()) else { return false };
                match (deep, below) {
                    (true, false) => rest.ends_with(end.as_str()),
                    (false, false) => !rest.contains('/') && rest.ends_with(end.as_str()),
                    // Below a directory whose name ends so: at any depth,
                    (true, true) => rest.match_indices('/').any(|(at, _)| rest[..at].ends_with(end.as_str())),
                    // or right in `dir`.
                    (false, true) => rest.split_once('/').is_some_and(|(first, _)| first.ends_with(end.as_str())),
                }
            }
        }
    }
}

impl Patterns {
    /// `None` when the ones of another shape can't be compiled together.
    fn new(patterns: impl Iterator<Item = String>) -> Option<Patterns> {
        let (mut plain, mut other, mut others) = (vec![], globset::GlobSetBuilder::new(), false);
        for p in patterns {
            match Plain::new(&p) {
                Some(p) => plain.push(p),
                // One that isn't a glob at all matches nothing.
                None => {
                    if let Ok(g) = globset::GlobBuilder::new(&p).literal_separator(true).build() {
                        other.add(g);
                        others = true;
                    }
                }
            }
        }
        let other = if others { Some(other.build().ok()?) } else { None };
        Some(Patterns { plain, other })
    }

    fn is_match(&self, path: &str) -> bool {
        self.plain.iter().any(|p| p.is_match(path)) || self.other.as_ref().is_some_and(|g| g.is_match(path))
    }
}

/// `files`, `include` and `exclude`, as absolute patterns with forward
/// slashes: each is the tsconfig's own, else that of the first base that
/// sets it (`workspace` finds a base that isn't installed), and is relative
/// to the tsconfig that sets it, or with `${configDir}` to the one loaded.
#[derive(Default)]
struct Lists {
    allow_js: Option<bool>,
    files: Option<Vec<String>>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
}

/// `dir` joined with `rel`, with `.` and `..` resolved in the text.
fn absolute(dir: &Path, rel: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    let dir = dir.to_string_lossy().replace('\\', "/");
    for part in dir.split('/').chain(rel.split(['/', '\\'])) {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

/// `absolute` for a pattern: what a glob reads in `dir` stands for itself.
fn absolute_glob(dir: &Path, rel: &str) -> String {
    absolute(Path::new(&globset::escape(&dir.to_string_lossy())), rel)
}

fn lists(path: &Path, config_dir: &Path, depth: usize, workspace: Workspace) -> Lists {
    let Some(json) = read(path) else { return Lists::default() };
    let dir = path.parent().unwrap_or(Path::new("."));
    let own = |key: &str| {
        let absolute = if key == "files" { absolute } else { absolute_glob };
        let place = |p: &str| match p.strip_prefix(CONFIG_DIR) {
            Some(rest) => absolute(config_dir, rest.trim_start_matches(['/', '\\'])),
            None => absolute(dir, p),
        };
        json.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(place).collect::<Vec<_>>())
    };
    let co = json.get("compilerOptions");
    let flag = |key: &str| co.and_then(|c| c.get(key)).and_then(Value::as_bool);
    // `checkJs` implies `allowJs` unless that is set too.
    let allow_js = flag("allowJs").or(flag("checkJs").filter(|on| *on));
    let mut l = Lists { allow_js, files: own("files"), include: own("include"), exclude: own("exclude") };
    if depth < 8 {
        for base in bases(&json, dir, workspace) {
            if l.allow_js.is_some() && l.files.is_some() && l.include.is_some() && l.exclude.is_some() {
                break;
            }
            let inherited = lists(&base, config_dir, depth + 1, workspace);
            l.allow_js = l.allow_js.or(inherited.allow_js);
            l.files = l.files.or(inherited.files);
            l.include = l.include.or(inherited.include);
            l.exclude = l.exclude.or(inherited.exclude);
        }
    }
    l
}

impl Roots {
    pub fn load(tsconfig: &Path, workspace: Workspace) -> Roots {
        Roots::read(tsconfig, workspace, false)
    }

    /// `wildcards` as TypeScript reads them: a pattern whose last part has
    /// a wildcard names files (`apps/*` is the files in `apps`, not what is
    /// below its folders); only one without is also a directory.
    fn read(tsconfig: &Path, workspace: Workspace, wildcards: bool) -> Roots {
        let dir = tsconfig.parent().unwrap_or(Path::new("."));
        let l = lists(tsconfig, dir, 0, workspace);
        let unnamed = l.files.is_none() && l.include.is_none();
        // TypeScript: with neither `files` nor `include`, everything under the tsconfig.
        let include = l.include.or_else(|| l.files.is_none().then(|| vec![absolute_glob(dir, "**/*")]));
        let literal = |p: &String| PathBuf::from(p.split('/').take_while(|c| !c.contains(['*', '?', '[', ']', '{', '}', '\\'])).collect::<Vec<_>>().join("/"));
        let mut under: Vec<PathBuf> = l.files.iter().chain(&include).flatten().map(literal).collect();
        // One directory per file: none below another.
        under.sort();
        under.dedup_by(|below, dir| below.starts_with(dir));
        let set = |patterns: Option<Vec<String>>| {
            Patterns::new(patterns?.into_iter().flat_map(|p| {
                // A pattern is a file, or a directory with everything below it.
                let files_only = wildcards && p.rsplit('/').next().is_some_and(|last| last.contains(['*', '?']));
                let below = (!files_only).then(|| format!("{}/**/*", p.trim_end_matches('/')));
                std::iter::once(p).chain(below)
            }))
        };
        let as_written = under.iter().all(|dir| as_written(dir).is_some());
        Roots { allow_js: l.allow_js.unwrap_or(false), unnamed, files: l.files.unwrap_or_default(), include: set(include), exclude: set(l.exclude), under, as_written }
    }

    /// Whether `file` is one of the program's root files.
    pub fn contains(&self, file: &Path) -> bool {
        // Every file and pattern lies under one of these: most programs
        // asked about a file are of another package, and are done here.
        let under = match as_written(file).filter(|_| self.as_written) {
            Some(text) => self.under.iter().any(|dir| below(text, dir.as_os_str().as_encoded_bytes())),
            None => self.under.iter().any(|dir| file.starts_with(dir)),
        };
        if !under {
            return false;
        }
        let f = file.to_string_lossy();
        let f = if f.contains('\\') { f.replace('\\', "/").into() } else { f };
        if !self.allow_js && [".js", ".jsx", ".mjs", ".cjs"].iter().any(|e| f.ends_with(e)) {
            return false;
        }
        self.files.iter().any(|named| **named == *f)
            || (self.include.as_ref().is_some_and(|g| g.is_match(&f)) && !self.exclude.as_ref().is_some_and(|g| g.is_match(&f)))
    }

    /// Whether a file in `dir` can be one of the program's root files: one
    /// of `under` is the directory, above it, or a file in it.
    pub fn may_hold(&self, dir: &Path) -> bool {
        match as_written(dir).filter(|text| self.as_written && !text.ends_with(b"/")) {
            // Below one of `under`, or with one right in it.
            Some(dir) => self.under.iter().map(|u| u.as_os_str().as_encoded_bytes()).any(|u| below(dir, u) || (u.len() > dir.len() && below(u, dir) && !u[dir.len() + 1..].contains(&b'/'))),
            None => self.under.iter().any(|u| is_under(dir, u) || u.parent() == Some(dir)),
        }
    }
}

/// What a tsconfig puts in its program besides the files it names.
#[derive(Default)]
pub struct Extras {
    /// `compilerOptions.types`: the tsconfig's own, else the first base's.
    pub types: Option<Vec<String>>,
    /// `compilerOptions.typeRoots`, absolute, likewise.
    pub type_roots: Option<Vec<PathBuf>>,
    /// The tsconfigs of its own `references` (never inherited).
    pub references: Vec<PathBuf>,
}

impl Extras {
    pub fn load(tsconfig: &Path, workspace: Workspace) -> Extras {
        fn go(path: &Path, config_dir: &Path, depth: usize, workspace: Workspace, out: &mut Extras) {
            let Some(json) = read(path) else { return };
            let dir = path.parent().unwrap_or(Path::new("."));
            let own = |key: &str| {
                let list = json.get("compilerOptions")?.get(key)?.as_array()?;
                Some(list.iter().filter_map(|t| t.as_str().map(String::from)).collect::<Vec<_>>())
            };
            out.types = out.types.take().or_else(|| own("types"));
            out.type_roots = out.type_roots.take().or_else(|| {
                let place = |r: String| match r.strip_prefix(CONFIG_DIR) {
                    Some(rest) => config_dir.join(rest.trim_start_matches(['/', '\\'])),
                    None => dir.join(r),
                };
                Some(own("typeRoots")?.into_iter().map(place).collect())
            });
            if depth == 0 {
                let references = json.get("references").and_then(Value::as_array).into_iter().flatten();
                out.references = references
                    .filter_map(|r| r.get("path")?.as_str())
                    .map(|p| PathBuf::from(absolute(dir, p)))
                    .map(|p| if p.is_dir() { p.join("tsconfig.json") } else { p })
                    .collect();
            }
            if depth < 8 {
                for base in bases(&json, dir, workspace) {
                    if out.types.is_some() && out.type_roots.is_some() {
                        break;
                    }
                    go(&base, config_dir, depth + 1, workspace, out);
                }
            }
        }
        let mut out = Extras::default();
        go(tsconfig, tsconfig.parent().unwrap_or(Path::new(".")), 0, workspace, &mut out);
        out
    }
}

/// Where a tsconfig's program writes its output, and where its sources
/// start: each option is the tsconfig's own, else that of the first base
/// that sets it, relative to the tsconfig that sets it.
#[derive(Default)]
pub struct Emit {
    pub out_dir: Option<PathBuf>,
    pub declaration_dir: Option<PathBuf>,
    pub root_dir: Option<PathBuf>,
    pub composite: Option<bool>,
    /// `disableSourceOfProjectReferenceRedirect`: unbuilt output of a
    /// referenced project isn't taken from its source.
    pub no_source_redirect: Option<bool>,
    /// `module` and `moduleResolution`, in lower case.
    module: Option<String>,
    module_resolution: Option<String>,
}

impl Emit {
    pub fn load(tsconfig: &Path, workspace: Workspace) -> Emit {
        fn go(path: &Path, config_dir: &Path, depth: usize, workspace: Workspace, out: &mut Emit) {
            let Some(json) = read(path) else { return };
            let dir = path.parent().unwrap_or(Path::new("."));
            let co = json.get("compilerOptions");
            let own = |key: &str| {
                let value = co?.get(key)?.as_str()?;
                Some(crate::workspaces::normalize(&match value.strip_prefix(CONFIG_DIR) {
                    Some(rest) => config_dir.join(rest.trim_start_matches(['/', '\\'])),
                    None => dir.join(value),
                }))
            };
            out.out_dir = out.out_dir.take().or_else(|| own("outDir"));
            out.declaration_dir = out.declaration_dir.take().or_else(|| own("declarationDir"));
            out.root_dir = out.root_dir.take().or_else(|| own("rootDir"));
            out.composite = out.composite.or_else(|| co?.get("composite")?.as_bool());
            out.no_source_redirect = out.no_source_redirect.or_else(|| co?.get("disableSourceOfProjectReferenceRedirect")?.as_bool());
            let name = |key: &str| Some(co?.get(key)?.as_str()?.to_lowercase());
            out.module = out.module.take().or_else(|| name("module"));
            out.module_resolution = out.module_resolution.take().or_else(|| name("moduleResolution"));
            if depth < 8 {
                for base in bases(&json, dir, workspace) {
                    go(&base, config_dir, depth + 1, workspace, out);
                }
            }
        }
        let mut out = Emit::default();
        go(tsconfig, tsconfig.parent().unwrap_or(Path::new(".")), 0, workspace, &mut out);
        out
    }

    /// The module resolution that reads `exports` and `imports`, if the
    /// tsconfig has one: `Some(true)` for Node's (`node16`, `nodenext`, or a
    /// `module` that implies it), where a file is an ES module or CommonJS;
    /// `Some(false)` for `bundler`. `None` for `node10` and `classic`, and
    /// when nothing is set.
    pub fn node_exports(&self) -> Option<bool> {
        let node = |name: &str| matches!(name, "node16" | "node18" | "node20" | "nodenext");
        match (self.module_resolution.as_deref(), self.module.as_deref()) {
            (Some(resolution), _) if node(resolution) => Some(true),
            (Some("bundler"), _) => Some(false),
            (Some(_), _) => None,
            (None, Some(module)) if node(module) => Some(true),
            (None, Some("preserve")) => Some(false),
            (None, _) => None,
        }
    }
}

/// A tsconfig other than the nearest `tsconfig.json` that may govern a file:
/// one next to it or further up (`tsconfig.spec.json`, `tsconfig.build.json`,
/// a `tsconfig.json` above a nearer one), or a project one of those lists
/// under `references`. An import that fails is tried with the options of
/// each that names the importing file.
pub struct Project {
    pub tsconfig: PathBuf,
    roots: Roots,
    /// Whether it is a project of its own: a `tsconfig.json`, or one that
    /// sets `files` or `include`. Any other is a set of options for others to
    /// extend (`tsconfig.base.json`), which names every file below it only
    /// because it names none.
    project: bool,
    /// Its `paths` and `baseUrl`, following `extends`.
    options: Option<Fallback>,
    /// `moduleSuffixes` in its order (`""` is the plain name), following
    /// `extends`; just `""` when unset.
    suffixes: Vec<String>,
    references: Vec<PathBuf>,
    /// Those projects, once loaded (`Projects` holds each).
    referenced: std::sync::OnceLock<Vec<std::sync::Weak<Project>>>,
    /// The tsconfigs it extends, at any depth.
    extends: Vec<PathBuf>,
}

/// Every tsconfig that the one at `path` extends, at any depth.
fn extended(path: &Path, depth: usize, workspace: Workspace, out: &mut Vec<PathBuf>) {
    let Some(json) = read(path).filter(|_| depth < 8) else { return };
    for base in bases(&json, path.parent().unwrap_or(Path::new(".")), workspace) {
        if !out.contains(&base) {
            out.push(base.clone());
            extended(&base, depth + 1, workspace, out);
        }
    }
}

/// The tsconfigs that one of `paths` extends, at any depth, and none of them
/// lists under `references`.
pub fn only_extended(paths: &[PathBuf], linked: &dyn Fn(&Path, &str) -> Option<PathBuf>) -> std::collections::HashSet<PathBuf> {
    let (mut bases, mut references) = (vec![], std::collections::HashSet::new());
    for path in paths {
        let workspace = |name: &str| linked(path, name);
        extended(path, 0, &workspace, &mut bases);
        references.extend(Extras::load(path, &workspace).references);
    }
    bases.iter().map(|base| crate::workspaces::normalize(base)).filter(|base| !references.contains(base)).collect()
}

/// `compilerOptions.moduleSuffixes` of the tsconfig, else of the first base
/// that sets it.
fn module_suffixes(path: &Path, depth: usize, workspace: Workspace) -> Option<Vec<String>> {
    let json = read(path)?;
    let own = json.get("compilerOptions").and_then(|c| c.get("moduleSuffixes")).and_then(Value::as_array);
    if let Some(a) = own {
        return Some(a.iter().filter_map(|s| s.as_str().map(String::from)).collect());
    }
    if depth >= 8 {
        return None;
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    bases(&json, dir, workspace).into_iter().find_map(|b| module_suffixes(&b, depth + 1, workspace))
}

/// `name` with a `moduleSuffixes` entry, as TypeScript places it: before the
/// extension of each file it tries (`./a.js` is `a.web.ts`, …), and for a
/// name without one, after it and after the `index` of a directory.
fn suffixed(name: &str, suffix: &str) -> Vec<String> {
    if suffix.is_empty() {
        return vec![name.to_string()];
    }
    match family(name) {
        Some((stem, tried)) => tried.iter().map(|e| format!("{stem}{suffix}{e}")).collect(),
        None => vec![format!("{name}{suffix}"), format!("{}/index{suffix}", name.trim_end_matches('/'))],
    }
}

impl Project {
    fn load(tsconfig: &Path, workspace: Workspace) -> Project {
        let dir = tsconfig.parent().unwrap_or(Path::new("."));
        let references = read(tsconfig)
            .iter()
            .flat_map(|json| json.get("references").and_then(Value::as_array).into_iter().flatten())
            .filter_map(|r| r.get("path").and_then(Value::as_str))
            // One spelling for each project, however it is reached
            // (`../b/../a` is `a`): projects that reference each other are
            // then each loaded once.
            .map(|r| PathBuf::from(absolute(dir, r)))
            .map(|p| if p.is_dir() { p.join("tsconfig.json") } else { p })
            .filter(|p| p.is_file())
            .collect();
        let named = lists(tsconfig, tsconfig.parent().unwrap_or(Path::new(".")), 0, workspace);
        let mut extends = vec![];
        extended(tsconfig, 0, workspace, &mut extends);
        Project {
            tsconfig: tsconfig.to_path_buf(),
            roots: Roots::read(tsconfig, workspace, true),
            project: tsconfig.file_name().is_some_and(|n| n == "tsconfig.json") || named.files.is_some() || named.include.is_some(),
            options: Fallback::unlisted(tsconfig, workspace),
            suffixes: module_suffixes(tsconfig, 0, workspace).unwrap_or_else(|| vec![String::new()]),
            references,
            referenced: std::sync::OnceLock::new(),
            extends,
        }
    }

    /// Whether it changes how any import resolves: it sets `paths`, `baseUrl`
    /// or `moduleSuffixes`.
    pub fn resolves(&self) -> bool {
        self.options.is_some() || self.suffixed()
    }

    fn suffixed(&self) -> bool {
        self.suffixes.iter().any(|s| !s.is_empty())
    }

    /// Whether `file` is one of its root files: a TypeScript or JavaScript
    /// file that its `files`, `include` and `exclude` name, or a component
    /// they do, which the framework's checker (`vue-tsc`, `svelte-check`)
    /// adds to what TypeScript takes in: `include: ["src"]` has its `.vue`.
    pub fn governs(&self, file: &Path) -> bool {
        self.names(file, false)
    }

    /// `governs`, also for a tsconfig that isn't a project by its name or
    /// its contents when it is `alone`: no tsconfig extends it, so it is no
    /// set of options for others, and TypeScript's default applies, which is
    /// every file below it.
    fn names(&self, file: &Path, alone: bool) -> bool {
        let source = file.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "vue" | "svelte"));
        source && (self.project || alone) && self.roots.contains(file)
    }

    /// Whether a file in `dir` can be one of its root files, by where its
    /// `files` and `include` point alone: asked once for a directory, where
    /// `governs` is asked for each file.
    pub fn may_govern_in(&self, dir: &Path) -> bool {
        self.roots.may_hold(dir)
    }

    /// The files it names among `files`, which are in `Path` order, by
    /// position; with `alone`, also as a tsconfig that names none itself and
    /// that no tsconfig extends.
    pub fn named<'a>(&'a self, files: &'a [&'a Path], alone: bool) -> impl Iterator<Item = usize> + 'a {
        self.roots.under.iter().flat_map(move |dir| {
            let first = files.partition_point(|f| *f < dir.as_path());
            let under = files[first..].iter().take_while(move |f| f.starts_with(dir));
            under.enumerate().filter(move |(_, f)| self.names(f, alone)).map(move |(i, _)| first + i)
        })
    }

    /// The tsconfigs it extends, at any depth.
    pub fn extends(&self) -> &[PathBuf] {
        &self.extends
    }

    /// Whether JavaScript files are in its program: `allowJs` or `checkJs`.
    pub fn allow_js(&self) -> bool {
        self.roots.allow_js
    }

    /// The directories its requests for a bare name start from: `baseUrl`,
    /// and the one its `paths` targets are relative to.
    pub fn bases(&self) -> Vec<&Path> {
        self.options.iter().flat_map(|o| o.base_url.as_deref().into_iter().chain([o.paths_base.as_path()])).collect()
    }

    /// The projects it lists under `references`.
    pub fn references(&self) -> &[PathBuf] {
        &self.references
    }

    /// What it resolves imports with, as text: two tsconfigs with the same
    /// answer every import alike.
    pub fn options(&self) -> String {
        let o = self.options.as_ref().map(|o| (&o.paths, &o.paths_base, &o.base_url));
        format!("{o:?} {:?} {}", self.suffixes, self.roots.allow_js)
    }

    /// The names to try for `spec`, which failed to resolve, in TypeScript's
    /// order: each target of the `paths` pattern that matches, or else
    /// `baseUrl`, each with the `moduleSuffixes` in turn. A relative import
    /// has only its suffixed names, and no name at all when the tsconfig has
    /// no suffixes. `strict` is as for `Fallback::candidates`.
    pub fn requests(&self, spec: &str, strict: bool) -> Vec<String> {
        let relative = spec.starts_with('.');
        let names: Vec<String> = match &self.options {
            _ if relative => vec![spec.to_string()],
            Some(options) => options.candidates(spec, strict, false).iter().map(|c| c.to_string_lossy().into_owned()).collect(),
            None => vec![],
        };
        let suffixes = self.suffixes.iter().filter(|s| !(relative && s.is_empty()));
        names.iter().flat_map(|name| suffixes.clone().flat_map(|s| suffixed(name, s))).collect()
    }
}

/// The tsconfigs that may govern the files of a directory, besides the
/// nearest `tsconfig.json`.
#[derive(Default)]
pub struct Projects {
    by_dir: std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<Vec<std::sync::Arc<Project>>>>>,
    /// The one `Project` for each tsconfig, so that two are the same project
    /// when they are the same in memory.
    by_path: std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<Project>>>,
}

/// The projects a list has already, by address.
type SeenProjects = rustc_hash::FxHashSet<*const Project>;

impl Projects {
    /// Every `tsconfig*.json` in `dir` and in each directory above it up to
    /// `root`, nearest first (in a directory, `tsconfig.json` and then by
    /// name), each followed by the projects it `references`. `linked` finds a
    /// workspace package for a tsconfig, for a base that isn't installed,
    /// and `listed` the `tsconfig*.json` of a directory.
    pub fn above(&self, dir: &Path, root: &Path, linked: &dyn Fn(&Path, &str) -> Option<PathBuf>, listed: &dyn Fn(&Path) -> Vec<PathBuf>) -> std::sync::Arc<Vec<std::sync::Arc<Project>>> {
        if let Some(found) = self.by_dir.lock().unwrap().get(dir) {
            return found.clone();
        }
        let mut here = listed(dir);
        here.sort_by_key(|p| (p.file_name().is_none_or(|n| n != "tsconfig.json"), p.clone()));
        let above = dir.parent().filter(|p| p.starts_with(root)).map(|parent| self.above(parent, root, linked, listed));
        let out = match above {
            // Most directories have no tsconfig of their own: the ones
            // above it are theirs as they are, and one list serves all.
            Some(above) if here.is_empty() => above,
            above => {
                let mut out: Vec<std::sync::Arc<Project>> = vec![];
                let mut seen = SeenProjects::default();
                for path in here {
                    self.add(self.at(&path, linked), 0, &mut out, &mut seen, linked);
                }
                for project in above.iter().flat_map(|above| above.iter()) {
                    if seen.insert(std::sync::Arc::as_ptr(project)) {
                        out.push(project.clone());
                    }
                }
                std::sync::Arc::new(out)
            }
        };
        self.by_dir.lock().unwrap().insert(dir.to_path_buf(), out.clone());
        out
    }

    /// The tsconfigs at `paths` and the projects they `references`, each once.
    pub fn all(&self, paths: &[PathBuf], linked: &dyn Fn(&Path, &str) -> Option<PathBuf>) -> Vec<std::sync::Arc<Project>> {
        let mut out: Vec<std::sync::Arc<Project>> = vec![];
        let mut seen = SeenProjects::default();
        for path in paths {
            let mut found = vec![];
            self.add(self.at(path, linked), 0, &mut found, &mut SeenProjects::default(), linked);
            out.extend(found.into_iter().filter(|p| seen.insert(std::sync::Arc::as_ptr(p))));
        }
        out
    }

    /// The project of the tsconfig at `path`, loaded once.
    fn at(&self, path: &Path, linked: &dyn Fn(&Path, &str) -> Option<PathBuf>) -> std::sync::Arc<Project> {
        if let Some(project) = self.by_path.lock().unwrap().get(path) {
            return project.clone();
        }
        let project = std::sync::Arc::new(Project::load(path, &|name: &str| linked(path, name)));
        self.by_path.lock().unwrap().entry(path.to_path_buf()).or_insert(project).clone()
    }

    /// Adds `project` and the ones it references to `out`, each once:
    /// `seen` has the ones in `out`.
    fn add(&self, project: std::sync::Arc<Project>, depth: usize, out: &mut Vec<std::sync::Arc<Project>>, seen: &mut SeenProjects, linked: &dyn Fn(&Path, &str) -> Option<PathBuf>) {
        if depth > 8 || !seen.insert(std::sync::Arc::as_ptr(&project)) {
            return;
        }
        out.push(project.clone());
        let referenced = project.referenced.get_or_init(|| project.references.iter().map(|path| std::sync::Arc::downgrade(&self.at(path, linked))).collect());
        for reference in referenced.iter().filter_map(std::sync::Weak::upgrade) {
            self.add(reference, depth + 1, out, seen, linked);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_that_reference_each_other_are_each_loaded_once() {
        // Three projects that list one another under `references` with
        // `../name`: however a path to one is spelled, it is one project.
        let dir = std::env::temp_dir().join(format!("detangle-project-references-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, others) in [("a", ["b", "c"]), ("b", ["a", "c"]), ("c", ["a", "b"])] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            let refs: Vec<String> = others.iter().map(|o| format!(r#"{{ "path": "../{o}" }}"#)).collect();
            std::fs::write(dir.join(name).join("tsconfig.json"), format!(r#"{{ "include": ["src"], "references": [{}] }}"#, refs.join(", "))).unwrap();
        }
        let projects = Projects::default();
        let listed = |dir: &Path| {
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
            entries.filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("tsconfig") && n.ends_with(".json"))).collect()
        };
        let found = projects.above(&dir.join("a"), &dir, &|_: &Path, _: &str| None, &listed);
        let mut names: Vec<String> = found.iter().map(|p| p.tsconfig.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/")).collect();
        names.sort();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(names, ["a/tsconfig.json", "b/tsconfig.json", "c/tsconfig.json"]);
    }

    /// A tsconfig and where its `extends` points are read once, until the
    /// scan makes a new resolver and has everything forgotten: then a
    /// changed file, and a base that has come since, are read from the disk.
    #[test]
    fn a_changed_tsconfig_is_read_again_by_the_next_resolver() {
        let dir = std::env::temp_dir().join(format!("detangle-tsconfig-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tsconfig = dir.join("tsconfig.json");
        let none: Workspace = &|_: &str| None;
        std::fs::write(&tsconfig, r#"{ "extends": "./base.json", "compilerOptions": { "customConditions": ["one"] } }"#).unwrap();
        assert_eq!(custom_conditions(&tsconfig, none), ["one"]);
        assert!(matches!(base(&dir, "./base.json", none), Base::Missing));
        // (Another test's resolver may forget in between: only what follows a `forget` is certain.)
        std::fs::write(&tsconfig, r#"{ "extends": "./base.json" }"#).unwrap();
        std::fs::write(dir.join("base.json"), r#"{ "compilerOptions": { "customConditions": ["two"] } }"#).unwrap();
        forget();
        assert_eq!(custom_conditions(&tsconfig, none), ["two"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A program is only asked about a file where its `files` and `include`
    /// point: nothing it names lies elsewhere.
    #[test]
    fn a_root_file_is_under_what_the_tsconfig_names() {
        let dir = std::env::temp_dir().join(format!("detangle-roots-under-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let none: Workspace = &|_: &str| None;
        let tsconfigs = [
            ("a/tsconfig.json", r#"{}"#),
            ("a/tsconfig.src.json", r#"{ "include": ["src"], "exclude": ["src/gen"] }"#),
            ("a/tsconfig.files.json", r#"{ "files": ["main.ts", "../b/[id]/page.ts"], "include": ["types/*.d.ts"] }"#),
            ("a/tsconfig.up.json", r#"{ "include": ["../b/**/*.ts", "./src/**/*"] }"#),
            ("a/tsconfig.star.json", r#"{ "compilerOptions": { "allowJs": true }, "include": ["*/lib", "s?c/*.js"] }"#),
            ("a/tsconfig.config.json", r#"{ "include": ["${configDir}/src/x.ts"] }"#),
            ("[b]/tsconfig.json", r#"{ "include": ["src"] }"#),
        ];
        let files = [
            "a/main.ts", "a/src/x.ts", "a/src/gen/y.ts", "a/src/deep/er/z.tsx", "a/types/env.d.ts", "a/types/more/env.d.ts", "a/pkg/lib/i.ts", "a/src/i.js",
            "b/x.ts", "b/[id]/page.ts", "b/deep/y.ts", "[b]/src/x.ts", "[b]/x.ts", "c/x.ts", "a.ts",
        ];
        let mut named = 0;
        for (tsconfig, body) in tsconfigs {
            std::fs::create_dir_all(dir.join(tsconfig).parent().unwrap()).unwrap();
            std::fs::write(dir.join(tsconfig), body).unwrap();
            // The project of a tsconfig governs no file of a directory it can't name one in.
            let project = Project::load(&dir.join(tsconfig), none);
            for file in files.map(|f| dir.join(f)) {
                assert!(!project.governs(&file) || project.may_govern_in(file.parent().unwrap()), "{tsconfig}: {}", file.display());
            }
            for wildcards in [false, true] {
                let roots = Roots::read(&dir.join(tsconfig), none, wildcards);
                for file in files.map(|f| dir.join(f)) {
                    let contains = roots.contains(&file);
                    named += usize::from(contains);
                    assert!(!contains || roots.may_hold(file.parent().unwrap()), "{tsconfig}: {}", file.display());
                }
            }
        }
        // A backslash in a file's own name is no way under a folder: the
        // file is under what it is in, as the disk has it.
        if cfg!(unix) {
            std::fs::write(dir.join("a/tsconfig.deep.json"), r#"{ "include": ["src/deep"] }"#).unwrap();
            let roots = Roots::read(&dir.join("a/tsconfig.deep.json"), none, true);
            let odd = dir.join("a").join("src\\deep\\z.ts");
            assert!(!roots.contains(&odd) && !roots.may_hold(odd.parent().unwrap()));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        // The tsconfigs name files in every way, and a directory nothing points at is left out.
        assert_eq!(named, 44);
        let roots = Roots { allow_js: false, unnamed: false, files: vec![], include: None, exclude: None, under: vec![PathBuf::from("/p/src"), PathBuf::from("/p/main.ts")], as_written: cfg!(unix) };
        assert!(roots.may_hold(Path::new("/p/src")) && roots.may_hold(Path::new("/p/src/a/b")) && roots.may_hold(Path::new("/p")));
        assert!(!roots.may_hold(Path::new("/p/lib")) && !roots.may_hold(Path::new("/")) && !roots.may_hold(Path::new("/p/srcs")));
    }

    /// A path is under another by its text as `Path::starts_with` has it,
    /// however the two are written.
    #[test]
    fn a_path_is_under_another_by_its_text_as_by_its_parts() {
        let paths = [
            "/", "/a", "/a/b", "/a/bc", "/a/b/c.ts", "/a/b/c.ts/d", "/a//b", "/a/./b", "/a/b/", "/a/b/.", "/a/b/..", "/a/../b", "/.", "/..", "/.a", "//", "//a", "/a/.b",
            "/a/b./c", "", ".", "..", "./", "./a", "./a/b", "../a", "a", "a/", "a/b", "a/.b", "a/./b", "a//b", ".a", "ab", "a/b/c", "\\a", "/a\\b", "/a/b\\c", "/a/été", "/a/ét",
        ];
        let mut told = 0;
        for file in paths.map(Path::new) {
            for dir in paths.map(Path::new) {
                assert_eq!(is_under(file, dir), file.starts_with(dir), "{file:?} under {dir:?}");
                told += usize::from(as_written(file).is_some() && as_written(dir).is_some());
            }
        }
        // Most are told from the text, on Unix; none elsewhere.
        assert_eq!(told, if cfg!(unix) { 28 * 28 } else { 0 });
    }

    /// A pattern of a plain shape matches what the glob it is written as
    /// matches, and the usual patterns of a tsconfig are all of one.
    #[test]
    fn a_plain_pattern_matches_as_its_glob_does() {
        let patterns = [
            "/p/src", "/p/src/", "/p/src/main.ts", "/p", "/", "", "/p/a,b", "/p/s.c", "/p/src/**/*", "/p/**/*", "/**/*", "/p/src/*", "/*", "/p/src/**/*.ts",
            "/p/**/*.d.ts", "/p/src/*.ts", "/p/*.config.js", "/p/src/**/*.ts/**/*", "/p/src/*.ts/**/*", "/p/src/**/*/**/*", "/p/src/*/**/*", "/p/**/*.tsx",
            "/p/src/**/*x", "/p/src/*x/**/*", "/p/**/*c/**/*", "/p/+(x)/**/*", "/p/**", "/p/**/", "/p/src/**", "/p/s*c", "/p/s?c/*.ts", "/p/**/src/*", "/p/*/src",
            "/p/*/*.ts", "/p/**/*.{ts,tsx}", "/p/[[]id[]]/**/*", "/p/src/**/**/*", "/p/src/***", "/p/src/*.t*", "/p/src/**/*.ts/x", "/p/src/**/*a/b/**/*",
            "/p/src\\x/*", "/p/src/*/", "/p/src/**/*/", "p/src/**/*", "src", "*", "**/*", "*.ts", "/p/src/**/*é", "/p/été/*",
        ];
        let paths = [
            "/p", "/p/", "/p/src", "/p/src/", "/p/src/main.ts", "/p/src/main.tsx", "/p/src/a/b/main.ts", "/p/src/a.ts/b", "/p/src/a.ts/b/c.ts", "/p/src/.ts", "/p/src/x",
            "/p/src/ax/b", "/p/src/a/bx/c", "/p/src//x", "/p/srcs/a.ts", "/p/a.config.js", "/p/a/b.config.js", "/p/env.d.ts", "/p/a/env.d.ts", "/p/a,b", "/p/sxc",
            "/p/sxc/a.ts", "/p/a/src", "/p/a/src/b", "/p/a/b/src/c", "/p/[id]/x", "/p/+(x)/y", "/p/src/a/b", "/p/src/a/b/c", "/q/src/a.ts", "/", "", "/x", "/x/y",
            "p/src/a", "src", "a.ts", "a/b.ts", "/p/src/caf\u{e9}", "/p/\u{e9}t\u{e9}/a", "/p/src/a\nb.ts", "/p/src\\x/a", "/p/src/main.ts/", "/p/src/a/",
        ];
        let mut plain = 0;
        for pattern in patterns {
            let glob = globset::GlobBuilder::new(pattern).literal_separator(true).build().map(|g| g.compile_matcher());
            let Some(p) = Plain::new(pattern) else { continue };
            plain += 1;
            let glob = glob.unwrap_or_else(|e| panic!("{pattern}: {e}"));
            for path in paths {
                // As `Roots` hands them over: with forward slashes, which the glob makes of them itself on Windows.
                let path = if cfg!(windows) { path.replace('\\', "/") } else { path.to_string() };
                assert_eq!(p.is_match(&path), glob.is_match(&path), "{pattern} on {path}");
            }
        }
        assert_eq!(plain, 29);
        assert_eq!(Plain::new("/p/src/**/*.ts/**/*"), Some(Plain::Wild { dir: "/p/src/".into(), deep: true, end: ".ts".into(), below: true }));
        assert_eq!(Plain::new("/p/*"), Some(Plain::Wild { dir: "/p/".into(), deep: false, end: "".into(), below: false }));
        // In a set they are tried with the patterns of every other shape.
        let set = |patterns: &[&str]| Patterns::new(patterns.iter().map(|p| p.to_string())).unwrap();
        let usual = set(&["/p/src", "/p/src/**/*", "/p/**/*.ts", "/p/**/*.ts/**/*", "/p/types/*.d.ts", "/p/**/*", "/p/**/*/**/*"]);
        assert!(usual.other.is_none() && usual.is_match("/p/a/b.ts") && !usual.is_match("/q/a.ts"));
        let mixed = set(&["/p/src", "/p/{a,b}/*.ts", "/p/[unclosed"]);
        assert!(mixed.other.is_some() && mixed.plain.len() == 1);
        assert!(mixed.is_match("/p/src") && mixed.is_match("/p/a/x.ts") && !mixed.is_match("/p/c/x.ts") && !mixed.is_match("/p/src/x.ts"));
        assert!(!set(&[]).is_match("/p/src"));
    }

    #[test]
    fn a_compiler_option_is_found_however_long_the_chain_and_a_loop_ends() {
        let dir = std::env::temp_dir().join(format!("detangle-tsconfig-chain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A tsconfig is read once until `forget`: each rewrite below is followed by one.
        for n in 0..12 {
            std::fs::write(dir.join(format!("c{n}.json")), format!("{{ \"extends\": \"./c{}.json\" }}", n + 1)).unwrap();
        }
        forget();
        std::fs::write(dir.join("c12.json"), "{ \"compilerOptions\": { \"verbatimModuleSyntax\": true } }").unwrap();
        forget();
        assert_eq!(compiler_option(&dir.join("c0.json"), "verbatimModuleSyntax"), Some(Value::Bool(true)));
        // Configs that extend each other: the search ends without an answer.
        std::fs::write(dir.join("c12.json"), "{ \"extends\": \"./c0.json\" }").unwrap();
        forget();
        assert_eq!(compiler_option(&dir.join("c0.json"), "verbatimModuleSyntax"), None);
        // Each of 24 configs extends the next twice: read once each, not 2^24 times.
        for n in 0..24 {
            std::fs::write(dir.join(format!("d{n}.json")), format!("{{ \"extends\": [\"./d{0}.json\", \"./d{0}.json\"] }}", n + 1)).unwrap();
        }
        forget();
        std::fs::write(dir.join("d24.json"), "{}").unwrap();
        forget();
        let started = std::time::Instant::now();
        assert_eq!(compiler_option(&dir.join("d0.json"), "verbatimModuleSyntax"), None);
        // The same with the last extending the first again.
        std::fs::write(dir.join("d24.json"), "{ \"extends\": \"./d0.json\" }").unwrap();
        forget();
        assert_eq!(compiler_option(&dir.join("d0.json"), "verbatimModuleSyntax"), None);
        // What a later base sets is still found past an earlier loop.
        std::fs::write(dir.join("d24.json"), "{ \"extends\": [\"./set.json\", \"./d0.json\"] }").unwrap();
        std::fs::write(dir.join("set.json"), "{ \"compilerOptions\": { \"verbatimModuleSyntax\": true } }").unwrap();
        forget();
        assert_eq!(compiler_option(&dir.join("d0.json"), "verbatimModuleSyntax"), Some(Value::Bool(true)));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn candidates_follow_typescript_matching() {
        let f = Fallback {
            tsconfig: PathBuf::from("/p/tsconfig.json"),
            missing: vec![],
            workspace: vec![],
            paths: vec![
                ("@app/*".into(), vec!["src/app/*".into(), "gen/*".into()]),
                ("@app/core/*".into(), vec!["core/*".into()]),
                ("exact".into(), vec!["lib/exact.ts".into()]),
                ("*.css".into(), vec!["styles/*.css".into()]),
            ],
            paths_base: PathBuf::from("/p"),
            base_url: Some(PathBuf::from("/p/src")),
            roots: None,
        };
        let names = |s: &str, strict| f.candidates(s, strict, true).iter().map(|p| p.to_string_lossy().replace('\\', "/")).collect::<Vec<_>>();
        let c = |s: &str| names(s, false);
        assert_eq!(c("@app/x"), ["/p/src/app/x", "/p/gen/x", "/p/src/@app/x"]);
        assert_eq!(c("@app/core/y"), ["/p/core/y", "/p/src/@app/core/y"]); // longest prefix wins
        assert_eq!(c("exact"), ["/p/lib/exact.ts", "/p/src/exact"]);
        assert_eq!(c("theme.css"), ["/p/styles/theme.css", "/p/src/theme.css"]);
        // A `*` that matches nothing: as the resolver has it, and as TypeScript.
        assert_eq!(c("@app/"), ["/p/src/app/", "/p/gen/", "/p/src/@app/"]);
        assert_eq!(names("@app/", true), ["/p/src/app/*", "/p/gen/*", "/p/src/@app/"]);
        assert_eq!(names("@app/x", true), c("@app/x"));
        assert_eq!(c("lodash"), ["/p/src/lodash"]);
        assert!(c("./a").is_empty());
        // Without `then_base`, `baseUrl` is only for what no pattern matches.
        assert_eq!((f.candidates("@app/x", false, false).len(), f.candidates("lodash", false, false)), (2, vec![PathBuf::from("/p/src").join("lodash")]));
        // A rooted path is no name either, on Windows as elsewhere.
        assert!(c("/a").is_empty() && c("/p/src/a").is_empty());
    }

    #[test]
    fn module_suffixes_go_before_the_extension() {
        assert_eq!(suffixed("./a", ".web"), ["./a.web", "./a/index.web"]);
        assert_eq!(suffixed("./a.js", ".web"), ["./a.web.ts", "./a.web.tsx", "./a.web.d.ts", "./a.web.js", "./a.web.jsx"]);
        assert_eq!(suffixed("/p/a.d.mts", ".ios"), ["/p/a.ios.mts", "/p/a.ios.d.mts", "/p/a.ios.mjs"]);
        assert_eq!(suffixed("./a", ""), ["./a"]);
    }

    #[test]
    fn substituted_extensions_follow_typescript() {
        assert_eq!(substituted("./a.ts"), ["./a.ts", "./a.tsx", "./a.d.ts", "./a.js", "./a.jsx"]);
        assert_eq!(substituted("./a.d.ts"), substituted("./a.ts"));
        assert_eq!(substituted("../b/a.jsx"), ["../b/a.tsx", "../b/a.ts", "../b/a.d.ts", "../b/a.jsx", "../b/a.js"]);
        assert_eq!(substituted("./a.d.mts"), ["./a.mts", "./a.d.mts", "./a.mjs"]);
        assert_eq!(substituted("./a.cjs"), ["./a.cts", "./a.d.cts", "./a.cjs"]);
        assert!(substituted("./a").is_empty() && substituted("./a.json").is_empty() && substituted("./a.ts?raw").is_empty());
    }
}
