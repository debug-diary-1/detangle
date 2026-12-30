//! Moves declarations out of a module that sits in an import cycle, so the
//! import that held the cycle can point somewhere below it.
//!
//! For a circular import A → B, the names A takes from B are followed to
//! the declarations that define them and on to everything those need, in B
//! and in the other modules of the cycle. If all of that is inert (loading
//! it only defines names) it goes to a new module next to each file it came
//! from, which imports nothing from the cycle. The old module imports what
//! it still uses and re-exports what it exported, so other importers keep
//! working; the importers inside the cycle import from the new module.
//!
//! The text of a moved declaration isn't touched: the diff holds moved
//! declarations and changed import/export lines, nothing else.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use super::decls::{Decls, Kind, Use};
use super::model::{Edit, ImportName, Imported, apply_edits, rewritable};
use super::{Candidate, Ctx};
use crate::graph::{Graph, ModuleKind};

pub const KIND: &str = "move";

/// Candidates per round: each one costs a rebuild of the graph.
const MAX_CANDIDATES: usize = 24;
/// A plan that moves more than this many lines isn't a fix, it's a rewrite.
const MAX_LINES: usize = 1500;
/// Less when declarations of several files end up in one new module.
const MAX_LINES_TOGETHER: usize = 400;

fn debug() -> bool {
    std::env::var_os("DETANGLE_FIX_DEBUG").is_some()
}

fn why(m: usize, name: &str, reason: impl Fn() -> String) {
    if debug() {
        eprintln!("move:   [{m}] {name}: {}", reason());
    }
}

/// Declarations of one module that can move together: the ones that define
/// a name and everything in the module they need.
struct Local {
    items: BTreeSet<usize>,
    /// Values the items import from other modules of the cycle.
    cross: Vec<(usize, Imported)>,
}

/// What moves, for one import to stop being circular.
#[derive(Default, Clone)]
struct Plan {
    /// Module → the statements that leave it.
    parts: BTreeMap<usize, BTreeSet<usize>>,
    /// Modules of the cycle the moved code would still import.
    deps: BTreeSet<usize>,
    /// Names a module of the cycle only passes on (`export { x } from`),
    /// with the module outside the cycle they come from: nothing to move,
    /// the importer can go to the source.
    via: BTreeMap<(usize, String), usize>,
}

/// Where a part goes.
struct Target {
    path: PathBuf,
    /// The module, when the file exists already.
    existing: Option<usize>,
    /// Put the code after the imports rather than at the end, and leave no
    /// re-export behind (the part moves into its only user).
    into_user: bool,
    /// A new module above the old one: it may import the old module, which
    /// keeps nothing of it, so every importer is pointed at the new one.
    up: bool,
}

thread_local! {
    /// Parsed files, kept from one round of proposals to the next: most
    /// files don't change in between.
    static PARSED: RefCell<HashMap<PathBuf, Rc<Decls>>> = RefCell::new(HashMap::new());
}

fn parsed(path: &Path, source: String) -> Rc<Decls> {
    PARSED.with(|cache| {
        let mut cache = cache.borrow_mut();
        match cache.get(path) {
            Some(d) if d.source == source => d.clone(),
            _ => {
                let d = Rc::new(Decls::parse(path, &source));
                cache.insert(path.to_path_buf(), d.clone());
                d
            }
        }
    })
}

/// (module, name) → what moves with the name, once worked out.
type Locals = HashMap<(usize, String), Option<Rc<Local>>>;

struct World<'a> {
    ctx: &'a Ctx<'a>,
    g: &'a Graph,
    files: RefCell<HashMap<usize, Option<Rc<Decls>>>>,
    resolved: RefCell<HashMap<usize, Rc<HashMap<String, usize>>>>,
    locals: RefCell<Locals>,
    packages: RefCell<HashMap<PathBuf, Option<PathBuf>>>,
}

/// An import to write in a destination.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Need {
    spec: String,
    imported: Imported,
    local: String,
    type_only: bool,
}

/// The style imports are written in, taken from the file.
#[derive(Clone)]
struct Style {
    quote: char,
    semi: &'static str,
}

impl Style {
    fn of(d: &Decls) -> Style {
        match d.model.imports.first() {
            Some(i) => {
                let q = d.source[i.source_span.start as usize..].chars().next().unwrap_or('"');
                let semi = if d.source[..i.span.end as usize].ends_with(';') { ";" } else { "" };
                Style { quote: if q == '\'' { '\'' } else { '"' }, semi }
            }
            None => {
                let semi = if d.items.iter().any(|i| d.source[..i.end].ends_with(';')) || d.items.is_empty() { ";" } else { "" };
                Style { quote: if d.source.matches('\'').count() > d.source.matches('"').count() { '\'' } else { '"' }, semi }
            }
        }
    }

    fn quoted(&self, spec: &str) -> String {
        format!("{q}{spec}{q}", q = self.quote)
    }
}

/// `import [type] default, { a, b } from "spec";`, wrapped the way the
/// common formatter does when it doesn't fit on a line.
fn print_named(keyword: &str, type_only: bool, default: Option<&str>, named: &[String], quoted: &str, semi: &str) -> String {
    let ty = if type_only { " type" } else { "" };
    let head = match default {
        Some(d) if named.is_empty() => return format!("{keyword}{ty} {d} from {quoted}{semi}"),
        Some(d) => format!("{keyword}{ty} {d}, "),
        None => format!("{keyword}{ty} "),
    };
    let one = format!("{head}{{ {} }} from {quoted}{semi}", named.join(", "));
    if one.len() <= 80 {
        return one;
    }
    let mut s = format!("{head}{{\n");
    for n in named {
        s.push_str("  ");
        s.push_str(n);
        s.push_str(",\n");
    }
    s.push_str(&format!("}} from {quoted}{semi}"));
    s
}

fn spec_text(d: &Decls, n: &ImportName, strip_type: bool) -> String {
    let from = if strip_type { n.type_modifier.map_or(n.span.start, |m| m.end) } else { n.span.start } as usize;
    d.source[from..n.span.end as usize].to_string()
}

fn need_text(n: &Need, inline_type: bool) -> String {
    let ty = if inline_type { "type " } else { "" };
    match &n.imported {
        Imported::Named(i) if *i == n.local => format!("{ty}{i}"),
        Imported::Named(i) => format!("{ty}{i} as {}", n.local),
        _ => n.local.clone(),
    }
}

/// Import statements for the needs, one per specifier and kind.
fn print_needs(needs: &[Need], style: &Style) -> String {
    let mut order: Vec<(&str, bool)> = vec![];
    for n in needs {
        if !order.contains(&(n.spec.as_str(), n.type_only)) {
            order.push((&n.spec, n.type_only));
        }
    }
    let mut out = String::new();
    for (spec, type_only) in order {
        let group: Vec<&Need> = needs.iter().filter(|n| n.spec == spec && n.type_only == type_only).collect();
        let quoted = style.quoted(spec);
        for n in group.iter().filter(|n| n.imported == Imported::Namespace) {
            let ty = if type_only { " type" } else { "" };
            out.push_str(&format!("import{ty} * as {} from {quoted}{}\n", n.local, style.semi));
        }
        let default = group.iter().find(|n| n.imported == Imported::Default).map(|n| n.local.as_str());
        let named: Vec<String> = group.iter().filter(|n| matches!(n.imported, Imported::Named(_))).map(|n| need_text(n, false)).collect();
        match (default, named.is_empty()) {
            (None, true) => {}
            // `import type D, { A }` isn't allowed.
            (Some(d), false) if type_only => {
                out.push_str(&print_named("import", true, Some(d), &[], &quoted, style.semi));
                out.push('\n');
                out.push_str(&print_named("import", true, None, &named, &quoted, style.semi));
                out.push('\n');
            }
            _ => {
                out.push_str(&print_named("import", type_only, default, &named, &quoted, style.semi));
                out.push('\n');
            }
        }
    }
    out
}

/// Edits that delete the ranges (whole lines), leaving the blank lines
/// around them as a formatter would: one between statements, none at the
/// end of the file.
fn removal(source: &str, mut ranges: Vec<(usize, usize)>) -> Vec<Edit> {
    ranges.sort();
    let mut merged: Vec<(usize, usize)> = vec![];
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if source[last.1..start].trim().is_empty() => last.1 = end,
            _ => merged.push((start, end)),
        }
    }
    merged
        .into_iter()
        .map(|(mut start, mut end)| {
            let after = &source[end..];
            if after.trim().is_empty() {
                // Last in the file: the blank lines before go too.
                end = source.len();
                let kept = source[..start].trim_end().len();
                start = (kept + 1).min(start);
            } else if start == 0 || source[..start].ends_with("\n\n") {
                end += after.len() - after.trim_start_matches('\n').len();
            }
            Edit { start, end, text: String::new() }
        })
        .collect()
}

/// Where a new import or re-export goes: after the run of imports and
/// re-exports the file starts with. The flag says there is no such run (the
/// new statement is the first thing in the file, after its header).
fn head_end(d: &Decls) -> (usize, bool) {
    let mut end = None;
    for item in &d.items {
        match item.kind {
            Kind::Import => end = Some(item.full_end),
            Kind::ReExport if end.is_some() => end = Some(item.full_end),
            _ => break,
        }
    }
    match end {
        Some(e) => (e, false),
        None => (d.items.first().map_or(d.source.len(), |i| i.full_start), true),
    }
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn relative(from_dir: &Path, to: &Path) -> String {
    let (from, to) = (normalize(from_dir), normalize(to));
    let (f, t): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec![];
    for _ in common..f.len() {
        parts.push("..".into());
    }
    for c in &t[common..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    let s = parts.join("/");
    if s.starts_with("..") { s } else { format!("./{s}") }
}

const EXTENSIONS: &[&str] = &[".d.ts", ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];

fn extension_of(spec: &str) -> Option<&'static str> {
    EXTENSIONS.iter().copied().find(|e| spec.ends_with(e))
}

fn strip_extension(s: &str) -> &str {
    extension_of(s).map_or(s, |e| &s[..s.len() - e.len()])
}

/// The specifier for `to` from a file in `from_dir`, written the way
/// `like` (another relative specifier of the same file) is: with or
/// without an extension, `.js` for a TypeScript file where that's the habit.
fn specifier_for(from_dir: &Path, to: &Path, like: Option<&str>) -> String {
    let rel = relative(from_dir, to);
    let stem = strip_extension(&rel).to_string();
    let actual = extension_of(&rel).unwrap_or("");
    match like.and_then(extension_of) {
        None => stem,
        Some(e) if e.starts_with(".j") || e == ".mjs" || e == ".cjs" => {
            let js = match actual {
                ".mts" | ".mjs" => ".mjs",
                ".cts" | ".cjs" => ".cjs",
                ".jsx" => ".jsx",
                ".tsx" if e == ".jsx" => ".jsx",
                _ => ".js",
            };
            format!("{stem}{js}")
        }
        Some(_) => format!("{stem}{actual}"),
    }
}

/// A relative specifier written in `from_dir`, as it reads from `to_dir`.
fn rebase(spec: &str, from_dir: &Path, to_dir: &Path) -> String {
    if !spec.starts_with('.') || normalize(from_dir) == normalize(to_dir) {
        return spec.to_string();
    }
    let slash = spec.ends_with('/');
    let mut s = relative(to_dir, &from_dir.join(spec));
    if slash {
        s.push('/');
    }
    s
}

/// Words of a file name: `fooBar`, `foo-bar`, `foo_bar`, `FooBar`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Case {
    Camel,
    Pascal,
    Kebab,
    Snake,
    Dot,
}

fn case_of(stem: &str) -> Option<Case> {
    if stem.contains('-') {
        Some(Case::Kebab)
    } else if stem.contains('_') {
        Some(Case::Snake)
    } else if stem.contains('.') {
        Some(Case::Dot)
    } else if stem.chars().next().is_some_and(char::is_uppercase) {
        Some(Case::Pascal)
    } else if stem.chars().any(char::is_uppercase) {
        Some(Case::Camel)
    } else {
        None
    }
}

fn with_suffix(stem: &str, suffix: &str, case: Case) -> String {
    let lower = suffix.to_lowercase();
    match case {
        Case::Camel | Case::Pascal => format!("{stem}{suffix}"),
        Case::Kebab => format!("{stem}-{lower}"),
        Case::Snake => format!("{stem}_{lower}"),
        Case::Dot => format!("{stem}.{lower}"),
    }
}

impl<'a> World<'a> {
    fn path(&self, m: usize) -> PathBuf {
        self.g.root.join(&self.g.modules[m].id)
    }

    fn decls(&self, m: usize) -> Option<Rc<Decls>> {
        if let Some(d) = self.files.borrow().get(&m) {
            return d.clone();
        }
        let module = &self.g.modules[m];
        let path = self.path(m);
        let d = (module.kind == ModuleKind::Local && module.scanned && rewritable(&path))
            .then(|| self.ctx.read(&path))
            .flatten()
            .filter(|s| !s.contains('\r'))
            .map(|s| parsed(&path, s))
            .filter(|d| d.ok);
        self.files.borrow_mut().insert(m, d.clone());
        d
    }

    /// Specifier → module, for the imports of `m`.
    fn resolved(&self, m: usize) -> Rc<HashMap<String, usize>> {
        if let Some(r) = self.resolved.borrow().get(&m) {
            return r.clone();
        }
        let mut map = HashMap::new();
        for &e in &self.g.out[m] {
            let edge = &self.g.edges[e];
            for (s, _) in edge.imports() {
                map.insert(s.to_string(), edge.to);
            }
        }
        let r = Rc::new(map);
        self.resolved.borrow_mut().insert(m, r.clone());
        r
    }

    /// The folder of the nearest package.json.
    fn package_of(&self, m: usize) -> Option<PathBuf> {
        let path = self.path(m);
        let mut dir = path.parent();
        while let Some(d) = dir {
            if let Some(known) = self.packages.borrow().get(d) {
                return known.clone();
            }
            if d.join("package.json").is_file() {
                self.packages.borrow_mut().insert(d.to_path_buf(), Some(d.to_path_buf()));
                return Some(d.to_path_buf());
            }
            if d == self.g.root {
                break;
            }
            dir = d.parent();
        }
        None
    }

    /// Whether code of one file is valid in the other: the same extension.
    fn same_language(&self, a: usize, b: usize) -> bool {
        extension_of(&self.g.modules[a].id) == extension_of(&self.g.modules[b].id)
    }

    fn same_cycle(&self, a: usize, b: usize) -> bool {
        self.g.cycle_of[a].is_some() && self.g.cycle_of[a] == self.g.cycle_of[b]
    }

    /// Whether loading the statement only defines names, wherever it is.
    fn movable(&self, m: usize, d: &Decls, i: usize) -> bool {
        let item = &d.items[i];
        if item.kind != Kind::Decl || !item.inert || item.located {
            return false;
        }
        // A call as the module loads is let through when it's into a
        // library and no code of the module runs before it.
        let resolved = self.resolved(m);
        item.calls.iter().all(|c| {
            let library = d.bindings.get(c).is_some_and(|&(di, _)| {
                let spec = &d.model.imports[di].specifier;
                resolved.get(spec).is_some_and(|&t| match self.g.modules[t].kind {
                    ModuleKind::Npm | ModuleKind::Builtin => true,
                    // Another package of the same repository.
                    ModuleKind::Local => !spec.starts_with('.') && self.package_of(t).is_some() && self.package_of(t) != self.package_of(m),
                    ModuleKind::Unresolved => false,
                })
            });
            library && !d.items[..i].iter().any(|x| x.kind == Kind::Other || (x.kind == Kind::Decl && (!x.inert || !x.calls.is_empty())))
        })
    }

    /// For A → B, the other way out: the declarations of A that use B, with
    /// everything in A that uses them, lifted into a module above A. A keeps
    /// nothing of them (it would import B again through the new module), so
    /// this only works when every importer can be pointed at the new module.
    fn plan_up(&self, a: usize, bs: &[usize]) -> Option<(Plan, Vec<usize>)> {
        let d = self.decls(a)?;
        let resolved = self.resolved(a);
        let mut from_b: HashSet<&str> = HashSet::new();
        for decl in d.model.imports.iter().filter(|i| resolved.get(&i.specifier).is_some_and(|t| bs.contains(t))) {
            if decl.bare {
                return None;
            }
            if !decl.type_only {
                from_b.extend(decl.names.iter().filter(|n| !n.inline_type).map(|n| n.local.as_str()));
            }
        }
        let value = |u: &Use| u.value || !d.erases;
        let mut set: BTreeSet<usize> =
            (0..d.items.len()).filter(|&i| d.items[i].uses.iter().any(|(n, u)| from_b.contains(n.as_str()) && value(u))).collect();
        if set.is_empty() {
            return None;
        }
        loop {
            let names: HashSet<&String> = set.iter().flat_map(|&i| &d.items[i].names).collect();
            let mut more: BTreeSet<usize> = BTreeSet::new();
            for (i, item) in d.items.iter().enumerate() {
                if set.contains(&i) {
                    // What it needs of the file and the file doesn't export
                    // comes along, and so does what it assigns to (an
                    // import can't be assigned).
                    for (n, u) in item.uses.iter().filter(|(n, _)| !names.contains(n)) {
                        if u.write || !d.exports(n) {
                            more.extend(d.declared.get(n).into_iter().flatten().copied());
                        }
                    }
                } else if item.kind != Kind::Import && item.uses.keys().any(|n| names.contains(n)) {
                    // What uses it goes up with it.
                    more.insert(i);
                }
            }
            let before = set.len();
            set.extend(more);
            if set.len() == before {
                break;
            }
        }
        let names: HashSet<&String> = set.iter().flat_map(|&i| &d.items[i].names).collect();
        if set.iter().any(|&i| !self.movable(a, &d, i) || d.items[i].names.iter().any(|n| d.exports_renamed(n)))
            || names.iter().any(|n| d.declared[*n].iter().any(|i| !set.contains(i)))
        {
            return None;
        }
        // Something has to stay for the module to still be one.
        if !d.items.iter().enumerate().any(|(i, item)| item.kind == Kind::Decl && !set.contains(&i)) {
            return None;
        }
        // An entry point's exports are someone else's to import.
        let stem = self.path(a).file_name().map(|f| strip_extension(&f.to_string_lossy()).to_string()).unwrap_or_default();
        if matches!(stem.as_str(), "index" | "main" | "mod") {
            return None;
        }
        // Every importer of the names has to be reachable.
        let mut imported: HashSet<&String> = HashSet::new();
        let mut passed_on = false;
        let mut importers: BTreeSet<usize> = BTreeSet::new();
        for &e in &self.g.inc[a] {
            let edge = &self.g.edges[e];
            let x = edge.from;
            if edge.imports().iter().any(|(_, f)| f.dynamic || f.require || f.amd || f.exotic != 0 || f.jsdoc || f.triple_slash) {
                return None;
            }
            let xd = self.decls(x)?;
            let xr = self.resolved(x);
            let to_a = |spec: &String| xr.get(spec) == Some(&a);
            if xd.model.imports.iter().filter(|i| to_a(&i.specifier)).any(|i| i.bare || i.names.iter().any(|n| !matches!(n.imported, Imported::Named(_))))
                || xd.stars.iter().any(|s| to_a(&s.specifier) && s.named)
                || xd.reexports.iter().any(|(_, imported, spec)| to_a(spec) && names.contains(imported))
            {
                return None;
            }
            passed_on |= xd.stars.iter().any(|s| to_a(&s.specifier));
            for i in xd.model.imports.iter().filter(|i| to_a(&i.specifier)) {
                for n in &i.names {
                    if let Imported::Named(n) = &n.imported
                        && let Some(n) = names.get(n)
                    {
                        imported.insert(*n);
                    }
                }
            }
            importers.insert(x);
        }
        // An exported name nobody in the project imports is used from
        // outside it, where the old module has to keep exporting it.
        if !passed_on && names.iter().any(|n| d.exports(n) && !imported.contains(*n)) {
            return None;
        }
        let plan = Plan { parts: BTreeMap::from([(a, set)]), ..Default::default() };
        Some((plan, importers.into_iter().collect()))
    }

    /// The declarations of `name` in `m` with everything of `m` they need,
    /// or `None` when some of it can't move.
    fn local(&self, m: usize, name: &str) -> Option<Rc<Local>> {
        let key = (m, name.to_string());
        if let Some(l) = self.locals.borrow().get(&key) {
            return l.clone();
        }
        let l = self.local_uncached(m, name).map(Rc::new);
        self.locals.borrow_mut().insert(key, l.clone());
        l
    }

    fn local_uncached(&self, m: usize, name: &str) -> Option<Local> {
        let d = self.decls(m)?;
        let resolved = self.resolved(m);
        let mut local = Local { items: BTreeSet::new(), cross: vec![] };
        let mut names = vec![name.to_string()];
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            while let Some(n) = names.pop() {
                if !seen.insert(n.clone()) {
                    continue;
                }
                let Some(items) = d.declared.get(&n) else {
                    why(m, name, || format!("{n} isn't declared in the file"));
                    return None;
                };
                if d.exports_renamed(&n) {
                    return None;
                }
                for &i in items {
                    let item = &d.items[i];
                    if !self.movable(m, &d, i) {
                        why(m, name, || format!("{n} can't move: {:?}", d.source[item.start..item.end].lines().next()));
                        return None;
                    }
                    local.items.insert(i);
                    for (used, u) in &item.uses {
                        if item.names.contains(used) {
                            continue;
                        }
                        if d.declared.contains_key(used) {
                            // An exported type can be imported back as a type;
                            // anything else has to come along.
                            let type_back = !u.value && d.exports(used);
                            if !type_back {
                                names.push(used.clone());
                            }
                        } else if let Some(&(di, ni)) = d.bindings.get(used) {
                            let decl = &d.model.imports[di];
                            let value = (u.value || !d.erases) && !decl.type_only && !decl.names[ni].inline_type;
                            if let Some(&t) = resolved.get(&decl.specifier)
                                && value
                                && self.same_cycle(m, t)
                            {
                                local.cross.push((t, decl.names[ni].imported.clone()));
                            }
                        }
                    }
                }
            }
            // A function that assigns to a moved variable moves with it.
            let moved: HashSet<&String> = local.items.iter().flat_map(|&i| &d.items[i].names).collect();
            let writers: Vec<String> = d
                .items
                .iter()
                .enumerate()
                .filter(|(i, item)| !local.items.contains(i) && item.uses.iter().any(|(n, u)| u.write && moved.contains(n)))
                .filter_map(|(_, item)| (item.kind == Kind::Decl).then(|| item.names.first().cloned()).flatten())
                .collect();
            if writers.is_empty() {
                break;
            }
            names.extend(writers);
        }
        // What stays must not write to what leaves, and code that runs as
        // the module loads must not touch it: an importer of the new module
        // could see it before that code ran.
        let moved: HashSet<&String> = local.items.iter().flat_map(|&i| &d.items[i].names).collect();
        for (i, item) in d.items.iter().enumerate() {
            if local.items.contains(&i) {
                continue;
            }
            let runs = item.kind == Kind::Other || (item.kind == Kind::Decl && !item.inert);
            for (used, u) in &item.uses {
                if moved.contains(used) && (u.write || (runs && u.value && u.eager)) {
                    why(m, name, || format!("{used} is used as the module loads: {:?}", d.source[item.start..item.end].lines().next()));
                    return None;
                }
            }
        }
        Some(local)
    }

    /// Everything that has to move for `starts` to live outside the cycle.
    fn plan(&self, starts: &[(usize, String)]) -> Option<Plan> {
        let mut plan = Plan::default();
        let mut seen: HashSet<(usize, String)> = HashSet::new();
        let mut queue: Vec<(usize, String, bool)> = starts.iter().map(|(m, n)| (*m, n.clone(), true)).collect();
        while let Some((m, name, required)) = queue.pop() {
            if !seen.insert((m, name.clone())) {
                continue;
            }
            if let Some(t) = self.passed_on(m, &name) {
                plan.via.insert((m, name), t);
                continue;
            }
            match self.local(m, &name) {
                Some(l) => {
                    plan.parts.entry(m).or_default().extend(l.items.iter().copied());
                    for (t, imported) in &l.cross {
                        match imported {
                            Imported::Named(n) => queue.push((*t, n.clone(), false)),
                            _ => {
                                plan.deps.insert(*t);
                            }
                        }
                    }
                }
                None if required => return None,
                None => {
                    plan.deps.insert(m);
                }
            }
        }
        Some(plan)
    }

    /// Whether `a` is the only module that uses what the plan takes out of
    /// `b`: then it can simply live in `a`.
    fn only_user(&self, a: usize, b: usize, plan: &Plan) -> bool {
        if plan.parts.len() != 1 || !plan.via.is_empty() {
            return false;
        }
        let (Some(part), Some(d)) = (plan.parts.get(&b), self.decls(b)) else { return false };
        let names: HashSet<&String> = part.iter().flat_map(|&i| &d.items[i].names).collect();
        if self.remainder(&d, Some(part)).keys().any(|n| names.contains(n)) || self.decls(a).is_none() || !self.same_language(a, b) {
            return false;
        }
        self.g.inc[b].iter().all(|&e| {
            let edge = &self.g.edges[e];
            if edge.from == a {
                return true;
            }
            if edge.imports().iter().any(|(_, f)| f.dynamic || f.require || f.reexport || f.amd || f.exotic != 0) {
                return false;
            }
            let Some(x) = self.decls(edge.from) else { return false };
            let resolved = self.resolved(edge.from);
            x.model.imports.iter().filter(|i| resolved.get(&i.specifier) == Some(&b)).all(|i| {
                i.names.iter().all(|n| matches!(&n.imported, Imported::Named(i) if !names.contains(i)))
            })
        })
    }

    /// The module outside the cycle that `m` re-exports `name` from, under
    /// the same name.
    fn passed_on(&self, m: usize, name: &str) -> Option<usize> {
        let d = self.decls(m)?;
        if d.declared.contains_key(name) {
            return None;
        }
        let (_, _, spec) = d.reexports.iter().find(|(e, i, _)| e == name && i == name)?;
        let t = *self.resolved(m).get(spec)?;
        (!self.same_cycle(m, t) && self.g.cycle_of[t].is_none() && self.g.modules[t].kind == ModuleKind::Local).then_some(t)
    }

    /// Whether the new modules would import each other in a circle: the
    /// declarations depend on each other across files, and moving each next
    /// to its file only moves the cycle.
    fn parts_cyclic(&self, plan: &Plan) -> bool {
        self.parts_order(plan, false)
    }

    /// Whether a part reads a name of another part as the module loads: put
    /// in one file, the order of the statements would matter.
    fn parts_read_each_other(&self, plan: &Plan) -> bool {
        self.parts_order(plan, true)
    }

    fn parts_order(&self, plan: &Plan, eager_only: bool) -> bool {
        let mut edges: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for (&m, items) in &plan.parts {
            let Some(d) = self.decls(m) else { return true };
            let resolved = self.resolved(m);
            for &i in items {
                for (n, u) in &d.items[i].uses {
                    let Some(&(di, ni)) = d.bindings.get(n) else { continue };
                    let decl = &d.model.imports[di];
                    if !((u.value || !d.erases) && !decl.type_only && !decl.names[ni].inline_type) || (eager_only && !u.eager) {
                        continue;
                    }
                    if let (Some(&t), Imported::Named(name)) = (resolved.get(&decl.specifier), &decl.names[ni].imported)
                        && t != m
                        && let Some(part) = plan.parts.get(&t)
                        && let Some(td) = self.decls(t)
                        && td.declared.get(name).is_some_and(|x| x.iter().any(|i| part.contains(i)))
                    {
                        edges.entry(m).or_default().insert(t);
                    }
                }
            }
        }
        if eager_only {
            return !edges.is_empty();
        }
        // Kahn: what can't be ordered is on a cycle.
        let mut left: BTreeSet<usize> = plan.parts.keys().copied().collect();
        loop {
            let free: Vec<usize> = left.iter().copied().filter(|m| edges.get(m).is_none_or(|t| t.iter().all(|t| !left.contains(t)))).collect();
            if free.is_empty() {
                return !left.is_empty();
            }
            for m in free {
                left.remove(&m);
            }
        }
    }

    fn lines(&self, plan: &Plan) -> usize {
        plan.parts
            .iter()
            .map(|(&m, items)| {
                let d = self.decls(m).unwrap();
                items.iter().map(|&i| d.text(i).lines().count()).sum::<usize>()
            })
            .sum()
    }

    /// How the statements of `m` outside `part` use each top-level name.
    fn remainder(&self, d: &Decls, part: Option<&BTreeSet<usize>>) -> HashMap<String, Use> {
        let mut uses: HashMap<String, Use> = HashMap::new();
        for (i, item) in d.items.iter().enumerate() {
            if part.is_some_and(|p| p.contains(&i)) {
                continue;
            }
            for (n, u) in &item.uses {
                let e = uses.entry(n.clone()).or_default();
                e.value |= u.value;
                e.ty |= u.ty;
                e.eager |= u.eager;
                e.write |= u.write;
            }
        }
        uses
    }

    /// Whether A uses what it imports from B as types only, though the
    /// imports don't say so: the type-only rewrite takes care of it.
    fn only_types(&self, a: usize, b: usize) -> bool {
        let Some(d) = self.decls(a) else { return false };
        if !d.typescript {
            return false;
        }
        let resolved = self.resolved(a);
        let uses = self.remainder(&d, None);
        let mut any = false;
        for decl in d.model.imports.iter().filter(|i| !i.type_only && resolved.get(&i.specifier) == Some(&b)) {
            any = true;
            let types = !decl.bare
                && decl.names.iter().all(|n| {
                    let u = uses.get(&n.local).copied().unwrap_or_default();
                    n.inline_type || (u.ty && !u.value)
                });
            if !types {
                return false;
            }
        }
        any
    }

    /// The names A imports from B as values: what has to move for the
    /// import to go. `None` when the import can't be redirected name by name.
    fn wanted(&self, a: usize, b: usize) -> Option<Vec<String>> {
        let d = self.decls(a)?;
        let resolved = self.resolved(a);
        let uses = self.remainder(&d, None);
        let mut names = vec![];
        for decl in d.model.imports.iter().filter(|i| resolved.get(&i.specifier) == Some(&b)) {
            if decl.type_only {
                continue;
            }
            if decl.bare {
                return None;
            }
            for n in &decl.names {
                let u = uses.get(&n.local).copied().unwrap_or_default();
                let type_use = n.inline_type || (d.erases && u.ty && !u.value);
                if type_use {
                    continue;
                }
                match &n.imported {
                    Imported::Named(i) => names.push(i.clone()),
                    _ => return None,
                }
            }
        }
        (!names.is_empty()).then_some(names)
    }

    /// A new module beside `m` named after `name`, in the naming style of
    /// the folder, when no such file exists.
    fn named_after(&self, m: usize, name: &str) -> Option<PathBuf> {
        let path = self.path(m);
        let file = path.file_name()?.to_str()?;
        let ext = EXTENSIONS.iter().find(|e| file.ends_with(*e))?;
        let mut words: Vec<String> = vec![];
        for c in name.chars() {
            if c == '_' || c == '$' {
                words.push(String::new());
            } else if c.is_uppercase() && words.last().is_some_and(|w| w.chars().last().is_some_and(char::is_lowercase)) {
                words.push(c.to_string());
            } else {
                match words.last_mut() {
                    Some(w) => w.push(c),
                    None => words.push(c.to_string()),
                }
            }
        }
        words.retain(|w| !w.is_empty());
        let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let stem = match self.case_around(m) {
            Case::Kebab | Case::Dot => lower.join("-"),
            Case::Snake => lower.join("_"),
            Case::Camel | Case::Pascal => name.to_string(),
        };
        let p = path.parent()?.join(format!("{stem}{ext}"));
        (!stem.is_empty() && !p.exists()).then_some(p)
    }

    /// The naming style of the file, or of the files around it when its
    /// name is one word.
    fn case_around(&self, m: usize) -> Case {
        let path = self.path(m);
        let stem = path.file_name().map(|f| strip_extension(&f.to_string_lossy()).to_string()).unwrap_or_default();
        case_of(&stem)
            .or_else(|| {
                let mut votes: HashMap<Case, usize> = HashMap::new();
                for e in std::fs::read_dir(path.parent()?).ok()?.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if let Some(c) = case_of(strip_extension(&name)) {
                        *votes.entry(c).or_default() += 1;
                    }
                }
                votes.into_iter().max_by_key(|&(c, n)| (n, c == Case::Camel)).map(|(c, _)| c)
            })
            .unwrap_or(Case::Camel)
    }

    /// The name of the module a part of `m` is extracted to: the file's name
    /// with a suffix, in the naming style of the file (or its folder).
    fn sibling(&self, m: usize, suffix: &str, taken: &HashSet<PathBuf>) -> Option<(PathBuf, Option<usize>)> {
        let path = self.path(m);
        let dir = path.parent()?;
        let file = path.file_name()?.to_str()?;
        let ext = EXTENSIONS.iter().find(|e| file.ends_with(*e))?;
        let stem = &file[..file.len() - ext.len()];
        let case = self.case_around(m);
        for n in 1..6 {
            let suffix = if n == 1 { suffix.to_string() } else { format!("{suffix}{n}") };
            let stem = if stem == "index" { suffix.to_lowercase() } else { with_suffix(stem, &suffix, case) };
            let p = dir.join(format!("{stem}{ext}"));
            if taken.contains(&p) {
                continue;
            }
            if !p.exists() {
                return Some((p, None));
            }
            // Extracted from this module before: more can join it.
            let id = p.strip_prefix(&self.g.root).ok()?.to_string_lossy().replace('\\', "/");
            if let Some(e) = self.g.find(ModuleKind::Local, &id)
                && self.g.cycle_of[e].is_none()
                && self.g.out[m].iter().any(|&x| self.g.edges[x].to == e && self.g.edges[x].flags.reexport)
            {
                return Some((p, Some(e)));
            }
        }
        None
    }

    /// Turns a plan into the files to write. `targets` says where each part
    /// goes; `group` is the cycle whose importers are redirected.
    fn rewrite(&self, plan: &Plan, targets: &BTreeMap<usize, Target>, importers: &[usize]) -> Option<Vec<(PathBuf, Option<String>)>> {
        // (module, name) → the module whose part declares it.
        let mut moved: HashMap<(usize, String), PathBuf> = HashMap::new();
        for (&m, items) in &plan.parts {
            let d = self.decls(m)?;
            for &i in items {
                for n in &d.items[i].names {
                    moved.insert((m, n.clone()), targets[&m].path.clone());
                }
            }
        }
        for ((m, n), &t) in &plan.via {
            moved.insert((*m, n.clone()), self.path(t));
        }
        let sources: BTreeSet<usize> = plan.parts.keys().chain(plan.via.keys().map(|(m, _)| m)).copied().collect();
        let mut edits: BTreeMap<PathBuf, (String, Vec<Edit>)> = BTreeMap::new();
        let mut writes: Vec<(PathBuf, Option<String>)> = vec![];
        // File → imports to add: (specifier, type-only, names).
        let mut additions: HashMap<usize, Vec<(String, bool, Vec<String>)>> = HashMap::new();
        // File → re-export statements to add after them.
        let mut new_exports: HashMap<usize, String> = HashMap::new();
        // New file → header, imports, text.
        let mut created: BTreeMap<PathBuf, (String, Vec<Need>, String, Style)> = BTreeMap::new();
        // Parts that share a new file must not declare a name twice.
        let mut declared_in: HashMap<(PathBuf, String), usize> = HashMap::new();
        for (&m, items) in &plan.parts {
            let d = self.decls(m)?;
            for n in items.iter().flat_map(|&i| &d.items[i].names) {
                if declared_in.insert((targets[&m].path.clone(), n.clone()), m).is_some_and(|other| other != m) {
                    return None;
                }
            }
        }
        let mut add = |path: PathBuf, source: &str, e: Vec<Edit>| {
            edits.entry(path).or_insert_with(|| (source.to_string(), vec![])).1.extend(e);
        };

        for (&m, items) in &plan.parts {
            let d = self.decls(m)?;
            let target = &targets[&m];
            let (src_path, src_dir) = (self.path(m), self.path(m).parent()?.to_path_buf());
            let dst_dir = target.path.parent()?.to_path_buf();
            let resolved = self.resolved(m);
            let style = Style::of(&d);
            let rest = self.remainder(&d, Some(items));
            let like = d.model.imports.iter().map(|i| i.specifier.as_str()).find(|s| s.starts_with('.'));
            let dest = match target.existing {
                Some(e) => Some(self.decls(e)?),
                None => None,
            };

            // What the moved statements use, in all.
            let mut used: BTreeMap<String, Use> = BTreeMap::new();
            for &i in items {
                for (n, u) in &d.items[i].uses {
                    let e = used.entry(n.clone()).or_default();
                    e.value |= u.value;
                    e.ty |= u.ty;
                }
            }
            if items.iter().any(|&i| d.items[i].jsx) && d.bindings.contains_key("React") {
                used.entry("React".to_string()).or_default().value = true;
            }
            let own: HashSet<&String> = items.iter().flat_map(|&i| &d.items[i].names).collect();
            let mut needs: Vec<Need> = vec![];
            // In the order the file imports them.
            let mut bound: Vec<(&String, (usize, usize))> = used.keys().filter_map(|n| d.bindings.get(n).map(|b| (n, *b))).collect();
            bound.sort_by_key(|(_, b)| *b);
            for (local, (di, ni)) in bound {
                let u = used[local];
                let decl = &d.model.imports[di];
                let name = &decl.names[ni];
                let to = resolved.get(&decl.specifier).copied();
                let type_only = decl.type_only || name.inline_type || (d.erases && !u.value);
                let mut spec = rebase(&decl.specifier, &src_dir, &dst_dir);
                if let (Some(t), Imported::Named(i)) = (to, &name.imported)
                    && let Some(tp) = moved.get(&(t, i.clone()))
                {
                    if *tp == target.path {
                        // Now declared in the same file.
                        if i != local {
                            return None;
                        }
                        continue;
                    }
                    spec = specifier_for(&dst_dir, tp, Some(&decl.specifier));
                } else if to.is_some() && to == target.existing {
                    match &name.imported {
                        Imported::Named(i) if i == local && dest.as_ref().is_some_and(|x| x.declared.contains_key(i)) => continue,
                        _ => return None,
                    }
                }
                needs.push(Need { spec, imported: name.imported.clone(), local: local.clone(), type_only });
            }
            // Exported types of the module that stay there.
            for (n, u) in &used {
                if d.declared.contains_key(n) && !own.contains(n) {
                    if (u.value && !target.up) || !d.exports(n) {
                        return None;
                    }
                    let spec = specifier_for(&dst_dir, &src_path, like);
                    needs.push(Need { spec, imported: Imported::Named(n.clone()), local: n.clone(), type_only: d.typescript && !u.value });
                }
            }

            // The moved text, exported where the old module still needs it.
            let mut body = String::new();
            for &i in items {
                let item = &d.items[i];
                let outside = item.names.iter().any(|n| rest.contains_key(n));
                let mut text = d.text(i).to_string();
                if !item.exported && outside {
                    text.insert_str(item.decl_start - item.full_start, "export ");
                }
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(text.trim_end());
                body.push('\n');
            }

            match &dest {
                None => {
                    let file = created.entry(target.path.clone()).or_insert_with(|| (d.header.clone(), vec![], String::new(), style.clone()));
                    for n in needs {
                        // One import per name; a value import serves a type use too.
                        match file.1.iter_mut().find(|x| x.local == n.local) {
                            Some(have) if have.imported == n.imported && have.spec == n.spec => have.type_only &= n.type_only,
                            Some(_) => return None,
                            None => file.1.push(n),
                        }
                    }
                    if !file.2.is_empty() {
                        file.2.push('\n');
                    }
                    file.2.push_str(&body);
                }
                Some(x) => {
                    let xr = self.resolved(target.existing?);
                    let mut e: Vec<Edit> = vec![];
                    let mut fresh: Vec<Need> = vec![];
                    for n in needs {
                        if normalize(&dst_dir.join(strip_extension(&n.spec))) == normalize(&dst_dir.join(strip_extension(&specifier_for(&dst_dir, &target.path, None)))) {
                            // An import of the destination itself.
                            if !x.declared.contains_key(&n.local) {
                                return None;
                            }
                            continue;
                        }
                        if let Some(&(di, ni)) = x.bindings.get(&n.local) {
                            let have = &x.model.imports[di];
                            let same = have.names[ni].imported == n.imported
                                && (have.specifier == n.spec
                                    || d.bindings.get(&n.local).and_then(|b| resolved.get(&d.model.imports[b.0].specifier)).is_some_and(|t| xr.get(&have.specifier) == Some(t)));
                            // A type import can't serve a value use.
                            let enough = n.type_only || !(have.type_only || have.names[ni].inline_type);
                            if same && enough {
                                continue;
                            }
                            return None;
                        }
                        if x.declared.contains_key(&n.local) {
                            return None;
                        }
                        fresh.push(n);
                    }
                    for n in items.iter().flat_map(|&i| &d.items[i].names) {
                        // The user's own import of the name gives way to it.
                        let own_import = target.into_user
                            && x.bindings.get(n).is_some_and(|&(di, ni)| {
                                let have = &x.model.imports[di];
                                xr.get(&have.specifier) == Some(&m) && matches!(&have.names[ni].imported, Imported::Named(i) if i == n)
                            });
                        if x.declared.contains_key(n) || (x.bindings.contains_key(n) && !own_import) {
                            return None;
                        }
                    }
                    let xstyle = Style::of(x);
                    // Join an import of the same module when there is one.
                    let mut separate: Vec<Need> = vec![];
                    let mut joined: BTreeMap<usize, Vec<String>> = BTreeMap::new();
                    for n in fresh {
                        let host = x.model.imports.iter().position(|i| {
                            i.specifier == n.spec
                                && i.type_only == n.type_only
                                && matches!(n.imported, Imported::Named(_))
                                && i.names.iter().all(|x| x.imported != Imported::Namespace)
                                && i.names.iter().any(|x| matches!(x.imported, Imported::Named(_)))
                        });
                        match host {
                            Some(h) => joined.entry(h).or_default().push(need_text(&n, false)),
                            None => separate.push(n),
                        }
                    }
                    for (h, extra) in joined {
                        let decl = &x.model.imports[h];
                        let default = decl.names.iter().find(|n| n.imported == Imported::Default).map(|n| n.local.as_str());
                        let mut named: Vec<String> =
                            decl.names.iter().filter(|n| matches!(n.imported, Imported::Named(_))).map(|n| spec_text(x, n, false)).collect();
                        named.extend(extra);
                        let quoted = &x.source[decl.source_span.start as usize..decl.source_span.end as usize];
                        e.push(Edit::new(decl.span, print_named("import", decl.type_only, default, &named, quoted, xstyle.semi)));
                    }
                    let last_import = x.items.iter().rfind(|i| i.kind == Kind::Import).map(|i| i.full_end);
                    let imports = print_needs(&separate, &xstyle);
                    let at = last_import.unwrap_or_else(|| x.items.first().map_or(x.source.len(), |i| i.full_start));
                    if target.into_user {
                        let mut text = imports;
                        text.push('\n');
                        text.push_str(&body);
                        if !x.source[at..].starts_with('\n') {
                            text.push('\n');
                        }
                        e.push(Edit { start: at, end: at, text });
                    } else {
                        if !imports.is_empty() {
                            let gap = if last_import.is_none() { "\n" } else { "" };
                            e.push(Edit { start: at, end: at, text: format!("{imports}{gap}") });
                        }
                        let nl = if x.source.ends_with('\n') { "" } else { "\n" };
                        e.push(Edit { start: x.source.len(), end: x.source.len(), text: format!("{nl}\n{body}") });
                    }
                    add(target.path.clone(), &x.source, e);
                }
            }

            // The old module: the statements go, with one of the blank
            // lines around them.
            let mut e: Vec<Edit> = removal(&d.source, items.iter().map(|&i| (d.items[i].full_start, d.items[i].full_end)).collect());
            if !target.into_user {
                let spec = specifier_for(&src_dir, &target.path, like);
                let quoted = style.quoted(&spec);
                let (mut values, mut types, mut ex_values, mut ex_types) = (vec![], vec![], vec![], vec![]);
                for &i in items {
                    let item = &d.items[i];
                    for n in &item.names {
                        let u = rest.get(n).copied().unwrap_or_default();
                        let as_type = d.typescript && (item.type_decl || !u.value);
                        if u.value || u.ty {
                            if as_type { types.push(n.clone()) } else { values.push(n.clone()) }
                        }
                        if item.exported {
                            if d.typescript && item.type_decl { ex_types.push(n.clone()) } else { ex_values.push(n.clone()) }
                        }
                    }
                }
                for v in [&mut values, &mut types, &mut ex_values, &mut ex_types] {
                    v.dedup();
                }
                // A name that is both a value and a type goes as a value.
                types.retain(|n| !values.contains(n));
                ex_types.retain(|n| !ex_values.contains(n));
                // Imports join the file's import of the same module, if
                // any, when the imports are gone over below.
                for (ty, names) in [(false, values), (true, types)] {
                    if !names.is_empty() {
                        additions.entry(m).or_default().push((spec.clone(), ty, names));
                    }
                }
                let mut text = String::new();
                for (ty, names) in [(false, &ex_values), (true, &ex_types)] {
                    if names.is_empty() {
                        continue;
                    }
                    match d.reexport_decls.iter().find(|r| r.specifier == spec && r.type_only == ty) {
                        Some(r) => {
                            let all: Vec<String> = r.names.iter().chain(names.iter()).cloned().collect();
                            e.push(Edit { start: r.start, end: r.end, text: print_named("export", ty, None, &all, &r.quoted, style.semi) });
                        }
                        None => {
                            text.push_str(&print_named("export", ty, None, names, &quoted, style.semi));
                            text.push('\n');
                        }
                    }
                }
                if !text.is_empty() {
                    new_exports.insert(m, text);
                }
            }
            add(src_path, &d.source, e);
        }

        // Imports: what the old modules no longer use goes, and importers
        // that can do without the old module altogether import from the new.
        let mut files: BTreeSet<usize> = plan.parts.keys().copied().collect();
        files.extend(importers.iter().copied());
        for x in files {
            let Some(d) = self.decls(x) else { continue };
            let resolved = self.resolved(x);
            let part = plan.parts.get(&x);
            let rest = self.remainder(&d, part);
            let in_part: HashSet<&String> = part.into_iter().flatten().flat_map(|&i| d.items[i].uses.keys()).collect();
            let here = self.path(x);
            let dir = here.parent()?.to_path_buf();
            let style = Style::of(&d);
            let like = d.model.imports.iter().map(|i| i.specifier.as_str()).find(|s| s.starts_with('.'));
            let user_of: Option<usize> = targets.iter().find(|(_, t)| t.existing == Some(x) && t.into_user).map(|(&m, _)| m);
            // Per imported module: can every value import of it be redirected?
            let mut redirect: HashMap<usize, bool> = HashMap::new();
            for decl in &d.model.imports {
                let Some(&t) = resolved.get(&decl.specifier) else { continue };
                if !sources.contains(&t) {
                    continue;
                }
                let ok = redirect.entry(t).or_insert(true);
                if decl.type_only {
                    continue;
                }
                for n in &decl.names {
                    let u = rest.get(&n.local).copied().unwrap_or_default();
                    let dropped = !u.value && !u.ty && in_part.contains(&n.local);
                    let type_use = n.inline_type || (d.erases && u.ty && !u.value);
                    let is_moved = matches!(&n.imported, Imported::Named(i) if moved.contains_key(&(t, i.clone())));
                    if !dropped && !type_use && !is_moved {
                        *ok = false;
                    }
                }
                if decl.bare {
                    *ok = false;
                }
            }
            let mut e: Vec<Edit> = vec![];
            for decl in &d.model.imports {
                if decl.bare {
                    continue;
                }
                let to = resolved.get(&decl.specifier).copied();
                let lifted = to.is_some_and(|t| targets.get(&t).is_some_and(|t| t.up));
                let redirected = to.is_some_and(|t| redirect.get(&t) == Some(&true)) || (to.is_some() && to == user_of) || lifted;
                // Each name stays, goes (unused now), or moves to a target.
                let mut keep: Vec<&ImportName> = vec![];
                let mut gone = 0;
                let mut by_target: Vec<(PathBuf, Vec<&ImportName>)> = vec![];
                for n in &decl.names {
                    let u = rest.get(&n.local).copied().unwrap_or_default();
                    if !u.value && !u.ty && in_part.contains(&n.local) {
                        gone += 1;
                        continue;
                    }
                    let target = match (&n.imported, to) {
                        (Imported::Named(i), Some(t)) if redirected => moved.get(&(t, i.clone())),
                        _ => None,
                    };
                    match target {
                        Some(t) if *t == here => {
                            // Declared here now.
                            if !matches!(&n.imported, Imported::Named(i) if *i == n.local) {
                                return None;
                            }
                            gone += 1;
                        }
                        Some(t) => match by_target.iter_mut().find(|(p, _)| p == t) {
                            Some((_, v)) => v.push(n),
                            None => by_target.push((t.clone(), vec![n])),
                        },
                        None => keep.push(n),
                    }
                }
                // Names to import from the same module join this statement.
                let mut extra: Vec<String> = vec![];
                if decl.names.iter().all(|n| n.imported != Imported::Namespace)
                    && decl.names.iter().any(|n| matches!(n.imported, Imported::Named(_)))
                    && let Some(list) = additions.get_mut(&x)
                    && let Some(i) = list.iter().position(|(s, ty, _)| *s == decl.specifier && *ty == decl.type_only)
                {
                    extra = list.remove(i).2;
                }
                if gone == 0 && by_target.is_empty() && extra.is_empty() {
                    // Nothing moved, but with the values gone elsewhere the
                    // rest of a redirected import is types only.
                    if !(redirected && !lifted && !decl.type_only && d.erases) {
                        continue;
                    }
                }
                let type_names = |names: &[&ImportName]| {
                    d.erases
                        && !names.is_empty()
                        && names.iter().all(|n| {
                            let u = rest.get(&n.local).copied().unwrap_or_default();
                            n.inline_type || (u.ty && !u.value)
                        })
                };
                let quoted_old = &d.source[decl.source_span.start as usize..decl.source_span.end as usize];
                // The whole import goes to one new module: only the
                // specifier changes.
                if gone == 0 && keep.is_empty() && extra.is_empty() && by_target.len() == 1 && (decl.type_only || !type_names(&by_target[0].1)) {
                    let spec = self.respecify(&decl.specifier, &dir, &by_target[0].0, &self.path(to?), like);
                    e.push(Edit::new(decl.source_span, style.quoted(&spec)));
                    continue;
                }
                let print = |names: &[&ImportName], quoted: &str, e_type: bool, extra: &[String]| -> String {
                    let default = names.iter().find(|n| n.imported == Imported::Default).map(|n| n.local.as_str());
                    if let Some(ns) = names.iter().find(|n| n.imported == Imported::Namespace) {
                        let ty = if e_type { " type" } else { "" };
                        return format!("import{ty} * as {} from {quoted}{}", ns.local, style.semi);
                    }
                    let mut named: Vec<String> =
                        names.iter().filter(|n| matches!(n.imported, Imported::Named(_))).map(|n| spec_text(&d, n, e_type)).collect();
                    named.extend(extra.iter().cloned());
                    if e_type && default.is_some() && !named.is_empty() {
                        return format!(
                            "{}\n{}",
                            print_named("import", true, default, &[], quoted, style.semi),
                            print_named("import", true, None, &named, quoted, style.semi)
                        );
                    }
                    print_named("import", e_type, default, &named, quoted, style.semi)
                };
                let mut lines: Vec<String> = vec![];
                if !keep.is_empty() || !extra.is_empty() {
                    let as_type = decl.type_only || (extra.is_empty() && redirected && !lifted && type_names(&keep));
                    if gone == 0 && by_target.is_empty() && extra.is_empty() && as_type == decl.type_only {
                        continue;
                    }
                    lines.push(print(&keep, quoted_old, as_type, &extra));
                }
                for (path, names) in &by_target {
                    let spec = self.respecify(&decl.specifier, &dir, path, &self.path(to?), like);
                    lines.push(print(names, &style.quoted(&spec), decl.type_only || type_names(names), &[]));
                }
                if lines.is_empty() {
                    // The whole statement goes, with its line.
                    let item = d.items.iter().find(|i| i.start == decl.span.start as usize)?;
                    e.push(Edit { start: item.full_start, end: item.full_end, text: String::new() });
                } else {
                    e.push(Edit::new(decl.span, lines.join("\n")));
                }
            }
            // A barrel that passes the old module on passes the new one on too.
            for star in &d.stars {
                if let Some(t) = resolved.get(&star.specifier).filter(|t| targets.get(t).is_some_and(|t| t.up)) {
                    let spec = self.respecify(&star.specifier, &dir, &targets[t].path, &self.path(*t), like);
                    let ty = if star.type_only { " type" } else { "" };
                    e.push(Edit { start: star.end, end: star.end, text: format!("\nexport{ty} * from {}{}", style.quoted(&spec), style.semi) });
                }
            }
            // The rest get statements of their own, after the imports.
            let mut text = String::new();
            for (spec, ty, names) in additions.remove(&x).unwrap_or_default() {
                text.push_str(&print_named("import", ty, None, &names, &style.quoted(&spec), style.semi));
                text.push('\n');
            }
            text.push_str(&new_exports.remove(&x).unwrap_or_default());
            if !text.is_empty() {
                let (at, first) = head_end(&d);
                if first {
                    text.push('\n');
                }
                e.push(Edit { start: at, end: at, text });
            }
            if !e.is_empty() {
                add(self.path(x), &d.source, e);
            }
        }
        for (path, (header, needs, body, style)) in created {
            let mut text = header;
            let imports = print_needs(&needs, &style);
            if !imports.is_empty() {
                text.push_str(&imports);
                text.push('\n');
            }
            text.push_str(&body);
            writes.push((path, Some(text)));
        }
        for (path, (source, e)) in edits {
            let mut text = apply_edits(&source, e)?;
            // With its first lines gone, a file doesn't start with a blank one.
            if !source.starts_with('\n') {
                text = text.trim_start_matches('\n').to_string();
            }
            writes.push((path, Some(text)));
        }
        Some(writes)
    }

    /// The specifier for `to`, written like `old`, which the same file
    /// uses for the module at `from`.
    fn respecify(&self, old: &str, dir: &Path, to: &Path, from: &Path, like: Option<&str>) -> String {
        if old.starts_with('.') {
            return specifier_for(dir, to, Some(old));
        }
        // An alias or a package path: beside the old module, the same path
        // with the file's name swapped.
        let file = |p: &Path| p.file_name().map(|f| strip_extension(&f.to_string_lossy()).to_string()).unwrap_or_default();
        if let (Some(parent), true) = (to.parent(), to.parent() == from.parent()) {
            let name = specifier_for(parent, to, Some(old));
            let name = name.trim_start_matches("./");
            let bare = strip_extension(old);
            let (head, last) = bare.rsplit_once('/').map_or(("", bare), |(h, l)| (h, l));
            if last == file(from) && !head.is_empty() {
                return format!("{head}/{name}");
            }
            if file(from) == "index" && extension_of(old).is_none() {
                return format!("{}/{name}", old.trim_end_matches('/'));
            }
        }
        specifier_for(dir, to, like)
    }
}

fn names_of(w: &World, plan: &Plan, m: usize) -> Vec<String> {
    let d = w.decls(m).unwrap();
    let rest = w.remainder(&d, Some(&plan.parts[&m]));
    let mut names: Vec<String> = plan.parts[&m]
        .iter()
        .flat_map(|&i| d.items[i].names.iter().filter(|n| d.items[i].exported || rest.contains_key(*n)).cloned().collect::<Vec<_>>())
        .collect();
    if names.is_empty() {
        names = plan.parts[&m].iter().flat_map(|&i| d.items[i].names.clone()).collect();
    }
    names.dedup();
    names
}

fn brief(names: &[String]) -> String {
    match names.len() {
        0..=3 => names.join(", "),
        n => format!("{}, {} and {} more", names[0], names[1], n - 2),
    }
}

/// Debugging aid: the declarations of every module in a cycle and what
/// they use of each other, one line each.
fn dump_symbols(w: &World) {
    let g = w.g;
    for m in (0..g.modules.len()).filter(|&m| g.cycle_of[m].is_some()) {
        let Some(d) = w.decls(m) else { continue };
        let resolved = w.resolved(m);
        for (i, item) in d.items.iter().enumerate() {
            if item.kind == Kind::Import {
                continue;
            }
            let mut uses = vec![];
            for (n, u) in &item.uses {
                if !(u.value || !d.erases) || item.names.contains(n) {
                    continue;
                }
                if d.declared.contains_key(n) {
                    uses.push(format!("{}#{n}", g.modules[m].id));
                } else if let Some(&(di, ni)) = d.bindings.get(n)
                    && let Some(&t) = resolved.get(&d.model.imports[di].specifier)
                    && g.cycle_of[t].is_some()
                    && let Imported::Named(i) = &d.model.imports[di].names[ni].imported
                {
                    uses.push(format!("{}#{i}", g.modules[t].id));
                }
            }
            let movable = item.names.first().is_some_and(|n| w.local(m, n).is_some());
            eprintln!(
                "symbol\t{}#{}\t{}\t{}\t{}\t{}",
                g.modules[m].id,
                if item.names.is_empty() { format!("<{i}>") } else { item.names.join("+") },
                d.text(i).lines().count(),
                movable,
                item.exported,
                uses.join(" ")
            );
        }
    }
}

/// A plan that passed the cheap tests, not yet written out.
struct Pending {
    a: usize,
    b: usize,
    names: Vec<String>,
    plan: Plan,
    together: bool,
    lines: usize,
    key: String,
    what: Vec<String>,
    label: String,
    /// The importers to redirect, for a plan that lifts code above `a`.
    up: Option<Vec<usize>>,
    /// The order they are tried in: 0 moves below, 1 lifts all of a module
    /// that needs the cycle, 2 lifts what needs one module of it.
    rank: u8,
}

pub fn propose(ctx: &Ctx) -> Vec<Candidate> {
    let g = ctx.graph;
    let w = World { ctx, g, files: Default::default(), resolved: Default::default(), locals: Default::default(), packages: Default::default() };
    if std::env::var("DETANGLE_FIX_DEBUG").is_ok_and(|v| v == "symbols") {
        dump_symbols(&w);
    }
    let mut pending: Vec<Pending> = vec![];
    let mut types_only: HashMap<Option<usize>, bool> = HashMap::new();
    let mut lifted: HashSet<usize> = HashSet::new();
    let mut keys: HashSet<String> = HashSet::new();
    for &e in &ctx.targets {
        let edge = &g.edges[e];
        let (a, b) = (edge.from, edge.to);
        if !edge.circular || a == b || edge.flags.type_only {
            continue;
        }
        let label = format!("{} -> {}", g.modules[a].id, g.modules[b].id);
        // Not while marking an import of the cycle type-only may settle it.
        let cycle = g.cycle_of[a];
        let settles = *types_only.entry(cycle).or_insert_with(|| {
            g.edges.iter().any(|e| e.circular && e.source.is_none() && g.cycle_of[e.from] == cycle && !e.flags.type_only && w.only_types(e.from, e.to))
        });
        // First everything of `a` that needs the cycle at once, then what
        // needs this one module.
        let mut lifts = vec![];
        if !settles && lifted.insert(a) {
            let all: Vec<usize> = g.out[a].iter().map(|&e| &g.edges[e]).filter(|e| e.circular && e.source.is_none() && !e.flags.type_only).map(|e| e.to).collect();
            if all.len() > 1 {
                lifts.push((1, w.plan_up(a, &all)));
            }
        }
        if !settles {
            lifts.push((2, w.plan_up(a, &[b])));
        }
        for (rank, lift) in lifts {
            let Some((plan, importers)) = lift else { continue };
            let lines = w.lines(&plan);
            let names: Vec<String> = {
                let d = w.decls(a).unwrap();
                plan.parts[&a].iter().flat_map(|&i| d.items[i].names.iter().filter(|n| d.exports(n)).cloned().collect::<Vec<_>>()).collect()
            };
            let key = format!("move-up:{}:{}", g.modules[a].id, names.join(","));
            if lines <= MAX_LINES_TOGETHER && !names.is_empty() && keys.insert(key.clone()) {
                let what = vec![format!("{} ({})", g.modules[a].id, brief(&names))];
                pending.push(Pending { a, b, names, plan, together: false, lines, key, what, label: label.clone(), up: Some(importers), rank });
            }
        }
        if edge.imports().iter().any(|(_, f)| !f.type_only && (f.dynamic || f.require || f.reexport || f.amd || f.exotic != 0)) {
            continue;
        }
        let Some(names) = w.wanted(a, b) else {
            if debug() {
                eprintln!("move: {label}: not redirectable name by name");
            }
            continue;
        };
        let starts: Vec<(usize, String)> = names.iter().map(|n| (b, n.clone())).collect();
        let Some(plan) = w.plan(&starts) else {
            if debug() {
                let blocked: Vec<&String> = names.iter().filter(|n| w.local(b, n).is_none()).collect();
                eprintln!("move: {label}: can't move {blocked:?}");
            }
            continue;
        };
        if plan.parts.is_empty() && plan.via.is_empty() {
            continue;
        }
        if !plan.deps.is_empty() {
            if debug() {
                let deps: Vec<&str> = plan.deps.iter().map(|&m| g.modules[m].id.as_str()).collect();
                eprintln!("move: {label}: {names:?} would still import the cycle: {deps:?}");
            }
            continue;
        }
        // Declarations that depend on each other across files can only
        // leave the cycle together, in one module.
        let together = w.parts_cyclic(&plan);
        if together && (w.parts_read_each_other(&plan) || plan.parts.keys().any(|&m| !w.same_language(m, *plan.parts.keys().next().unwrap()))) {
            continue;
        }
        let lines = w.lines(&plan);
        if lines > if together { MAX_LINES_TOGETHER } else { MAX_LINES } {
            if debug() {
                eprintln!("move: {label}: {lines} lines to move");
            }
            continue;
        }
        let mut key = String::from(KIND);
        let mut what: Vec<String> = vec![];
        for &m in plan.parts.keys() {
            let names = names_of(&w, &plan, m);
            key.push_str(&format!(":{}:{}", g.modules[m].id, names.join(",")));
            what.push(format!("{} ({})", g.modules[m].id, brief(&names)));
        }
        if plan.parts.is_empty() {
            // Only imports change: this one's.
            key.push_str(&format!(":{}:{}", g.modules[a].id, g.modules[b].id));
        }
        if !keys.insert(key.clone()) {
            continue;
        }
        pending.push(Pending { a, b, names, plan, together, lines, key, what, label, up: None, rank: 0 });
    }
    // Least moved first. Only what will be tried is written out.
    // Lifting changes where importers find a name: after everything else.
    pending.sort_by(|x, y| x.rank.cmp(&y.rank).then(x.lines.cmp(&y.lines)).then_with(|| x.key.cmp(&y.key)));
    let mut found: Vec<Candidate> = vec![];
    for Pending { a, b, names, plan, together, lines, key, what, label, up, .. } in pending {
        if found.len() >= MAX_CANDIDATES {
            break;
        }
        if let Some(importers) = up {
            // Named after what it holds when that is one thing.
            let path = match names.as_slice() {
                [one] => w.named_after(a, one),
                _ => None,
            };
            let Some(path) = path.or_else(|| w.sibling(a, "Extra", &HashSet::new()).filter(|(_, e)| e.is_none()).map(|(p, _)| p)) else { continue };
            let rel = path.strip_prefix(&g.root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            let targets = BTreeMap::from([(a, Target { path, existing: None, into_user: true, up: true })]);
            if let Some(writes) = w.rewrite(&plan, &targets, &importers) {
                if debug() {
                    eprintln!("move: {label}: up, {lines} line(s): {} -> {rel}", what.join("; "));
                }
                let summary = format!("move {} up to {rel}: it is what needs the cycle (as {})", what.join(" and "), g.modules[b].id);
                found.push(Candidate { kind: KIND, key, summary, writes });
            }
            continue;
        }
        let mut targets: BTreeMap<usize, Target> = BTreeMap::new();
        let mut taken: HashSet<PathBuf> = HashSet::new();
        let mut ok = true;
        // `core.ts` gives `coreBase.ts`.
        let suffix = |m: usize| if strip_extension(&g.modules[m].id).to_lowercase().ends_with("core") { "Base" } else { "Core" };
        if together {
            let home = if plan.parts.contains_key(&b) { b } else { *plan.parts.keys().next().unwrap() };
            match w.sibling(home, suffix(home), &taken) {
                Some((path, None)) => {
                    for &m in plan.parts.keys() {
                        targets.insert(m, Target { path: path.clone(), existing: None, into_user: false, up: false });
                    }
                }
                _ => ok = false,
            }
        } else {
            for &m in plan.parts.keys() {
                match w.sibling(m, suffix(m), &taken) {
                    Some((path, existing)) => {
                        taken.insert(path.clone());
                        targets.insert(m, Target { path, existing, into_user: false, up: false });
                    }
                    None => ok = false,
                }
            }
        }
        if !ok {
            continue;
        }
        let cycle = g.cycle_of[a];
        let importers: Vec<usize> =
            if plan.parts.is_empty() { vec![a] } else { (0..g.modules.len()).filter(|&m| g.cycle_of[m] == cycle).collect() };
        let rel = |p: &Path| p.strip_prefix(&g.root).unwrap_or(p).to_string_lossy().replace('\\', "/");
        // Into its only user, when there is just the one: no new module.
        if w.only_user(a, b, &plan) && lines <= MAX_LINES_TOGETHER {
            let into = BTreeMap::from([(b, Target { path: w.path(a), existing: Some(a), into_user: true, up: false })]);
            if let Some(writes) = w.rewrite(&plan, &into, &[a]) {
                let key = key.replacen(KIND, "move-into", 1) + ":" + &g.modules[a].id;
                let summary = format!("move {} into {}, its only user", what.join(" and "), g.modules[a].id);
                found.push(Candidate { kind: KIND, key, summary, writes });
            }
        }
        let Some(writes) = w.rewrite(&plan, &targets, &importers) else {
            if debug() {
                eprintln!("move: {label}: no rewrite for {names:?}");
            }
            continue;
        };
        let to: BTreeSet<String> = targets.values().map(|t| rel(&t.path)).collect();
        let to: Vec<String> = to.into_iter().collect();
        if debug() {
            eprintln!("move: {label}: {} line(s): {} -> {}", lines, what.join("; "), to.join(", "));
        }
        let summary = if plan.parts.is_empty() {
            let from: BTreeSet<String> = plan.via.values().map(|&t| g.modules[t].id.clone()).collect();
            format!("{}: import {} from {}", g.modules[a].id, brief(&names), from.into_iter().collect::<Vec<_>>().join(", "))
        } else {
            format!("move {} to {}", what.join(" and "), to.join(", "))
        };
        found.push(Candidate { kind: KIND, key, summary, writes });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specifiers_follow_the_style_of_the_file() {
        let (dir, to) = (Path::new("/p/src/a"), Path::new("/p/src/b/xCore.ts"));
        assert_eq!(specifier_for(dir, to, Some("./y")), "../b/xCore");
        assert_eq!(specifier_for(dir, to, Some("./y.js")), "../b/xCore.js");
        assert_eq!(specifier_for(dir, to, Some("./y.ts")), "../b/xCore.ts");
        assert_eq!(specifier_for(Path::new("/p/src/b"), to, None), "./xCore");
        assert_eq!(rebase("./y", Path::new("/p/src/a"), Path::new("/p/src/b")), "../a/y");
        assert_eq!(rebase("../y.js", Path::new("/p/src/a"), Path::new("/p/src")), "./y.js");
        assert_eq!(rebase("react", Path::new("/p/src/a"), Path::new("/p/src")), "react");
    }

    #[test]
    fn names_follow_the_style_of_the_file() {
        assert_eq!(with_suffix("fooBar", "Core", case_of("fooBar").unwrap()), "fooBarCore");
        assert_eq!(with_suffix("foo-bar", "Core", case_of("foo-bar").unwrap()), "foo-bar-core");
        assert_eq!(with_suffix("foo_bar", "Core", case_of("foo_bar").unwrap()), "foo_bar_core");
        assert_eq!(with_suffix("foo.service", "Core", case_of("foo.service").unwrap()), "foo.service.core");
        assert_eq!(case_of("foo"), None);
    }

    #[test]
    fn long_imports_wrap() {
        let names: Vec<String> = (0..9).map(|i| format!("someLongName{i}")).collect();
        let s = print_named("import", false, None, &names, "\"./x\"", ";");
        assert!(s.starts_with("import {\n  someLongName0,\n") && s.ends_with("  someLongName8,\n} from \"./x\";"));
        assert_eq!(print_named("export", true, None, &["A".into()], "'./x'", ""), "export type { A } from './x'");
    }
}
