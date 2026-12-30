//! The dependency graph: modules, deduplicated edges, cycles and metrics.

use std::collections::{HashSet, VecDeque};

use rustc_hash::FxHashMap as HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use serde::Serialize;

use crate::config::Options;
use crate::scan::{ImportFlags, ScannedFile, Target, Work};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModuleKind {
    Local,
    Npm,
    Builtin,
    Unresolved,
}

impl ModuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ModuleKind::Local => "local",
            ModuleKind::Npm => "npm",
            ModuleKind::Builtin => "core",
            ModuleKind::Unresolved => "unresolved",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Module {
    pub id: String,
    pub kind: ModuleKind,
    /// Parsed by detangle (as opposed to e.g. a .css/.json file that was only imported).
    pub scanned: bool,
    pub parse_errors: usize,
    /// Tags from the module's group (or the group's own, on the group graph).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    /// `to` is built output that isn't scanned: the module it is built from
    /// (`ScannedFile::sources`), where a cycle through the import goes on.
    #[serde(skip)]
    pub source: Option<usize>,
    /// Shared with the scan's import (no copy per edge).
    pub specifier: Arc<str>,
    /// When the file imports the target more than once: every import
    /// (specifier and kind). `flags` merges them.
    #[serde(skip)]
    pub each: Vec<(Arc<str>, ImportFlags)>,
    pub flags: ImportFlags,
    /// Dependency types, e.g. `["npm-dev", "type-only"]`. Interned: edges
    /// share the few distinct lists (see `intern_types`).
    pub types: &'static [&'static str],
    pub circular: bool,
    /// npm package declared in more than one package.json section.
    #[serde(skip)]
    pub multi_type: bool,
}

impl Edge {
    /// Where cycles go on from the edge: `to`, or the source behind it.
    pub fn end(&self) -> usize {
        self.source.unwrap_or(self.to)
    }

    /// The individual imports behind the edge: (specifier, kind).
    pub fn imports(&self) -> Vec<(&str, ImportFlags)> {
        if self.each.is_empty() {
            vec![(&*self.specifier, self.flags)]
        } else {
            self.each.iter().map(|(s, f)| (&**s, *f)).collect()
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct Timings {
    /// Walk, parse and resolve (they run as one parallel pass).
    pub scan_ms: f64,
    pub graph_ms: f64,
}

pub struct Graph {
    pub root: PathBuf,
    /// An `options` pattern failed while matching, so the graph may have the
    /// wrong modules or dependencies in it: nothing may be concluded from it.
    pub problem: Option<String>,
    pub modules: Vec<Module>,
    pub edges: Vec<Edge>,
    /// Outgoing / incoming edge indices per module.
    pub out: Vec<Vec<usize>>,
    pub inc: Vec<Vec<usize>>,
    /// Strongly connected components that form cycles, largest first.
    pub cycles: Vec<Vec<usize>>,
    pub cycle_of: Vec<Option<usize>>,
    pub timings: Timings,
    /// Module ids per kind (indexed by `ModuleKind as usize`).
    index: [HashMap<String, usize>; 4],
    cycles_ignore_type_only: bool,
    /// The folder-level graph, built on first use.
    folders: std::sync::OnceLock<Box<Graph>>,
    /// Folder graphs only: (afferent, efferent) module-level coupling per node.
    couplings: Vec<(u32, u32)>,
    /// Group instance of each module (index into `groups()`), if any.
    pub group_of: Vec<Option<usize>>,
    groups: Option<Box<Graph>>,
    /// Group graphs only: each node's root path.
    pub group_roots: Vec<String>,
    /// Group graphs only: the module-graph edges behind each edge.
    pub members: Vec<Vec<usize>>,
    /// The project's workspace packages, for the notes on what isn't
    /// installed or built: the scan's, when it shared them (`share`).
    workspaces: std::sync::Arc<crate::workspaces::Workspaces>,
}

/// Scratch space for `path_where`, reused across searches.
#[derive(Default)]
struct Bfs {
    epoch: u32,
    seen: Vec<u32>,
    prev: Vec<usize>,
    queue: VecDeque<usize>,
}

thread_local! {
    static BFS: std::cell::RefCell<Bfs> = std::cell::RefCell::new(Bfs::default());
}

impl Graph {
    pub fn build(root: &Path, files: &[ScannedFile], work: Work, opts: &Options) -> Graph {
        let t = std::time::Instant::now();
        let mut g = Graph {
            root: root.to_path_buf(),
            problem: None,
            modules: vec![],
            edges: vec![],
            out: vec![],
            inc: vec![],
            cycles: vec![],
            cycle_of: vec![],
            timings: Timings { scan_ms: work.scan_ms, graph_ms: 0.0 },
            index: Default::default(),
            cycles_ignore_type_only: opts.cycles_ignore_type_only,
            folders: Default::default(),
            couplings: vec![],
            group_of: vec![],
            groups: None,
            group_roots: vec![],
            members: vec![],
            workspaces: Default::default(),
        };
        for f in files {
            let id = g.rel(&f.path);
            let m = g.intern(ModuleKind::Local, id);
            g.modules[m].scanned = true;
            g.modules[m].parse_errors = f.parse_errors;
        }

        // Scanned files are modules 0..n in order; look targets up by path to
        // avoid a path → string conversion per import. Keyed by `OsStr`,
        // which hashes much faster than `Path` (a miss just interns by id).
        let by_path: HashMap<&OsStr, usize> = files.iter().enumerate().map(|(i, f)| (f.path.as_os_str(), i)).collect();
        let mut pkgs = PackageJsons::default();
        // Target → edge, for deduplicating imports within the current file.
        let mut seen: HashMap<usize, usize> = HashMap::default();
        let mut bases: Vec<Vec<&'static str>> = vec![];
        let filter = PathFilter::new(opts);
        for (from, f) in files.iter().enumerate() {
            seen.clear();
            if filter.unfollowed(&g.modules[from].id) {
                continue;
            }
            for (at, imp) in f.imports.iter().enumerate() {
                if (opts.ignore_type_only && imp.flags.type_only) || (opts.exclude_dynamic && imp.flags.dynamic) {
                    continue;
                }
                if filter.active() {
                    let keep = match &imp.target {
                        Target::Local(p) => filter.keep(&[&g.rel(p)]),
                        Target::Npm(pkg) => filter.keep(&[pkg, &format!("node_modules/{pkg}/")]),
                        Target::Builtin(n) => filter.keep(&[n]),
                        Target::Unresolved => filter.keep(&[&imp.specifier]),
                    };
                    if !keep {
                        continue;
                    }
                }
                let (to, base) = match &imp.target {
                    Target::Local(p) => match by_path.get(p.as_os_str()) {
                        Some(&i) => (i, vec!["local"]),
                        None => (g.intern(ModuleKind::Local, g.rel(p)), vec!["local"]),
                    },
                    Target::Npm(pkg) => {
                        let base = pkgs.classify(&f.path, pkg, &imp.specifier);
                        (g.intern_ref(ModuleKind::Npm, pkg), base)
                    }
                    Target::Builtin(n) => (g.intern_ref(ModuleKind::Builtin, n), vec!["core"]),
                    Target::Unresolved => {
                        (g.intern_ref(ModuleKind::Unresolved, &imp.specifier), vec!["unresolvable"])
                    }
                };
                match seen.get(&to) {
                    Some(&e) => {
                        let edge = &mut g.edges[e];
                        if edge.each.is_empty() {
                            edge.each.push((edge.specifier.clone(), edge.flags));
                        }
                        edge.each.push((imp.specifier.clone(), imp.flags));
                        edge.flags = edge.flags.merge(imp.flags);
                        // One package under two names (an npm alias and
                        // its own): an undeclared one stays reported.
                        if base == ["npm-undeclared"] {
                            bases[e] = base;
                        }
                    }
                    None => {
                        seen.insert(to, g.edges.len());
                        bases.push(base);
                        let source = f.sources.iter().find(|(j, _)| *j == at).filter(|_| !filter.unfollowed(&g.modules[to].id));
                        g.edges.push(Edge {
                            from,
                            to,
                            source: source.and_then(|(_, p)| by_path.get(p.as_os_str()).copied()),
                            specifier: imp.specifier.clone(),
                            each: vec![],
                            flags: imp.flags,
                            types: &[],
                            circular: false,
                            multi_type: false,
                        });
                    }
                }
            }
        }
        for (e, base) in g.edges.iter_mut().zip(bases) {
            // Bundling isn't a section of its own.
            e.multi_type = base.iter().filter(|t| **t != "npm-bundled").count() > 1;
            e.types = edge_types(base, e.flags);
        }

        g.link();
        g.problem = filter.failure().map(String::from);
        g.timings.graph_ms = t.elapsed().as_secs_f64() * 1000.0;
        g
    }

    /// Takes the workspace packages the scan read (`Session::workspaces`),
    /// so that the notes don't read every lockfile and package.json again.
    pub(crate) fn share(&mut self, workspaces: std::sync::Arc<crate::workspaces::Workspaces>) {
        self.workspaces = workspaces;
    }

    /// Builds adjacency lists and finds cycles once modules and edges are set.
    fn link(&mut self) {
        self.out = vec![vec![]; self.modules.len()];
        self.inc = vec![vec![]; self.modules.len()];
        for (i, e) in self.edges.iter().enumerate() {
            self.out[e.from].push(i);
            self.inc[e.to].push(i);
        }
        self.find_cycles(self.cycles_ignore_type_only);
    }

    /// Assigns modules to groups (the first matching definition, or with
    /// `deepest` the one matching the longest path), gives them their
    /// group's tags, and builds the group graph.
    pub fn assign_groups(&mut self, defs: &[crate::groups::Group], deepest: bool) {
        let mut g = Graph {
            root: self.root.clone(),
            problem: None,
            modules: vec![],
            edges: vec![],
            out: vec![],
            inc: vec![],
            cycles: vec![],
            cycle_of: vec![],
            timings: self.timings,
            index: Default::default(),
            cycles_ignore_type_only: self.cycles_ignore_type_only,
            folders: Default::default(),
            couplings: vec![],
            group_of: vec![],
            groups: None,
            group_roots: vec![],
            members: vec![],
            workspaces: Default::default(),
        };
        self.group_of = vec![None; self.modules.len()];
        if !defs.is_empty() {
            for m in 0..self.modules.len() {
                if self.modules[m].kind != ModuleKind::Local {
                    continue;
                }
                let id = &self.modules[m].id;
                let found = if deepest {
                    // Longest root wins; among equals, the first definition.
                    defs.iter().filter_map(|d| d.instance(id).map(|i| (d, i))).rev().max_by_key(|(_, (_, root))| root.len())
                } else {
                    defs.iter().find_map(|d| d.instance(id).map(|i| (d, i)))
                };
                let Some((def, (label, root))) = found else {
                    continue;
                };
                let i = match g.index[ModuleKind::Local as usize].get(&label) {
                    Some(&i) => i,
                    None => {
                        let i = g.intern(ModuleKind::Local, label);
                        g.modules[i].tags = def.tags.clone();
                        g.group_roots.push(root);
                        i
                    }
                };
                g.modules[i].scanned |= self.modules[m].scanned;
                self.modules[m].tags = def.tags.clone();
                self.group_of[m] = Some(i);
            }
            let mut seen: HashMap<(usize, usize), usize> = HashMap::default();
            for (mi, e) in self.edges.iter().enumerate() {
                let (Some(a), Some(b)) = (self.group_of[e.from], self.group_of[e.to]) else { continue };
                if a == b {
                    continue;
                }
                match seen.get(&(a, b)) {
                    Some(&i) => {
                        g.members[i].push(mi);
                        let ge = &mut g.edges[i];
                        ge.flags = ge.flags.merge(e.flags);
                        ge.types = union_types(ge.types, e.types);
                    }
                    None => {
                        seen.insert((a, b), g.edges.len());
                        g.members.push(vec![mi]);
                        g.edges.push(Edge { from: a, to: b, source: None, circular: false, each: vec![], ..e.clone() });
                    }
                }
            }
            for ge in &mut g.edges {
                let base = ge.types.iter().copied().filter(|t| !IMPORT_KIND_TYPES.contains(t)).collect();
                ge.types = edge_types(base, ge.flags);
            }
        }
        g.link();
        self.groups = Some(Box::new(g));
    }

    /// When dependencies were never installed (no `node_modules` at or above
    /// the root, as in a CI checkout before `npm ci`): the declared npm
    /// packages that unresolvable imports name, with the number of such
    /// imports. Empty once anything is installed, so a single missing
    /// package stays an ordinary unresolvable import, and under Yarn
    /// Plug'n'Play, which has no `node_modules`. The project's own workspace
    /// packages aren't counted: they resolve without an install, so one
    /// that doesn't is missing something an install wouldn't bring.
    pub fn not_installed(&self) -> std::collections::BTreeMap<String, usize> {
        let mut out = std::collections::BTreeMap::new();
        if self.root.join(".pnp.cjs").is_file()
            || self.root.join(".pnp.js").is_file()
            || self.root.ancestors().any(|d| d.join("node_modules").is_dir())
        {
            return out;
        }
        let mut pkgs = PackageJsons::default();
        let workspaces = &self.workspaces;
        let mut installed: HashMap<(PathBuf, String), bool> = HashMap::default();
        let mut modules = ModulesDirs::default();
        for e in &self.edges {
            let spec = &*e.specifier;
            if self.modules[e.to].kind != ModuleKind::Unresolved
                || !crate::scan::is_bare(spec)
                || spec.starts_with('#')
                || crate::scan::is_builtin(spec)
            {
                continue;
            }
            let pkg = crate::scan::package_name(spec);
            let file = self.root.join(&self.modules[e.from].id);
            let dir = file.parent().unwrap_or(&self.root).to_path_buf();
            // The same for every import of the package from the directory:
            // the name is as written, and neither question looks at the file.
            let missing = *installed.entry((dir, pkg.to_string())).or_insert_with_key(|(dir, pkg)| {
                let here = dir.ancestors().any(|d| modules.has(d) && d.join("node_modules").join(pkg).is_dir());
                !here && pkgs.classify(&file, pkg, spec) != ["npm-undeclared"] && workspaces.linked(&file, pkg).is_none()
            });
            if missing {
                *out.entry(pkg.to_string()).or_insert(0) += 1;
            }
        }
        out
    }

    /// Unresolvable imports that point at build output that hasn't been
    /// built, by what is missing (`dist/`, `packages/ui/lib/`, or a single
    /// file), with the number of such imports, most first. They are:
    ///
    /// * a relative import into a directory that is absent and git-ignored
    ///   (`../libesm/index.js`), or of an absent file that a `.gitignore`
    ///   names (a pattern for every file of a kind, like `*.js`, doesn't
    ///   count);
    /// * a relative import into an absent directory that an entry point of
    ///   the package it is in (`main`, `module`, `types`, `exports`) is in
    ///   too;
    /// * an import by name of the package the file is in (which needs
    ///   `exports`, as in Node), or of another package of the project
    ///   (linked in `node_modules`, or a workspace package), whose entry
    ///   point for that import is absent.
    ///
    /// What is missing inside a test, fixture, template or example folder
    /// doesn't count: a fixture's own `.next/` is not this project's build
    /// output. They stay unresolvable imports: this only says why.
    pub fn not_built(&self) -> Vec<(String, usize)> {
        let mut found = std::collections::BTreeMap::new();
        let mut look: Option<Unbuilt> = None;
        for e in &self.edges {
            if self.modules[e.to].kind != ModuleKind::Unresolved {
                continue;
            }
            let look = look.get_or_insert_with(|| Unbuilt::new(&self.root, self.workspaces.clone()));
            let file = look.root.join(&self.modules[e.from].id);
            if let Some(missing) = look.output(&file, &e.specifier) {
                *found.entry(missing).or_insert(0) += 1;
            }
        }
        let mut found: Vec<(String, usize)> = found.into_iter().collect();
        found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        found
    }

    /// Imports of another package's build output that isn't scanned and
    /// whose source isn't known (`Edge::source`), where a cycle could go on
    /// unseen: by the output's folder (`packages/ui/dist/`), with their
    /// number, most first. A cycle could when the other package's code, any
    /// file of it but its tests, leads back to the importing file. An output
    /// that `do_not_follow` matches is meant to end there and doesn't count.
    pub fn untraced(&self, opts: &Options) -> Vec<(String, usize)> {
        let script = |id: &str| [".js", ".mjs", ".cjs", ".jsx", ".d.ts", ".d.mts", ".d.cts"].iter().any(|e| id.ends_with(e));
        let filter = PathFilter::new(opts);
        let ends = |e: &Edge| {
            let to = &self.modules[e.to];
            e.source.is_none() && !to.scanned && script(&to.id) && self.counts_for_cycles(e, self.cycles_ignore_type_only) && !filter.unfollowed(&to.id)
        };
        let ending: Vec<usize> = (0..self.edges.len()).filter(|&i| ends(&self.edges[i])).collect();
        if ending.is_empty() {
            return vec![];
        }
        // The package a scanned file is in: the nearest package.json above it.
        let mut look = Unbuilt::new(&self.root, self.workspaces.clone());
        let mut known: HashMap<&str, Option<&str>> = HashMap::default();
        let mut home = |id| {
            let dir = dir_of(id);
            *known.entry(dir).or_insert_with(|| ancestors(dir).chain([""]).find(|d| self.root.join(d).join("package.json").is_file()))
        };
        let homes: Vec<Option<&str>> = self.modules.iter().map(|m| if m.scanned { home(&m.id) } else { None }).collect();
        let tests = regex::Regex::new(&format!(r"{}|\.(spec|test|stories)\.[^/]+$", crate::infer::LEFT_OUT)).expect("a valid pattern");
        let mut code: HashMap<&str, Vec<usize>> = HashMap::default();
        for (m, home) in homes.iter().enumerate() {
            if let Some(home) = home {
                let files = code.entry(home).or_default();
                files.extend((!tests.is_match(&self.modules[m].id)).then_some(m));
            }
        }
        // The output's package, and the folder in it that holds the output.
        // One with a package.json of its own (`dist/package.json`) has no code.
        let mut outputs: HashMap<usize, (&str, String)> = HashMap::default();
        for &i in &ending {
            let to = self.edges[i].to;
            let id = &self.modules[to].id;
            let Some(home) = ancestors(dir_of(id)).chain([""]).find(|d| code.contains_key(d)) else { continue };
            let rest = if home.is_empty() { &id[..] } else { &id[home.len() + 1..] };
            let folder = rest.find('/').map_or(rest, |at| &rest[..=at]);
            if look.is_output(&self.root.join(home), &self.root.join(id), folder) {
                outputs.insert(to, (home, if home.is_empty() { folder.to_string() } else { format!("{home}/{folder}") }));
            }
        }
        // What each package's code leads to, through such output as well.
        let mut reached: HashMap<&str, HashSet<usize>> = HashMap::default();
        let mut found = std::collections::BTreeMap::new();
        for &i in &ending {
            let e = &self.edges[i];
            let Some((home, folder)) = outputs.get(&e.to).filter(|(home, _)| homes[e.from] != Some(home)) else { continue };
            let reached = reached.entry(home).or_insert_with(|| {
                let mut seen: HashSet<usize> = code[home].iter().copied().collect();
                let mut queue: Vec<usize> = code[home].clone();
                while let Some(m) = queue.pop() {
                    for e in self.out[m].iter().map(|&i| &self.edges[i]).filter(|e| self.counts_for_cycles(e, self.cycles_ignore_type_only)) {
                        let behind = outputs.get(&e.to).filter(|_| e.source.is_none()).map_or(&[][..], |(home, _)| &code[home]);
                        queue.extend(behind.iter().copied().chain([e.end()]).filter(|&next| seen.insert(next)));
                    }
                }
                seen
            });
            if reached.contains(&e.from) {
                *found.entry(folder.clone()).or_insert(0) += 1;
            }
        }
        let mut found: Vec<(String, usize)> = found.into_iter().collect();
        found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        found
    }

    /// The group graph (empty until `assign_groups`).
    pub fn groups(&self) -> &Graph {
        static EMPTY: std::sync::OnceLock<Graph> = std::sync::OnceLock::new();
        match &self.groups {
            Some(g) => g,
            None => EMPTY.get_or_init(|| Graph {
                root: PathBuf::new(),
                problem: None,
                modules: vec![],
                edges: vec![],
                out: vec![],
                inc: vec![],
                cycles: vec![],
                cycle_of: vec![],
                timings: Timings::default(),
                index: Default::default(),
                cycles_ignore_type_only: true,
                folders: Default::default(),
                couplings: vec![],
                group_of: vec![],
                groups: None,
                group_roots: vec![],
                members: vec![],
                workspaces: Default::default(),
            }),
        }
    }

    /// The folder a module belongs to: `src/features/cart` for
    /// `src/features/cart/cart.ts`, `.` for root-level files.
    pub fn folder_of(&self, m: usize) -> Option<String> {
        let module = &self.modules[m];
        (module.kind == ModuleKind::Local).then(|| match dir_of(&module.id) {
            "" => ".".to_string(),
            d => d.to_string(),
        })
    }

    /// The folder-level graph. Every directory is a node standing for its
    /// whole subtree, so `src/features/cart` includes its subfolders:
    ///
    /// * a module edge `a → b` makes every folder containing `a` but not `b`
    ///   depend on `b`'s own folder (npm packages are `node_modules/<name>`);
    /// * instability uses module-level coupling across the folder boundary
    ///   (Ce = edges leaving the subtree, Ca = edges entering it).
    ///
    /// Cycles are found exactly (strongly connected components), as for modules.
    pub fn folders(&self) -> &Graph {
        self.folders.get_or_init(|| {
            let mut f = Graph {
                root: self.root.clone(),
                problem: None,
                modules: vec![],
                edges: vec![],
                out: vec![],
                inc: vec![],
                cycles: vec![],
                cycle_of: vec![],
                timings: self.timings,
                index: Default::default(),
                cycles_ignore_type_only: self.cycles_ignore_type_only,
                folders: Default::default(),
                couplings: vec![],
                group_of: vec![],
                groups: None,
                group_roots: vec![],
                members: vec![],
                workspaces: Default::default(),
            };
            for (m, module) in self.modules.iter().enumerate() {
                if module.kind != ModuleKind::Local {
                    continue;
                }
                for x in ancestors(dir_of(&module.id)) {
                    let i = f.intern_ref(ModuleKind::Local, x);
                    f.modules[i].scanned |= self.modules[m].scanned;
                }
            }
            let mut ce: HashMap<usize, u32> = HashMap::default();
            let mut ca: HashMap<usize, u32> = HashMap::default();
            let mut seen: HashMap<(usize, usize), usize> = HashMap::default();
            for e in &self.edges {
                let a = &self.modules[e.from];
                let b = &self.modules[e.to];
                if a.kind != ModuleKind::Local {
                    continue;
                }
                let (kind, target) = folder_target(b);
                let t = f.intern(kind, target);
                let source = e.source.map(|s| &self.modules[s].id);
                for x in ancestors(dir_of(&a.id)) {
                    if b.kind == ModuleKind::Local && inside(&b.id, x) {
                        continue;
                    }
                    let xi = f.index[ModuleKind::Local as usize][x];
                    // Output built from the folder itself leads out of it, not into a cycle.
                    let source = source.filter(|s| !inside(s, x)).and_then(|s| f.index[ModuleKind::Local as usize].get(folder_name(s)).copied());
                    *ce.entry(xi).or_default() += 1;
                    match seen.get(&(xi, t)) {
                        Some(&i) => {
                            let fe = &mut f.edges[i];
                            fe.source = fe.source.or(source);
                            fe.flags = fe.flags.merge(e.flags);
                            fe.multi_type |= e.multi_type;
                            fe.types = union_types(fe.types, e.types);
                        }
                        None => {
                            seen.insert((xi, t), f.edges.len());
                            f.edges.push(Edge { from: xi, to: t, source, circular: false, each: vec![], ..e.clone() });
                        }
                    }
                }
                if b.kind == ModuleKind::Local {
                    for y in ancestors(dir_of(&b.id)) {
                        if !inside(&a.id, y) {
                            *ca.entry(f.index[ModuleKind::Local as usize][y]).or_default() += 1;
                        }
                    }
                } else {
                    *ca.entry(t).or_default() += 1;
                }
            }
            // `type-only` etc. describe the merged edge, not any one import.
            for fe in &mut f.edges {
                let base =
                    fe.types.iter().copied().filter(|t| !matches!(*t, "type-only" | "dynamic" | "require" | "reexport" | "resource" | "ambient")).collect();
                fe.types = edge_types(base, fe.flags);
            }
            f.couplings = (0..f.modules.len())
                .map(|i| (ca.get(&i).copied().unwrap_or(0), ce.get(&i).copied().unwrap_or(0)))
                .collect();
            f.link();
            Box::new(f)
        })
    }

    /// The folder-graph edges that module edge `edge` contributes to, as
    /// `(folder, target)` node indices in `folders()`: one per folder
    /// containing the importing file but not the imported one.
    pub fn folder_edges(&self, edge: usize) -> Vec<(usize, usize)> {
        let e = &self.edges[edge];
        let (a, b) = (&self.modules[e.from], &self.modules[e.to]);
        if a.kind != ModuleKind::Local {
            return Vec::new();
        }
        let f = self.folders();
        let (kind, target) = folder_target(b);
        let Some(&t) = f.index[kind as usize].get(&target) else { return Vec::new() };
        ancestors(dir_of(&a.id))
            .filter(|x| !(b.kind == ModuleKind::Local && inside(&b.id, x)))
            .filter_map(|x| f.index[ModuleKind::Local as usize].get(x).map(|&x| (x, t)))
            .collect()
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    }

    fn intern_ref(&mut self, kind: ModuleKind, id: &str) -> usize {
        match self.index[kind as usize].get(id) {
            Some(&i) => i,
            None => self.intern(kind, id.to_string()),
        }
    }

    fn intern(&mut self, kind: ModuleKind, id: String) -> usize {
        if let Some(&i) = self.index[kind as usize].get(&id) {
            return i;
        }
        let i = self.modules.len();
        self.index[kind as usize].insert(id.clone(), i);
        self.modules.push(Module { id, kind, scanned: false, parse_errors: 0, tags: vec![] });
        i
    }

    /// An import resolved through a `declare module` goes to a declaration,
    /// which is as much a type-level fact as a type-only import.
    fn counts_for_cycles(&self, e: &Edge, ignore_type_only: bool) -> bool {
        !(ignore_type_only && (e.flags.type_only || e.flags.ambient))
            && self.modules[e.to].kind == ModuleKind::Local
    }

    fn find_cycles(&mut self, ignore_type_only: bool) {
        let mut dg = DiGraph::<(), ()>::with_capacity(self.modules.len(), self.edges.len());
        for _ in &self.modules {
            dg.add_node(());
        }
        for e in &self.edges {
            if self.counts_for_cycles(e, ignore_type_only) {
                dg.add_edge(NodeIndex::new(e.from), NodeIndex::new(e.end()), ());
            }
        }
        let mut cycles: Vec<Vec<usize>> = tarjan_scc(&dg)
            .into_iter()
            .map(|c| c.into_iter().map(|n| n.index()).collect::<Vec<_>>())
            .filter(|c| c.len() > 1 || dg.contains_edge(NodeIndex::new(c[0]), NodeIndex::new(c[0])))
            .collect();
        for c in &mut cycles {
            c.sort_by(|a, b| self.modules[*a].id.cmp(&self.modules[*b].id));
        }
        cycles.sort_by(|a, b| {
            b.len().cmp(&a.len()).then_with(|| self.modules[a[0]].id.cmp(&self.modules[b[0]].id))
        });
        self.cycle_of = vec![None; self.modules.len()];
        for (ci, c) in cycles.iter().enumerate() {
            for &m in c {
                self.cycle_of[m] = Some(ci);
            }
        }
        for i in 0..self.edges.len() {
            let e = &self.edges[i];
            let circular = self.counts_for_cycles(e, ignore_type_only)
                && self.cycle_of[e.from].is_some()
                && self.cycle_of[e.from] == self.cycle_of[e.end()];
            self.edges[i].circular = circular;
        }
        self.cycles = cycles;
    }

    /// Shortest cycle through `edge` (a circular edge): `[from, to, ..., from]`.
    pub fn cycle_path(&self, edge: usize) -> Vec<usize> {
        let e = &self.edges[edge];
        let mut path = vec![e.from];
        path.extend(self.path_between(e.end(), e.from, true).unwrap_or_default());
        path
    }

    /// A shortest representative cycle for a strongly connected component.
    pub fn representative_cycle(&self, cycle: usize) -> Vec<usize> {
        let start = self.cycles[cycle][0];
        self.out[start]
            .iter()
            .filter(|&&e| self.edges[e].circular)
            .map(|&e| self.cycle_path(e))
            .min_by_key(|p| p.len())
            .unwrap_or_else(|| vec![start])
    }

    /// BFS for the shortest module path `from → … → to` (inclusive).
    /// With `circular_only`, only edges marked circular are followed, to
    /// where a cycle goes on from them (`Edge::end`).
    pub fn path_between(&self, from: usize, to: usize, circular_only: bool) -> Option<Vec<usize>> {
        if circular_only { self.path_where(from, to, |e| e.circular, |_| true) } else { self.search(from, to, |e| e.to, |_| true, |_| true) }
    }

    /// BFS for the shortest path `from → … → to` along cycles (each edge
    /// leads to its `Edge::end`) using only edges satisfying `edge_ok` and
    /// intermediate/end modules satisfying `node_ok`.
    pub fn path_where(&self, from: usize, to: usize, edge_ok: impl Fn(&Edge) -> bool, node_ok: impl Fn(usize) -> bool) -> Option<Vec<usize>> {
        self.search(from, to, Edge::end, edge_ok, node_ok)
    }

    fn search(
        &self,
        from: usize,
        to: usize,
        end: impl Fn(&Edge) -> usize,
        edge_ok: impl Fn(&Edge) -> bool,
        node_ok: impl Fn(usize) -> bool,
    ) -> Option<Vec<usize>> {
        BFS.with(|b| {
            let mut b = b.borrow_mut();
            let Bfs { epoch, seen, prev, queue } = &mut *b;
            // Stamping visits with an epoch avoids clearing the arrays per
            // search (rules run one per circular edge).
            *epoch = epoch.wrapping_add(1);
            if *epoch == 0 || seen.len() < self.modules.len() {
                seen.clear();
                seen.resize(self.modules.len(), 0);
                prev.resize(self.modules.len(), 0);
                *epoch = 1;
            }
            let epoch = *epoch;
            queue.clear();
            seen[from] = epoch;
            queue.push_back(from);
            while let Some(m) = queue.pop_front() {
                if m == to {
                    let mut path = vec![to];
                    let mut cur = to;
                    while cur != from {
                        cur = prev[cur];
                        path.push(cur);
                    }
                    path.reverse();
                    return Some(path);
                }
                for &e in &self.out[m] {
                    let edge = &self.edges[e];
                    let next = end(edge);
                    if seen[next] == epoch || !edge_ok(edge) || !node_ok(next) {
                        continue;
                    }
                    seen[next] = epoch;
                    prev[next] = m;
                    queue.push_back(next);
                }
            }
            None
        })
    }

    /// Every module reachable from `starts` following dependencies (`forward`)
    /// or dependents (`!forward`), including the starts themselves.
    pub fn closure(&self, starts: &[usize], forward: bool) -> HashSet<usize> {
        let mut seen: HashSet<usize> = starts.iter().copied().collect();
        let mut q: VecDeque<usize> = starts.iter().copied().collect();
        while let Some(m) = q.pop_front() {
            let adj = if forward { &self.out[m] } else { &self.inc[m] };
            for &e in adj {
                let next = if forward { self.edges[e].to } else { self.edges[e].from };
                if seen.insert(next) {
                    q.push_back(next);
                }
            }
        }
        seen
    }

    pub fn fan_in(&self, m: usize) -> usize {
        self.inc[m].len()
    }

    pub fn fan_out(&self, m: usize) -> usize {
        self.out[m].len()
    }

    /// Martin's instability: Ce / (Ca + Ce). 0 = stable, 1 = unstable.
    pub fn instability(&self, m: usize) -> f64 {
        let (i, o) = match self.couplings.get(m) {
            Some(&(ca, ce)) => (ca as usize, ce as usize),
            None => (self.fan_in(m), self.fan_out(m)),
        };
        if i + o == 0 { 0.0 } else { o as f64 / (i + o) as f64 }
    }

    pub fn is_orphan(&self, m: usize) -> bool {
        self.modules[m].kind == ModuleKind::Local && self.out[m].is_empty() && self.inc[m].is_empty()
    }

    pub fn find(&self, kind: ModuleKind, id: &str) -> Option<usize> {
        self.index[kind as usize].get(id).copied()
    }

    /// Resolve a user-typed module reference: exact id, root-relative path,
    /// then unique suffix/substring match.
    pub fn lookup(&self, query: &str) -> Result<usize, String> {
        let q = query.trim_start_matches("./");
        if let Some(i) = self.modules.iter().position(|m| m.id == q) {
            return Ok(i);
        }
        if let Ok(abs) = dunce::canonicalize(query)
            && let Some(i) = self.find(ModuleKind::Local, &self.rel(&abs)) {
                return Ok(i);
            }
        let hits: Vec<usize> = (0..self.modules.len())
            .filter(|&i| self.modules[i].id.ends_with(q))
            .collect();
        let hits = if hits.is_empty() {
            (0..self.modules.len()).filter(|&i| self.modules[i].id.contains(q)).collect()
        } else {
            hits
        };
        match hits.as_slice() {
            [one] => Ok(*one),
            [] => Err(format!("no module matches '{query}'")),
            many => Err(format!(
                "'{query}' is ambiguous; matches {}{}",
                many.iter().take(5).map(|&i| self.modules[i].id.as_str()).collect::<Vec<_>>().join(", "),
                if many.len() > 5 { ", …" } else { "" }
            )),
        }
    }

    pub fn total_ms(&self) -> f64 {
        self.timings.scan_ms + self.timings.graph_ms
    }

    pub fn local_count(&self) -> usize {
        self.modules.iter().filter(|m| m.kind == ModuleKind::Local).count()
    }
}

/// `base` is the kind of target — for npm packages every package.json
/// section declaring it (e.g. `["npm", "npm-dev"]`), primary first.
fn edge_types(base: Vec<&'static str>, f: ImportFlags) -> &'static [&'static str] {
    let mut t = base;
    if f.type_only {
        t.push("type-only");
    }
    if f.dynamic {
        t.push("dynamic");
    }
    if f.require {
        t.push("require");
    }
    if f.reexport {
        t.push("reexport");
    }
    if f.resource {
        t.push("resource");
    }
    if f.amd {
        t.push("amd");
    }
    if f.jsdoc {
        t.push("jsdoc");
    }
    if f.triple_slash {
        t.push("triple-slash");
    }
    if f.exotic != 0 {
        t.push("exotic-require");
    }
    if f.builtin_call {
        t.push("process-get-builtin-module");
    }
    if f.ambient {
        t.push("ambient");
    }
    intern_types(t)
}

/// `a` plus the types of `b` it lacks, in order.
fn union_types(a: &'static [&'static str], b: &'static [&'static str]) -> &'static [&'static str] {
    if b.iter().all(|t| a.contains(t)) {
        return a;
    }
    let mut v = a.to_vec();
    v.extend(b.iter().filter(|t| !a.contains(t)));
    intern_types(v)
}

/// The shared copy of a list of dependency types. Only a few dozen distinct
/// lists occur, so each is allocated once for the life of the process
/// instead of once per edge.
fn intern_types(t: Vec<&'static str>) -> &'static [&'static str] {
    static ALL: std::sync::LazyLock<std::sync::Mutex<HashSet<&'static [&'static str]>>> =
        std::sync::LazyLock::new(Default::default);
    thread_local! {
        static LOCAL: std::cell::RefCell<HashMap<Vec<&'static str>, &'static [&'static str]>> = Default::default();
    }
    LOCAL.with(|local| {
        if let Some(&s) = local.borrow().get(&t) {
            return s;
        }
        let mut all = ALL.lock().unwrap();
        let s = match all.get(t.as_slice()) {
            Some(&s) => s,
            None => {
                let s: &'static [&'static str] = Box::leak(t.clone().into_boxed_slice());
                all.insert(s);
                s
            }
        };
        local.borrow_mut().insert(t, s);
        s
    })
}

/// Dependency types derived from how a module is imported (not what it is).
pub const IMPORT_KIND_TYPES: &[&str] =
    &["type-only", "dynamic", "require", "reexport", "resource", "amd", "jsdoc", "triple-slash", "exotic-require", "process-get-builtin-module", "ambient"];

#[derive(Default)]
struct PackageDeps {
    deps: HashSet<String>,
    dev: HashSet<String>,
    peer: HashSet<String>,
    optional: HashSet<String>,
    /// `bundledDependencies` / `bundleDependencies`.
    bundled: HashSet<String>,
    /// npm aliases: for `"slash3": "npm:slash@^3.0.0"`, `slash3` → `slash`.
    aliases: HashMap<String, String>,
}

/// The catalogs of a pnpm-workspace.yaml: `catalog` (named `default`) and
/// each entry of `catalogs`, as dependency name → range. A dependency
/// written `"catalog:"` or `"catalog:<name>"` in a package.json has its
/// range here.
fn pnpm_catalogs(yaml: &str) -> HashMap<String, HashMap<String, String>> {
    let unquote = |s: &str| s.trim().trim_matches(|c| c == '\'' || c == '"').to_string();
    // `key: value`, `key:` or `'key': value`; a range such as `npm:x@1`
    // holds a colon too, but none followed by a blank.
    let entry = |code: &str| -> Option<(String, String)> {
        let code = code.trim();
        let (key, rest) = match code.chars().next()? {
            q @ ('\'' | '"') => {
                let end = code[1..].find(q)? + 2;
                (&code[..end], code[end..].trim_start().strip_prefix(':')?)
            }
            _ => {
                let at = code.char_indices().find(|&(i, c)| c == ':' && code[i + 1..].chars().next().is_none_or(char::is_whitespace))?.0;
                (&code[..at], &code[at + 1..])
            }
        };
        Some((unquote(key), unquote(rest)))
    };
    // A comment starts at a `#` that begins the line or follows a blank.
    let uncommented = |line: &'_ str| -> usize {
        let mut blank = true;
        for (i, c) in line.char_indices() {
            if c == '#' && blank {
                return i;
            }
            blank = c.is_whitespace();
        }
        line.len()
    };
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::default();
    // The catalog the lines below belong to, and whether `catalogs:` is open.
    let (mut current, mut named) = (None::<String>, false);
    for line in yaml.lines() {
        let code = line[..uncommented(line)].trim_end();
        if code.is_empty() {
            continue;
        }
        let indent = code.len() - code.trim_start().len();
        let Some((key, value)) = entry(code) else { continue };
        if indent == 0 {
            named = key == "catalogs" && value.is_empty();
            current = (key == "catalog" && value.is_empty()).then(|| "default".to_string());
        } else if named && value.is_empty() {
            current = Some(key);
        } else if let Some(catalog) = &current {
            out.entry(catalog.clone()).or_default().insert(key, value);
        }
    }
    out
}

/// The catalogs of the pnpm workspaces met so far, by workspace root.
#[derive(Default)]
struct Catalogs {
    by_root: HashMap<OsString, HashMap<String, HashMap<String, String>>>,
    /// The workspace root of each directory asked about: a package.json
    /// can take every one of its dependencies from a catalog.
    root_of: HashMap<OsString, Option<PathBuf>>,
}

impl Catalogs {
    /// What the range `catalog:` or `catalog:<name>` (given without
    /// `catalog:`) stands for, for the dependency `name` of a package.json
    /// in `dir`: read from the nearest pnpm-workspace.yaml at or above it.
    fn range(&mut self, dir: &Path, catalog: &str, name: &str) -> Option<String> {
        let root = self
            .root_of
            .entry(dir.as_os_str().to_os_string())
            .or_insert_with(|| dir.ancestors().find(|d| d.join("pnpm-workspace.yaml").is_file()).map(Path::to_path_buf))
            .as_deref()?;
        let catalogs = self.by_root.entry(root.as_os_str().to_os_string()).or_insert_with(|| {
            pnpm_catalogs(&std::fs::read_to_string(root.join("pnpm-workspace.yaml")).unwrap_or_default())
        });
        catalogs.get(if catalog.is_empty() { "default" } else { catalog })?.get(name).cloned()
    }
}

impl PackageDeps {
    fn read(path: &Path, catalogs: &mut Catalogs) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        let keys = |field: &str| -> HashSet<String> {
            v.get(field)
                .and_then(|d| d.as_object())
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default()
        };
        let aliases = ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"]
            .iter()
            .filter_map(|field| v.get(*field)?.as_object())
            .flatten()
            .filter_map(|(name, range)| {
                // With a pnpm catalog, the range is in pnpm-workspace.yaml.
                let range = range.as_str()?;
                let from_catalog = match range.strip_prefix("catalog:") {
                    Some(catalog) => Some(catalogs.range(path.parent()?, catalog.trim(), name)?),
                    None => None,
                };
                let target = from_catalog.as_deref().unwrap_or(range).strip_prefix("npm:")?;
                // The version follows the last `@`; a leading one is a scope.
                let end = target.rfind('@').filter(|i| *i > 0).unwrap_or(target.len());
                Some((name.clone(), target[..end].to_string()))
            })
            .collect();
        Some(Self {
            deps: keys("dependencies"),
            dev: keys("devDependencies"),
            peer: keys("peerDependencies"),
            optional: keys("optionalDependencies"),
            bundled: ["bundledDependencies", "bundleDependencies"]
                .iter()
                .find_map(|k| v.get(*k).and_then(|b| b.as_array()))
                .map(|a| a.iter().filter_map(|n| n.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            aliases,
        })
    }

    /// Every section declaring `name`, most significant first.
    fn kinds_of(&self, name: &str) -> Vec<&'static str> {
        [(&self.deps, "npm"), (&self.peer, "npm-peer"), (&self.optional, "npm-optional"), (&self.dev, "npm-dev")]
            .into_iter()
            .filter(|(set, _)| set.contains(name))
            .map(|(_, kind)| kind)
            .chain(self.bundled.contains(name).then_some("npm-bundled"))
            .collect()
    }
}

/// An entry point of a package that isn't there: its path, the first part
/// of the path that is missing, and whether that part is a directory.
type GoneEntry = (PathBuf, PathBuf, bool);

/// Which directories have a `node_modules` directory, each asked once: only
/// in one that does is there anything for a package.
#[derive(Default)]
struct ModulesDirs(HashMap<PathBuf, bool>);

impl ModulesDirs {
    fn has(&mut self, dir: &Path) -> bool {
        if let Some(has) = self.0.get(dir) {
            return *has;
        }
        let has = dir.join("node_modules").is_dir();
        self.0.insert(dir.to_path_buf(), has);
        has
    }
}

/// Finds what an unresolvable import is missing, when that is build output
/// (see `Graph::not_built`).
struct Unbuilt {
    root: PathBuf,
    /// The outermost directory whose `.gitignore` applies: the repository's
    /// (the root, when it is in no repository).
    top: PathBuf,
    ignores: HashMap<PathBuf, Option<ignore::gitignore::Gitignore>>,
    packages: HashMap<PathBuf, Option<serde_json::Value>>,
    /// (directory, package) → the package's directory, when it is one of the
    /// project's own.
    own: HashMap<(PathBuf, String), Option<PathBuf>>,
    /// (package directory, subpath) → what an import of it through the
    /// package's `exports` is missing.
    exported: HashMap<(PathBuf, String), Option<String>>,
    /// Package directory → its entry points that aren't there.
    gone: HashMap<PathBuf, std::rc::Rc<Vec<GoneEntry>>>,
    /// The directory of the importing file asked about last, and what each
    /// import of its files is missing (`output`): the files of a directory
    /// come together, and many import the same.
    asked: (PathBuf, HashMap<String, Option<String>>),
    modules: ModulesDirs,
    /// Whether a path is there, each asked once.
    there: std::cell::RefCell<HashMap<PathBuf, bool>>,
    workspaces: std::sync::Arc<crate::workspaces::Workspaces>,
    /// Folders whose missing files are not this project's build output:
    /// what a fixture, a template or an example would generate for itself
    /// (`test/fixtures/app/.next/`).
    elsewhere: Option<regex::Regex>,
}

impl Unbuilt {
    /// What a relative import can name without its extension.
    const EXTENSIONS: [&'static str; 9] = ["", ".ts", ".tsx", ".d.ts", ".js", ".jsx", ".mjs", ".cjs", ".json"];

    fn new(root: &Path, workspaces: std::sync::Arc<crate::workspaces::Workspaces>) -> Self {
        let root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let top = root.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&root).to_path_buf();
        let elsewhere = regex::Regex::new(r"(^|/)(__)?(tests?|testing|e2e|fixtures?|mocks?|examples?|stories|templates?)(__)?/").ok();
        Unbuilt { root, top, ignores: HashMap::default(), packages: HashMap::default(), own: HashMap::default(), exported: HashMap::default(), gone: HashMap::default(), asked: Default::default(), modules: ModulesDirs::default(), there: Default::default(), workspaces, elsewhere }
    }

    /// `rel` from `base`, without touching the disk; `None` outside the root.
    fn join(&self, base: &Path, rel: &str) -> Option<PathBuf> {
        let mut path = base.to_path_buf();
        for part in rel.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    path.pop();
                }
                part => path.push(part),
            }
        }
        (path.starts_with(&self.root) && path != self.root).then_some(path)
    }

    /// The first part of `path` (under the root) that doesn't exist, and
    /// whether it is a directory on the way to `path`.
    fn absent(&self, path: &Path) -> Option<(PathBuf, bool)> {
        let rel = path.strip_prefix(&self.root).ok()?;
        let parts = rel.components().count();
        let mut at = self.root.clone();
        let mut there = self.there.borrow_mut();
        for (i, part) in rel.components().enumerate() {
            at.push(part);
            let known = there.get(&at).copied();
            if !known.unwrap_or_else(|| *there.entry(at.clone()).or_insert(at.symlink_metadata().is_ok())) {
                return Some((at, i + 1 < parts));
            }
        }
        None
    }

    fn show(&self, path: &Path, dir: bool) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        if dir { format!("{rel}/") } else { rel }
    }

    /// Whether a `.gitignore` at or above `path` ignores it (or a directory
    /// it is in). With `named`, only by a pattern that names it: `*.js` and
    /// the like say nothing about one file.
    fn ignored(&mut self, path: &Path, dir: bool, named: bool) -> bool {
        let Some(parent) = path.parent() else { return false };
        for d in parent.ancestors().take_while(|d| d.starts_with(&self.top)) {
            let rules = self.ignores.entry(d.to_path_buf()).or_insert_with(|| {
                let file = d.join(".gitignore");
                file.is_file().then(|| ignore::gitignore::Gitignore::new(file).0)
            });
            match rules.as_ref().map(|r| r.matched_path_or_any_parents(path, dir)) {
                Some(ignore::Match::Ignore(glob)) => {
                    let last = glob.original().trim_end_matches('/').rsplit('/').next().unwrap_or("");
                    return !(named && last.starts_with('*'));
                }
                Some(ignore::Match::Whitelist(_)) => return false,
                _ => {}
            }
        }
        false
    }

    /// Whether `file`, in the package at `package`, is something a build
    /// made: a `.gitignore` names it or a folder it is in, or an entry point
    /// of the package is in the same `folder` of it (`dist/`).
    fn is_output(&mut self, package: &Path, file: &Path, folder: &str) -> bool {
        self.ignored(file, false, true)
            || self.package(package).is_some_and(|json| Self::entries(json, None).iter().any(|entry| folder.ends_with('/') && entry.trim_start_matches("./").starts_with(folder)))
    }

    fn package(&mut self, dir: &Path) -> Option<&serde_json::Value> {
        self.packages
            .entry(dir.to_path_buf())
            .or_insert_with(|| serde_json::from_slice(&std::fs::read(dir.join("package.json")).ok()?).ok())
            .as_ref()
    }

    /// The directory of package `pkg` as imported from `file`, when it is
    /// the package the file is in, or one of the project's own that an
    /// install links.
    fn own_package(&mut self, file: &Path, pkg: &str) -> Option<PathBuf> {
        let from = file.parent()?.to_path_buf();
        if let Some(known) = self.own.get(&(from.clone(), pkg.to_string())) {
            return known.clone();
        }
        let mut found = None;
        let mut installed = false;
        let root = self.root.clone();
        for d in from.ancestors().take_while(|d| d.starts_with(&root)) {
            if self.package(d).and_then(|p| p["name"].as_str()) == Some(pkg) {
                found = Some(d.to_path_buf());
                break;
            }
            let link = d.join("node_modules").join(pkg);
            if self.modules.has(d) && link.symlink_metadata().is_ok() {
                // A link to a folder of the project; anything else is an installed package.
                installed = true;
                found = dunce::canonicalize(&link)
                    .ok()
                    .filter(|real| real.starts_with(&self.root) && !real.components().any(|c| c.as_os_str() == "node_modules"));
                break;
            }
        }
        if found.is_none() && !installed {
            found = self.workspaces.linked(file, pkg);
        }
        self.own.insert((from, pkg.to_string()), found.clone());
        found
    }

    /// The files a package.json names as entry points, relative to it: for
    /// the package itself (`Some("")`), for a subpath, or all of them
    /// (`None`; a pattern's are cut at the `*`).
    fn entries(package: &serde_json::Value, subpath: Option<&str>) -> Vec<String> {
        fn leaves(v: &serde_json::Value, out: &mut Vec<String>) {
            match v {
                serde_json::Value::String(s) => out.push(s.clone()),
                serde_json::Value::Array(a) => a.iter().for_each(|v| leaves(v, out)),
                serde_json::Value::Object(o) => o.values().for_each(|v| leaves(v, out)),
                _ => {}
            }
        }
        let mut out = vec![];
        let exports = &package["exports"];
        let by_subpath = exports.as_object().filter(|o| o.keys().any(|k| k.starts_with('.')));
        if subpath.is_none_or(str::is_empty) {
            for field in ["main", "module", "types", "typings"] {
                leaves(&package[field], &mut out);
            }
        }
        match (subpath, by_subpath) {
            (None, _) => {
                leaves(exports, &mut out);
                out.iter_mut().for_each(|s| s.truncate(s.find('*').unwrap_or(s.len())));
            }
            (Some(""), None) => leaves(exports, &mut out),
            (Some(""), Some(keys)) => keys.get(".").into_iter().for_each(|v| leaves(v, &mut out)),
            (Some(_), None) => {}
            (Some(sub), Some(keys)) => {
                let sub = format!("./{sub}");
                if let Some(v) = keys.get(&sub) {
                    leaves(v, &mut out);
                } else {
                    for (key, v) in keys {
                        let Some((before, after)) = key.split_once('*') else { continue };
                        if let Some(star) = sub.strip_prefix(before).and_then(|s| s.strip_suffix(after)) {
                            let mut targets = vec![];
                            leaves(v, &mut targets);
                            out.extend(targets.iter().map(|t| t.replace('*', star)));
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// What the import `spec` in `file` is missing, when that is build output.
    fn output(&mut self, file: &Path, spec: &str) -> Option<String> {
        // The answer is the same for every file of a directory.
        let dir = file.parent()?;
        if self.asked.0 != dir {
            self.asked = (dir.to_path_buf(), HashMap::default());
        }
        if let Some(known) = self.asked.1.get(spec) {
            return known.clone();
        }
        let missing = self.missing(file, spec).filter(|missing| !self.elsewhere.as_ref().is_some_and(|e| e.is_match(missing)));
        self.asked.1.insert(spec.to_string(), missing.clone());
        missing
    }

    fn missing(&mut self, file: &Path, spec: &str) -> Option<String> {
        let from = file.parent()?;
        if spec.starts_with('.') {
            let target = self.join(from, spec)?;
            return self.missing_file(&target);
        }
        if !crate::scan::is_bare(spec) || spec.starts_with('#') || crate::scan::is_builtin(spec) {
            return None;
        }
        let pkg = crate::scan::package_name(spec);
        let subpath = spec[pkg.len()..].trim_start_matches('/');
        let home = self.own_package(file, pkg)?;
        let package = self.package(&home)?;
        let exports = !package["exports"].is_null();
        // A package finds itself by name only through `exports`, as in Node.
        if file.starts_with(&home) && !exports {
            return None;
        }
        if !exports && !subpath.is_empty() {
            // No `exports`: the subpath is a file of the package.
            let target = self.join(&home, subpath)?;
            return self.missing_file(&target);
        }
        // The answer is the same for every import of that subpath.
        let key = (home, subpath.to_string());
        if let Some(known) = self.exported.get(&key) {
            return known.clone();
        }
        let missing = self.missing_export(&key.0, subpath);
        self.exported.insert(key, missing.clone());
        missing
    }

    /// What an import of `subpath` of the package at `home` is missing, when
    /// that is build output: the package has `exports`.
    fn missing_export(&mut self, home: &Path, subpath: &str) -> Option<String> {
        let entries = Self::entries(self.package(home)?, Some(subpath));
        // An entry written `.js` whose TypeScript source is there (under a
        // condition the import doesn't match) is not what is missing.
        let source_there = |e: &Path| e.to_str().is_some_and(|name| crate::tsconfig_fallback::substituted(name).iter().any(|source| Path::new(source).is_file()));
        let gone: Vec<PathBuf> = entries.iter().filter_map(|e| self.join(home, e)).filter(|e| !source_there(e) && self.absent(e).is_some()).collect();
        // Every entry that isn't there has to be build output: where an
        // entry point of the package is, or something a `.gitignore`
        // ignores. One that is neither (`./exports/*.ts` or `./icons/*.svg`
        // for a name the package has no such source for) says the import
        // names something the package doesn't have, built or not.
        let mut missing = None;
        for entry in &gone {
            let output = match self.missing_file(entry) {
                Some(output) => output,
                None => {
                    let (absent, dir) = self.absent(entry)?;
                    if !self.ignored(&absent, dir, false) {
                        return None;
                    }
                    self.show(&absent, dir)
                }
            };
            missing.get_or_insert(output);
        }
        missing
    }

    /// What `target`, a path an import names, is missing, when that is
    /// build output.
    fn missing_file(&mut self, target: &Path) -> Option<String> {
        let (absent, dir) = self.absent(target)?;
        let named: Vec<PathBuf> = if dir {
            vec![]
        } else {
            Self::EXTENSIONS.iter().map(|ext| PathBuf::from(format!("{}{ext}", target.display()))).collect()
        };
        if dir && self.ignored(&absent, true, false) {
            return Some(self.show(&absent, true));
        }
        if let Some(file) = named.iter().find(|f| self.ignored(f, false, true)) {
            return Some(self.show(file, false));
        }
        // An entry point of the package it is in.
        let home = absent.ancestors().skip(1).take_while(|d| d.starts_with(&self.root)).find(|d| d.join("package.json").is_file())?.to_path_buf();
        let entries = match self.gone.get(&home) {
            Some(known) => known.clone(),
            None => {
                let all = Self::entries(self.package(&home)?, None);
                let gone = all.iter().filter_map(|e| self.join(&home, e)).filter_map(|entry| self.absent(&entry).map(|(gone, dir)| (entry, gone, dir)));
                let gone = std::rc::Rc::new(gone.collect::<Vec<_>>());
                self.gone.insert(home, gone.clone());
                gone
            }
        };
        for (entry, gone, gone_dir) in entries.iter() {
            match gone_dir {
                true if dir && *gone == absent => return Some(self.show(&absent, true)),
                false if named.contains(entry) => return Some(self.show(entry, false)),
                _ => {}
            }
        }
        None
    }
}

/// Caches parsed package.json files by directory.
#[derive(Default)]
struct PackageJsons {
    by_dir: HashMap<OsString, Option<PackageDeps>>,
    catalogs: Catalogs,
}

impl PackageJsons {
    /// Classifies `pkg` as imported from `file` by walking up through every
    /// enclosing package.json (so monorepo root deps count).
    /// Returns every dependency type the package is declared as, in the
    /// nearest package.json that declares it. `spec` is the import as
    /// written: a package installed under an npm alias is declared by that
    /// name (`"slash3": "npm:slash@^3.0.0"` declares `slash`, imported as
    /// `slash3`), which matters where the alias is a link to the real
    /// package, as pnpm installs it.
    fn classify(&mut self, file: &Path, pkg: &str, spec: &str) -> Vec<&'static str> {
        let written = crate::scan::package_name(spec);
        let alias = (crate::scan::is_bare(spec) && written != pkg).then_some(written);
        let types_pkg = match pkg.strip_prefix('@') {
            Some(s) => format!("@types/{}", s.replacen('/', "__", 1)),
            None => format!("@types/{pkg}"),
        };
        for dir in file.ancestors().skip(1) {
            let key = dir.as_os_str();
            if !self.by_dir.contains_key(key) {
                let read = PackageDeps::read(&dir.join("package.json"), &mut self.catalogs);
                self.by_dir.insert(key.to_os_string(), read);
            }
            let deps = &self.by_dir[key];
            if let Some(d) = deps {
                let kinds = d.kinds_of(pkg);
                let kinds = if kinds.is_empty() { d.kinds_of(&types_pkg) } else { kinds };
                if !kinds.is_empty() {
                    return kinds;
                }
                if let Some(name) = alias.filter(|name| d.aliases.get(*name).is_some_and(|target| target == pkg)) {
                    return d.kinds_of(name);
                }
            }
        }
        vec!["npm-undeclared"]
    }
}

/// `include_only` / `exclude_path` / `do_not_follow` from the options.
pub struct PathFilter {
    include: Option<fancy_regex::Regex>,
    exclude: Option<fancy_regex::Regex>,
    do_not_follow: Option<fancy_regex::Regex>,
    /// The first pattern that failed while matching (it ran out of its
    /// backtracking budget, say). It can't say whether it matches, so the
    /// caller must fail; nothing more is matched once it's set, as every
    /// further attempt could cost as much as the first.
    failed: std::sync::OnceLock<String>,
}

impl PathFilter {
    /// Patterns were validated when the config was loaded. An empty pattern
    /// (`exclude_path = ""` or `[]`) sets no filter, rather than matching
    /// every path.
    pub fn new(opts: &Options) -> Self {
        let re = |p: &Option<crate::config::Pat>| p.as_ref().filter(|p| !p.0.is_empty()).and_then(|p| fancy_regex::Regex::new(&p.0).ok());
        PathFilter {
            include: re(&opts.include_only),
            exclude: re(&opts.exclude_path),
            do_not_follow: re(&opts.do_not_follow),
            failed: Default::default(),
        }
    }

    /// The pattern that failed while matching, if one did.
    pub fn failure(&self) -> Option<&str> {
        self.failed.get().map(String::as_str)
    }

    /// Does `name` match `re`? A failure is recorded and reads as "no".
    fn hit(&self, option: &str, re: &fancy_regex::Regex, name: &str) -> bool {
        if self.failed.get().is_some() {
            return false;
        }
        re.is_match(name).unwrap_or_else(|e| {
            let _ = self.failed.set(format!("options.{option}: regex {:?} failed on {name:?}: {e}", re.as_str()));
            false
        })
    }

    /// Is `id` a module whose imports aren't followed?
    fn unfollowed(&self, id: &str) -> bool {
        self.do_not_follow.as_ref().is_some_and(|r| self.hit("do_not_follow", r, id))
    }

    pub fn active(&self) -> bool {
        self.include.is_some() || self.exclude.is_some()
    }

    /// Kept when some name is included and no name is excluded.
    pub fn keep(&self, names: &[&str]) -> bool {
        self.include.as_ref().is_none_or(|r| names.iter().any(|n| self.hit("include_only", r, n)))
            && !self.exclude.as_ref().is_some_and(|r| names.iter().any(|n| self.hit("exclude_path", r, n)))
    }
}

/// `src/a/b.ts` → `src/a`; root-level → "".
/// A module's node in the folder graph: its directory for a local file
/// (`.` at the root), `node_modules/<name>` for a package, else its id.
fn folder_target(m: &Module) -> (ModuleKind, String) {
    match m.kind {
        ModuleKind::Local => (ModuleKind::Local, folder_name(&m.id).to_string()),
        ModuleKind::Npm => (ModuleKind::Npm, format!("node_modules/{}", m.id)),
        k => (k, m.id.clone()),
    }
}

/// The folder of a local file: `.` at the root.
fn folder_name(id: &str) -> &str {
    match dir_of(id) {
        "" => ".",
        dir => dir,
    }
}

fn dir_of(id: &str) -> &str {
    id.rfind('/').map_or("", |i| &id[..i])
}

/// `src/a/b` → [`src/a/b`, `src/a`, `src`].
fn ancestors(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors((!dir.is_empty()).then_some(dir), |d| {
        let p = dir_of(d);
        (!p.is_empty()).then_some(p)
    })
}

/// Is `id` somewhere below `folder`?
fn inside(id: &str, folder: &str) -> bool {
    id.len() > folder.len() && id.starts_with(folder) && id.as_bytes()[folder.len()] == b'/'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pnpm_catalogs_by_name() {
        let yaml = "packages:\n  - 'packages/*'\n\n# shared\ncatalog:\n  typescript: npm:@typescript/typescript6@6.0.2 # next\n  '@types/node': \"^22\"\n  react: ^19.0.0\nonlyBuiltDependencies:\n  - esbuild\ncatalogs:\n  react18:\n    react: ^18.3.1\n    \"react-dom\": ^18.3.1\n  old:\n    pad: 'npm:left-pad@1.3.0'\noverrides:\n  react: ^19.0.0\n";
        let c = pnpm_catalogs(yaml);
        let at = |catalog: &str, name: &str| c.get(catalog).and_then(|m| m.get(name)).map(String::as_str);
        assert_eq!(at("default", "typescript"), Some("npm:@typescript/typescript6@6.0.2"));
        assert_eq!(at("default", "@types/node"), Some("^22"));
        assert_eq!(at("react18", "react-dom"), Some("^18.3.1"));
        assert_eq!(at("old", "pad"), Some("npm:left-pad@1.3.0"));
        // Other sections are not catalogs.
        assert_eq!(c.len(), 3);
        assert_eq!(c["default"].len(), 3);
        assert!(pnpm_catalogs("catalog: {}\npackages: []\n").is_empty());
        // Blanks around the colon and before a comment are the writer's choice.
        let c = pnpm_catalogs("catalog:\t# tools\n  \"typescript\" : npm:@typescript/typescript6@6.0.2\n  pad:\tnpm:left-pad@1.3.0\t# old\n  '@a/b'   :   ^1\n");
        assert_eq!(c["default"]["typescript"], "npm:@typescript/typescript6@6.0.2");
        assert_eq!(c["default"]["pad"], "npm:left-pad@1.3.0");
        assert_eq!(c["default"]["@a/b"], "^1");
    }
}
