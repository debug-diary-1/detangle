//! File discovery, import extraction (oxc parser) and module resolution
//! (oxc_resolver). Everything per-file runs in parallel.

use std::cell::RefCell;
use std::rc::Rc;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser, ParserReturn};
use oxc_resolver::{
    Resolution, ResolveError, ResolveOptions, Resolver, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};
use oxc_span::SourceType;
use rayon::prelude::*;
use serde::Serialize;

use crate::aliases::{Aliases, Rewrite};
use crate::config::Options;
use crate::tsconfig_fallback::{Emit, Extras, Fallback, Project, Projects, Roots};
use crate::sfc;

pub const SOURCE_EXTS: &[&str] =
    &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue", "svelte"];

/// Files a bundler loads that are neither code nor JSON, by extension.
const ASSET_EXTS: &[&str] = &[
    "css", "scss", "sass", "less", "styl", "pcss", "postcss", "svg", "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "bmp", "woff", "woff2", "ttf",
    "eot", "otf", "mp3", "mp4", "wav", "webm", "ogg", "wasm", "txt", "md", "mdx", "html", "yaml", "yml", "toml", "csv", "pdf", "graphql", "gql", "glsl",
];

const NODE_BUILTINS: &[&str] = &[
    "_http_agent", "_http_client", "_http_common", "_http_incoming", "_http_outgoing",
    "_http_server", "_stream_duplex", "_stream_passthrough", "_stream_readable",
    "_stream_transform", "_stream_wrap", "_stream_writable", "_tls_common", "_tls_wrap",
    "assert", "assert/strict", "async_hooks", "buffer", "child_process", "cluster", "console",
    "constants", "crypto", "dgram", "diagnostics_channel", "dns", "dns/promises", "domain",
    "events", "fs", "fs/promises", "http", "http2", "https", "inspector", "inspector/promises",
    "module", "net", "os",
    "path", "path/posix", "path/win32", "perf_hooks", "process", "punycode", "querystring",
    "readline", "readline/promises", "repl", "stream", "stream/consumers", "stream/promises",
    "stream/web", "string_decoder", "sys", "timers", "timers/promises", "tls", "trace_events",
    "tty", "url", "util", "util/types", "v8", "vm", "wasi", "worker_threads", "zlib",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ImportFlags {
    pub type_only: bool,
    pub dynamic: bool,
    pub require: bool,
    pub reexport: bool,
    /// Angular component resource (`templateUrl`, `styleUrl(s)`).
    pub resource: bool,
    /// AMD `define([...])` / `require([...])`, or `/// <amd-dependency>`.
    pub amd: bool,
    /// JSDoc `@import` / `{import("…")}` (with `options.jsdoc_imports`).
    pub jsdoc: bool,
    /// A `/// <reference path|types="…" />` directive.
    pub triple_slash: bool,
    /// A call to one of `options.exotic_require` (`module.require`, …): its
    /// position in that list, plus one (0 = not exotic).
    pub exotic: u8,
    /// `process.getBuiltinModule("fs")` (with `options.builtin_module_calls`).
    pub builtin_call: bool,
    /// Not an import: the file declares this module (`declare module "name"`
    /// in a script file). Kept with the file's raw imports, never on an edge.
    pub declares: bool,
    /// Resolved through such a declaration, as TypeScript does when nothing
    /// else resolves: the target is the declaring file, or its npm package.
    pub ambient: bool,
}

impl ImportFlags {
    /// Combine two imports of the same target from the same file: the edge is
    /// type-only / dynamic only if *every* import of it is.
    pub fn merge(self, o: Self) -> Self {
        Self {
            type_only: self.type_only && o.type_only,
            dynamic: self.dynamic && o.dynamic,
            require: self.require || o.require,
            reexport: self.reexport || o.reexport,
            resource: self.resource && o.resource,
            amd: self.amd || o.amd,
            jsdoc: self.jsdoc && o.jsdoc,
            triple_slash: self.triple_slash || o.triple_slash,
            exotic: self.exotic.max(o.exotic),
            builtin_call: self.builtin_call || o.builtin_call,
            declares: self.declares || o.declares,
            ambient: self.ambient && o.ambient,
        }
    }

    /// Compact form for the parse cache: one bit per flag, the exotic index above.
    fn to_bits(self) -> u32 {
        let b = [self.type_only, self.dynamic, self.require, self.reexport, self.resource, self.amd, self.jsdoc, self.triple_slash, self.builtin_call, self.declares, self.ambient];
        b.iter().enumerate().fold(u32::from(self.exotic) << 16, |acc, (i, &on)| acc | (u32::from(on) << i))
    }

    fn from_bits(b: u32) -> Self {
        let on = |i: u32| b >> i & 1 == 1;
        ImportFlags {
            type_only: on(0),
            dynamic: on(1),
            require: on(2),
            reexport: on(3),
            resource: on(4),
            amd: on(5),
            jsdoc: on(6),
            triple_slash: on(7),
            builtin_call: on(8),
            declares: on(9),
            ambient: on(10),
            exotic: (b >> 16) as u8,
        }
    }

    /// A plain `import`/`export` (not require, dynamic, AMD, a directive…).
    pub fn is_import(self) -> bool {
        !(self.require || self.dynamic || self.amd || self.triple_slash || self.exotic != 0 || self.builtin_call)
    }
}

/// Import forms detected only when asked for, as in other tools.
#[derive(Debug, Clone, Default)]
pub struct Detect {
    pub jsdoc: bool,
    pub builtin_calls: bool,
    /// Callees that act like `require`, e.g. `module.require`.
    pub exotic: Vec<String>,
}

impl Detect {
    pub fn new(opts: &Options) -> Self {
        Detect { jsdoc: opts.jsdoc_imports, builtin_calls: opts.builtin_module_calls, exotic: opts.exotic_require.clone() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Local(PathBuf),
    Npm(String),
    Builtin(String),
    Unresolved,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    /// Shared with the scan's raw imports and the graph's edges.
    pub specifier: Arc<str>,
    pub flags: ImportFlags,
    pub target: Target,
}

/// (modified time, size): a cheap proxy for "content changed".
type Stamp = Option<(SystemTime, u64)>;

fn stamp(p: &Path) -> Stamp {
    stamp_of(&std::fs::metadata(p).ok()?)
}

fn stamp_of(m: &std::fs::Metadata) -> Stamp {
    Some((m.modified().ok()?, m.len()))
}

/// A file's contents and stamp, from a single open.
fn read_source(path: &Path) -> std::io::Result<(String, Stamp)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let mut source = String::with_capacity(meta.len() as usize + 1);
    file.read_to_string(&mut source)?;
    Ok((source, stamp_of(&meta)))
}

/// On-disk parse cache: each file's imports, reused while the file is
/// unchanged. Files are compared by modification time and size; with the
/// `content` strategy a file whose metadata changed (e.g. a fresh checkout)
/// is still reused when its contents hash the same. The comparison happens
/// in `parse_file`, so each file is stat'ed once.
mod cache {
    use super::*;
    use crate::config::CacheStrategy;
    use std::ffi::OsString;
    use std::hash::{Hash, Hasher};

    /// A compact binary file: it loads several times faster than JSON.
    const FILE: &str = "parse-cache.bin";
    const MAGIC: &[u8] = b"detangle-parse-cache-2\n";

    #[derive(Clone)]
    struct Entry {
        /// Modification time and size.
        meta: String,
        /// Content hash (`content` strategy only; else empty).
        hash: String,
        errors: usize,
        /// (specifier, `ImportFlags::to_bits`)
        imports: Vec<(Arc<str>, u32)>,
    }

    /// A loaded cache: each file's previous scan, plus what's needed to save
    /// the cache again.
    #[derive(Default)]
    pub struct Loaded {
        /// By path; `OsString` hashes much faster than `PathBuf`.
        pub files: HashMap<OsString, Hit>,
        entries: HashMap<String, Entry>,
    }

    pub struct Hit {
        /// The file as last scanned, with the stamp it had then.
        pub file: ScannedFile,
        /// Its content hash (`content` strategy only).
        pub hash: Option<String>,
    }

    fn fingerprint(opts: &Options) -> String {
        let d = Detect::new(opts);
        format!("{}|{:?}|{}|{}|{:?}", env!("CARGO_PKG_VERSION"), opts.cache_strategy, d.jsdoc, d.builtin_calls, d.exotic)
    }

    fn meta(stamp: Stamp) -> Option<String> {
        let (t, len) = stamp?;
        let t = t.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{}.{:09}:{len}", t.as_secs(), t.subsec_nanos()))
    }

    /// Inverse of `meta`.
    fn parse_meta(m: &str) -> Stamp {
        let (t, len) = m.split_once(':')?;
        let (secs, nanos) = t.split_once('.')?;
        let t = std::time::UNIX_EPOCH + std::time::Duration::new(secs.parse().ok()?, nanos.parse().ok()?);
        Some((t, len.parse().ok()?))
    }

    pub fn hash(bytes: &[u8]) -> String {
        let mut h = rustc_hash::FxHasher::default();
        bytes.hash(&mut h);
        format!("{:016x}:{}", h.finish(), bytes.len())
    }

    /// Length-prefixed strings and little-endian numbers.
    struct Writer(Vec<u8>);

    impl Writer {
        fn num(&mut self, n: usize) {
            self.0.extend_from_slice(&(n as u32).to_le_bytes());
        }
        fn str(&mut self, s: &str) {
            self.num(s.len());
            self.0.extend_from_slice(s.as_bytes());
        }
    }

    struct Reader<'b>(&'b [u8]);

    impl<'b> Reader<'b> {
        fn num(&mut self) -> Option<usize> {
            let (n, rest) = self.0.split_first_chunk::<4>()?;
            self.0 = rest;
            Some(u32::from_le_bytes(*n) as usize)
        }
        fn str(&mut self) -> Option<&'b str> {
            let n = self.num()?;
            let (s, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            std::str::from_utf8(s).ok()
        }
    }

    fn decode(bytes: &[u8], opts: &Options) -> Option<HashMap<String, Entry>> {
        let mut r = Reader(bytes.strip_prefix(MAGIC)?);
        if r.str()? != fingerprint(opts) {
            return None;
        }
        let n = r.num()?;
        let mut entries = HashMap::with_capacity(n);
        for _ in 0..n {
            let rel = r.str()?.to_string();
            let meta = r.str()?.to_string();
            let hash = r.str()?.to_string();
            let errors = r.num()?;
            let count = r.num()?;
            let imports = (0..count).map(|_| Some((Arc::from(r.str()?), r.num()? as u32))).collect::<Option<_>>()?;
            entries.insert(rel, Entry { meta, hash, errors, imports });
        }
        r.0.is_empty().then_some(entries)
    }

    pub fn load(dir: &Path, root: &Path, opts: &Options) -> Loaded {
        let Some(entries) = std::fs::read(dir.join(FILE)).ok().and_then(|b| decode(&b, opts)) else {
            return Loaded::default();
        };
        let content = opts.cache_strategy == CacheStrategy::Content;
        let files = entries
            .iter()
            .map(|(rel, e)| {
                let path = root.join(rel);
                let raw = e.imports.iter().map(|(s, b)| (s.clone(), ImportFlags::from_bits(*b))).collect();
                let key = path.as_os_str().to_os_string();
                let file = ScannedFile { path, imports: vec![], parse_errors: e.errors, raw, stamp: parse_meta(&e.meta), overlaid: false, by_program: vec![], sources: vec![] };
                let hash = (content && !e.hash.is_empty()).then(|| e.hash.clone());
                (key, Hit { file, hash })
            })
            .collect();
        Loaded { files, entries }
    }

    /// Saves the cache, reusing loaded entries (and their hashes) where current.
    fn save(dir: &Path, root: &Path, opts: &Options, files: &[ScannedFile], loaded: &HashMap<String, Entry>) -> Result<()> {
        let content = opts.cache_strategy == CacheStrategy::Content;
        let entries: Vec<(String, Entry)> = files
            .par_iter()
            .filter_map(|f| {
                let rel = f.path.strip_prefix(root).ok()?.to_string_lossy().into_owned();
                let m = meta(f.stamp)?;
                if let Some(e) = loaded.get(&rel).filter(|e| e.meta == m) {
                    return Some((rel, e.clone()));
                }
                let imports = f.raw.iter().map(|(s, fl)| (s.clone(), fl.to_bits())).collect();
                let hash = if content { hash(&std::fs::read(&f.path).ok()?) } else { String::new() };
                Some((rel, Entry { meta: m, hash, errors: f.parse_errors, imports }))
            })
            .collect();
        let mut w = Writer(MAGIC.to_vec());
        w.str(&fingerprint(opts));
        w.num(entries.len());
        for (rel, e) in &entries {
            w.str(rel);
            w.str(&e.meta);
            w.str(&e.hash);
            w.num(e.errors);
            w.num(e.imports.len());
            for (spec, bits) in &e.imports {
                w.str(spec);
                w.num(*bits as usize);
            }
        }
        std::fs::create_dir_all(dir)?;
        // Unique per thread, not just per process: several projects in one
        // process (e.g. the Node add-on) may save at once.
        let thread: String = format!("{:?}", std::thread::current().id()).chars().filter(char::is_ascii_digit).collect();
        let tmp = dir.join(format!("{FILE}.{}.{thread}", std::process::id()));
        std::fs::write(&tmp, w.0)?;
        std::fs::rename(tmp, dir.join(FILE))?;
        Ok(())
    }

    impl Loaded {
        pub fn save(&self, dir: &Path, root: &Path, opts: &Options, files: &[ScannedFile]) -> Result<()> {
            save(dir, root, opts, files, &self.entries)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Threads in one process saving the same cache mustn't share a
        /// temp file (one's rename would fail, or move the other's
        /// half-written file into place).
        #[test]
        fn saves_from_two_threads() {
            let dir = std::env::temp_dir().join(format!("detangle-cache-threads-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let opts = Options::default();
            std::thread::scope(|s| {
                for _ in 0..2 {
                    s.spawn(|| {
                        for _ in 0..500 {
                            save(&dir, &dir, &opts, &[], &HashMap::new()).unwrap();
                        }
                    });
                }
            });
            assert!(decode(&std::fs::read(dir.join(FILE)).unwrap(), &opts).is_some());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub imports: Vec<Import>,
    pub parse_errors: usize,
    /// Unresolved imports, kept so a file can be re-resolved without re-parsing.
    raw: Vec<(Arc<str>, ImportFlags)>,
    stamp: Stamp,
    /// `raw` comes from an editor buffer (`Session::overlay`), not the disk.
    overlaid: bool,
    /// The imports, by position, that a TypeScript program holding the file
    /// resolved after they had failed (`Programs`).
    by_program: Vec<usize>,
    /// The imports, by position, that resolved to built output which isn't
    /// scanned, with the scanned source file it is built from.
    pub sources: Vec<(usize, PathBuf)>,
}

/// What a rebuild had to do.
#[derive(Debug, Default, Clone, Copy)]
pub struct Work {
    pub walked: bool,
    pub reparsed: usize,
    pub reresolved: usize,
    /// Some file's resolved imports or parse errors changed, or files came
    /// or went: the graph must be rebuilt.
    pub graph_changed: bool,
    pub scan_ms: f64,
}

/// A long-lived scan of a project that can be updated incrementally.
pub struct Session {
    root: PathBuf,
    dir: PathBuf,
    opts: Options,
    resolver: Resolvers,
    files: Vec<ScannedFile>,
    /// Every `tsconfig*.json` the walk came across, in path order.
    tsconfigs: Vec<PathBuf>,
    /// Position of each file, by path; built on the first `update` (one-shot
    /// commands never need it).
    index: HashMap<PathBuf, usize>,
    /// The imports that `apply_conditions` resolved last, by file and by
    /// position in the file.
    conditioned: Vec<(usize, Vec<(usize, Target)>)>,
    /// The imports that `apply_references` resolved last, likewise.
    redirected: Vec<(usize, Vec<(usize, Target)>)>,
    pub work: Work,
}

impl Session {
    /// Full scan: walk, parse and resolve everything.
    pub fn new(root: &Path, dir: &Path, opts: &Options) -> Result<Self> {
        let t = Instant::now();
        let resolver = make_resolver(root, opts)?;
        let detect = Detect::new(opts);
        let cache_dir = opts.cache.dir(root);
        let cached = cache_dir.as_deref().map(|d| cache::load(d, root, opts)).unwrap_or_default();
        // Walk, parse and resolve in one pass: each file is handled by the
        // walker thread that finds it, so parsing starts with the first file.
        let (fresh, seen) = (AtomicBool::new(false), AtomicUsize::new(0));
        let tsconfigs = Mutex::new(vec![]);
        let mut files = walk_sources(root, dir, opts, None, Some(&tsconfigs), |p| {
            let hit = cached.files.get(p.as_os_str());
            seen.fetch_add(usize::from(hit.is_some()), Ordering::Relaxed);
            let (mut f, how) = parse_file(p, hit.map(|h| &h.file), hit.and_then(|h| h.hash.as_deref()), &detect);
            if how != Scanned::Reused {
                fresh.store(true, Ordering::Relaxed);
            }
            f.resolve(&resolver);
            f
        })?;
        files.sort_by_cached_key(|f| path_key(&f.path));
        // Rewrite the cache only when a file changed or went away.
        let changed = fresh.into_inner() || seen.into_inner() != cached.files.len();
        if let Some(d) = &cache_dir
            && changed
        {
            // A cache that can't be written only costs speed.
            let _ = cached.save(d, root, opts, &files);
        }
        let mut s = Session {
            root: root.to_path_buf(),
            dir: dir.to_path_buf(),
            opts: opts.clone(),
            resolver,
            files,
            tsconfigs: sorted(tsconfigs.into_inner().unwrap()),
            index: HashMap::new(),
            conditioned: vec![],
            redirected: vec![],
            work: Work::default(),
        };
        s.apply_programs(None);
        let n = s.files.len();
        s.work = Work { walked: true, reparsed: n, reresolved: n, graph_changed: true, scan_ms: ms(t) };
        Ok(s)
    }

    /// Notes about tsconfigs that failed to load.
    pub fn notes(&self) -> Vec<String> {
        self.resolver.notes()
    }

    /// The project's workspace packages as the scan read them, for what
    /// else asks about them (`Graph::share`).
    pub(crate) fn workspaces(&self) -> Arc<crate::workspaces::Workspaces> {
        self.resolver.workspaces.clone()
    }

    /// Why the scanned imports can't be trusted, if they can't: an alias
    /// regex failed while matching, so imports may have missed their alias.
    /// The next `update`, or `overlay` that changes a file, resolves every
    /// file again.
    pub fn problem(&self) -> Option<&str> {
        self.resolver.aliases.failure()
    }

    /// After an alias regex failed: forgets the failure so the files can be
    /// resolved again. Returns whether there was one. The resolver gets a new
    /// id, as the per-directory memos hold targets resolved without regex
    /// aliases.
    fn forget_alias_failure(&mut self) -> bool {
        let failed = self.resolver.aliases.clear_failure();
        if failed {
            self.resolver.id = next_resolver_id();
        }
        failed
    }

    pub fn files(&self) -> &[ScannedFile] {
        &self.files
    }

    fn reindex(&mut self) {
        self.index = self.files.iter().enumerate().map(|(i, f)| (f.path.clone(), i)).collect();
    }

    /// Gives the resolver the tsconfigs the walk found, when it was one of
    /// the whole project: it needs no walk of its own for them.
    fn tell_tsconfigs(&self) {
        if self.dir == self.root {
            self.resolver.tsconfigs.get_or_init(|| self.tsconfigs.clone());
        }
    }

    fn resolve_all(&mut self) {
        self.tell_tsconfigs();
        let r = &self.resolver;
        self.files.par_iter_mut().for_each(|f| f.resolve(r));
        self.apply_programs(None);
    }

    /// What follows from the TypeScript programs the files are in, once
    /// every file's imports are resolved: the `paths` of a program that
    /// holds a file, the conditions of one that reaches it, then the
    /// modules its files declare. `fresh` are the files just resolved again
    /// (`None`: all of them); the result says whether an import of any other
    /// file changed.
    fn apply_programs(&mut self, fresh: Option<&[usize]>) -> bool {
        self.tell_tsconfigs();
        // The conditions come after the `paths`, as in TypeScript: what
        // they resolved last time is put back first, for the `paths` to try.
        let redirected = std::mem::take(&mut self.redirected);
        let (before, redirected) = (self.take_conditioned(fresh), self.put_back(fresh, redirected));
        let named = self.apply_paths(fresh);
        let conditioned = self.apply_conditions(fresh, before);
        let referenced = self.apply_references(fresh, redirected);
        let ambient = self.apply_ambient(fresh);
        self.find_sources();
        ambient || named || conditioned || referenced
    }

    /// Finds the source behind the imports that resolved to built output
    /// which isn't scanned (git ignores `dist/`): the output is a leaf of
    /// the graph, and a cycle between two packages goes on in the source it
    /// is built from (`built_source`). The import keeps its target: that is
    /// what the file imports, and what rules are about. What an output is
    /// built from follows from the tsconfigs and the set of files alone.
    fn find_sources(&mut self) {
        let (r, scanned) = (&self.resolver, Reached::new(&self.files));
        let output = |imp: &Import| match &imp.target {
            Target::Local(p) if !imp.flags.ambient && (is_javascript(p) || is_declaration(p)) && scanned.position(p).is_none() => Some(p.clone()),
            _ => None,
        };
        let outputs: Vec<Vec<(usize, PathBuf)>> = self.files.par_iter().map(|f| f.imports.iter().enumerate().filter_map(|(j, imp)| Some((j, output(imp)?))).collect()).collect();
        let distinct: HashSet<&PathBuf> = outputs.iter().flatten().map(|(_, output)| output).collect();
        let common = Mutex::default();
        let sources: HashMap<&PathBuf, PathBuf> = distinct.into_par_iter().filter_map(|output| Some((output, built_source(r, &scanned, &common, output)?))).collect();
        for (f, outputs) in self.files.iter_mut().zip(&outputs) {
            f.sources = outputs.iter().filter_map(|(j, output)| Some((*j, sources.get(output)?.clone()))).collect();
        }
    }

    /// Puts back the imports that `apply_conditions` resolved last, and
    /// gives them.
    fn take_conditioned(&mut self, fresh: Option<&[usize]>) -> Vec<(usize, Vec<(usize, Target)>)> {
        let before = std::mem::take(&mut self.conditioned);
        self.put_back(fresh, before)
    }

    /// Makes the imports of `before` unresolved again, and gives them back.
    fn put_back(&mut self, fresh: Option<&[usize]>, before: Vec<(usize, Vec<(usize, Target)>)>) -> Vec<(usize, Vec<(usize, Target)>)> {
        let is_fresh = |i: usize| fresh.is_none_or(|fresh| fresh.contains(&i));
        // A file resolved again has them unresolved already.
        for (i, answers) in before.iter().filter(|(i, _)| !is_fresh(*i)) {
            for (j, _) in answers {
                self.files[*i].imports[*j].target = Target::Unresolved;
            }
        }
        before
    }

    /// Resolves the failed imports of files that a TypeScript program has
    /// without its tsconfig naming them (a named file imports them) with
    /// that tsconfig's `customConditions`. A tsconfig of the file's own
    /// that names it doesn't keep another program from having it so. `before` are the ones resolved
    /// so last time, put back already (`take_conditioned`): a file that no
    /// such program reaches any more keeps none.
    fn apply_conditions(&mut self, fresh: Option<&[usize]>, before: Vec<(usize, Vec<(usize, Target)>)>) -> bool {
        let is_fresh = |i: usize| fresh.is_none_or(|fresh| fresh.contains(&i));
        let r = &self.resolver;
        if r.use_custom_conditions && r.manual_tsconfig.is_none() {
            let reached = Reached::new(&self.files);
            // The programs anywhere in the project are only asked about a
            // bare import that failed: without one, none is walked.
            let failing = |f: &ScannedFile| f.imports.iter().any(|imp| (imp.target == Target::Unresolved || imp.flags.ambient) && is_bare(&imp.specifier));
            let elsewhere = if self.files.par_iter().any(failing) { r.conditioning(&self.tsconfigs, &reached) } else { vec![] };
            // Read first: what a program holds follows from every file's imports.
            self.conditioned = self
                .files
                .par_iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    let a = conditioned(r, &reached, &elsewhere, f);
                    (!a.is_empty()).then_some((i, a))
                })
                .collect();
            for (i, answers) in &self.conditioned {
                for (j, target) in answers {
                    let imp = &mut self.files[*i].imports[*j];
                    (imp.target, imp.flags.ambient) = (target.clone(), false);
                }
            }
        }
        let elsewhere = |list: &[(usize, Vec<(usize, Target)>)]| list.iter().filter(|(i, _)| !is_fresh(*i)).cloned().collect::<Vec<_>>();
        elsewhere(&before) != elsewhere(&self.conditioned)
    }

    /// Resolves the imports of workspace packages that failed because the
    /// `exports` entry is unbuilt output of a project that a program
    /// holding the file lists under `references`: to the source file, as
    /// TypeScript does (`redirected`). A program holds the files its
    /// tsconfig names and the files those import, so what one import
    /// resolves to here can bring a file into a program: it goes round
    /// until nothing more resolves. `before` are the ones resolved so last
    /// time, put back already.
    fn apply_references(&mut self, fresh: Option<&[usize]>, before: Vec<(usize, Vec<(usize, Target)>)>) -> bool {
        let is_fresh = |i: usize| fresh.is_none_or(|fresh| fresh.contains(&i));
        let r = &self.resolver;
        let programs = if r.manual_tsconfig.is_none() { r.redirecting(&self.tsconfigs) } else { vec![] };
        if !programs.is_empty() {
            let redirects = Redirects { programs: &programs, outputs: OnceLock::new(), into: Mutex::default(), targets: Mutex::default() };
            // The files of a directory are together: what one asked stands for the next.
            let pending = self.files.par_iter().enumerate().map_init(OwnPackages::default, |own, (i, f)| (i, redirectable(r, own, f)));
            let mut pending: Vec<(usize, Vec<(usize, PathBuf)>)> = pending.filter(|(_, imports)| !imports.is_empty()).collect();
            // What each program holds, kept from one round to the next
            // while nothing it holds came to import a file it doesn't.
            let mut held = HashMap::new();
            while !pending.is_empty() {
                // Read first: what a program holds follows from every file's imports.
                let reached = Reached { programs: Mutex::new(held), ..Reached::new(&self.files) };
                reached.link();
                // The programs that could take one of the imports somewhere.
                let mut packages: HashSet<(&Path, bool)> = HashSet::new();
                for (i, imports) in &pending {
                    packages.extend(imports.iter().filter_map(|(j, package)| written_for(&self.files[*i].imports[*j], package)));
                }
                let wanted: HashSet<usize> = packages.iter().flat_map(|(package, inside)| redirects.writing(r, package, *inside).to_vec()).collect();
                let inside: Vec<_> = programs.par_iter().enumerate().map(|(at, program)| wanted.contains(&at).then(|| reached.held(r, program))).collect();
                let holds = |at: usize, i: usize| inside[at].as_ref().and_then(|inside| inside.get()).is_some_and(|inside| inside[i]);
                let found: Vec<(usize, Vec<(usize, Target)>)> = pending
                    .par_iter()
                    .filter_map(|(i, imports)| Some((*i, redirected(r, &redirects, &self.files[*i], imports, |at| holds(at, *i)))).filter(|(_, answers)| !answers.is_empty()))
                    .collect();
                let local = |target: &Target| if let Target::Local(path) = target { reached.position(path) } else { None };
                let edges: Vec<(usize, usize)> = found.iter().flat_map(|(i, answers)| answers.iter().filter_map(|(_, target)| Some((*i, local(target)?)))).collect();
                drop(inside);
                held = reached.programs.into_inner().unwrap();
                let walked = held.len();
                held.retain(|_, inside| inside.get().is_some_and(|inside| !edges.iter().any(|&(from, to)| inside[from] && !inside[to])));
                // More resolves only where a program came to hold more.
                let grew = held.len() < walked;
                for (i, answers) in &found {
                    for (j, target) in answers {
                        let imp = &mut self.files[*i].imports[*j];
                        (imp.target, imp.flags.ambient) = (target.clone(), false);
                    }
                    if let Some((_, imports)) = pending.iter_mut().find(|(at, _)| at == i) {
                        imports.retain(|(j, _)| !answers.iter().any(|(answered, _)| answered == j));
                    }
                }
                pending.retain(|(_, imports)| !imports.is_empty());
                self.redirected.extend(found);
                if !grew {
                    break;
                }
            }
            // One list for a file, in order: to compare with the last time.
            self.redirected.sort_by_key(|(i, _)| *i);
            self.redirected.dedup_by(|later, first| later.0 == first.0 && { first.1.append(&mut later.1); true });
            self.redirected.iter_mut().for_each(|(_, answers)| answers.sort_by_key(|(j, _)| *j));
        }
        let elsewhere = |list: &[(usize, Vec<(usize, Target)>)]| list.iter().filter(|(i, _)| !is_fresh(*i)).cloned().collect::<Vec<_>>();
        elsewhere(&before) != elsewhere(&self.redirected)
    }

    /// Resolves imports that nothing else resolved through the project's
    /// `declare module` declarations, and puts back the ones resolved
    /// through a declaration that is gone or out of view. `fresh` are the
    /// files just resolved again; the result says whether an import of any
    /// other file changed (a declaration came or went, or a file that brings
    /// one into a program did).
    fn apply_ambient(&mut self, fresh: Option<&[usize]>) -> bool {
        let ambient = Ambient::collect(&self.files, &self.resolver);
        let reached = Reached::new(&self.files);
        let r = &self.resolver;
        // Read first: what a program holds follows from every file's imports.
        let answers: Vec<(usize, Answers)> = self
            .files
            .par_iter()
            .enumerate()
            .filter_map(|(i, f)| {
                let a = ambient.answers(r, &reached, f);
                (!a.is_empty()).then_some((i, a))
            })
            .collect();
        let elsewhere = answers.iter().any(|(i, _)| fresh.is_none_or(|fresh| !fresh.contains(i)));
        for (i, answers) in answers {
            for (j, target) in answers {
                let imp = &mut self.files[i].imports[j];
                imp.flags.ambient = target.is_some();
                imp.target = target.unwrap_or(Target::Unresolved);
            }
        }
        elsewhere
    }

    /// Resolves imports that failed with the tsconfigs above their file
    /// through the TypeScript programs, anywhere in the project, that hold
    /// the file (`Programs`), and puts back the ones a program resolved that
    /// no longer holds the file. It comes before the conditions and the
    /// declarations, like the tsconfigs above the file. `fresh` are the
    /// files just resolved again; the result says whether an import of any
    /// other file changed.
    fn apply_paths(&mut self, fresh: Option<&[usize]>) -> bool {
        let mut before = vec![];
        for (i, f) in self.files.iter_mut().enumerate() {
            for j in std::mem::take(&mut f.by_program) {
                before.push((i, j, std::mem::replace(&mut f.imports[j].target, Target::Unresolved)));
            }
        }
        let answers = Programs::answers(&self.files, &self.tsconfigs, &self.resolver);
        let elsewhere = answers.iter().filter(|(i, _, _)| fresh.is_none_or(|fresh| !fresh.contains(i))).ne(before.iter());
        for (i, j, target) in answers {
            let f = &mut self.files[i];
            f.imports[j].flags.ambient = false;
            f.imports[j].target = target;
            f.by_program.push(j);
        }
        elsewhere
    }

    /// Brings the scan up to date after the given paths changed. Config
    /// changes (tsconfig, package.json) need a fresh `Session` instead.
    pub fn update(&mut self, changed: &[PathBuf]) -> Result<()> {
        let mut work = Work::default();
        // Decide from the filesystem, not from event kinds: watchers (notably
        // macOS FSEvents) often report a plain save as a create.
        if self.index.len() != self.files.len() {
            self.reindex();
        }
        let structural = changed.iter().any(|p| match self.index.get(p) {
            Some(_) => !p.is_file(),                                      // removed
            None if p.is_file() => has_source_ext(p),                     // added
            None => p.is_dir() || p.extension().is_none(),                // dir created/removed/renamed
        });

        let t = Instant::now();
        let detect = Detect::new(&self.opts);
        let dirty: Vec<usize> = if structural {
            let tsconfigs = Mutex::new(vec![]);
            let paths = sorted(walk_sources(&self.root, &self.dir, &self.opts, None, Some(&tsconfigs), |p| p)?);
            self.tsconfigs = sorted(tsconfigs.into_inner().unwrap());
            work.walked = true;
            let same_set = paths.len() == self.files.len() && paths.iter().zip(&self.files).all(|(p, f)| *p == f.path);
            if !same_set {
                // The set of files changed, so any import may now resolve
                // differently (`./foo` → the new `foo.ts`): re-resolve all
                // with fresh resolver caches, but only re-parse what changed.
                let mut old: HashMap<PathBuf, ScannedFile> = self.files.drain(..).map(|f| (f.path.clone(), f)).collect();
                let reused: Vec<(PathBuf, Option<ScannedFile>)> =
                    paths.into_iter().map(|p| { let o = old.remove(&p); (p, o) }).collect();
                let parsed: Vec<(ScannedFile, Scanned)> = reused
                    .into_par_iter()
                    .map(|(p, prev)| match prev {
                        // An editor buffer stays authoritative until its own file changes.
                        Some(prev) if prev.overlaid && !changed.contains(&p) => (prev, Scanned::Reused),
                        Some(prev) if prev.overlaid => parse_file(p, None, None, &detect),
                        prev => parse_file(p, prev.as_ref(), None, &detect),
                    })
                    .collect();
                work.reparsed = parsed.iter().filter(|(_, how)| *how != Scanned::Reused).count();
                self.files = parsed.into_iter().map(|(f, _)| f).collect();
                self.resolver = make_resolver(&self.root, &self.opts)?;
                self.resolve_all();
                self.reindex();
                work.reresolved = self.files.len();
                work.graph_changed = true;
                work.scan_ms = ms(t);
                self.work = work;
                return Ok(());
            }
            // Same files (e.g. an editor's atomic save): re-parse the reported
            // paths plus anything whose stamp moved.
            let mut v: Vec<usize> = (0..self.files.len())
                .into_par_iter()
                .filter(|&i| !self.files[i].overlaid && stamp(&self.files[i].path) != self.files[i].stamp)
                .collect();
            v.extend(changed.iter().filter_map(|p| self.index.get(p).copied()));
            v
        } else {
            changed.iter().filter_map(|p| self.index.get(p).copied()).collect()
        };
        let mut dirty = dirty;
        dirty.sort_unstable();
        dirty.dedup();

        // Same file set: only re-parse and re-resolve the files that changed.
        let retry = self.forget_alias_failure();
        let r = &self.resolver;
        let updated: Vec<(usize, ScannedFile)> = dirty
            .par_iter()
            .map(|&i| {
                let (mut f, _) = parse_file(self.files[i].path.clone(), None, None, &detect);
                f.resolve(r);
                (i, f)
            })
            .collect();
        work.reparsed = updated.len();
        work.reresolved = updated.len();
        let old: Vec<ScannedFile> = updated.into_iter().map(|(i, f)| std::mem::replace(&mut self.files[i], f)).collect();
        if retry {
            // Every file was resolved, or may have been, without its aliases.
            self.resolve_all();
            work.reresolved = self.files.len();
            work.graph_changed = true;
        } else if self.apply_programs(Some(&dirty)) {
            // A `declare module` came or went, or an import that puts a
            // file in a program did: imports in any file resolve differently.
            work.reresolved = self.files.len();
            work.graph_changed = true;
        }
        for (&i, old) in dirty.iter().zip(&old) {
            let f = &self.files[i];
            work.graph_changed |= old.imports != f.imports || old.parse_errors != f.parse_errors;
        }
        // A declaration file that isn't scanned (git ignores it) can be in a
        // program all the same: the resolver has it as it was first read.
        if changed.iter().any(|p| is_declaration(p) && !self.index.contains_key(p)) {
            self.refresh_resolution()?;
            work.reresolved = self.work.reresolved;
            work.graph_changed |= self.work.graph_changed;
        }
        work.scan_ms = ms(t);
        self.work = work;
        Ok(())
    }

    fn position(&mut self, path: &Path) -> Option<usize> {
        if self.index.len() != self.files.len() {
            self.reindex();
        }
        self.index.get(path).copied()
    }

    /// Whether `path` is one of the scanned files.
    pub fn contains(&mut self, path: &Path) -> bool {
        self.position(path).is_some()
    }

    /// Whether a walk would include `path`: under `dir`, a source file, not
    /// ignored (.gitignore, .ignore, hidden, node_modules) and kept by the
    /// include/exclude globs. It walks only the directories on the way to
    /// `path`, with the walk's own rules, rather than the whole tree.
    pub fn eligible(&self, path: &Path) -> bool {
        walk_sources_along(&self.root, &self.dir, &self.opts, path).is_ok_and(|found| found.iter().any(|p| p == path))
    }

    /// Adds `path`, an eligible file that isn't a member yet: the structural
    /// update its watcher event would bring.
    pub fn admit(&mut self, path: &Path) -> Result<()> {
        self.update(&[path.to_path_buf()])
    }

    /// Makes `source` (an editor buffer) the contents of member `path`.
    /// Returns whether its imports or parse errors changed; if so, only this
    /// file is re-resolved (resolution depends on the set of files and on
    /// config files, which a buffer doesn't change) and `work.graph_changed`
    /// is set. The buffer stays in effect across updates until an update
    /// names `path` itself, which re-reads it from disk.
    pub fn overlay(&mut self, path: &Path, source: &str) -> bool {
        let Some(i) = self.position(path) else { return false };
        let t = Instant::now();
        let detect = Detect::new(&self.opts);
        let (raw, parse_errors) = ALLOC.with(|a| {
            let mut alloc = a.borrow_mut();
            alloc.reset();
            extract(&alloc, path, source, &detect)
        });
        let f = &mut self.files[i];
        if f.raw == raw && f.parse_errors == parse_errors {
            self.work = Work::default();
            return false;
        }
        f.raw = raw;
        f.parse_errors = parse_errors;
        f.overlaid = true;
        let reresolved = if self.forget_alias_failure() {
            self.resolve_all();
            self.files.len()
        } else {
            self.files[i].resolve(&self.resolver);
            // A buffer that declares a module changes other files' imports.
            if self.apply_programs(Some(&[i])) { self.files.len() } else { 1 }
        };
        self.work = Work { reparsed: 1, reresolved, graph_changed: true, scan_ms: ms(t), ..Default::default() };
        true
    }

    /// Re-resolves every file with a fresh resolver, from the imports
    /// already extracted: no walk, no parse. For when installed packages
    /// changed (a lockfile did), which changes what bare imports resolve to
    /// but not the files or their imports. Overlays are kept.
    pub fn refresh_resolution(&mut self) -> Result<()> {
        let t = Instant::now();
        let before: Vec<Vec<Import>> = self.files.iter_mut().map(|f| std::mem::take(&mut f.imports)).collect();
        self.resolver = make_resolver(&self.root, &self.opts)?;
        self.resolve_all();
        let changed = self.files.iter().zip(&before).any(|(f, b)| f.imports != *b);
        let n = self.files.len();
        self.work = Work { reresolved: n, graph_changed: changed, scan_ms: ms(t), ..Default::default() };
        Ok(())
    }

    /// Whether `dir` contains a scanned file, at any depth.
    pub fn is_member_dir(&self, dir: &Path) -> bool {
        self.files.iter().any(|f| f.path.starts_with(dir))
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(Glob::new(p)?);
    }
    Ok(Some(b.build()?))
}

/// Walks `dir` (respecting .gitignore) and returns source files, filtered by
/// the include/exclude globs, which are matched against root-relative paths.
pub fn discover(root: &Path, dir: &Path, opts: &Options) -> Result<Vec<PathBuf>> {
    Ok(sorted(walk_sources(root, dir, opts, None, None, |p| p)?))
}

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_by_cached_key(|p| path_key(p));
    paths
}

/// A sort key giving `Path::cmp`'s order (component by component) for the
/// normalised paths the walker produces: the bytes, with separators mapped
/// below everything else. Keys compare with memcmp, far faster than
/// comparing paths (13 ms → 1 ms for VS Code's 10k files).
fn path_key(p: &Path) -> Vec<u8> {
    p.as_os_str().as_encoded_bytes().iter().map(|&c| if std::path::is_separator(char::from(c)) { 0 } else { c }).collect()
}

/// The source files a walk would find on the way to `path` (at most `path`
/// itself), visiting only its ancestors.
fn walk_sources_along(root: &Path, dir: &Path, opts: &Options, path: &Path) -> Result<Vec<PathBuf>> {
    walk_sources(root, dir, opts, Some(path), None, |p| p)
}

/// Like `discover`, but maps each source file with `f` on the walker thread
/// that found it. The results are unordered. With `only`, the walk visits
/// just that path and the directories leading to it. `tsconfigs` takes every
/// `tsconfig*.json` on the way, whatever the include/exclude globs say.
fn walk_sources<T: Send>(root: &Path, dir: &Path, opts: &Options, only: Option<&Path>, tsconfigs: Option<&Mutex<Vec<PathBuf>>>, f: impl Fn(PathBuf) -> T + Sync) -> Result<Vec<T>> {
    let include = globset(&opts.include)?;
    let exclude = globset(&opts.exclude)?;
    let filter = crate::graph::PathFilter::new(opts);
    let found = Mutex::new(Vec::new());
    let f = &f;
    let only = only.map(Path::to_path_buf);
    WalkBuilder::new(dir)
        .require_git(false)
        .filter_entry(move |e| e.file_name() != "node_modules" && only.as_deref().is_none_or(|p| p.starts_with(e.path())))
        .build_parallel()
        .run(|| {
            Box::new(|entry| {
                let Ok(entry) = entry else { return WalkState::Continue };
                let path = entry.path();
                let is_file = entry.file_type().is_some_and(|t| t.is_file());
                if let Some(found) = tsconfigs
                    && is_file
                    && entry.file_name().to_str().is_some_and(|n| n.starts_with("tsconfig") && n.ends_with(".json"))
                {
                    found.lock().unwrap().push(path.to_path_buf());
                }
                let is_source = is_file
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| SOURCE_EXTS.contains(&e));
                if is_source {
                    let rel = path.strip_prefix(root).unwrap_or(path);
                    let included = include.as_ref().is_none_or(|g| g.is_match(rel));
                    let excluded = exclude.as_ref().is_some_and(|g| g.is_match(rel));
                    let kept = !filter.active() || filter.keep(&[&rel.to_string_lossy().replace('\\', "/")]);
                    if included && !excluded && kept {
                        let item = f(path.to_path_buf());
                        found.lock().unwrap().push(item);
                    }
                }
                WalkState::Continue
            })
        });
    if let Some(e) = filter.failure() {
        bail!("{e}");
    }
    Ok(found.into_inner().unwrap())
}

fn with_extra(mut base: Vec<String>, extra: &[String]) -> Vec<String> {
    for e in extra {
        if !base.contains(e) {
            base.push(e.clone());
        }
    }
    base
}

/// The main resolver honours tsconfig; `plain` ignores it. A tsconfig that
/// can't be loaded (e.g. `extends` a package that isn't installed) makes the
/// main resolver fail for *every* import in its scope, so failures are
/// retried without it.
struct Resolvers {
    /// Tells resolvers apart in the thread-local `DirMemo`s.
    id: u64,
    /// The project root (canonical): workspace packages live under it.
    root: PathBuf,
    /// `options.resolve.preserve_symlinks`: keep linked packages at their
    /// node_modules path.
    preserve_symlinks: bool,
    main: Resolver,
    plain: Resolver,
    /// `main` without each of its condition names in turn, for a bare import
    /// whose matched `exports` condition points at a missing file (#18).
    without_condition: Vec<Resolver>,
    /// Whether tsconfig `customConditions` apply: `condition_names` is unset.
    use_custom_conditions: bool,
    /// The final condition list for a tsconfig's `customConditions`, by
    /// tsconfig path (`None` when it declares none).
    custom_conditions: Mutex<HashMap<PathBuf, Option<Vec<String>>>>,
    /// Resolvers by condition list, shared by tsconfigs with the same one.
    custom: Mutex<HashMap<Vec<String>, Arc<Variant>>>,
    aliases: Aliases,
    /// `options.resolve.builtins` (a replacement list) and `builtins_add`.
    builtins: Option<Vec<String>>,
    builtins_add: Vec<String>,
    /// `options.tsconfig`, when it names one tsconfig for every file.
    manual_tsconfig: Option<PathBuf>,
    /// Tsconfigs that failed to load, by path: their own `paths` and
    /// `baseUrl` (`None` when nothing in them is missing).
    fallbacks: Mutex<HashMap<PathBuf, Arc<Loaded>>>,
    /// The project's workspace packages, for when nothing is installed.
    workspaces: Arc<crate::workspaces::Workspaces>,
    /// What the retries of a failed import ask the disk, each asked once.
    disk: Disk,
    /// Declaration files that aren't scanned, by path: those of installed
    /// packages that the project references and the project's own that a
    /// tsconfig names. The modules each declares and the files it references.
    declarations: Mutex<HashMap<PathBuf, Arc<Declarations>>>,
    /// The programs with `customConditions` at and above a directory.
    conditions: Mutex<HashMap<PathBuf, Conditions>>,
    /// The declaration files next to the scanned files that the walk left out.
    unscanned: OnceLock<Vec<PathBuf>>,
    /// The TypeScript programs to look for a file in at a directory.
    programs: Mutex<HashMap<PathBuf, Arc<Vec<Arc<TsProgram>>>>>,
    /// Each of them by its tsconfig, read once: a project is listed under
    /// `references` by many others. Two programs are of the same tsconfig
    /// when they are the same in memory.
    loaded_programs: Mutex<HashMap<PathBuf, Arc<TsProgram>>>,
    /// The project's tsconfigs, and those of them that others extend and
    /// none references (`base_only`).
    tsconfigs: OnceLock<Vec<PathBuf>>,
    only_extended: OnceLock<HashSet<PathBuf>>,
    /// The `exports` of the project's own packages, by directory.
    exports: Mutex<HashMap<PathBuf, Option<Arc<serde_json::Value>>>>,
    /// The file those `exports` name for an import (`exported_file`).
    exported: Mutex<HashMap<Exported, Option<PathBuf>>>,
    /// The `node_modules` directories at and above a directory, nearest first.
    node_modules: Mutex<HashMap<PathBuf, Arc<Vec<PathBuf>>>>,
    /// Whether a tsconfig takes in the JavaScript files of a directory.
    javascript: Mutex<HashMap<PathBuf, bool>>,
    /// `main` with Node's `module-sync` condition, made when first asked for.
    module_sync: OnceLock<Resolver>,
    /// The tsconfigs above a directory besides the nearest tsconfig.json,
    /// loaded when an import in it fails.
    projects: Projects,
    /// The `paths` and `baseUrl` of the tsconfigs with Node's module
    /// resolution (`node16`, `nodenext`), by path: `None` for any other.
    node_names: Mutex<HashMap<PathBuf, Option<Arc<Fallback>>>>,
}

/// What is on the disk around the importing files, kept for as long as the
/// resolver: a failed import asks the same of every directory above its
/// file, and most files of a project have the same ones above them.
#[derive(Default)]
struct Disk {
    /// The nearest package.json at or above a directory.
    manifests: RwLock<HashMap<PathBuf, Option<Arc<Manifest>>>>,
    /// The nearest tsconfig.json at or above a directory.
    tsconfigs: RwLock<HashMap<PathBuf, Option<Arc<Nearest>>>>,
    /// What a directory lists besides its source files.
    listed: RwLock<HashMap<PathBuf, Arc<Listed>>>,
    /// Whether the nearest package.json at or above a directory says
    /// `"type": "module"`.
    modules: RwLock<HashMap<PathBuf, bool>>,
    /// What `referenced_entry` found: by the program's tsconfig, the
    /// package's directory, the import and the conditions.
    referenced: RwLock<HashMap<Referenced, Option<Target>>>,
    /// What a `node_modules` has for a package, by `node_modules/<pkg>`.
    entries: RwLock<HashMap<PathBuf, Entry>>,
}

/// What a `node_modules` has for a package.
#[derive(Clone)]
enum Entry {
    Nothing,
    /// A link that points at nothing, or a file.
    NoDirectory,
    /// A directory, with where it really is when that can be told.
    Directory(Option<PathBuf>),
}

/// An import of a package of the project's own as a program with
/// `references` reads it.
type Referenced = (PathBuf, PathBuf, String, Vec<String>);

/// The files of a directory that say what TypeScript has there, whatever
/// git ignores: read once, as the programs and their declarations each ask.
#[derive(Default)]
struct Listed {
    /// `tsconfig*.json`, sorted.
    tsconfigs: Vec<PathBuf>,
    /// The declaration files a wildcard matches: none that is hidden.
    declarations: Vec<PathBuf>,
}

/// The nearest tsconfig.json above the directories that share it.
struct Nearest {
    path: PathBuf,
    /// Whether it fails to load, once asked.
    unloadable: OnceLock<bool>,
}

/// A package.json, read once.
struct Manifest {
    /// The directory it is in.
    dir: PathBuf,
    /// What it says, when it is JSON.
    json: Option<serde_json::Value>,
}

impl Disk {
    /// What is at `link`, a package's place in a `node_modules`: asked
    /// once, where every directory below with an import of the package
    /// asks, and follows the link to its end.
    fn entry(&self, link: &Path) -> Entry {
        if let Some(known) = self.entries.read().unwrap().get(link) {
            return known.clone();
        }
        let entry = match link.symlink_metadata() {
            Err(_) => Entry::Nothing,
            Ok(_) if link.is_dir() => Entry::Directory(dunce::canonicalize(link).ok()),
            Ok(_) => Entry::NoDirectory,
        };
        self.entries.write().unwrap().entry(link.to_path_buf()).or_insert(entry).clone()
    }

    /// `in_es_module_package` for a file in `dir`: the package.json is read
    /// once for the directories below it, where every file with an import
    /// to redirect asks.
    fn in_es_module_package(&self, dir: &Path) -> bool {
        if let Some(known) = self.modules.read().unwrap().get(dir) {
            return *known;
        }
        let module = match std::fs::read(dir.join("package.json")) {
            Ok(text) => serde_json::from_slice::<serde_json::Value>(&text).is_ok_and(|package| package["type"] == "module"),
            Err(_) => dir.parent().is_some_and(|parent| self.in_es_module_package(parent)),
        };
        *self.modules.write().unwrap().entry(dir.to_path_buf()).or_insert(module)
    }

    fn listed(&self, dir: &Path) -> Arc<Listed> {
        if let Some(listed) = self.listed.read().unwrap().get(dir) {
            return listed.clone();
        }
        let mut listed = Listed::default();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with("tsconfig") && name.ends_with(".json") {
                listed.tsconfigs.push(entry.path());
            }
            // As for TypeScript, a wildcard doesn't match a hidden file.
            if !name.starts_with('.') && name.contains(".d.") && is_declaration(Path::new(name)) {
                listed.declarations.push(entry.path());
            }
        }
        listed.tsconfigs.sort();
        self.listed.write().unwrap().entry(dir.to_path_buf()).or_insert(Arc::new(listed)).clone()
    }

    /// The nearest package.json at or above `dir` that is a file, as far up
    /// as `root`.
    fn manifest_above(&self, dir: &Path, root: &Path) -> Option<Arc<Manifest>> {
        if !dir.starts_with(root) {
            return None;
        }
        if let Some(found) = self.manifests.read().unwrap().get(dir) {
            return found.clone();
        }
        let file = dir.join("package.json");
        let found = if file.is_file() {
            let json = std::fs::read(&file).ok().and_then(|text| serde_json::from_slice(&text).ok());
            Some(Arc::new(Manifest { dir: dir.to_path_buf(), json }))
        } else {
            dir.parent().and_then(|parent| self.manifest_above(parent, root))
        };
        self.manifests.write().unwrap().entry(dir.to_path_buf()).or_insert(found).clone()
    }

    /// The nearest tsconfig.json at or above `dir` that is a file.
    fn tsconfig_above(&self, dir: &Path) -> Option<Arc<Nearest>> {
        if let Some(found) = self.tsconfigs.read().unwrap().get(dir) {
            return found.clone();
        }
        let file = dir.join("tsconfig.json");
        let found = if file.is_file() {
            Some(Arc::new(Nearest { path: file, unloadable: OnceLock::new() }))
        } else {
            dir.parent().and_then(|parent| self.tsconfig_above(parent))
        };
        self.tsconfigs.write().unwrap().entry(dir.to_path_buf()).or_insert(found).clone()
    }
}

thread_local! {
    /// The file a thread last asked `Resolvers::variant` about, with the
    /// resolver's id and the answer: every import of a file asks.
    static VARIANT: RefCell<(u64, PathBuf, Option<std::sync::Weak<Variant>>)> = const { RefCell::new((u64::MAX, PathBuf::new(), None)) };
}

/// The fallback of a tsconfig that failed to load, once worked out.
type Loaded = OnceLock<Option<Arc<Fallback>>>;

/// A tsconfig as the TypeScript program it describes.
struct TsProgram {
    tsconfig: PathBuf,
    /// The files it names.
    roots: Roots,
    /// Its `types`, `typeRoots` and `references`.
    extras: Extras,
    /// What `types` and `typeRoots` bring in, once looked up.
    types: OnceLock<Types>,
    /// Where it writes its output, once looked up.
    emit: OnceLock<Emit>,
    /// The projects it lists under `references` that are there, once looked
    /// up (`Resolvers::loaded_programs` holds each).
    direct: OnceLock<Vec<std::sync::Weak<TsProgram>>>,
    /// Those, and the ones they list in turn, once looked up.
    referenced: OnceLock<Vec<Arc<TsProgram>>>,
}

impl TsProgram {
    /// Whether it is only options by its name and contents: not named
    /// `tsconfig.json`, and without `files`, `include` or `references`.
    fn only_options(&self) -> bool {
        self.roots.unnamed && self.extras.references.is_empty() && self.tsconfig.file_name().is_some_and(|name| name != "tsconfig.json")
    }
}

/// An import of one of the project's own packages through its `exports`:
/// the package's directory, the subpath, the conditions, and whether a list
/// of targets is read as Node reads it.
type Exported = (PathBuf, String, Vec<String>, bool);

/// What a program's `compilerOptions.types` and `typeRoots` bring into it.
#[derive(Default)]
struct Types {
    /// Files of the project: of a workspace package, or in a `typeRoots`
    /// directory.
    local: Vec<PathBuf>,
    /// The modules that declaration files of installed packages declare.
    declared: Ambient,
}

/// Programs whose tsconfig sets `customConditions`, each with its resolvers.
type Conditions = Arc<Vec<(Arc<TsProgram>, Arc<Variant>)>>;

/// Such programs with, for each scanned file, whether the program has it.
type Holding = Vec<(Arc<TsProgram>, Arc<Variant>, Arc<OnceLock<Vec<bool>>>)>;

/// `main` and `without_condition` with extra leading condition names.
struct Variant {
    main: Resolver,
    without_condition: Vec<Resolver>,
}

fn without_each(main: &Resolver) -> Vec<Resolver> {
    let conditions = &main.options().condition_names;
    conditions
        .iter()
        .map(|c| {
            let rest = conditions.iter().filter(|x| *x != c).cloned().collect();
            main.clone_with_options(ResolveOptions { condition_names: rest, ..main.options().clone() })
        })
        .collect()
}

impl Resolvers {
    /// The resolvers for `from`'s governing tsconfig when it declares
    /// `customConditions`, as TypeScript honours them in `exports`/`imports`.
    fn variant(&self, from: &Path) -> Option<Arc<Variant>> {
        if !self.use_custom_conditions {
            return None;
        }
        // The resolver looks the path up again each time, and loads a
        // tsconfig that fails to load once more: asked once for a file.
        VARIANT.with(|last| {
            let mut last = last.borrow_mut();
            if last.0 != self.id || last.1 != from {
                let tsconfig = if self.unloadable_above(from) { None } else { self.main.find_tsconfig(from).ok().flatten() };
                let found = tsconfig.and_then(|tsconfig| self.variant_of(tsconfig.path()));
                *last = (self.id, from.to_path_buf(), found.as_ref().map(Arc::downgrade));
                return found;
            }
            // Kept by the resolver for as long as it lives.
            last.2.as_ref().and_then(std::sync::Weak::upgrade)
        })
    }

    /// Takes the tsconfig the resolver found for `file`, whose imports are
    /// resolved next: `variant` then has its answer.
    fn found_tsconfig(&self, file: &Path, tsconfig: Option<&Arc<oxc_resolver::TsConfig>>) {
        if self.use_custom_conditions {
            let found = tsconfig.and_then(|tsconfig| self.variant_of(tsconfig.path()));
            VARIANT.with(|last| *last.borrow_mut() = (self.id, file.to_path_buf(), found.as_ref().map(Arc::downgrade)));
        }
    }

    /// Whether the nearest tsconfig.json above `file` fails to load. The
    /// resolver then finds no tsconfig for any file below it, which it
    /// works out for each file, and for each import, by loading the
    /// tsconfig once more. `false` where the resolver doesn't read the path
    /// as written, or doesn't start from the nearest tsconfig.json.
    fn unloadable_above(&self, file: &Path) -> bool {
        let as_written = file.is_absolute() && file.to_str().is_some_and(|f| !f.contains(['?', '#'])) && !file.components().any(|c| c.as_os_str() == "node_modules");
        if !as_written || self.manual_tsconfig.is_some() || self.preserve_symlinks {
            return false;
        }
        let Some(nearest) = file.parent().and_then(|dir| self.disk.tsconfig_above(dir)) else { return false };
        // A tsconfig that can't be read is passed over for the next one up.
        *nearest.unloadable.get_or_init(|| matches!(self.main.resolve_tsconfig(&nearest.path), Err(e) if !matches!(e, ResolveError::IOError(_))))
    }

    /// The resolvers for the `customConditions` of the tsconfig at `path`.
    fn variant_of(&self, path: &Path) -> Option<Arc<Variant>> {
        let cached = self.custom_conditions.lock().unwrap().get(path).cloned();
        let names = match cached {
            Some(n) => n,
            None => {
                // A base config in a workspace package, as for `paths`.
                let custom = crate::tsconfig_fallback::custom_conditions(path, &|name: &str| self.workspaces.linked(path, name));
                let names = (!custom.is_empty()).then(|| {
                    let mut names = custom.clone();
                    names.extend(self.main.options().condition_names.iter().filter(|c| !custom.contains(c)).cloned());
                    names
                });
                self.custom_conditions.lock().unwrap().insert(path.to_path_buf(), names.clone());
                names
            }
        }?;
        if let Some(v) = self.custom.lock().unwrap().get(&names) {
            return Some(v.clone());
        }
        let main = self.main.clone_with_options(ResolveOptions { condition_names: names.clone(), ..self.main.options().clone() });
        let v = Arc::new(Variant { without_condition: without_each(&main), main });
        Some(self.custom.lock().unwrap().entry(names).or_insert(v).clone())
    }

    /// The resolvers for the `customConditions` of the tsconfig at `path`,
    /// when they apply and it has some.
    fn conditions_of(&self, path: &Path) -> Option<Arc<Variant>> {
        self.use_custom_conditions.then(|| self.variant_of(path)).flatten()
    }

    fn is_builtin(&self, spec: &str) -> bool {
        let listed = |l: &[String]| l.iter().any(|b| b == spec || b == spec.trim_start_matches("node:"));
        match &self.builtins {
            Some(list) => listed(list),
            None => is_builtin(spec) || listed(&self.builtins_add),
        }
    }

    /// The fallback for the tsconfig governing `file`, which failed to load.
    fn fallback_for(&self, file: &Path) -> Option<Arc<Fallback>> {
        let tsconfig = match &self.manual_tsconfig {
            Some(p) => p.clone(),
            None => self.disk.tsconfig_above(file.parent()?)?.path.clone(),
        };
        // Loaded by one thread; the others go on with other tsconfigs.
        let loaded = self.fallbacks.lock().unwrap().entry(tsconfig.clone()).or_default().clone();
        // A base config in a workspace package is found where an install
        // would link that package for the tsconfig's own folder.
        loaded.get_or_init(|| Fallback::load(&tsconfig, &|name: &str| self.workspaces.linked(&tsconfig, name)).map(Arc::new)).clone()
    }

    /// The `paths` and `baseUrl` of the tsconfig at `path`, when its module
    /// resolution is Node's (`node16`, `nodenext`), where an ES module names
    /// a file in full.
    fn node_names(&self, path: &Path) -> Option<Arc<Fallback>> {
        let mut map = self.node_names.lock().unwrap();
        map.entry(path.to_path_buf())
            .or_insert_with_key(|p| {
                let workspace = |name: &str| self.workspaces.linked(p, name);
                let node = Emit::load(p, &workspace).node_exports() == Some(true);
                node.then(|| Fallback::unlisted(p, &workspace)).flatten().map(Arc::new)
            })
            .clone()
    }

    /// The tsconfigs above `file` that set `paths`, `baseUrl` or
    /// `moduleSuffixes`: next to the nearest tsconfig.json or further up, or
    /// a project one of them `references`. None under an explicit
    /// `options.tsconfig`, which is the one tsconfig for every file.
    fn projects_above(&self, file: &Path) -> Arc<Vec<Arc<Project>>> {
        match (&self.manual_tsconfig, file.parent()) {
            (None, Some(dir)) => self.projects.above(dir, &self.root, &|tsconfig: &Path, name: &str| self.workspaces.linked(tsconfig, name), &|dir: &Path| self.disk.listed(dir).tsconfigs.clone()),
            _ => Arc::default(),
        }
    }

    /// Notes about tsconfigs that failed to load.
    fn notes(&self) -> Vec<String> {
        let map = self.fallbacks.lock().unwrap();
        crate::tsconfig_fallback::notes(&self.root, map.values().filter_map(|loaded| loaded.get()?.as_deref()))
    }
    /// The projects that `program` lists under `references` itself.
    fn direct(&self, program: &TsProgram) -> Vec<Arc<TsProgram>> {
        let there = |path: &&PathBuf| path.is_file();
        let direct = program.direct.get_or_init(|| program.extras.references.iter().filter(there).map(|path| Arc::downgrade(&self.program_at(path))).collect());
        direct.iter().filter_map(std::sync::Weak::upgrade).collect()
    }

    /// The program of the tsconfig at `path`.
    fn program_at(&self, path: &Path) -> Arc<TsProgram> {
        if let Some(program) = self.loaded_programs.lock().unwrap().get(path) {
            return program.clone();
        }
        // A base config in a workspace package, as for `paths`.
        let workspace = |name: &str| self.workspaces.linked(path, name);
        let (roots, extras) = (Roots::load(path, &workspace), Extras::load(path, &workspace));
        let program = TsProgram { tsconfig: path.to_path_buf(), roots, extras, types: OnceLock::new(), emit: OnceLock::new(), direct: OnceLock::new(), referenced: OnceLock::new() };
        self.loaded_programs.lock().unwrap().entry(path.to_path_buf()).or_insert(Arc::new(program)).clone()
    }

    /// The TypeScript programs to look for a file in at `dir`: the tsconfigs
    /// (any `tsconfig*.json`) in it, and the projects they reference (a
    /// solution tsconfig names no file itself).
    fn programs_in(&self, dir: &Path) -> Arc<Vec<Arc<TsProgram>>> {
        if let Some(programs) = self.programs.lock().unwrap().get(dir) {
            return programs.clone();
        }
        let mut programs: Vec<Arc<TsProgram>> = self.disk.listed(dir).tsconfigs.iter().map(|tsconfig| self.program_at(tsconfig)).collect();
        let mut seen: rustc_hash::FxHashSet<*const TsProgram> = programs.iter().map(Arc::as_ptr).collect();
        let mut at = 0;
        while at < programs.len().min(64) {
            let referenced = self.direct(&programs[at]);
            programs.extend(referenced.into_iter().filter(|p| seen.insert(Arc::as_ptr(p))));
            at += 1;
        }
        programs.truncate(64);
        self.programs.lock().unwrap().entry(dir.to_path_buf()).or_insert(Arc::new(programs)).clone()
    }

    /// The `exports` of the package.json in `dir`, one of the project's own
    /// packages, read once: `None` when it has none.
    fn exports_of(&self, dir: &Path) -> Option<Arc<serde_json::Value>> {
        if let Some(known) = self.exports.lock().unwrap().get(dir) {
            return known.clone();
        }
        let json = std::fs::read(dir.join("package.json")).ok().and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok());
        let exports = json.and_then(|mut package| package.get_mut("exports").map(serde_json::Value::take)).filter(|exports| !exports.is_null()).map(Arc::new);
        self.exports.lock().unwrap().entry(dir.to_path_buf()).or_insert(exports).clone()
    }

    /// Whether a tsconfig.json takes in the JavaScript file `file`: the
    /// nearest one above it sets `allowJs` or `checkJs` (the one given for
    /// every file, when one is). TypeScript resolves its imports then.
    fn takes_javascript(&self, file: &Path) -> bool {
        let Some(dir) = file.parent() else { return false };
        if let Some(known) = self.javascript.lock().unwrap().get(dir) {
            return *known;
        }
        let nearest = || dir.ancestors().map(|d| d.join("tsconfig.json")).find(|p| p.is_file());
        let tsconfig = self.manual_tsconfig.clone().or_else(nearest).and_then(|p| self.main.resolve_tsconfig(&p).ok());
        let taken = tsconfig.is_some_and(|t| t.compiler_options.allow_js.or(t.compiler_options.check_js) == Some(true));
        *self.javascript.lock().unwrap().entry(dir.to_path_buf()).or_insert(taken)
    }

    /// The `node_modules` directories at and above `dir`, nearest first:
    /// each directory is looked at once.
    fn node_modules_from(&self, dir: &Path) -> Arc<Vec<PathBuf>> {
        if let Some(known) = self.node_modules.lock().unwrap().get(dir) {
            return known.clone();
        }
        let here = Some(dir.join("node_modules")).filter(|modules| modules.is_dir());
        let above = dir.parent().map(|parent| self.node_modules_from(parent));
        let found = Arc::new(here.into_iter().chain(above.iter().flat_map(|dirs| dirs.iter().cloned())).collect::<Vec<_>>());
        self.node_modules.lock().unwrap().entry(dir.to_path_buf()).or_insert(found).clone()
    }

    /// Where `program` writes its output, read once.
    fn emit_of<'p>(&self, program: &'p TsProgram) -> &'p Emit {
        program.emit.get_or_init(|| Emit::load(&program.tsconfig, &|name: &str| self.workspaces.linked(&program.tsconfig, name)))
    }

    /// Where a referenced project's declarations map to its sources: the
    /// directory its sources are taken from (`rootDir`; with `composite` and
    /// no `rootDir`, the tsconfig's own) and the one its declarations go to
    /// (`declarationDir`, else `outDir`, else beside the sources). `None`
    /// with neither `rootDir` nor `composite`: TypeScript then takes the
    /// directory the project's files have in common, which isn't worked out.
    fn output_of<'p>(&self, project: &'p TsProgram) -> Option<(&'p Path, &'p Path)> {
        let emit = self.emit_of(project);
        let sources = match (&emit.root_dir, emit.composite) {
            (Some(dir), _) => dir.as_path(),
            (None, Some(true)) => project.tsconfig.parent()?,
            _ => return None,
        };
        Some((sources, emit.declaration_dir.as_deref().or(emit.out_dir.as_deref()).unwrap_or(sources)))
    }

    /// The programs of `tsconfigs` that take the source of a referenced
    /// project: with `references`, and without
    /// `disableSourceOfProjectReferenceRedirect`.
    fn redirecting(&self, tsconfigs: &[PathBuf]) -> Vec<Arc<TsProgram>> {
        let program = |tsconfig: &PathBuf| self.programs_in(tsconfig.parent()?).iter().find(|p| p.tsconfig == *tsconfig).cloned();
        tsconfigs.iter().filter_map(program).filter(|p| !p.extras.references.is_empty() && self.emit_of(p).no_source_redirect != Some(true)).collect()
    }

    /// The projects that `program` lists under `references` and the ones
    /// those list in turn (a solution tsconfig hands on its own), each once:
    /// TypeScript's resolved project references.
    fn referenced<'p>(&self, program: &'p TsProgram) -> &'p [Arc<TsProgram>] {
        program.referenced.get_or_init(|| {
            let mut found: Vec<Arc<TsProgram>> = vec![];
            let mut seen: rustc_hash::FxHashSet<*const TsProgram> = std::iter::once(std::ptr::from_ref(program)).collect();
            let mut queue: std::collections::VecDeque<Arc<TsProgram>> = self.direct(program).into();
            while let Some(project) = queue.pop_front().filter(|_| found.len() < 256) {
                if seen.insert(Arc::as_ptr(&project)) {
                    queue.extend(self.direct(&project));
                    found.push(project);
                }
            }
            found
        })
    }

    /// Whether the tsconfig of `program` is only there for others to extend,
    /// and no program anybody compiles: it is `only_options`, another one
    /// extends it, and none lists it under `references`. While the files are walked the
    /// tsconfigs aren't known yet, and the first to ask looks for them.
    fn base_only(&self, program: &TsProgram) -> bool {
        program.only_options()
            && self
                .only_extended
                .get_or_init(|| {
                    let tsconfigs = self.tsconfigs.get_or_init(|| {
                        let found = Mutex::new(vec![]);
                        let _ = walk_sources(&self.root, &self.root, &Options::default(), None, Some(&found), drop);
                        sorted(found.into_inner().unwrap())
                    });
                    crate::tsconfig_fallback::only_extended(tsconfigs, &|tsconfig: &Path, name: &str| self.workspaces.linked(tsconfig, name))
                })
                .contains(&program.tsconfig)
    }

    /// The programs TypeScript has `file` in as a file its tsconfig names:
    /// those of the nearest directory above it where one does. A tsconfig
    /// further up doesn't count: a base config that others extend names
    /// every file below it.
    fn programs_of(&self, file: &Path) -> Vec<Arc<TsProgram>> {
        for dir in file.ancestors().skip(1).take_while(|d| crate::tsconfig_fallback::is_under(d, &self.root)) {
            let with: Vec<Arc<TsProgram>> = self.programs_in(dir).iter().filter(|p| p.roots.contains(file) && !self.base_only(p)).cloned().collect();
            if !with.is_empty() {
                return with;
            }
        }
        vec![]
    }

    /// The `customConditions` of the programs that have `file` without
    /// naming it, because a file they name imports it: the tsconfigs in
    /// each directory above it, nearest first. Also when a tsconfig of its
    /// own names the file: TypeScript resolves its imports in every program
    /// that holds it, each with its own options. A JavaScript file is only
    /// in a program with `allowJs`. Then those of `elsewhere`, the programs
    /// with `customConditions` anywhere in the project (`conditioning`): a
    /// tool beside the application that imports the application's files
    /// has them in its program as well.
    fn conditions_reaching(&self, reached: &Reached, elsewhere: &Holding, file: &Path) -> Vec<Arc<Variant>> {
        let mut found: Vec<Arc<Variant>> = vec![];
        let Some(dir) = file.parent() else { return found };
        let above = self.conditions_above(dir);
        let js = is_javascript(file);
        for (program, v) in above.iter().filter(|(p, _)| p.roots.allow_js || !js) {
            if !found.iter().any(|f| Arc::ptr_eq(f, v)) && reached.by(self, program, file) && !program.roots.contains(file) {
                found.push(v.clone());
            }
        }
        let Some(i) = reached.position(file).filter(|_| !elsewhere.is_empty()) else { return found };
        for (program, v, inside) in elsewhere.iter().filter(|(p, _, _)| p.roots.allow_js || !js) {
            if !found.iter().any(|f| Arc::ptr_eq(f, v)) && inside.get().is_some_and(|inside| inside[i]) && !program.roots.contains(file) {
                found.push(v.clone());
            }
        }
        found
    }

    /// The programs of the tsconfigs above `file` that have it without
    /// naming it, because a file they name imports it; a JavaScript file
    /// only with `allowJs`.
    fn programs_reaching(&self, reached: &Reached, file: &Path) -> Vec<Arc<TsProgram>> {
        let js = is_javascript(file);
        let dirs = file.ancestors().skip(1).take_while(|d| d.starts_with(&self.root));
        let programs = dirs.flat_map(|dir| self.programs_in(dir).iter().cloned().collect::<Vec<_>>());
        programs.filter(|p| (p.roots.allow_js || !js) && !p.roots.contains(file) && !self.base_only(p) && reached.by(self, p, file)).collect()
    }

    /// The programs of `tsconfigs`, the project's, that set
    /// `customConditions`, with those conditions and the scanned files each
    /// has: worked out here, on all threads, so that asking for a file
    /// costs a lookup.
    fn conditioning(&self, tsconfigs: &[PathBuf], reached: &Reached) -> Holding {
        let program = |tsconfig: &PathBuf| {
            let variant = self.variant_of(tsconfig)?;
            Some((self.programs_in(tsconfig.parent()?).iter().find(|p| p.tsconfig == *tsconfig)?.clone(), variant))
        };
        let programs: Vec<(Arc<TsProgram>, Arc<Variant>)> = tsconfigs.iter().filter_map(program).filter(|(p, _)| !self.base_only(p)).collect();
        if programs.len() > 1 {
            reached.link();
        }
        programs.into_par_iter().map(|(p, v)| (reached.held(self, &p), p, v)).map(|(inside, p, v)| (p, v, inside)).collect()
    }

    /// The programs of the tsconfigs in `dir` and in each directory above it
    /// that set `customConditions`, nearest first, with those conditions.
    fn conditions_above(&self, dir: &Path) -> Conditions {
        if let Some(found) = self.conditions.lock().unwrap().get(dir) {
            return found.clone();
        }
        let mut found: Vec<(Arc<TsProgram>, Arc<Variant>)> = self.programs_in(dir).iter().filter_map(|p| Some((p.clone(), self.variant_of(&p.tsconfig)?))).filter(|(p, _)| !self.base_only(p)).collect();
        if let Some(parent) = dir.parent().filter(|p| p.starts_with(&self.root)) {
            found.extend(self.conditions_above(parent).iter().cloned());
        }
        self.conditions.lock().unwrap().entry(dir.to_path_buf()).or_insert(Arc::new(found)).clone()
    }

    /// What the program's `compilerOptions.types` bring into it, each name
    /// looked up as TypeScript does (a `typeRoots` directory, `@types`, then
    /// the package itself, which can be a workspace package that isn't
    /// installed); without `types`, every package folder in its `typeRoots`.
    /// The packages TypeScript adds by itself from `node_modules/@types`
    /// aren't looked at.
    ///
    /// And the declaration files the tsconfig names that aren't scanned
    /// (`scanned` has the files that are): TypeScript has every file a
    /// tsconfig names, whatever git ignores. Looked for where the tsconfig
    /// names a file itself, and in the directories that hold scanned files;
    /// an ignored directory isn't read.
    fn types_of<'p>(&self, program: &'p TsProgram, scanned: &Reached) -> &'p Types {
        program.types.get_or_init(|| {
            let (mut types, mut seen) = (Types::default(), vec![]);
            let from = &program.tsconfig;
            let mut entry = |spec: &str| match resolve(self, from, spec, None) {
                // A declaration file of the project that isn't scanned
                // (`"types": ["./worker-configuration.d.ts"]`, ignored).
                Some(Target::Local(p)) if is_declaration(&p) && scanned.position(&p).is_none() => {
                    types.declared.add_project_file(self, &p, scanned, &mut types.local, &mut seen);
                    true
                }
                Some(Target::Local(p)) => {
                    types.local.push(p);
                    true
                }
                Some(Target::Npm(_)) => {
                    let before = seen.len();
                    types.declared.add_package_file(self, from, from, spec, &mut seen);
                    seen.len() > before
                }
                _ => false,
            };
            let roots = program.extras.type_roots.as_deref().unwrap_or_default();
            match &program.extras.types {
                Some(names) => {
                    for name in names {
                        let at_types = match name.strip_prefix('@') {
                            Some(scoped) => format!("@types/{}", scoped.replacen('/', "__", 1)),
                            None => format!("@types/{name}"),
                        };
                        let in_roots = roots.iter().map(|r| source_request(&r.join(name), ""));
                        let _ = in_roots.chain([at_types, name.clone()]).any(|spec| entry(&spec));
                    }
                }
                None => {
                    let folders = roots.iter().flat_map(|r| std::fs::read_dir(r).into_iter().flatten().flatten());
                    let mut folders: Vec<PathBuf> = folders.map(|e| e.path()).filter(|p| p.is_dir()).take(256).collect();
                    folders.sort();
                    for folder in folders {
                        entry(&source_request(&folder, ""));
                    }
                }
            }
            let under = &program.roots.under;
            let named = under.iter().filter(|p| is_declaration(p) && scanned.position(p).is_none() && p.is_file());
            let beside = self.unscanned_declarations(scanned).iter().filter(|p| under.iter().any(|u| p.starts_with(u)));
            let mut unscanned: Vec<&PathBuf> = named.chain(beside).filter(|p| program.roots.contains(p)).collect();
            unscanned.sort();
            unscanned.dedup();
            for path in unscanned {
                types.declared.add_project_file(self, path, scanned, &mut types.local, &mut seen);
            }
            types.declared.sort();
            types
        })
    }

    /// The declaration files in the directories that hold scanned files
    /// which aren't scanned themselves, found once.
    fn unscanned_declarations(&self, scanned: &Reached) -> &[PathBuf] {
        self.unscanned.get_or_init(|| {
            let dirs: Vec<&Path> = scanned.dirs().iter().copied().filter(|d| d.starts_with(&self.root)).collect();
            // Every directory is read, side by side: on threads of this
            // list's own, as the pool's wait here for it.
            let threads = rayon::current_num_threads().min(dirs.len() / 256).max(1);
            let mut parts = dirs.chunks(dirs.len().div_ceil(threads).max(1));
            let read = |part: &[&Path]| part.iter().for_each(|d| drop(self.disk.listed(d)));
            let first = parts.next().unwrap_or_default();
            std::thread::scope(|s| {
                parts.for_each(|part| drop(s.spawn(move || read(part))));
                read(first);
            });
            let listed = dirs.iter().map(|d| self.disk.listed(d));
            listed.flat_map(|l| l.declarations.iter().filter(|p| scanned.position(p).is_none()).cloned().collect::<Vec<_>>()).collect()
        })
    }

    /// What the declaration file at `path` declares and references, read once.
    fn declarations_of(&self, path: &Path) -> Arc<Declarations> {
        let cached = self.declarations.lock().unwrap().get(path).cloned();
        cached.unwrap_or_else(|| {
            let d = Arc::new(Declarations::read(path));
            self.declarations.lock().unwrap().insert(path.to_path_buf(), d.clone());
            d
        })
    }

    /// The first `node_modules/<pkg>` above the file `from` that is a
    /// directory, as Node looks for it.
    fn installed_dir(&self, from: &Path, pkg: &str) -> Option<PathBuf> {
        self.node_modules_from(from.parent()?).iter().map(|m| m.join(pkg)).find(|p| matches!(self.disk.entry(p), Entry::Directory(_)))
    }

    /// Whether package `pkg` is there for `from` outside `node_modules`:
    /// where Plug'n'Play has it, or in an extra module directory. It has a
    /// package.json there, which its `exports` can keep to itself.
    fn installed_elsewhere(&self, from: &Path, pkg: &str) -> bool {
        (self.main.options().yarn_pnp || !self.aliases.modules.is_empty())
            && matches!(self.plain.resolve_file(from, &format!("{pkg}/package.json")), Ok(_) | Err(ResolveError::PackagePathNotExported { .. }))
    }

    /// Whether a `node_modules` above the file `from` has anything for
    /// `pkg`: a link that points at nothing too.
    fn has_entry(&self, from: &Path, pkg: &str) -> bool {
        from.parent().is_some_and(|dir| self.node_modules_from(dir).iter().any(|m| !matches!(self.disk.entry(&m.join(pkg)), Entry::Nothing)))
    }

    /// Whether other conditions can change how the resolver finds package
    /// `pkg` from `from`: they choose among the entries of a package that is
    /// there, one installed or linked above the file, or the file's own.
    /// Plug'n'Play and extra module directories keep packages elsewhere.
    fn conditions_matter(&self, from: &Path, pkg: &str) -> bool {
        self.main.options().yarn_pnp || !self.aliases.modules.is_empty() || self.has_entry(from, pkg) || self.workspaces.own(from, pkg).is_some()
    }

    fn resolve_file(&self, from: &Path, spec: &str) -> Result<Resolution, ResolveError> {
        let variant = self.variant(from);
        let main = variant.as_ref().map_or(&self.main, |v| &v.main);
        main.resolve_file(from, spec).or_else(|e| match e {
            ResolveError::Ignored(_) => Err(e),
            _ => self.plain.resolve_file(from, spec).map_err(|_| e),
        })
    }
}

fn make_resolver(root: &Path, opts: &Options) -> Result<Resolvers> {
    // A new resolver reads every tsconfig again.
    crate::tsconfig_fallback::forget();
    let aliases = Aliases::load(root, opts)?;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let tsconfig = match &opts.tsconfig {
        Some(p) => TsconfigDiscovery::Manual(TsconfigOptions {
            config_file: root.join(p),
            references: TsconfigReferences::Auto,
        }),
        None => TsconfigDiscovery::Auto,
    };
    let r = &opts.resolve;
    let main = Resolver::new(ResolveOptions {
        tsconfig: Some(tsconfig),
        extensions: with_extra(
            r.extensions.clone().unwrap_or_else(|| {
                s(&[".ts", ".tsx", ".d.ts", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".node", ".vue", ".svelte"])
            }),
            &aliases.extensions,
        ),
        // TS ESM projects write `./foo.js` while the file on disk is `foo.ts`.
        extension_alias: vec![
            // Prefer TS source, then the real runtime file, then its typings.
            (".js".into(), s(&[".ts", ".tsx", ".js", ".jsx", ".d.ts"])),
            (".jsx".into(), s(&[".tsx", ".jsx"])),
            (".mjs".into(), s(&[".mts", ".mjs"])),
            (".cjs".into(), s(&[".cts", ".cjs"])),
        ],
        condition_names: r.condition_names.clone().unwrap_or_else(|| s(&["import", "require", "node", "default", "types"])),
        main_fields: r.main_fields.clone().unwrap_or_else(|| s(&["module", "main", "types", "typings"])),
        main_files: r.main_files.clone().unwrap_or_else(|| s(&["index"])),
        exports_fields: r.exports_fields.as_ref().map_or_else(|| vec![s(&["exports"])], |f| f.iter().map(|x| x.split('.').map(String::from).collect()).collect()),
        alias_fields: r.alias_fields.iter().map(|x| x.split('.').map(String::from).collect()).collect(),
        symlinks: !r.preserve_symlinks,
        yarn_pnp: r.yarn_pnp.unwrap_or_else(|| root.join(".pnp.cjs").is_file() || root.join(".pnp.js").is_file()),
        // Where the Plug'n'Play manifest is looked for, whatever directory detangle runs in.
        cwd: Some(root.to_path_buf()),
        // webpack's resolve.modules (e.g. `src` or an absolute directory).
        modules: with_extra(s(&["node_modules"]), &aliases.modules),
        ..ResolveOptions::default()
    });
    let plain = main.clone_with_options(ResolveOptions { tsconfig: None, ..main.options().clone() });
    let without_condition = without_each(&main);
    Ok(Resolvers {
        id: next_resolver_id(),
        root: root.to_path_buf(),
        preserve_symlinks: r.preserve_symlinks,
        main,
        plain,
        without_condition,
        use_custom_conditions: r.condition_names.is_none(),
        custom_conditions: Mutex::default(),
        custom: Mutex::default(),
        aliases,
        builtins: r.builtins.clone(),
        builtins_add: r.builtins_add.clone(),
        manual_tsconfig: opts.tsconfig.as_ref().map(|p| root.join(p)),
        fallbacks: Mutex::default(),
        workspaces: Default::default(),
        disk: Disk::default(),
        declarations: Mutex::default(),
        conditions: Mutex::default(),
        unscanned: OnceLock::new(),
        programs: Mutex::default(),
        loaded_programs: Mutex::default(),
        tsconfigs: OnceLock::new(),
        only_extended: OnceLock::new(),
        exports: Mutex::default(),
        exported: Mutex::default(),
        node_modules: Mutex::default(),
        javascript: Mutex::default(),
        module_sync: OnceLock::new(),
        projects: Projects::default(),
        node_names: Mutex::default(),
    })
}

fn next_resolver_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    static ALLOC: RefCell<Allocator> = RefCell::new(Allocator::default());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scanned {
    /// Unchanged since `prev`: its imports were reused.
    Reused,
    /// Its metadata changed but its contents hash the same: imports reused.
    Rehashed,
    Parsed,
}

/// Parses `path`, reusing `prev`'s imports when the file is unchanged: when
/// its stamp is the same, or its contents hash to `prev_hash`. The result
/// still needs `resolve`.
fn parse_file(path: PathBuf, prev: Option<&ScannedFile>, prev_hash: Option<&str>, detect: &Detect) -> (ScannedFile, Scanned) {
    let reuse = |prev: &ScannedFile, stamp: Stamp| ScannedFile { imports: vec![], by_program: vec![], sources: vec![], stamp, ..prev.clone() };
    if let Some(prev) = prev
        && prev.stamp.is_some()
        && prev.stamp == stamp(&path)
    {
        return (reuse(prev, prev.stamp), Scanned::Reused);
    }
    // One open for both the stamp and the contents.
    let (source, st) = match read_source(&path) {
        Ok(r) => r,
        Err(_) => {
            return (ScannedFile { stamp: stamp(&path), path, imports: vec![], parse_errors: 1, raw: vec![], overlaid: false, by_program: vec![], sources: vec![] }, Scanned::Parsed);
        }
    };
    if let (Some(prev), Some(h)) = (prev, prev_hash)
        && cache::hash(source.as_bytes()) == h
    {
        return (reuse(prev, st), Scanned::Rehashed);
    }
    let (raw, parse_errors) = ALLOC.with(|a| {
        let mut alloc = a.borrow_mut();
        alloc.reset();
        extract(&alloc, &path, &source, detect)
    });
    (ScannedFile { path, imports: vec![], parse_errors, raw, stamp: st, overlaid: false, by_program: vec![], sources: vec![] }, Scanned::Parsed)
}

impl ScannedFile {
    #[cfg(test)]
    pub fn for_test(path: PathBuf, imports: Vec<Import>) -> Self {
        ScannedFile { path, imports, parse_errors: 0, raw: vec![], stamp: None, overlaid: false, by_program: vec![], sources: vec![] }
    }

    fn resolve(&mut self, resolver: &Resolvers) {
        DIR_MEMO.with(|m| {
            let mut m = m.borrow_mut();
            m.enter(resolver, &self.path);
            self.by_program.clear();
            self.imports = self
                .raw
                .iter()
                .filter(|(_, flags)| !flags.declares)
                .filter_map(|(specifier, flags)| {
                    let target = m.resolve(resolver, &self.path, specifier, *flags)?;
                    Some(Import { specifier: specifier.clone(), flags: *flags, target })
                })
                .collect();
        });
    }
}

/// Resolutions for the directory a thread is working in. A resolution
/// depends only on the importing file's directory, the tsconfig that governs
/// the file and the specifier (and on more of the file as `targets` and
/// `by_program` say), and files of one directory are mostly
/// resolved together on one thread (the walker hands a thread a whole
/// directory), so imports repeated across a directory's files resolve once.
#[derive(Default)]
struct DirMemo {
    resolver: u64,
    dir: PathBuf,
    /// The governing tsconfig, by identity (the resolver caches it).
    tsconfig: Option<std::sync::Arc<oxc_resolver::TsConfig>>,
    /// When the governing tsconfig failed to load: its own `paths` and `baseUrl`.
    fallback: Option<Arc<Fallback>>,
    /// Whether that tsconfig would govern the file if it loaded.
    governed: bool,
    /// The other tsconfigs above the directory, looked up at the first
    /// import that fails.
    projects: Option<Arc<Vec<Arc<Project>>>>,
    /// Which of them resolve anything and can name a file of the directory.
    near: Option<Vec<usize>>,
    /// The file whose imports were last tried with them, and which of them
    /// govern it: files of one directory differ (`a.ts` and `a.spec.ts`).
    governed_file: PathBuf,
    governing: Vec<usize>,
    /// What each of them resolves the imports that failed to.
    project_targets: rustc_hash::FxHashMap<(usize, String), Option<Target>>,
    /// The file whose imports were last tried as output of a referenced
    /// project, and the programs that name it and have `references`.
    referencing_file: PathBuf,
    referencing: Vec<Arc<TsProgram>>,
    /// The programs of each directory above that has any, nearest first,
    /// once asked.
    programs_above: Option<Vec<Arc<Vec<Arc<TsProgram>>>>>,
    /// Whether that file is an ES module, once asked.
    referencing_es_module: Option<bool>,
    /// What the imports tried so resolved to, for those programs: by the
    /// import, whether it is a `require`, an `import()`, in an ES module.
    referenced_targets: rustc_hash::FxHashMap<(String, bool, bool, bool), Option<Target>>,
    /// The project's own packages with `exports` that the directory's files
    /// import, by the name imported: each one's directory (`None` for any
    /// other name).
    own_packages: rustc_hash::FxHashMap<String, Option<PathBuf>>,
    /// The `node_modules` directories above the directory, nearest first,
    /// once asked.
    node_modules: Option<Arc<Vec<PathBuf>>>,
    /// What an ES module's imports are instead of a file that the governing
    /// tsconfig's `paths` or `baseUrl` don't name in full (`resolve_in_full`).
    in_full: rustc_hash::FxHashMap<String, Option<Target>>,
    /// The names of the tsconfig that `resolve_in_full` is about, and
    /// whether the directory's package.json makes its files ES modules.
    node_names: Option<Option<Arc<Fallback>>>,
    es_package: Option<bool>,
    /// Apart for JavaScript files, which are read as Node reads them when no
    /// tsconfig takes them in.
    targets: [rustc_hash::FxHashMap<String, Option<Target>>; 2],
}

thread_local! {
    static DIR_MEMO: RefCell<DirMemo> = RefCell::new(DirMemo::default());
}

impl DirMemo {
    fn enter(&mut self, resolver: &Resolvers, file: &Path) {
        let dir = file.parent().unwrap_or(file);
        let same_place = self.resolver == resolver.id && self.dir == dir;
        // A tsconfig that fails to load governs nothing; resolution then
        // falls back to the plain resolver, which ignores tsconfigs, plus the
        // failed tsconfig's own `paths` and `baseUrl`.
        let found = if resolver.unloadable_above(file) { Err(()) } else { resolver.main.find_tsconfig(file).map_err(drop) };
        resolver.found_tsconfig(file, found.as_ref().ok().and_then(Option::as_ref));
        let (tsconfig, fallback) = match found {
            Ok(t) => (t, None),
            Err(_) if same_place && self.tsconfig.is_none() && self.fallback.is_some() => (None, self.fallback.clone()),
            Err(_) => (None, resolver.fallback_for(file)),
        };
        let same_tsconfig = match (&self.tsconfig, &tsconfig) {
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let same_fallback = match (&self.fallback, &fallback) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let governed = fallback.as_ref().is_some_and(|f| f.governs(file));
        if !same_place || !same_tsconfig || !same_fallback || governed != self.governed {
            self.resolver = resolver.id;
            self.dir = dir.to_path_buf();
            self.tsconfig = tsconfig;
            self.fallback = fallback;
            self.governed = governed;
            self.projects = None;
            self.near = None;
            self.governed_file.clear();
            self.project_targets.clear();
            self.referencing_file.clear();
            self.referencing.clear();
            self.referenced_targets.clear();
            self.own_packages.clear();
            self.node_modules = None;
            self.programs_above = None;
            self.in_full.clear();
            self.node_names = None;
            self.es_package = None;
            self.targets.iter_mut().for_each(|targets| targets.clear());
        }
    }

    fn resolve(&mut self, resolver: &Resolvers, from: &Path, spec: &str, flags: ImportFlags) -> Option<Target> {
        let js = usize::from(is_javascript(from));
        let t = match self.targets[js].get(spec) {
            Some(t) => t.clone(),
            None => {
                let t = resolve(resolver, from, spec, self.fallback.as_deref());
                let t = if matches!(t, Some(Target::Unresolved)) { resolve_substituted(resolver, from, spec).or(t) } else { t };
                let t = t.map(|t| there(resolver, spec, t).unwrap_or(Target::Unresolved));
                if !by_program(resolver, from, spec, &t) {
                    self.targets[js].insert(spec.to_string(), t.clone());
                }
                t
            }
        };
        if let Some(Target::Local(found)) = &t {
            return self.resolve_in_full(resolver, from, spec, found).or(t);
        }
        if !matches!(t, Some(Target::Unresolved)) {
            return t;
        }
        self.resolve_governing(resolver, from, spec).or_else(|| self.resolve_referenced(resolver, from, spec, flags)).or(t)
    }

    /// Whether `from`, a file of the directory, is an ES module.
    fn es_module(&mut self, resolver: &Resolvers, from: &Path) -> bool {
        match from.extension().and_then(|e| e.to_str()) {
            Some("mts" | "mjs") => true,
            Some("cts" | "cjs") => false,
            _ => *self.es_package.get_or_insert_with(|| from.parent().is_some_and(|dir| resolver.disk.in_es_module_package(dir))),
        }
    }

    /// `full_names_only`, with what the directory already knows.
    fn full_names_only(&mut self, resolver: &Resolvers, from: &Path, spec: &str) -> bool {
        is_bare(spec) && !spec.starts_with('#') && self.es_module(resolver, from) && resolver.workspaces.declares(from, package_name(spec))
    }

    /// In an ES module under `node16` or `nodenext` resolution, TypeScript
    /// takes a name that `paths` or `baseUrl` give as a file by its full name
    /// only (`vite/index.js`, which is `vite/index.ts`): it adds no extension
    /// and opens no directory, where the resolver does both. So when the
    /// governing tsconfig made `found` of a declared package's name that way
    /// (a folder `vite` under `baseUrl`), the import is the package instead:
    /// what `node_modules` has for it, or a package that isn't installed.
    /// `None` when `found` stands.
    fn resolve_in_full(&mut self, resolver: &Resolvers, from: &Path, spec: &str, found: &Path) -> Option<Target> {
        if !is_bare(spec) || spec.starts_with('#') {
            return None;
        }
        let tsconfig = &self.tsconfig;
        let names = self.node_names.get_or_insert_with(|| {
            let tsconfig = tsconfig.as_ref().filter(|t| t.compiler_options.base_url.is_some() || t.compiler_options.paths.is_some())?;
            resolver.node_names(tsconfig.path())
        });
        let names = names.clone()?;
        if !self.es_module(resolver, from) {
            return None;
        }
        if let Some(t) = self.in_full.get(spec) {
            return t.clone();
        }
        let pkg = package_name(spec);
        let candidates = if resolver.workspaces.declares(from, pkg) { names.candidates(spec, false, true) } else { vec![] };
        let in_full = |c: &PathBuf| named_in_full(&c.to_string_lossy(), found);
        // A `found` that no name of the tsconfig's gives came another way,
        // and stands; so does one that an install links there.
        let made = || candidates.iter().any(|c| resolver.plain.resolve_file(from, &c.to_string_lossy()).is_ok_and(|res| res.path() == found));
        let t = if candidates.iter().any(in_full) || !made() {
            None
        } else {
            match resolver.plain.resolve_file(from, spec) {
                Ok(res) if res.path() == found => None,
                Ok(res) => Some(classify(res.path(), spec)),
                Err(_) if resolver.workspaces.linked(from, pkg).is_some() => None,
                Err(_) => Some(Target::Unresolved),
            }
        };
        self.in_full.insert(spec.to_string(), t.clone());
        t
    }

    /// An import of one of the project's own packages that failed is tried
    /// as output of a project that the importing file's programs list under
    /// `references` (`referenced_source`). The programs are the file's own,
    /// so files of one directory differ: a test the tsconfig leaves out has
    /// no program with references, and its import stays unresolved. So does
    /// an import of a kind TypeScript doesn't read (a `require` call in a
    /// TypeScript file): only Node resolves that one, to what is built.
    fn resolve_referenced(&mut self, resolver: &Resolvers, from: &Path, spec: &str, flags: ImportFlags) -> Option<Target> {
        if !is_bare(spec) || spec.starts_with('#') || !followed(flags, is_javascript(from)) || resolver.is_builtin(spec) || resolver.aliases.rewrite(spec).is_some() {
            return None;
        }
        // Most imports that fail are of npm packages that aren't installed:
        // the package is looked up first, once for the directory.
        let pkg = package_name(spec);
        let package = match self.own_packages.get(pkg) {
            Some(known) => known.clone(),
            None => {
                let node_modules = self.node_modules.get_or_insert_with(|| from.parent().map(|dir| resolver.node_modules_from(dir)).unwrap_or_default());
                let found = own_package(resolver, from, pkg, node_modules).filter(|package| resolver.exports_of(package).is_some());
                self.own_packages.insert(pkg.to_string(), found.clone());
                found
            }
        }?;
        if self.referencing_file != from {
            self.referencing_file = from.to_path_buf();
            self.referencing_es_module = None;
            // As `programs_of`: the programs of the nearest directory where
            // one names the file, of which the ones that redirect are asked
            // first, and the tsconfigs above are those of the directory.
            let redirects = |p: &Arc<TsProgram>| !p.extras.references.is_empty() && resolver.emit_of(p).no_source_redirect != Some(true);
            let above = self.programs_above.get_or_insert_with(|| {
                let dirs = from.ancestors().skip(1).take_while(|d| d.starts_with(&resolver.root));
                dirs.map(|dir| resolver.programs_in(dir)).filter(|programs| !programs.is_empty()).collect()
            });
            let mut programs: Vec<Arc<TsProgram>> = vec![];
            let mut bases: Vec<&Arc<TsProgram>> = vec![];
            for group in above.iter() {
                programs = group.iter().filter(|p| redirects(p) && p.roots.contains(from)).cloned().collect();
                if !programs.is_empty() || group.iter().any(|p| !redirects(p) && p.roots.contains(from) && !p.only_options()) {
                    break;
                }
                bases.extend(group.iter().filter(|p| p.roots.contains(from)));
            }
            // Asked only where the answer hangs on it (`base_only`).
            if !programs.is_empty() && !bases.iter().all(|p| resolver.base_only(p)) {
                programs.clear();
            }
            // The files of a directory are mostly of the same programs.
            if programs.len() != self.referencing.len() || programs.iter().zip(&self.referencing).any(|(a, b)| !Arc::ptr_eq(a, b)) {
                self.referencing = programs;
                self.referenced_targets.clear();
            }
        }
        if self.referencing.is_empty() {
            return None;
        }
        // Only Node's resolution tells a CommonJS file from an ES module.
        let es_module = self.referencing.iter().any(|p| resolver.emit_of(p).node_exports() == Some(true)) && *self.referencing_es_module.get_or_insert_with(|| is_es_module(resolver, from));
        let key = (spec.to_string(), flags.require, flags.dynamic, es_module);
        if let Some(known) = self.referenced_targets.get(&key) {
            return known.clone();
        }
        let target = referenced_source(resolver, spec, flags, es_module, &package, &self.referencing);
        self.referenced_targets.insert(key, target.clone());
        target
    }

    /// An import that fails is tried with the other tsconfigs that govern
    /// the file, as a TypeScript import resolver given several projects
    /// does: a `tsconfig.*.json` next to the nearest tsconfig.json or
    /// further up, a tsconfig.json above a nearer one, or a project one of
    /// them `references`, when its `files`, `include` and `exclude` name the
    /// file. Each applies its `paths`, `baseUrl` and `moduleSuffixes`, and
    /// its `customConditions` to a package's `exports`; the first that finds
    /// a file wins. The nearest tsconfig.json is one of them for a
    /// JavaScript file it takes in with `checkJs` alone. An ES module takes
    /// the names of one with Node's resolution in full (`full_names_only`).
    fn resolve_governing(&mut self, resolver: &Resolvers, from: &Path, spec: &str) -> Option<Target> {
        let projects = self.projects.get_or_insert_with(|| resolver.projects_above(from)).clone();
        if self.governed_file != from {
            self.governed_file = from.to_path_buf();
            let resolves = |i: &usize| projects[*i].resolves() || resolver.conditions_of(&projects[*i].tsconfig).is_some();
            // Few of them can name a file of this directory at all.
            let near = self.near.get_or_insert_with(|| (0..projects.len()).filter(|i| projects[*i].may_govern_in(&self.dir) && resolves(i)).collect());
            self.governing = near.iter().copied().filter(|i| projects[*i].governs(from)).collect();
        }
        let package = is_bare(spec) && !resolver.is_builtin(spec);
        let full_only = !self.governing.is_empty() && self.full_names_only(resolver, from, spec);
        for i in 0..self.governing.len() {
            let index = self.governing[i];
            // What an ES module gets is kept apart, under a name no import has.
            let full = full_only && resolver.node_names(&projects[index].tsconfig).is_some();
            let key = (index, if full { format!("\0{spec}") } else { spec.to_string() });
            let t = match self.project_targets.get(&key) {
                Some(t) => t.clone(),
                None => {
                    let requests = projects[index].requests(spec, false);
                    let found = requests.iter().find_map(|c| resolve_named(resolver, from, c).filter(|res| !full || named_in_full(c, res.path())));
                    let t = found.map(|res| classify(res.path(), spec));
                    let conditions = if package && t.is_none() { resolver.conditions_of(&projects[index].tsconfig) } else { None };
                    let t = t.or_else(|| resolve_with_conditions(resolver, from, spec, conditions.as_deref()?));
                    let t = t.and_then(|t| there(resolver, spec, t));
                    self.project_targets.insert(key, t.clone());
                    t
                }
            };
            if t.is_some() {
                return t;
            }
        }
        None
    }
}

/// Whether what `spec` in `from` resolves to, `target`, hangs on the
/// programs that name the file and on whether it is an ES module: an import
/// of the file's own package that failed or is taken to the source of its
/// output (`resolve_own_output`), or one of a file in a package found past
/// a nearer link to a directory that isn't there (`resolve_unlinked`).
fn by_program(resolver: &Resolvers, from: &Path, spec: &str, target: &Option<Target>) -> bool {
    if !is_bare(spec) || matches!(target, None | Some(Target::Builtin(_))) || (matches!(target, Some(Target::Npm(_))) && !resolver.preserve_symlinks) {
        return false;
    }
    let pkg = package_name(spec);
    let manifest = from.parent().and_then(|dir| resolver.disk.manifest_above(dir, &resolver.root));
    let own = manifest.as_ref().and_then(|m| m.json.as_ref()).is_some_and(|json| if spec.starts_with('#') { json.get("imports").is_some() } else { json["name"] == pkg && json.get("exports").is_some() });
    let further_up = || spec != pkg && !resolver.has_entry(from, pkg) && resolver.workspaces.further_up(from, pkg);
    (own || further_up()) && (*target == Some(Target::Unresolved) || resolver.resolve_file(from, spec).is_err())
}

/// Whether an import of `spec` in `from` takes a name of a tsconfig with
/// Node's resolution only in full (`resolve_in_full`): an ES module that
/// imports a package a package.json declares.
fn full_names_only(resolver: &Resolvers, from: &Path, spec: &str) -> bool {
    is_bare(spec) && !spec.starts_with('#') && is_es_module(resolver, from) && resolver.workspaces.declares(from, package_name(spec))
}

/// Whether `name` is `found` in full: as written, or with the extension of
/// the source that its output's stands for (`index.js` for `index.ts`).
fn named_in_full(name: &str, found: &Path) -> bool {
    Path::new(name) == found || crate::tsconfig_fallback::substituted(name).iter().any(|n| Path::new(n) == found)
}

/// The file that `name`, a path a tsconfig's `paths` or `baseUrl` gives for
/// an import in `from`, is: as written, else through a workspace link that
/// an install is yet to make (`through_link`).
fn resolve_named(resolver: &Resolvers, from: &Path, name: &str) -> Option<Resolution> {
    let found = |name: &str| resolver.plain.resolve_file(from, name).ok().filter(|res| !added_json(Path::new(name), res.path()));
    found(name).or_else(|| found(&through_link(resolver, name)?))
}

/// `name` with the `node_modules/<package>` on its way replaced by the
/// directory of the project's own workspace package that an install links
/// there (`"vue": ["./node_modules/@acme/vendors/vue"]` in a fresh clone).
/// `None` when something is there already, a link that points at nothing
/// included, or when an install puts no such link in that `node_modules`.
fn through_link(resolver: &Resolvers, name: &str) -> Option<String> {
    let parts: Vec<Component> = Path::new(name).components().collect();
    let at = parts.iter().rposition(|c| c.as_os_str() == "node_modules")?;
    let scoped = parts.get(at + 1)?.as_os_str().to_str()?.starts_with('@');
    let rest = at + if scoped { 3 } else { 2 };
    let pkg = parts.get(at + 1..rest)?.iter().map(|c| c.as_os_str().to_str()).collect::<Option<Vec<_>>>()?.join("/");
    // The folder as an install knows it, without the `..` of a target.
    let mut holder = PathBuf::new();
    for part in &parts[..at] {
        match part {
            Component::ParentDir => drop(holder.pop()),
            part => holder.push(part),
        }
    }
    if holder.join("node_modules").join(&pkg).symlink_metadata().is_ok() {
        return None;
    }
    let dir = resolver.workspaces.linked_in(&holder, &pkg)?;
    Some(source_request(&dir, &parts[rest..].iter().collect::<PathBuf>().to_string_lossy()))
}

/// TypeScript never adds `.json` to a name: `oxlint` isn't `oxlint.json`.
fn added_json(requested: &Path, found: &Path) -> bool {
    found.extension().is_some_and(|e| e == "json") && requested.extension().is_none_or(|e| e != "json")
}

/// A relative import that failed, written with an extension TypeScript
/// replaces: `./types.ts` where only `types.d.ts` is there, `./dom.d.ts`
/// where only `dom.ts` is. The first name TypeScript would try that is a
/// file, and that file exactly.
fn resolve_substituted(resolver: &Resolvers, from: &Path, spec: &str) -> Option<Target> {
    if !spec.starts_with('.') {
        return None;
    }
    let dir = from.parent()?;
    let name = crate::tsconfig_fallback::substituted(spec).into_iter().find(|name| dir.join(name).is_file())?;
    let res = resolver.plain.resolve_file(from, &name).ok()?;
    (res.path().file_name() == Path::new(&name).file_name()).then(|| classify(res.path(), spec))
}

/// Parses a script or module file. Node wraps a CommonJS module in a
/// function, so a top-level `return` is legal there (it ends the module
/// early), and only there. A `.js` file that fails to parse is parsed again
/// allowing it, unless the file is an ES module: it has an `import` or
/// `export`, or its package.json says `"type": "module"`. `.cjs` allows it
/// already, `.mjs` never does, and TypeScript rejects it in every file.
fn parse<'a>(alloc: &'a Allocator, path: &Path, source: &'a str, st: SourceType) -> ParserReturn<'a> {
    let ret = Parser::new(alloc, source, st).parse();
    if ret.diagnostics.is_empty()
        || !(st.is_javascript() && st.is_unambiguous())
        || ret.module_record.has_module_syntax
        || in_es_module_package(path)
    {
        return ret;
    }
    let options = ParseOptions { allow_return_outside_function: true, ..ParseOptions::default() };
    Parser::new(alloc, source, st).with_options(options).parse()
}

/// Whether Node reads the file as an ES module: by its extension, else by
/// the nearest package.json, which the resolver reads once.
fn is_es_module(resolver: &Resolvers, path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some("mts" | "mjs") => true,
        Some("cts" | "cjs") => false,
        _ => path.parent().is_some_and(|dir| resolver.disk.in_es_module_package(dir)),
    }
}

/// Whether the nearest package.json makes its `.js` files ES modules.
fn in_es_module_package(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .find_map(|dir| std::fs::read(dir.join("package.json")).ok())
        .and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok())
        .is_some_and(|package| package["type"] == "module")
}

fn extract(alloc: &Allocator, path: &Path, source: &str, detect: &Detect) -> (Vec<(Arc<str>, ImportFlags)>, usize) {
    let mut c = Collector { out: vec![], decorator_depth: 0, detect };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !matches!(ext, "vue" | "svelte") {
        let st = SourceType::from_path(path).unwrap_or_default();
        // React projects routinely put JSX in plain .js files (CRA, Vite and
        // Babel all accept it); TS files keep their own rules, since
        // `<T>value` casts conflict with JSX there.
        let st = if st.is_javascript() { st.with_jsx(true) } else { st };
        let ret = parse(alloc, path, source, st);
        c.visit_program(&ret.program);
        c.comments(&ret.program, source);
        return (c.out, ret.diagnostics.len());
    }
    let mut errors = 0;
    for block in sfc::script_blocks(source) {
        if let Some(src) = block.src {
            c.push(src, ImportFlags::default());
            continue;
        }
        let st = match block.lang {
            "ts" => SourceType::ts(),
            "tsx" => SourceType::tsx(),
            _ => SourceType::jsx(),
        };
        let ret = Parser::new(alloc, block.content, st).parse();
        c.visit_program(&ret.program);
        c.comments(&ret.program, block.content);
        errors += ret.diagnostics.len();
    }
    (c.out, errors)
}

/// A resolved path is an npm package if it lives in node_modules.
fn classify(p: &Path, spec: &str) -> Target {
    if !p.components().any(|c| c.as_os_str() == "node_modules") {
        return Target::Local(p.to_path_buf());
    }
    // Prefer the name as written (`lodash/fp` → `lodash`); fall back to the
    // path for aliases, `#imports` and absolute specifiers.
    let from_path = package_from_path(p);
    let pkg = if is_bare(spec) && !spec.starts_with('#') && from_path.as_deref().is_none_or(|n| package_name(spec) == n) {
        package_name(spec).to_string()
    } else {
        from_path.unwrap_or_else(|| spec.to_string())
    };
    Target::Npm(pkg)
}

/// `target`, unless it is a declaration of the project's own that stands for
/// a missing asset: `styles.css.d.ts` says what importing `styles.css`
/// gives, not that a build has made the file, and no compiler makes it. The
/// asset is what the package's `exports` name for the import besides
/// declarations, when they name nothing but assets; without such `exports`,
/// the file the declaration is beside. An import that names the declaration
/// itself (`./styles.css.d.ts`) wants no asset.
fn there(resolver: &Resolvers, spec: &str, target: Target) -> Option<Target> {
    let Target::Local(found) = &target else { return Some(target) };
    if !is_declaration(found) || is_declaration(Path::new(spec)) {
        return Some(target);
    }
    let asset = |p: &Path| p.extension().and_then(|e| e.to_str()).is_some_and(|e| ASSET_EXTS.contains(&e));
    let exported = || {
        let package = resolver.disk.manifest_above(found.parent()?, &resolver.root).filter(|_| is_bare(spec))?;
        let (json, name) = (package.json.as_ref()?, package_name(spec));
        json.get("name").filter(|n| *n == name)?;
        let named = targets_of(json.get("exports")?, &format!(".{}", &spec[name.len()..]), None, false);
        let files: Vec<PathBuf> = named.iter().map(|(entry, _)| package.dir.join(entry)).filter(|file| !is_declaration(file)).collect();
        (!files.is_empty()).then_some(files)
    };
    let stands_for = exported().unwrap_or_else(|| {
        let name = found.to_str().unwrap_or_default();
        [".d.ts", ".d.mts", ".d.cts"].iter().find_map(|e| name.strip_suffix(e)).map(PathBuf::from).into_iter().collect()
    });
    let missing = !stands_for.is_empty() && stands_for.iter().all(|file| asset(file) && !file.is_file());
    (!missing).then_some(target)
}

pub fn has_source_ext(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| SOURCE_EXTS.contains(&e))
}

pub fn is_builtin(spec: &str) -> bool {
    spec.starts_with("node:") || spec.starts_with("bun:") || NODE_BUILTINS.contains(&spec)
}

pub fn is_bare(spec: &str) -> bool {
    !(spec.starts_with('.') || spec.starts_with('/'))
}

/// `@scope/pkg/deep/file` → `@scope/pkg`, `pkg/deep` → `pkg`.
pub fn package_name(spec: &str) -> &str {
    let mut ends = spec.match_indices('/').map(|(i, _)| i);
    let end = if spec.starts_with('@') { ends.nth(1) } else { ends.next() };
    &spec[..end.unwrap_or(spec.len())]
}

fn package_from_path(p: &Path) -> Option<String> {
    let parts: Vec<_> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let i = parts.iter().rposition(|c| *c == "node_modules")?;
    let first = parts.get(i + 1)?;
    if first.starts_with('@') {
        Some(format!("{first}/{}", parts.get(i + 2)?))
    } else {
        Some(first.to_string())
    }
}

fn resolve(resolver: &Resolvers, from: &Path, spec: &str, fallback: Option<&Fallback>) -> Option<Target> {
    // Aliases (webpack / babel / detangle.toml) replace the specifier outright.
    match resolver.aliases.rewrite(spec) {
        Some(Rewrite::Ignore) => return None,
        Some(Rewrite::Candidates(cands)) => {
            for c in &cands {
                if let Ok(res) = resolver.resolve_file(from, c) {
                    return Some(classify(res.path(), c));
                }
            }
            return Some(Target::Unresolved);
        }
        None => {}
    }
    // Babel `root`: bare specifiers are also looked up in these directories.
    if is_bare(spec) && !resolver.is_builtin(spec) {
        for r in &resolver.aliases.roots {
            if let Ok(res) = resolver.resolve_file(from, &r.join(spec).to_string_lossy()) {
                return Some(classify(res.path(), spec));
            }
        }
    }
    // A failed tsconfig's own `paths` and `baseUrl`, tried before packages
    // as TypeScript does.
    for c in fallback.map(|f| f.candidates(spec, false, true)).unwrap_or_default() {
        let c = c.to_string_lossy();
        let found = resolver.plain.resolve_file(from, &c).ok().or_else(|| resolver.plain.resolve_file(from, &through_link(resolver, &c)?).ok());
        if let Some(res) = found {
            return Some(classify(res.path(), spec));
        }
    }
    if resolver.is_builtin(spec) {
        // `node:fs` ≡ `fs`, but `node:sqlite` / `node:test` only exist with the
        // prefix (plain `sqlite` is an npm package), so keep it for those.
        let bare = spec.trim_start_matches("node:");
        let name = if NODE_BUILTINS.contains(&bare) { bare } else { spec };
        return Some(Target::Builtin(name.to_string()));
    }
    match resolver.resolve_file(from, spec) {
        Ok(res) => Some(classify(res.path(), spec)),
        Err(ResolveError::Ignored(_)) => None,
        Err(ResolveError::Builtin { .. }) => Some(Target::Builtin(spec.to_string())),
        Err(_) if is_bare(spec) && !spec.starts_with('#') => {
            // Node takes the first matching `exports` condition even when its
            // file is missing; TypeScript moves on to the next one. Leaving
            // out the condition that matched makes the next one match.
            let variant = resolver.variant(from);
            let without = variant.as_ref().map_or(&resolver.without_condition, |v| &v.without_condition);
            for r in without.iter().filter(|_| resolver.conditions_matter(from, package_name(spec))) {
                if let Ok(res) = r.resolve_file(from, spec) {
                    return Some(classify(res.path(), spec));
                }
            }
            let conditions = &variant.as_ref().map_or(&resolver.main, |v| &v.main).options().condition_names;
            if let Some(t) = resolve_own_output(resolver, from, spec).or_else(|| resolve_unbuilt_workspace(resolver, from, spec, fallback)).or_else(|| resolve_listed(resolver, from, spec, conditions)).or_else(|| resolve_as_written(resolver, from, spec, conditions)).or_else(|| resolve_module_sync(resolver, from, spec)) {
                return Some(t);
            }
            // Types-only packages (`import type { X } from "estree"`) live in @types.
            let pkg = package_name(spec);
            let types = match pkg.strip_prefix('@') {
                Some(scoped) => format!("@types/{}", scoped.replacen('/', "__", 1)),
                None => format!("@types/{pkg}"),
            };
            match resolver.resolve_file(from, &format!("{types}/package.json")) {
                Ok(_) => Some(Target::Npm(pkg.to_string())),
                Err(_) => Some(Target::Unresolved),
            }
        }
        Err(ResolveError::Json(_)) if spec.starts_with('.') => Some(resolve_past_manifest(resolver, from, spec).unwrap_or(Target::Unresolved)),
        Err(_) => Some(resolve_own_output(resolver, from, spec).or_else(|| resolve_through_imports(resolver, from, spec, fallback)).unwrap_or(Target::Unresolved)),
    }
}

/// The import of a package that the `imports` of the package `from` is in
/// name for `spec` (`"#lib/*": "@x/lib/*"`): Node and TypeScript go on from
/// there as for an import of that package from the package.json's folder.
/// Only the nearest package.json counts, with `imports` or without, and of
/// the conditions the first that matches, as in Node: one that names a file
/// is no package. `None` too where a `node_modules` between the file and
/// that folder has the package: the file would find it there, the
/// package.json doesn't.
fn imported_package(resolver: &Resolvers, from: &Path, spec: &str, conditions: &[String]) -> Option<String> {
    use serde_json::Value;
    fn named<'v>(target: &'v Value, conditions: &[String]) -> Option<&'v str> {
        match target {
            Value::String(name) => Some(name.as_str()).filter(|n| is_bare(n) && !n.starts_with('#')),
            Value::Object(by_condition) => named(by_condition.iter().find(|(c, _)| *c == "default" || conditions.contains(c))?.1, conditions),
            Value::Array(targets) => named(targets.first()?, conditions),
            _ => None,
        }
    }
    if !spec.starts_with('#') {
        return None;
    }
    // The nearest package.json, as read once for the directories below it.
    let manifest = resolver.disk.manifest_above(from.parent()?, &resolver.root)?;
    let (package, json) = (manifest.dir.as_path(), manifest.json.as_ref()?);
    let (target, star) = entry_of(json.get("imports")?, spec)?;
    let name = named(target, conditions)?;
    let name = star.map_or(name.to_string(), |star| name.replace('*', star));
    let between = from.ancestors().skip(1).take_while(|d| *d != package);
    (!between.into_iter().any(|d| d.join("node_modules").join(package_name(&name)).symlink_metadata().is_ok())).then_some(name)
}

/// An `imports` entry that names a workspace package nothing links yet:
/// the package's `exports` entry, as for the file's import of it by name.
fn resolve_through_imports(resolver: &Resolvers, from: &Path, spec: &str, fallback: Option<&Fallback>) -> Option<Target> {
    let variant = resolver.variant(from);
    let conditions = &variant.as_ref().map_or(&resolver.main, |v| &v.main).options().condition_names;
    resolve_unbuilt_workspace(resolver, from, &imported_package(resolver, from, spec, conditions)?, fallback)
}

/// A relative import whose lookup stops at a `package.json` that isn't
/// strict JSON (comments, a trailing comma). TypeScript reads that file
/// leniently and takes the import's file all the same, so the file is
/// looked for here as the resolver would: the source a `.js` stands for,
/// the path as written, with each extension, then as a directory's index.
/// A directory with a `package.json` of its own is left alone: its entry
/// is for that file to say.
fn resolve_past_manifest(resolver: &Resolvers, from: &Path, spec: &str) -> Option<Target> {
    let options = resolver.plain.options();
    let base = crate::workspaces::normalize(&from.parent()?.join(spec));
    let name = base.to_str()?;
    let with = |stem: &str, ext: &str| Some(PathBuf::from(format!("{stem}{ext}"))).filter(|p| p.is_file());
    let file = |name: &str| match options.extension_alias.iter().find(|(ext, _)| name.ends_with(ext.as_str())) {
        Some((ext, sources)) => sources.iter().find_map(|source| with(&name[..name.len() - ext.len()], source)),
        None => with(name, "").or_else(|| options.extensions.iter().find_map(|ext| with(name, ext))),
    };
    let index = || if base.join("package.json").exists() { None } else { options.main_files.iter().find_map(|main| options.extensions.iter().find_map(|ext| with(&format!("{name}/{main}"), ext))) };
    let found = if spec.ends_with('/') { index() } else { file(name).or_else(index) };
    let found = found?;
    Some(classify(&if options.symlinks { dunce::canonicalize(&found).unwrap_or(found) } else { found }, spec))
}

/// A package's import of itself by name, or through its `imports`, whose
/// entry is output of the importing file's own TypeScript program and isn't
/// built: TypeScript takes the source file that output is built from. The
/// program is a tsconfig in the package that names the file and sets
/// `outDir` or `declarationDir`; the entry lies in one of them, and its path
/// from there is the source's path from `rootDir` (with `composite` and no
/// `rootDir`, from the tsconfig's directory), with the extension the output
/// is built from: `development/index.d.ts` is `src/index.ts`. Every entry
/// the importer's conditions match is tried in the order `exports` has them:
/// `import` entries for an ES module, `require` ones for CommonJS.
fn resolve_own_output(resolver: &Resolvers, from: &Path, spec: &str) -> Option<Target> {
    let internal = spec.starts_with('#');
    if !internal && !is_bare(spec) {
        return None;
    }
    let manifest = resolver.disk.manifest_above(from.parent()?, &resolver.root)?;
    let (package, json) = (manifest.dir.as_path(), manifest.json.as_ref()?);
    let (map, subpath) = if internal {
        (json.get("imports")?, spec.to_string())
    } else {
        let name = package_name(spec);
        if json.get("name")?.as_str()? != name {
            return None;
        }
        (json.get("exports")?, format!(".{}", &spec[name.len()..]))
    };
    // Most packages have no program with output: which one names the file isn't asked then.
    let writes = |p: &Arc<TsProgram>| p.tsconfig.starts_with(package) && (resolver.emit_of(p).out_dir.is_some() || resolver.emit_of(p).declaration_dir.is_some());
    if !from.ancestors().skip(1).take_while(|d| d.starts_with(&resolver.root)).any(|dir| resolver.programs_in(dir).iter().any(writes)) {
        return None;
    }
    let variant = resolver.variant(from);
    let conditions = &variant.as_ref().map_or(&resolver.main, |v| &v.main).options().condition_names;
    let es_module = is_es_module(resolver, from);
    for program in resolver.programs_of(from).iter().filter(|p| p.tsconfig.starts_with(package)) {
        let emit = resolver.emit_of(program);
        let sources = match (&emit.root_dir, emit.composite) {
            (Some(dir), _) => dir.clone(),
            (None, Some(true)) => program.tsconfig.parent()?.to_path_buf(),
            _ => continue,
        };
        // Without one of these TypeScript reads neither `exports` nor
        // `imports`. With Node's, a CommonJS file takes `require` entries.
        let Some(node) = emit.node_exports() else { continue };
        let other = if node && !es_module { "import" } else { "require" };
        let conditions: Vec<String> = conditions.iter().filter(|c| *c != other).cloned().collect();
        for entry in &entries_of(map, &subpath, &conditions) {
            let output = crate::workspaces::normalize(&package.join(entry));
            for dir in [&emit.declaration_dir, &emit.out_dir].into_iter().flatten() {
                if let Some(source) = output.strip_prefix(dir).ok().and_then(|rest| source_of(&sources.join(rest))) {
                    return Some(Target::Local(source));
                }
            }
        }
    }
    None
}

/// The source file TypeScript builds the output file `output` from, when it
/// is there: `index.js` and `index.d.ts` come from `index.tsx`, `.ts`, `.jsx`
/// or `.js`; the `.mjs` and `.cjs` families from their own.
fn source_of(output: &Path) -> Option<PathBuf> {
    const FROM: [(&str, &[&str]); 6] = [
        (".mjs", &[".mts", ".mjs"]),
        (".cjs", &[".cts", ".cjs"]),
        (".js", &[".tsx", ".ts", ".jsx", ".js"]),
        (".d.mts", &[".mts", ".mjs"]),
        (".d.cts", &[".cts", ".cjs"]),
        (".d.ts", &[".tsx", ".ts", ".jsx", ".js"]),
    ];
    let name = output.to_str()?;
    let (stem, sources) = FROM.iter().find_map(|(ext, sources)| Some((name.strip_suffix(ext)?, sources)))?;
    sources.iter().map(|ext| PathBuf::from(format!("{stem}{ext}"))).find(|p| p.is_file())
}

/// The source files a bundler may have built `output` from besides the ones
/// TypeScript would have (`source_of`): it writes `index.mjs`, `index.cjs`
/// and `index.d.mts` for a plain `index.ts` too.
fn bundled_from(output: &Path) -> impl Iterator<Item = PathBuf> {
    let name = output.to_str().unwrap_or_default();
    let stem = [".d.mts", ".d.cts", ".mjs", ".cjs"].iter().find_map(|ext| name.strip_suffix(ext));
    stem.into_iter().flat_map(|stem| [".tsx", ".ts", ".jsx", ".js"].map(|ext| PathBuf::from(format!("{stem}{ext}"))))
}

/// The scanned source file that `output`, a file that is there and isn't
/// scanned, is built from: a tsconfig in a directory above it, nearest
/// first, writes there and names the source. The output lies in its
/// `declarationDir` or `outDir`, and its path from there is the source's
/// path from `rootDir`; without `rootDir`, from the tsconfig's directory
/// with `composite`, else from the directory the project's files have in
/// common (kept in `common`, by tsconfig), or the tsconfig's (TypeScript 6).
/// Without `outDir` it lies beside the source.
fn built_source(resolver: &Resolvers, scanned: &Reached, common: &Mutex<HashMap<PathBuf, Option<PathBuf>>>, output: &Path) -> Option<PathBuf> {
    let from = |program: &TsProgram| {
        let named = |source: &PathBuf| program.roots.contains(source) && scanned.position(source).is_some();
        let source = |path: &Path| source_of(path).filter(named).or_else(|| bundled_from(path).find(named));
        let emit = resolver.emit_of(program);
        let written: Vec<&Path> = [&emit.declaration_dir, &emit.out_dir].into_iter().flatten().filter_map(|dir| output.strip_prefix(dir).ok()).collect();
        if written.is_empty() {
            return if emit.out_dir.is_none() { source(output) } else { None };
        }
        let own = program.tsconfig.parent()?;
        let shared = || {
            if let Some(known) = common.lock().unwrap().get(&program.tsconfig) {
                return known.clone();
            }
            let shared = scanned.shared_dir(program);
            common.lock().unwrap().entry(program.tsconfig.clone()).or_insert(shared).clone()
        };
        let dirs = match (&emit.root_dir, emit.composite) {
            (Some(dir), _) => vec![dir.clone()],
            (None, Some(true)) => vec![own.to_path_buf()],
            _ => shared().into_iter().chain([own.to_path_buf()]).collect(),
        };
        dirs.iter().find_map(|dir| written.iter().find_map(|rest| source(&dir.join(rest))))
    };
    let above = output.ancestors().skip(1).take_while(|dir| crate::tsconfig_fallback::is_under(dir, &resolver.root));
    above.into_iter().find_map(|dir| resolver.programs_in(dir).iter().filter(|p| !resolver.base_only(p)).find_map(|p| from(p)))
}

/// The declaration file TypeScript looks for where an `exports` entry names
/// `output`: the entry itself when it is one, else the one beside a
/// JavaScript file (`index.js` has `index.d.ts`, `index.mjs` has
/// `index.d.mts`).
fn declaration_of(output: &Path) -> Option<PathBuf> {
    const BESIDE: [(&str, &str); 7] = [(".d.ts", ".d.ts"), (".d.mts", ".d.mts"), (".d.cts", ".d.cts"), (".mjs", ".d.mts"), (".cjs", ".d.cts"), (".jsx", ".d.ts"), (".js", ".d.ts")];
    let name = output.to_str()?;
    BESIDE.iter().find_map(|(ext, declaration)| Some(PathBuf::from(format!("{}{declaration}", name.strip_suffix(ext)?))))
}

/// The first file there is among those that the `exports` of the project's
/// own package at `package` name for `spec` under `conditions`, in the order
/// `exports` has them. TypeScript goes on to the next matching condition
/// when one names a file that isn't there, however many do: past `types`
/// and `require` at build output to an `import` at the source. A name with
/// a TypeScript or JavaScript extension is also the files TypeScript takes
/// for it (`./src/index.js` is `src/index.ts`).
///
/// A list of targets is read as TypeScript reads it, each in turn, except
/// for an import in a JavaScript file that no tsconfig takes in (`allowJs`,
/// `checkJs`): only Node reads that file, and Node takes the first target
/// of a list, there or not.
///
/// A pattern's target that doesn't use the `*` (`"./icons/*"` with
/// `"types": ["./icons/*.d.ts", "./icon.d.ts"]`) is one file for every name,
/// and TypeScript takes it for a name that nothing stands behind. Here it
/// counts for a name that some target with the `*` has a file for, under
/// any condition (the icon's `.svg`): a misspelt name stays unresolved.
fn exported_file(resolver: &Resolvers, from: &Path, package: &Path, spec: &str, conditions: &[String]) -> Option<PathBuf> {
    let map = &*resolver.exports_of(package)?;
    let subpath = format!(".{}", &spec[package_name(spec).len()..]);
    let as_node = is_javascript(from) && !resolver.takes_javascript(from);
    let key = (package.to_path_buf(), subpath, conditions.to_vec(), as_node);
    if let Some(known) = resolver.exported.lock().unwrap().get(&key) {
        return known.clone();
    }
    let subpath = &key.1;
    let file = |entry: &str| {
        let path = crate::workspaces::normalize(&package.join(entry));
        let names = crate::tsconfig_fallback::substituted(path.to_str()?);
        let mut files = names.iter().map(PathBuf::from).chain(names.is_empty().then(|| path.clone()));
        files.find(|file| file.starts_with(package) && file.is_file())
    };
    let named = OnceLock::new();
    let named = || *named.get_or_init(|| targets_of(map, subpath, None, false).iter().any(|(entry, fixed)| !fixed && file(entry).is_some()));
    let found = targets_of(map, subpath, Some(conditions), as_node).iter().find_map(|(entry, fixed)| file(entry).filter(|_| !fixed || named()));
    resolver.exported.lock().unwrap().insert(key, found.clone());
    found
}

/// The directory of the project's own package that an import of `pkg` in
/// `from` is of: where its link in `node_modules` (the directories above
/// `from`, nearest first) leads, a directory under the root and outside
/// `node_modules`; with nothing there for the name, where an install would
/// link it. A link that points at nothing is neither.
fn own_package(resolver: &Resolvers, from: &Path, pkg: &str, node_modules: &[PathBuf]) -> Option<PathBuf> {
    let mut dangling = false;
    for link in node_modules.iter().map(|dir| dir.join(pkg)) {
        match resolver.disk.entry(&link) {
            Entry::Nothing => continue,
            Entry::Directory(real) => {
                let real = real?;
                return (real.starts_with(&resolver.root) && !real.components().any(|c| c.as_os_str() == "node_modules")).then_some(real);
            }
            Entry::NoDirectory => dangling = true,
        }
    }
    if dangling { None } else { resolver.workspaces.linked(from, pkg) }
}

/// An import of the project's own package at `package` whose `exports` entry
/// isn't there because it is output, not built yet, of a TypeScript project
/// that one of `programs` (the importing file's, each with `references`)
/// lists there, directly or through the references of a project it lists:
/// TypeScript takes the source file that output is built from (its "source
/// of project reference redirect"), unless the importing program sets
/// `disableSourceOfProjectReferenceRedirect`. As there, only a declaration
/// file stands for its source: the entry itself, or the one TypeScript looks
/// for beside a JavaScript entry. It lies in the referenced project's
/// `declarationDir`, else its `outDir`, else beside the source, and its path
/// from there is the source's path from `rootDir` (with `composite` and no
/// `rootDir`, from the tsconfig's directory). The source has to be a file
/// the referenced project names. Every entry the conditions of the importing
/// program match is tried in the order `exports` has them: `import` entries
/// or `require` ones by the kind of import (under Node's resolution a
/// CommonJS file's `import` is a `require`, and its `import()` isn't); a
/// program whose module resolution doesn't read `exports` gets the entries
/// the resolver's own conditions match.
fn referenced_source(resolver: &Resolvers, spec: &str, flags: ImportFlags, es_module: bool, package: &Path, programs: &[Arc<TsProgram>]) -> Option<Target> {
    programs.iter().find_map(|program| referenced_entry(resolver, spec, &referencing_conditions(resolver, program, flags, es_module), package, program))
}

/// The conditions `program` reads the `exports` of a package with, for an
/// import of that kind in a CommonJS file or an ES module.
fn referencing_conditions(resolver: &Resolvers, program: &TsProgram, flags: ImportFlags, es_module: bool) -> Vec<String> {
    let variant = resolver.conditions_of(&program.tsconfig);
    let conditions = &variant.as_ref().map_or(&resolver.main, |v| &v.main).options().condition_names;
    let required = |node: bool| flags.require || (node && !es_module && !flags.dynamic);
    let other = resolver.emit_of(program).node_exports().map(|node| if required(node) { "import" } else { "require" });
    conditions.iter().filter(|c| Some(c.as_str()) != other).cloned().collect()
}

/// The source file behind the first `exports` entry of the package at
/// `package` that `spec` names under `conditions` and that is unbuilt
/// output of a project `program` references (`referenced_source`). For a
/// package without `exports`, behind what TypeScript reads for the import
/// (`unexported_declarations`).
fn referenced_entry(resolver: &Resolvers, spec: &str, conditions: &[String], package: &Path, program: &TsProgram) -> Option<Target> {
    // The same from every directory of the program: looked for once.
    let key = (program.tsconfig.clone(), package.to_path_buf(), spec.to_string(), conditions.to_vec());
    if let Some(known) = resolver.disk.referenced.read().unwrap().get(&key) {
        return known.clone();
    }
    let found = referenced_entry_of(resolver, spec, conditions, package, program);
    resolver.disk.referenced.write().unwrap().entry(key).or_insert(found).clone()
}

fn referenced_entry_of(resolver: &Resolvers, spec: &str, conditions: &[String], package: &Path, program: &TsProgram) -> Option<Target> {
    let name = package_name(spec);
    let subpath = format!(".{}", &spec[name.len()..]);
    let declarations: Vec<PathBuf> = match resolver.exports_of(package) {
        Some(map) => entries_of(&map, &subpath, conditions).iter().filter_map(|entry| declaration_of(&crate::workspaces::normalize(&package.join(entry)))).collect(),
        None => unexported_declarations(package, &subpath),
    };
    // With preserve_symlinks the import would stay at the link: an npm package.
    let source = built_from(resolver, &declarations, program)?;
    Some(if resolver.preserve_symlinks { Target::Npm(name.to_string()) } else { Target::Local(source) })
}

/// The source file that the first of `declarations` is built from in a
/// project `program` references: one the project names, and that is there.
fn built_from(resolver: &Resolvers, declarations: &[PathBuf], program: &TsProgram) -> Option<PathBuf> {
    declarations.iter().find_map(|declaration| {
        resolver.referenced(program).iter().find_map(|project| {
            let (sources, output) = resolver.output_of(project)?;
            let source = source_of(&sources.join(declaration.strip_prefix(output).ok()?))?;
            project.roots.contains(&source).then_some(source)
        })
    })
}

/// The source file behind a relative import of `file`, a name that isn't
/// there, when it is unbuilt output of a project `program` references:
/// TypeScript redirects a file it comes to by a relative path like one it
/// comes to through a package. The declaration is the file itself, the one
/// beside a JavaScript file, or for a name without an extension `name.d.ts`
/// and `name/index.d.ts`: not those where the name has to be `full`, in an
/// ES module under Node's resolution.
fn referenced_file(resolver: &Resolvers, file: &Path, full: bool, program: &TsProgram) -> Option<Target> {
    let declarations = match (declaration_of(file), file.to_str()) {
        (Some(declaration), _) => vec![declaration],
        (None, Some(name)) if !full => vec![PathBuf::from(format!("{name}.d.ts")), file.join("index.d.ts")],
        _ => vec![],
    };
    built_from(resolver, &declarations, program).map(Target::Local)
}

/// The declaration files TypeScript looks for where an import names
/// `subpath` (`.`, `./dist/util`) of the package without `exports` at
/// `package`: for the package itself what `typings`, `types` or else `main`
/// names (`index` with none of them), for a subpath the file of that name.
/// A declaration file is itself, a JavaScript file has one beside it, and
/// a name without an extension is `name.d.ts` or `name/index.d.ts`.
fn unexported_declarations(package: &Path, subpath: &str) -> Vec<PathBuf> {
    let entry = match subpath.strip_prefix("./") {
        Some(file) => file.to_string(),
        None => {
            let json = std::fs::read(package.join("package.json")).ok().and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok());
            let field = |name: &str| json.as_ref()?.get(name)?.as_str().map(str::to_string);
            ["typings", "types", "main"].iter().find_map(|name| field(name)).unwrap_or_else(|| "index".to_string())
        }
    };
    let path = crate::workspaces::normalize(&package.join(entry));
    if !path.starts_with(package) {
        return vec![];
    }
    match (declaration_of(&path), path.to_str()) {
        (Some(declaration), _) => vec![declaration],
        (None, Some(name)) => vec![PathBuf::from(format!("{name}.d.ts")), path.join("index.d.ts")],
        (None, None) => vec![],
    }
}

/// What `redirected` needs of the project besides a file: the programs
/// that take the source of a referenced project, and what was worked out
/// for the files so far.
struct Redirects<'a> {
    programs: &'a [Arc<TsProgram>],
    /// Each directory that a referenced project writes its declarations
    /// to, with the programs that have such a project, by position: many
    /// programs list the same projects.
    outputs: OnceLock<Vec<(&'a Path, Vec<usize>)>>,
    /// Package directory → the programs with a referenced project that
    /// writes its declarations there, by position.
    into: Mutex<HashMap<(PathBuf, bool), Writers>>,
    /// What a program takes an import to, by `RedirectKey`.
    targets: Mutex<HashMap<RedirectKey, Option<Target>>>,
}

/// An import of a package of the project's own as one program reads it:
/// the package's directory, the import, the conditions, and the program's
/// position. A relative import: the file it names, no import, and `full`
/// as the one condition when the name has to be the whole file name.
type RedirectKey = (PathBuf, String, Vec<String>, usize);

/// Programs by position: those with a referenced project that writes
/// somewhere.
type Writers = Arc<Vec<usize>>;

impl Redirects<'_> {
    /// The programs that have a referenced project with output in `package`;
    /// `inside`, with output that the directory `package` lies in.
    fn writing(&self, resolver: &Resolvers, package: &Path, inside: bool) -> Writers {
        let key = (package.to_path_buf(), inside);
        if let Some(known) = self.into.lock().unwrap().get(&key) {
            return known.clone();
        }
        let outputs = self.outputs.get_or_init(|| {
            let mut outputs: Vec<(&Path, Vec<usize>)> = vec![];
            let mut known: HashMap<&Path, usize> = HashMap::new();
            for (at, program) in self.programs.iter().enumerate() {
                for (_, output) in resolver.referenced(program).iter().filter_map(|project| resolver.output_of(project)) {
                    let slot = *known.entry(output).or_insert_with(|| {
                        outputs.push((output, vec![]));
                        outputs.len() - 1
                    });
                    if outputs[slot].1.last() != Some(&at) {
                        outputs[slot].1.push(at);
                    }
                }
            }
            outputs
        });
        let writes = |output: &Path| crate::tsconfig_fallback::is_under(package, output) || (!inside && crate::tsconfig_fallback::is_under(output, package));
        let mut found: Vec<usize> = outputs.iter().filter(|(output, _)| writes(output)).flat_map(|(_, programs)| programs.iter().copied()).collect();
        found.sort_unstable();
        found.dedup();
        self.into.lock().unwrap().entry(key).or_insert(Arc::new(found)).clone()
    }

    fn target(&self, resolver: &Resolvers, key: RedirectKey) -> Option<Target> {
        if let Some(known) = self.targets.lock().unwrap().get(&key) {
            return known.clone();
        }
        let program = &self.programs[key.3];
        let found = if key.1.is_empty() { referenced_file(resolver, &key.0, !key.2.is_empty(), program) } else { referenced_entry(resolver, &key.1, &key.2, &key.0, program) };
        self.targets.lock().unwrap().entry(key).or_insert(found).clone()
    }
}

/// The imports of `f` that failed and name a package of the project's own:
/// each by position, with the package's directory. They are the ones a
/// program's `references` can take to a source file. The package `f` is a
/// file of is one of them under its own name, when it has `exports`
/// (Node's self-reference, which needs no link). So is a relative import
/// that failed, with the file it names in place of a package: a program
/// redirects that one too when the file is output of a referenced project.
fn redirectable(resolver: &Resolvers, own: &mut OwnPackages, f: &ScannedFile) -> Vec<(usize, PathBuf)> {
    let mut found = vec![];
    let (js, Some(dir)) = (is_javascript(&f.path), f.path.parent()) else { return found };
    if own.dir != dir {
        *own = OwnPackages { dir: dir.to_path_buf(), packages: Default::default() };
    }
    for (j, imp) in f.imports.iter().enumerate() {
        let spec = &*imp.specifier;
        if !(imp.target == Target::Unresolved || imp.flags.ambient) || !followed(imp.flags, js) {
            continue;
        }
        if spec.starts_with('.') {
            if !spec.contains(['?', '#']) {
                found.push((j, crate::workspaces::normalize(&dir.join(spec))));
            }
            continue;
        }
        if !is_bare(spec) || spec.starts_with('#') || resolver.is_builtin(spec) || resolver.aliases.rewrite(spec).is_some() {
            continue;
        }
        let pkg = package_name(spec);
        if !own.packages.contains_key(pkg) {
            let package = resolver.workspaces.own(&f.path, pkg).or_else(|| own_package(resolver, &f.path, pkg, &resolver.node_modules_from(dir)));
            own.packages.insert(pkg.to_string(), package);
        }
        found.extend(own.packages[pkg].clone().map(|package| (j, package)));
    }
    found
}

/// What `redirectable` asked for the files of one directory: each package
/// they import by name, with its directory when it is one of the project's
/// own (their own package or `own_package`, the same for every file of a
/// directory).
#[derive(Default)]
struct OwnPackages {
    dir: PathBuf,
    packages: rustc_hash::FxHashMap<String, Option<PathBuf>>,
}

/// The directory that a referenced project has to write into for `imp`,
/// one of `redirectable` with its package or file, to be redirected: the
/// package's, or the one a relative import's file is in, which then has to
/// lie inside the project's output (true).
fn written_for<'p>(imp: &Import, package: &'p Path) -> Option<(&'p Path, bool)> {
    if imp.specifier.starts_with('.') { package.parent().map(|dir| (dir, true)) } else { Some((package, false)) }
}

/// The imports of `f` among `pending` (`redirectable`) that a program with
/// `references` takes to the source of a referenced project's unbuilt
/// output, where the program holds `f` (`holds`, by the program's
/// position): its tsconfig names the file, or a file it holds imports it.
/// TypeScript reads such a file with the options of the referenced project
/// that names it, and maps the output through the references of the
/// program: so the conditions are those of the file's own tsconfigs (the
/// program's, for a file none names).
fn redirected(resolver: &Resolvers, redirects: &Redirects, f: &ScannedFile, pending: &[(usize, PathBuf)], holds: impl Fn(usize) -> bool) -> Vec<(usize, Target)> {
    let mut answers = vec![];
    let mut own = None;
    let mut es_module = None;
    for (j, package) in pending {
        let imp = &f.imports[*j];
        let file = imp.specifier.starts_with('.');
        let Some((written, inside)) = written_for(imp, package) else { continue };
        let programs = redirects.writing(resolver, written, inside);
        let found = programs.iter().filter(|&&at| holds(at)).find_map(|&at| {
            let own = own.get_or_insert_with(|| resolver.programs_of(&f.path));
            let options = if own.is_empty() { std::slice::from_ref(&redirects.programs[at]) } else { &own[..] };
            let node = options.iter().any(|p| resolver.emit_of(p).node_exports() == Some(true));
            let es_module = node && *es_module.get_or_insert_with(|| is_es_module(resolver, &f.path));
            if file {
                // Under Node's resolution an `import` in an ES module, and an `import()` anywhere, names the file in full.
                let full = node && !imp.flags.require && (es_module || imp.flags.dynamic);
                return redirects.target(resolver, (package.clone(), String::new(), if full { vec!["full".to_string()] } else { vec![] }, at));
            }
            options.iter().find_map(|p| redirects.target(resolver, (package.clone(), imp.specifier.to_string(), referencing_conditions(resolver, p, imp.flags, es_module), at)))
        });
        answers.extend(found.map(|target| (*j, target)));
    }
    answers
}

/// The files that a package.json `exports` or `imports` map names for
/// `subpath` (`.`, `./feature`, `#internal`) under `conditions`, in the
/// map's order: each a path in the package (`./lib/index.js`).
fn entries_of(map: &serde_json::Value, subpath: &str, conditions: &[String]) -> Vec<String> {
    targets_of(map, subpath, Some(conditions), false).into_iter().map(|(path, _)| path).collect()
}

/// `entries_of`, under every condition when `conditions` is `None`, each
/// with whether it is a pattern's target that doesn't use the `*`: one file
/// for every name the pattern matches. `as_node` reads a list of targets as
/// Node does: only the first that names anything, and none past a `null`.
fn targets_of(map: &serde_json::Value, subpath: &str, conditions: Option<&[String]>, as_node: bool) -> Vec<(String, bool)> {
    use serde_json::Value;
    fn collect(target: &Value, star: Option<&str>, conditions: Option<&[String]>, as_node: bool, out: &mut Vec<(String, bool)>) {
        match target {
            Value::String(path) if path.starts_with("./") => out.push(match star {
                Some(star) => (path.replace('*', star), !path.contains('*')),
                None => (path.clone(), false),
            }),
            Value::Array(targets) if as_node => {
                let before = out.len();
                for t in targets.iter().take_while(|t| !t.is_null()) {
                    collect(t, star, conditions, as_node, out);
                    if out.len() > before {
                        break;
                    }
                }
            }
            Value::Array(targets) => targets.iter().for_each(|t| collect(t, star, conditions, as_node, out)),
            Value::Object(by_condition) => {
                for (condition, target) in by_condition {
                    if condition == "default" || conditions.is_none_or(|c| c.contains(condition)) {
                        collect(target, star, conditions, as_node, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = vec![];
    if let Some((target, star)) = entry_of(map, subpath) {
        collect(target, star, conditions, as_node, &mut out);
    }
    out
}

/// What a package.json `exports` or `imports` map has for `subpath`, and
/// what the `*` of the pattern stands for when a pattern has it.
fn entry_of<'m, 's>(map: &'m serde_json::Value, subpath: &'s str) -> Option<(&'m serde_json::Value, Option<&'s str>)> {
    let subpaths = map.as_object().filter(|o| o.keys().any(|k| k.starts_with(['.', '#'])));
    let Some(subpaths) = subpaths else {
        // `exports` without subpaths is the package itself.
        return (subpath == ".").then_some((map, None));
    };
    if let Some(target) = subpaths.get(subpath) {
        return Some((target, None));
    }
    // A pattern: one `*`; the longest part before it wins.
    let patterns = subpaths.iter().filter_map(|(key, target)| {
        let (before, after) = key.split_once('*')?;
        let star = subpath.strip_prefix(before)?.strip_suffix(after)?;
        (!star.is_empty()).then_some((before.len(), star, target))
    });
    patterns.max_by_key(|(before, _, _)| *before).map(|(_, star, target)| (target, Some(star)))
}

/// A package import that failed in a JavaScript file that no tsconfig takes
/// in, with Node's `module-sync` condition as well: Node matches it for
/// `import` and for `require` (22.12 on), and only Node reads such a file.
/// TypeScript has no such condition, so a file it reads keeps its answer.
/// Not with an explicit `condition_names`, which is used as written.
fn resolve_module_sync(resolver: &Resolvers, from: &Path, spec: &str) -> Option<Target> {
    if !resolver.use_custom_conditions || !is_javascript(from) || resolver.takes_javascript(from) {
        return None;
    }
    let with = resolver.module_sync.get_or_init(|| {
        let mut condition_names = vec!["module-sync".to_string()];
        condition_names.extend(resolver.main.options().condition_names.iter().cloned());
        resolver.main.clone_with_options(ResolveOptions { condition_names, ..resolver.main.options().clone() })
    });
    Some(classify(with.resolve_file(from, spec).ok()?.path(), spec))
}

/// A subpath with a `?` or `#` in it that the `exports` of an installed
/// package have as it is written (`"./queried?q=1"`): Node matches the
/// subpath as it stands, where the resolver takes a query or fragment off
/// first, as bundlers do. Only an exact key, whose file is there.
fn resolve_as_written(resolver: &Resolvers, from: &Path, spec: &str, conditions: &[String]) -> Option<Target> {
    if !spec.contains(['?', '#']) {
        return None;
    }
    let pkg = package_name(spec);
    let installed = resolver.node_modules_from(from.parent()?).iter().map(|modules| modules.join(pkg)).find(|dir| dir.is_dir())?;
    let package = dunce::canonicalize(&installed).ok()?;
    resolver.exports_of(&package)?.as_object()?.get(&format!(".{}", &spec[pkg.len()..]))?;
    Some(classify(&exported_file(resolver, from, &package, spec, conditions)?, spec))
}

/// An import of a package installed in a `node_modules` above `from`, not
/// one of the project's own, which failed where its `exports` have a list
/// of targets (`"types": ["./x.d.ts", "./generic.d.ts"]`): the resolver, as
/// Node, takes the first target of a list, there or not; TypeScript tries
/// each in turn and takes the first whose file is there. The entry is read
/// as for a package of the project's own (`exported_file`), under
/// `conditions`. An entry without a list is left as the resolver found it.
fn resolve_listed(resolver: &Resolvers, from: &Path, spec: &str, conditions: &[String]) -> Option<Target> {
    fn has_list(target: &serde_json::Value) -> bool {
        target.is_array() || target.as_object().is_some_and(|by_condition| by_condition.values().any(has_list))
    }
    let pkg = package_name(spec);
    let Entry::Directory(Some(package)) = resolver.disk.entry(&resolver.installed_dir(from, pkg)?) else { return None };
    let map = resolver.exports_of(&package)?;
    entry_of(&map, &format!(".{}", &spec[pkg.len()..])).filter(|(target, _)| has_list(target))?;
    Some(classify(&exported_file(resolver, from, &package, spec, conditions)?, spec))
}

/// A workspace package of this project (linked into node_modules, its real
/// directory under the root and outside node_modules) that has no `exports`
/// and whose `main` points at build output that doesn't exist yet, as in a
/// fresh clone of a monorepo: the import resolves as Node resolves it, to
/// the package's index file, or to the subpath as a file in it. A package
/// with `exports` resolves through them only: an entry that isn't built and
/// a subpath that isn't exported stay unresolved here, whatever file of
/// that name lies in the package. Installed packages are never resolved
/// this way.
///
/// Before an install there is no link at all: the import then resolves as it
/// would through the link the project's package manager makes.
fn resolve_unbuilt_workspace(resolver: &Resolvers, from: &Path, spec: &str, fallback: Option<&Fallback>) -> Option<Target> {
    let pkg = package_name(spec);
    let sub = spec[pkg.len()..].trim_start_matches('/');
    let Some(linked) = resolver.installed_dir(from, pkg) else {
        // A link that points at nothing is an install's, to a directory a
        // build makes: the import fails until then, and stays reported.
        let dangling = resolver.has_entry(from, pkg);
        return if dangling { None } else { resolve_unlinked_workspace(resolver, from, spec, fallback) };
    };
    let Entry::Directory(Some(real)) = resolver.disk.entry(&linked) else { return None };
    if !real.starts_with(&resolver.root) || real.components().any(|c| c.as_os_str() == "node_modules") {
        return None;
    }
    if resolver.exports_of(&real).is_some() {
        let variant = resolver.variant(from);
        let file = exported_file(resolver, from, &real, spec, &variant.as_ref().map_or(&resolver.main, |v| &v.main).options().condition_names)?;
        return Some(if resolver.preserve_symlinks { Target::Npm(pkg.to_string()) } else { Target::Local(file) });
    }
    // With preserve_symlinks the link is kept, as it is for a built package.
    let base = if resolver.preserve_symlinks { linked } else { real };
    let res = resolver.plain.resolve_file(from, &source_request(&base, sub)).ok()?;
    Some(classify(res.path(), spec))
}

/// The path request for `sub` in the package at `base` (the package itself
/// when empty), which resolves without the package's `exports`.
fn source_request(base: &Path, sub: &str) -> String {
    // The package itself is a directory request (a trailing separator), so a
    // sibling file named like it (packages/lib.ts) can't match first. The
    // separator is `/` on every platform: the resolver knows a directory
    // request by that one alone, and after a `\` on Windows it reads the
    // directory without its package.json (no `main`, no `types`).
    if sub.is_empty() {
        format!("{}/", base.display())
    } else {
        base.join(sub).to_string_lossy().into_owned()
    }
}

/// A workspace package that isn't linked into any node_modules yet (nothing
/// is installed): resolved as through the link an install would make. An
/// import from the package's own directory resolves through its `exports`
/// like one through the link (a package can import itself by name), with the
/// importer's conditions, and through those only; a package without
/// `exports` as a linked one, by its index file or the subpath in it. The
/// conditions include the `customConditions` of a tsconfig that failed to
/// load (`fallback`) and governs the importer: its `extends` names a
/// workspace package, which an install links too.
///
/// A package that no install links into itself still imports itself by name
/// when it has `exports` (Node's self-reference): through those only, never
/// into its sources.
fn resolve_unlinked_workspace(resolver: &Resolvers, from: &Path, spec: &str, fallback: Option<&Fallback>) -> Option<Target> {
    let variant = match fallback {
        Some(f) if resolver.use_custom_conditions && f.governs(from) => resolver.variant_of(&f.tsconfig),
        _ => resolver.variant(from),
    };
    resolve_unlinked(resolver, from, spec, variant.as_deref())
}

/// `resolve_unlinked_workspace` with the conditions of `variant`, when the
/// importer has a tsconfig's `customConditions`.
fn resolve_unlinked(resolver: &Resolvers, from: &Path, spec: &str, variant: Option<&Variant>) -> Option<Target> {
    let pkg = package_name(spec);
    let (dir, own, further_up) = match resolver.workspaces.link(from, pkg) {
        Some((dir, further_up)) => (dir, false, further_up),
        None => (resolver.workspaces.own(from, pkg)?, true, false),
    };
    let (main, without) = variant.map_or((&resolver.main, &resolver.without_condition), |v| (&v.main, &v.without_condition));
    let through_exports = std::iter::once(main).chain(without).find_map(|r| r.resolve(&dir, spec).ok());
    let found = match through_exports {
        Some(res) => Some(res.into_path_buf()),
        None => exported_file(resolver, from, &dir, spec, &main.options().condition_names),
    };
    let res = match found {
        Some(path) => path,
        None if own => return None,
        // A package with `exports` is what they name. One without, found
        // past a nearer link to a directory that isn't there: an ES module
        // under Node's resolution imports a file of it by its full name
        // only, no directory, no added extension.
        None if resolver.exports_of(&dir).is_some() || (further_up && spec.len() > pkg.len() && is_es_module(resolver, from) && node_resolution(resolver, from)) => return None,
        None => resolver.plain.resolve_file(from, &source_request(&dir, spec[pkg.len()..].trim_start_matches('/'))).ok()?.into_path_buf(),
    };
    // With preserve_symlinks the import would stay at the link: an npm package.
    Some(if resolver.preserve_symlinks && !own { Target::Npm(pkg.to_string()) } else { classify(&res, spec) })
}

/// The failed imports of `f`, by position, that resolve with the
/// `customConditions` of a TypeScript program that has `f` without its
/// tsconfig naming it: TypeScript compiles what the named files import with
/// the same options. A file that no program reaches keeps Node's conditions,
/// and its import of an unbuilt entry stays unresolved.
fn conditioned(resolver: &Resolvers, reached: &Reached, elsewhere: &Holding, f: &ScannedFile) -> Vec<(usize, Target)> {
    let mut answers = vec![];
    let mut variants = None;
    for (j, imp) in f.imports.iter().enumerate() {
        if !(imp.target == Target::Unresolved || imp.flags.ambient) || !is_bare(&imp.specifier) {
            continue;
        }
        // Not the conditions of the file's own tsconfig again: with those it failed.
        let variants = variants.get_or_insert_with(|| {
            let own = resolver.variant(&f.path);
            let mut reaching = resolver.conditions_reaching(reached, elsewhere, &f.path);
            reaching.retain(|v| own.as_ref().is_none_or(|own| !Arc::ptr_eq(own, v)));
            reaching
        });
        if let Some(t) = variants.iter().find_map(|v| there(resolver, &imp.specifier, resolve_conditioned(resolver, &f.path, &imp.specifier, v)?)) {
            answers.push((j, t));
        }
    }
    answers
}

/// A bare import that failed, with the conditions of `variant`: through
/// `exports` or `imports` as installed, else through the `exports` of a
/// workspace package that nothing links yet.
fn resolve_conditioned(resolver: &Resolvers, from: &Path, spec: &str, variant: &Variant) -> Option<Target> {
    let internal = spec.starts_with('#');
    let pkg = package_name(spec);
    // Nothing changes with other conditions unless the package is there, or
    // is a workspace package that an install links.
    if !internal && !resolver.conditions_matter(from, pkg) && resolver.workspaces.link(from, pkg).is_none() {
        return None;
    }
    let installed = resolver.has_entry(from, pkg);
    let resolvers = || std::iter::once(&variant.main).chain(&variant.without_condition);
    if let Some(res) = resolvers().find_map(|r| r.resolve_file(from, spec).ok()) {
        return Some(classify(res.path(), spec));
    }
    if internal {
        // An entry that names a package: that package, with these conditions.
        let named = imported_package(resolver, from, spec, &variant.main.options().condition_names)?;
        return resolve_conditioned(resolver, from, &named, variant);
    }
    // Installed or linked: what is there decides, a link that points at
    // nothing too. A linked package of the project's own is its `exports`
    // entry that is there, as before an install.
    if installed {
        let file = exported_file(resolver, from, &own_package(resolver, from, pkg, &resolver.node_modules_from(from.parent()?))?, spec, &variant.main.options().condition_names)?;
        return Some(if resolver.preserve_symlinks { Target::Npm(pkg.to_string()) } else { Target::Local(file) });
    }
    resolve_unlinked(resolver, from, spec, Some(variant))
}

/// A package import with the conditions of another tsconfig that names the
/// importing file: through `node_modules`, or through the link an install
/// would make for a workspace package, and through `exports` or `imports`
/// only (never into the sources of an unbuilt package).
fn resolve_with_conditions(resolver: &Resolvers, from: &Path, spec: &str, conditions: &Variant) -> Option<Target> {
    let resolvers = || std::iter::once(&conditions.main).chain(&conditions.without_condition);
    if let Some(res) = resolvers().find_map(|r| r.resolve_file(from, spec).ok()) {
        return Some(classify(res.path(), spec));
    }
    let pkg = package_name(spec);
    // Once something is in node_modules for the package, that decides: also
    // a link that points at nothing, which fails until its directory is made.
    if resolver.has_entry(from, pkg) {
        return None;
    }
    let (dir, _) = resolver.workspaces.link(from, pkg)?;
    let res = resolvers().find_map(|r| r.resolve(&dir, spec).ok())?;
    Some(if resolver.preserve_symlinks { Target::Npm(pkg.to_string()) } else { classify(res.path(), spec) })
}

/// Whether a tsconfig that names the file sets Node's module resolution
/// (`node16`, `nodenext`).
fn node_resolution(resolver: &Resolvers, file: &Path) -> bool {
    resolver.programs_of(file).iter().any(|program| {
        resolver.emit_of(program).node_exports() == Some(true)
    })
}

/// What a declaration file of an installed package brings into view.
#[derive(Default)]
struct Declarations {
    /// The modules it declares (`declare module "name"`).
    names: Vec<Arc<str>>,
    /// Its `/// <reference path|types>` directives, as written.
    references: Vec<Arc<str>>,
}

/// The modules declared by `declare module "name" { … }`, which TypeScript
/// resolves an import to when nothing else does. A declaration counts when
/// it's in a scanned file, or in a declaration file of an installed package
/// that a scanned file reaches through `/// <reference types|path>`
/// directives, and when TypeScript has that scanned file in the importing
/// file's program: a tsconfig that names the importing file in its `files`
/// and `include` names that file too, or reaches it from the files it names
/// (`Reached`). A program's `compilerOptions.types` add their own (`Types`).
#[derive(Default)]
struct Ambient {
    exact: HashMap<Arc<str>, Vec<Declared>>,
    /// `prefix*suffix` declarations with a prefix (`virtual:*`), longest
    /// prefix first. A pattern without one (`*.svg`, `*?raw`) describes a
    /// kind of file rather than a module, and is no evidence that the file an
    /// import names exists, so those are left out.
    patterns: Vec<(Arc<str>, usize, Declared)>,
    /// The packages that any package.json of the project declares, once a
    /// pattern is asked about one.
    packages: OnceLock<HashSet<String>>,
}

/// What a file's imports resolve to through declarations, by position:
/// `None` puts an import back to unresolved.
type Answers = Vec<(usize, Option<Target>)>;

/// Where a module is declared: what an import of it resolves to, and the
/// scanned file that declares it or references the package that does.
struct Declared {
    target: Target,
    by: PathBuf,
    /// Declared by a pattern (`declare module "virtual:*"`).
    pattern: bool,
}

impl Ambient {
    /// From the files in their sorted order, so that of the declarations an
    /// importing file can see, the first file's is taken; one in the project
    /// comes before one in a package.
    fn collect(files: &[ScannedFile], resolver: &Resolvers) -> Ambient {
        let mut a = Ambient::default();
        for f in files {
            for (name, _) in f.raw.iter().filter(|(_, flags)| flags.declares) {
                a.add(name, Declared { target: Target::Local(f.path.clone()), by: f.path.clone(), pattern: name.contains('*') });
            }
        }
        for f in files {
            let mut seen: Vec<PathBuf> = vec![];
            for imp in f.imports.iter().filter(|i| i.flags.triple_slash && !i.flags.amd && matches!(i.target, Target::Npm(_))) {
                a.add_package_file(resolver, &f.path, &f.path, &imp.specifier, &mut seen);
            }
        }
        a.sort();
        a
    }

    fn sort(&mut self) {
        self.patterns.sort_by_key(|(_, star, _)| std::cmp::Reverse(*star));
    }

    fn add(&mut self, name: &Arc<str>, d: Declared) {
        let mut stars = name.match_indices('*').map(|(i, _)| i);
        match (stars.next(), stars.next()) {
            (None, _) => self.exact.entry(name.clone()).or_default().push(d),
            // TypeScript takes one `*` as a wildcard; a name with more is no pattern.
            (Some(star), None) if star > 0 => self.patterns.push((name.clone(), star, d)),
            _ => {}
        }
    }

    /// The declarations of the package file that `spec`, a reference
    /// directive in `from`, names, and of the files it references in turn.
    /// `by` is the scanned file the references start from.
    fn add_package_file(&mut self, resolver: &Resolvers, by: &Path, from: &Path, spec: &str, seen: &mut Vec<PathBuf>) {
        let Ok(res) = resolver.resolve_file(from, spec) else { return };
        let path = res.path();
        if !is_declaration(path) || seen.len() >= 256 || seen.iter().any(|p| p == path) {
            return;
        }
        seen.push(path.to_path_buf());
        let Some(pkg) = package_from_path(path) else { return };
        let decls = resolver.declarations_of(path);
        // `@types/foo` stands for `foo`, as for a types-only package.
        let pkg = match pkg.strip_prefix("@types/") {
            Some(t) if t.contains("__") => format!("@{}", t.replacen("__", "/", 1)),
            Some(t) => t.to_string(),
            None => pkg,
        };
        for name in &decls.names {
            self.add(name, Declared { target: Target::Npm(pkg.clone()), by: by.to_path_buf(), pattern: name.contains('*') });
        }
        for r in &decls.references {
            self.add_package_file(resolver, by, path, r, seen);
        }
    }

    /// The declarations of `path`, a declaration file of the project that
    /// isn't scanned, and of what it references: package files, and other
    /// files of the project that aren't scanned. A scanned file it
    /// references goes to `local`, for the program to start from.
    fn add_project_file(&mut self, resolver: &Resolvers, path: &Path, scanned: &Reached, local: &mut Vec<PathBuf>, seen: &mut Vec<PathBuf>) {
        if seen.len() >= 256 || seen.iter().any(|p| p == path) {
            return;
        }
        seen.push(path.to_path_buf());
        let decls = resolver.declarations_of(path);
        for name in &decls.names {
            self.add(name, Declared { target: Target::Local(path.to_path_buf()), by: path.to_path_buf(), pattern: name.contains('*') });
        }
        for r in &decls.references {
            match resolve(resolver, path, r, None) {
                Some(Target::Local(p)) if scanned.position(&p).is_some() => local.push(p),
                Some(Target::Local(p)) if is_declaration(&p) => self.add_project_file(resolver, &p, scanned, local, seen),
                Some(Target::Npm(_)) => self.add_package_file(resolver, path, path, r, seen),
                _ => {}
            }
        }
    }

    /// The declarations of `spec`: exact names, then patterns.
    fn of<'a>(&'a self, spec: &'a str) -> impl Iterator<Item = &'a Declared> {
        let exact = self.exact.get(spec).into_iter().flatten();
        let patterns = self
            .patterns
            .iter()
            .filter(move |(p, star, _)| spec.len() >= p.len() - 1 && spec.starts_with(&p[..*star]) && spec.ends_with(&p[star + 1..]))
            .map(|(_, _, d)| d);
        exact.chain(patterns)
    }

    /// Whether a package.json of the project declares the package `spec` is
    /// of: a pattern (`declare module "pkg/*.mjs"`) then doesn't answer for
    /// it, as it says nothing about a misspelt file.
    fn of_package(&self, resolver: &Resolvers, reached: &Reached, spec: &str) -> bool {
        let packages = || reached.dirs().iter().filter(|dir| crate::tsconfig_fallback::is_under(dir, &resolver.root)).flat_map(|dir| resolver.workspaces.named_in(dir)).collect();
        self.packages.get_or_init(packages).contains(package_name(spec))
    }

    /// What `spec` in `from`, a file of `programs`, resolves to: the first
    /// declaration in a file that one of the programs names, else the first
    /// in a file that one reaches, else one that a program's `types` bring
    /// in. TypeScript merges the declarations of one name; a named file
    /// comes first so that what a program reaches is only worked out when
    /// the answer hangs on it.
    fn lookup(&self, resolver: &Resolvers, reached: &Reached, programs: &[Arc<TsProgram>], from: &Path, spec: &str) -> Option<Target> {
        // A scheme in front of a relative path names a file, which a bundler
        // fails on when it is missing: as written, or as a relative import
        // finds it (an added extension, a directory's index).
        if let Some(path) = scheme_path(spec).filter(|_| !self.exact.contains_key(spec)) {
            let there = from.parent().is_some_and(|dir| dir.join(path).exists()) || resolver.plain.resolve_file(from, path).is_ok();
            if !there {
                return None;
            }
        }
        // A package that a package.json above the file declares and that
        // isn't installed: the install is what the import lacks.
        if resolver.workspaces.names(from, package_name(spec)) && resolver.installed_dir(from, package_name(spec)).is_none() && !resolver.installed_elsewhere(from, package_name(spec)) {
            return None;
        }
        let named = |d: &&Declared| d.by == from || programs.iter().any(|p| p.roots.contains(&d.by));
        let found = self.of(spec).find(named);
        let found = found.or_else(|| self.of(spec).find(|d| programs.iter().any(|p| reached.by(resolver, p, &d.by))));
        let found = found.or_else(|| programs.iter().find_map(|p| resolver.types_of(p, reached).declared.of(spec).next()));
        found.filter(|d| !(d.pattern && self.of_package(resolver, reached, spec))).map(|d| d.target.clone())
    }

    /// The imports of `f`, by position, that the declarations answer
    /// otherwise than `f` has them: the ones nothing else resolved, and the
    /// ones resolved through a declaration that is gone or out of view.
    fn answers(&self, resolver: &Resolvers, reached: &Reached, f: &ScannedFile) -> Answers {
        let mut answers = vec![];
        let (mut programs, mut holding) = (None, None);
        for (j, imp) in f.imports.iter().enumerate() {
            // A relative or absolute specifier names a file, which is there or isn't.
            if !imp.flags.ambient && (imp.target != Target::Unresolved || !is_bare(&imp.specifier)) {
                continue;
            }
            // In no program that names it, the file's own declaration still
            // answers: whatever program has the file has that.
            let programs = programs.get_or_insert_with(|| resolver.programs_of(&f.path));
            let found = self.lookup(resolver, reached, programs, &f.path, &imp.specifier);
            // Then the programs above that have the file without naming it,
            // for a name the project declares: only then are they walked.
            let found = found.or_else(|| {
                self.of(&imp.specifier).next()?;
                let holding = holding.get_or_insert_with(|| resolver.programs_reaching(reached, &f.path));
                self.lookup(resolver, reached, holding, &f.path, &imp.specifier)
            });
            if found.is_some() != imp.flags.ambient || found.as_ref().is_some_and(|t| *t != imp.target) {
                answers.push((j, found));
            }
        }
        answers
    }
}

/// The relative path behind a scheme (`./logo.png` of `url:./logo.png`,
/// `../a.css` of `bundle-text:../a.css?x`), which names one file. A pattern
/// declaration (`declare module "url:*"`) says what such an import gives,
/// not that the file exists. `None` for a glob, which names no one file.
fn scheme_path(spec: &str) -> Option<&str> {
    let at = spec.find(":./").or_else(|| spec.find(":../"))?;
    let path = spec[at + 1..].split(['?', '#']).next()?;
    (!path.contains(['*', '{'])).then_some(path)
}

/// Whether TypeScript reads the file an import of this kind names. It
/// follows `require` in JavaScript only, and none of the kinds it doesn't
/// know.
fn followed(fl: ImportFlags, javascript: bool) -> bool {
    !(fl.amd || fl.resource || fl.builtin_call || fl.exotic != 0 || (fl.require && !javascript))
}

/// The files a TypeScript program holds, a flag for each: `roots`,
/// and what those reach through imports of the kinds TypeScript reads.
/// `target` says where the program takes an import (`None`: nowhere), and
/// `admits` whether one file brings in another that it imports.
fn held<'t>(
    files: &[&'t ScannedFile],
    position: impl Fn(&Path) -> Option<usize>,
    roots: impl Iterator<Item = usize>,
    target: impl Fn(&'t Import) -> Option<&'t Target>,
    admits: impl Fn(&Path, usize) -> bool,
) -> Vec<bool> {
    let mut inside = vec![false; files.len()];
    let mut queue: Vec<usize> = roots.filter(|&i| !std::mem::replace(&mut inside[i], true)).collect();
    while let Some(i) = queue.pop() {
        let f = files[i];
        let js = is_javascript(&f.path);
        for imp in f.imports.iter().filter(|imp| followed(imp.flags, js)) {
            if let Some(Target::Local(p)) = target(imp)
                && let Some(j) = position(p)
                && !inside[j]
                && admits(&f.path, j)
            {
                inside[j] = true;
                queue.push(j);
            }
        }
    }
    inside
}

/// The tsconfigs of the whole project that set `paths`, `baseUrl` or
/// `moduleSuffixes`, as the TypeScript programs they describe. A program
/// holds the files its tsconfig names and the files those reach through
/// imports, and resolves the imports of each with its own options: so an
/// import that failed with the tsconfigs above its file is tried with every
/// program that holds the file, wherever its tsconfig is. Tsconfigs with the
/// same options are taken together (`Group`).
struct Programs<'a> {
    /// The scanned files, then the ones they reach that aren't (`unscanned`).
    files: Vec<&'a ScannedFile>,
    /// The paths of the scanned ones.
    paths: Vec<&'a Path>,
    index: HashMap<&'a Path, usize>,
    /// The tsconfigs that another extends: with neither `files` nor
    /// `include` such a one is options for the others, and names no file.
    extended: HashSet<PathBuf>,
    resolver: &'a Resolvers,
}

/// The tsconfigs with one set of options, all with Node's module resolution
/// or none (`Resolvers::node_names`).
struct Group<'a> {
    projects: Vec<Arc<Project>>,
    /// The projects they reference, at any depth.
    referenced: Vec<Arc<Project>>,
    /// What the options resolve the project's specifiers to, where to anything.
    targets: HashMap<&'a str, Target>,
    /// Those among them that the options don't name in full, when their
    /// module resolution is Node's (`resolve_in_full`): none otherwise.
    partly: HashSet<&'a str>,
}

/// An import that a tsconfig's `paths` and `baseUrl` are for: not relative.
fn by_name(imp: &Import) -> bool {
    crate::tsconfig_fallback::is_name(&imp.specifier)
}

/// An import for a program to try: not relative, and nothing else resolved
/// it (a declaration comes after the programs).
fn failed(imp: &Import) -> bool {
    (imp.target == Target::Unresolved || imp.flags.ambient) && by_name(imp)
}

/// Whether a program has the file as TypeScript or JavaScript source.
fn in_program(p: &Path, allow_js: bool) -> bool {
    match p.extension().and_then(|e| e.to_str()) {
        Some("ts" | "tsx" | "mts" | "cts") => true,
        Some("js" | "jsx" | "mjs" | "cjs") => allow_js,
        _ => false,
    }
}

/// A component, which the framework's own checker (`vue-tsc`,
/// `svelte-check`) compiles with the program whose files name or import it.
fn is_component(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "vue" || e == "svelte")
}

/// The TypeScript files that imports lead to and the scan leaves out
/// (generated and git-ignored, or in a folder named `build`), with their
/// imports resolved: a program holds them, and what they import, all the same.
fn unscanned(files: &[ScannedFile], resolver: &Resolvers) -> Vec<ScannedFile> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let scanned: HashSet<&Path> = files.iter().map(|f| f.path.as_path()).collect();
    let mut left_out = |f: &ScannedFile| -> Vec<PathBuf> {
        let local = f.imports.iter().filter_map(|imp| if let Target::Local(p) = &imp.target { Some(p) } else { None });
        local.filter(|p| in_program(p, false) && !is_declaration(p) && !scanned.contains(p.as_path()) && seen.insert((*p).clone())).cloned().collect()
    };
    let mut queue: Vec<PathBuf> = files.iter().flat_map(&mut left_out).collect();
    let mut out: Vec<ScannedFile> = vec![];
    while !queue.is_empty() {
        let mut found: Vec<ScannedFile> = queue.into_par_iter().map(|p| parse_file(p, None, None, &Detect::default()).0).collect();
        found.par_iter_mut().for_each(|f| f.resolve(resolver));
        queue = found.iter().flat_map(&mut left_out).collect();
        out.append(&mut found);
    }
    out
}

impl<'a> Programs<'a> {
    /// The failed imports that the programs resolve, as (file, import,
    /// target), in order: the ones that every program holding the file and
    /// finding a file for the import resolves to the same file. Where two
    /// programs name different files, TypeScript has two answers and the
    /// import stays unresolved.
    fn answers(files: &'a [ScannedFile], tsconfigs: &[PathBuf], resolver: &'a Resolvers) -> Vec<(usize, usize, Target)> {
        if resolver.manual_tsconfig.is_some() {
            return vec![];
        }
        let failing: HashSet<&str> = files.iter().flat_map(|f| &f.imports).filter(|i| failed(i)).map(|i| &*i.specifier).collect();
        if failing.is_empty() {
            return vec![];
        }
        let unscanned = unscanned(files, resolver);
        let scanned = files.len();
        let files: Vec<&ScannedFile> = files.iter().chain(&unscanned).collect();
        // A program takes a name through its own `paths` first: also one
        // that the importer's own tsconfig resolved.
        let asked = |i: &&Import| by_name(i) && (failed(i) || matches!(i.target, Target::Local(_)));
        let specs: HashSet<&str> = files.iter().flat_map(|f| &f.imports).filter(asked).map(|i| &*i.specifier).collect();
        let all = resolver.projects.all(tsconfigs, &|tsconfig: &Path, name: &str| resolver.workspaces.linked(tsconfig, name));
        let mut groups: Vec<Group> = vec![];
        let mut by_options: HashMap<(String, bool), usize> = HashMap::new();
        for p in all.iter().filter(|p| p.resolves()) {
            let at = *by_options.entry((p.options(), resolver.node_names(&p.tsconfig).is_some())).or_insert(groups.len());
            if at == groups.len() {
                groups.push(Group { projects: vec![], referenced: vec![], targets: HashMap::new(), partly: HashSet::new() });
            }
            groups[at].projects.push(p.clone());
        }
        // Few groups resolve any of the failed imports: only those are
        // walked, and asked where the other names lead.
        groups.par_iter_mut().for_each(|g| (g.targets, g.partly) = Programs::targets(resolver, &g.projects[0], &failing));
        groups.retain(|g| !g.targets.is_empty());
        let others: HashSet<&str> = specs.difference(&failing).copied().collect();
        groups.par_iter_mut().for_each(|g| {
            let (targets, partly) = Programs::targets(resolver, &g.projects[0], &others);
            g.targets.extend(targets);
            g.partly.extend(partly);
        });
        let by_path: HashMap<&Path, &Arc<Project>> = all.iter().map(|p| (p.tsconfig.as_path(), p)).collect();
        for g in &mut groups {
            let mut queue: Vec<&Path> = g.projects.iter().flat_map(|p| p.references()).map(PathBuf::as_path).collect();
            let mut seen: HashSet<&Path> = HashSet::new();
            while let Some(path) = queue.pop() {
                if let Some(p) = by_path.get(path).filter(|_| seen.insert(path)) {
                    g.referenced.push((*p).clone());
                    queue.extend(p.references().iter().map(PathBuf::as_path));
                }
            }
        }
        let paths: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
        let index = paths.iter().enumerate().map(|(i, p)| (*p, i)).collect();
        let extended = all.iter().flat_map(|p| p.extends()).map(|base| crate::workspaces::normalize(base)).collect();
        let programs = Programs { files, index, paths: paths[..scanned].to_vec(), extended, resolver };
        let mut found: Vec<(usize, usize, &Target)> = groups.par_iter().flat_map_iter(|g| programs.walk(g)).collect();
        found.sort_by_key(|(i, j, _)| (*i, *j));
        found.dedup();
        // What is left twice has two targets.
        let split: HashSet<(usize, usize)> = found.windows(2).filter(|w| (w[0].0, w[0].1) == (w[1].0, w[1].1)).map(|w| (w[0].0, w[0].1)).collect();
        found.into_iter().filter(|(i, j, t)| **t != Target::Unresolved && !split.contains(&(*i, *j))).map(|(i, j, t)| (i, j, t.clone())).collect()
    }

    /// What the options of `project` resolve each of `specs` to, where they
    /// name a file that is there. Most name none (under `baseUrl` every
    /// specifier is a name), so one is looked for only when each directory
    /// on its way lists what comes next. And, for options with Node's
    /// module resolution, which of them aren't named in full.
    fn targets(resolver: &Resolvers, project: &Project, specs: &HashSet<&'a str>) -> (HashMap<&'a str, Target>, HashSet<&'a str>) {
        // A directory's entries in lower case, and each without its extensions.
        type Entries = (HashSet<String>, HashSet<String>);
        let listed: RefCell<HashMap<PathBuf, Rc<Entries>>> = RefCell::default();
        let entries = |dir: &Path| -> Rc<Entries> {
            if let Some(found) = listed.borrow().get(dir) {
                return found.clone();
            }
            let names: HashSet<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_lowercase()).collect();
            let stems = names.iter().filter_map(|n| n.split('.').next()).map(String::from).collect();
            listed.borrow_mut().entry(dir.to_path_buf()).or_insert(Rc::new((names, stems))).clone()
        };
        let bases = project.bases();
        let possible = |candidate: &str| {
            let Some((base, below)) = bases.iter().find_map(|b| Some((b, Path::new(candidate).strip_prefix(b).ok()?))) else { return true };
            let mut dir = base.to_path_buf();
            let mut below = below.components().peekable();
            while let Some(c) = below.next() {
                match c {
                    // Maybe a link that an install is yet to make.
                    Component::Normal(name) if name == "node_modules" => return true,
                    Component::ParentDir => drop(dir.pop()),
                    Component::Normal(name) => {
                        let name = name.to_string_lossy().to_lowercase();
                        let (names, stems) = &*entries(&dir);
                        // A directory has the name as written; the file at the end may add extensions.
                        if !names.contains(&name) && (below.peek().is_some() || !stems.contains(name.split('.').next().unwrap_or_default())) {
                            return false;
                        }
                        dir.push(c);
                    }
                    _ => {}
                }
            }
            true
        };
        let node = resolver.node_names(&project.tsconfig).is_some();
        let target = |spec: &&'a str| {
            // As TypeScript itself: nothing here stands in for the resolver.
            let requests = project.requests(spec, true);
            let (name, found) = requests.iter().filter(|c| possible(c)).find_map(|c| Some((c, resolve_named(resolver, &project.tsconfig, c)?)))?;
            Some((*spec, there(resolver, spec, classify(found.path(), spec))?, node && !named_in_full(name, found.path())))
        };
        let found: Vec<(&'a str, Target, bool)> = specs.iter().filter_map(target).collect();
        let partly = found.iter().filter(|(_, _, partly)| *partly).map(|(spec, _, _)| *spec).collect();
        (found.into_iter().map(|(spec, target, _)| (spec, target)).collect(), partly)
    }

    /// The failed imports that the group's options resolve in the files its
    /// programs hold: the files their tsconfigs name, and what those import.
    /// A relative import is followed to its file. Any other is followed
    /// only where the group's own `paths` and `baseUrl` take it, which
    /// TypeScript tries first: how else it resolved for the importer's own
    /// tsconfig (another tsconfig's alias, a workspace package's sources
    /// before a build) says nothing about this program. A file that a
    /// referenced project names is that project's, and isn't followed.
    fn walk<'g>(&'g self, group: &'g Group) -> Vec<(usize, usize, &'g Target)> {
        let allow_js = group.projects[0].allow_js();
        let named = |p: &'g Arc<Project>| p.named(&self.paths, !self.extended.contains(&crate::workspaces::normalize(&p.tsconfig)));
        let roots = group.projects.iter().flat_map(named);
        let referenced: OnceLock<Vec<bool>> = OnceLock::new();
        let referenced = |j: usize| {
            referenced.get_or_init(|| {
                let mut referenced = vec![false; self.files.len()];
                group.referenced.iter().flat_map(named).for_each(|i| referenced[i] = true);
                referenced
            })[j]
        };
        let target = |imp: &'g Import| if by_name(imp) { group.targets.get(&*imp.specifier) } else { Some(&imp.target) };
        // The compiler itself reads no component, so what only a component
        // imports is in no program of its own.
        let reads = |from: &Path, to: &Path| is_component(to) || (in_program(to, allow_js) && !is_component(from));
        let inside = held(&self.files, |p| self.index.get(p).copied(), roots, target, |from, j| reads(from, &self.files[j].path) && !referenced(j));
        let mut found = vec![];
        for (i, f) in self.files[..self.paths.len()].iter().enumerate().filter(|(i, _)| inside[*i]) {
            for (j, imp) in f.imports.iter().enumerate().filter(|(_, imp)| failed(imp)) {
                // An ES module takes a name in full (`resolve_in_full`): to
                // this program the import is the package, which is missing.
                let partly = || group.partly.contains(&*imp.specifier) && full_names_only(self.resolver, &f.path, &imp.specifier);
                found.extend(group.targets.get(&*imp.specifier).map(|t| (i, j, if partly() { &Target::Unresolved } else { t })));
            }
        }
        found
    }
}

/// The files each TypeScript program holds beyond the ones its tsconfig
/// names: what those reach through imports and `/// <reference>` directives,
/// as far as they are scanned files, starting also from the project's own
/// files that `compilerOptions.types` and `typeRoots` name. Worked out for a
/// program when a declaration outside its named files is asked about.
struct Reached<'a> {
    files: &'a [ScannedFile],
    index: OnceLock<rustc_hash::FxHashMap<&'a Path, usize>>,
    /// The directories that hold a scanned file, at any depth.
    dirs: OnceLock<Vec<&'a Path>>,
    /// By tsconfig: for each scanned file, whether the program has it.
    programs: Mutex<HashMap<PathBuf, Arc<OnceLock<Vec<bool>>>>>,
    /// For each scanned file, the scanned files its imports resolved to.
    edges: OnceLock<Vec<Vec<u32>>>,
}

fn is_javascript(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "js" | "jsx" | "mjs" | "cjs"))
}

fn is_declaration(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| [".d.ts", ".d.mts", ".d.cts"].iter().any(|e| n.ends_with(e)))
}

impl<'a> Reached<'a> {
    fn new(files: &'a [ScannedFile]) -> Self {
        Reached { files, index: OnceLock::new(), dirs: OnceLock::new(), programs: Mutex::default(), edges: OnceLock::new() }
    }

    fn dirs(&self) -> &[&'a Path] {
        self.dirs.get_or_init(|| {
            let mut seen: std::collections::HashSet<&Path> = Default::default();
            let mut dirs = vec![];
            for f in self.files {
                // Up to the first directory another file led to already.
                dirs.extend(f.path.ancestors().skip(1).take_while(|d| seen.insert(d)));
            }
            dirs
        })
    }

    fn position(&self, path: &Path) -> Option<usize> {
        self.index.get_or_init(|| self.files.iter().enumerate().map(|(i, f)| (f.path.as_path(), i)).collect()).get(path).copied()
    }

    /// Whether `program` has the scanned file `path`.
    fn by(&self, resolver: &Resolvers, program: &TsProgram, path: &Path) -> bool {
        let Some(i) = self.position(path) else { return false };
        self.held(resolver, program).get().is_some_and(|inside| inside[i])
    }

    /// For each scanned file, whether `program` has it: worked out once.
    fn held(&self, resolver: &Resolvers, program: &TsProgram) -> Arc<OnceLock<Vec<bool>>> {
        let cell = {
            let mut programs = self.programs.lock().unwrap();
            match programs.get(&program.tsconfig) {
                Some(cell) => cell.clone(),
                None => programs.entry(program.tsconfig.clone()).or_default().clone(),
            }
        };
        cell.get_or_init(|| self.walk(resolver, program));
        cell
    }

    /// The scanned files that the imports of `f` resolved to, for those of
    /// the kinds TypeScript reads: an import goes where it resolved for its
    /// file, and an ambient one adds no file.
    fn imported(&self, f: &ScannedFile) -> Vec<u32> {
        let js = is_javascript(&f.path);
        let local = |imp: &Import| match &imp.target {
            Target::Local(p) if followed(imp.flags, js) && !imp.flags.ambient => self.position(p).map(|j| j as u32),
            _ => None,
        };
        f.imports.iter().filter_map(local).collect()
    }

    /// Works out what every file imports on all threads at once, where
    /// many programs are about to be walked: otherwise the first walk does.
    fn link(&self) {
        let edges = self.files.par_iter().map(|f| self.imported(f)).collect();
        let _ = self.edges.set(edges);
    }

    /// The scanned files that the tsconfig of `program` names, by position.
    fn named(&self, program: &TsProgram) -> impl Iterator<Item = usize> {
        // The files are in `Path` order: the ones under a directory are together.
        program.roots.under.iter().flat_map(|dir| {
            let first = self.files.partition_point(|f| f.path.as_path() < dir.as_path());
            let under = self.files[first..].iter().take_while(move |f| crate::tsconfig_fallback::is_under(&f.path, dir));
            under.enumerate().filter(|(_, f)| program.roots.contains(&f.path)).map(move |(i, _)| first + i)
        })
    }

    /// The directory that the files `program` names have in common, which
    /// TypeScript lays its output out from: declaration files don't count.
    fn shared_dir(&self, program: &TsProgram) -> Option<PathBuf> {
        let mut dirs = self.named(program).map(|i| &self.files[i].path).filter(|p| !is_declaration(p)).filter_map(|p| p.parent());
        let first = dirs.next()?;
        dirs.try_fold(first, |shared, dir| shared.ancestors().find(|a| dir.starts_with(a))).map(Path::to_path_buf)
    }

    fn walk(&self, resolver: &Resolvers, program: &TsProgram) -> Vec<bool> {
        let named = self.named(program);
        let typed = resolver.types_of(program, self).local.iter().filter_map(|p| self.position(p));
        let edges = self.edges.get_or_init(|| self.files.iter().map(|f| self.imported(f)).collect());
        let mut inside = vec![false; self.files.len()];
        let mut queue: Vec<usize> = named.chain(typed).filter(|&i| !std::mem::replace(&mut inside[i], true)).collect();
        while let Some(i) = queue.pop() {
            for &j in &edges[i] {
                let j = j as usize;
                if !inside[j] && (program.roots.allow_js || !is_javascript(&self.files[j].path)) {
                    inside[j] = true;
                    queue.push(j);
                }
            }
        }
        inside
    }
}

impl Declarations {
    fn read(path: &Path) -> Declarations {
        let Ok(source) = std::fs::read_to_string(path) else { return Declarations::default() };
        let (raw, _) = ALLOC.with(|a| {
            let mut alloc = a.borrow_mut();
            alloc.reset();
            extract(&alloc, path, &source, &Detect::default())
        });
        let mut d = Declarations::default();
        for (spec, flags) in raw {
            if flags.declares {
                d.names.push(spec);
            } else if flags.triple_slash && !flags.amd {
                d.references.push(spec);
            }
        }
        d
    }
}

struct Collector<'d> {
    out: Vec<(Arc<str>, ImportFlags)>,
    decorator_depth: usize,
    detect: &'d Detect,
}

static TRIPLE_SLASH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"^///\s*<(reference\s+(path|types)|amd-dependency\s+path)\s*=\s*["']([^"']+)["']"#).expect("valid")
});
static JSDOC_IMPORT_TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"@import\s[^@]*?\bfrom\s*["']([^"']+)["']"#).expect("valid")
});
static JSDOC_BRACKET: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r#"\bimport\(\s*["']([^"']+)["']\s*\)"#).expect("valid"));

impl Collector<'_> {
    fn push(&mut self, spec: &str, flags: ImportFlags) {
        self.out.push((spec.into(), flags));
    }

    /// Imports written in comments: triple-slash directives and (when
    /// enabled) JSDoc type imports.
    fn comments(&mut self, program: &Program, source: &str) {
        for c in &program.comments {
            let text = c.span.source_text(source);
            if let Some(m) = TRIPLE_SLASH.captures(text) {
                let spec = &m[3];
                let flags = ImportFlags { triple_slash: true, amd: m[1].starts_with("amd"), ..Default::default() };
                // `path` is relative to the file even without "./".
                if m.get(2).is_some_and(|k| k.as_str() == "types") || !is_bare(spec) {
                    self.push(spec, flags);
                } else {
                    self.push(&format!("./{spec}"), flags);
                }
            } else if self.detect.jsdoc && text.starts_with("/**") {
                let flags = ImportFlags { type_only: true, jsdoc: true, ..Default::default() };
                for re in [&*JSDOC_IMPORT_TAG, &*JSDOC_BRACKET] {
                    for m in re.captures_iter(text) {
                        self.push(&m[1], flags);
                    }
                }
            }
        }
    }

    /// Ambient module declarations: `declare module "name" { … }` at the top
    /// level of a script. In a file with a top-level import or export the
    /// same syntax augments a module that must exist already, and declares
    /// nothing.
    fn declarations(&mut self, program: &Program) {
        let is_module = program.body.iter().any(|s| match s {
            Statement::TSImportEqualsDeclaration(d) => matches!(d.module_reference, TSModuleReference::ExternalModuleReference(_)),
            s => s.as_module_declaration().is_some(),
        });
        if is_module {
            return;
        }
        for s in &program.body {
            if let Statement::TSModuleDeclaration(d) = s
                && let TSModuleDeclarationName::StringLiteral(name) = &d.id
            {
                self.push(name.value.as_str(), ImportFlags { declares: true, ..Default::default() });
            }
        }
    }

    /// AMD dependency arrays: `define([...], f)`, `define("id", [...], f)`,
    /// `require([...], f)`.
    fn amd(&mut self, args: &[Argument]) {
        let Some(Expression::ArrayExpression(a)) = args.iter().filter_map(|a| a.as_expression()).find(|e| !matches!(e, Expression::StringLiteral(_))) else {
            return;
        };
        for e in &a.elements {
            // The special dependencies AMD loaders provide themselves.
            if let Some(s) = e.as_expression().and_then(static_string).filter(|s| !matches!(*s, "require" | "exports" | "module")) {
                self.push(s, ImportFlags { amd: true, ..Default::default() });
            }
        }
    }
}

/// Whether `e` is the callee `name` as written (`a`, `a.b`, `a.b.c`).
fn callee_is(e: &Expression, name: &str) -> bool {
    match e {
        Expression::Identifier(id) => id.name == name,
        Expression::StaticMemberExpression(m) => name
            .strip_suffix(m.property.name.as_str())
            .and_then(|n| n.strip_suffix('.'))
            .is_some_and(|n| callee_is(&m.object, n)),
        _ => false,
    }
}

fn static_string<'a>(e: &'a Expression<'_>) -> Option<&'a str> {
    match e {
        Expression::StringLiteral(s) => Some(s.value.as_str()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            t.quasis.first()?.value.cooked.as_ref().map(|c| c.as_str())
        }
        _ => None,
    }
}

impl<'a> Visit<'a> for Collector<'_> {
    fn visit_program(&mut self, it: &Program<'a>) {
        self.declarations(it);
        walk::walk_program(self, it);
    }

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        let all_type_specifiers = it.specifiers.as_ref().is_some_and(|s| {
            !s.is_empty()
                && s.iter().all(|sp| {
                    matches!(sp, ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type())
                })
        });
        let type_only = it.import_kind.is_type() || all_type_specifiers;
        self.push(it.source.value.as_str(), ImportFlags { type_only, ..Default::default() });
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if let Some(src) = &it.source {
            let type_only = it.export_kind.is_type()
                || (!it.specifiers.is_empty() && it.specifiers.iter().all(|s| s.export_kind.is_type()));
            self.push(
                src.value.as_str(),
                ImportFlags { type_only, reexport: true, ..Default::default() },
            );
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        self.push(
            it.source.value.as_str(),
            ImportFlags { type_only: it.export_kind.is_type(), reexport: true, ..Default::default() },
        );
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some(s) = static_string(&it.source) {
            self.push(s, ImportFlags { dynamic: true, ..Default::default() });
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let single = (it.arguments.len() == 1).then(|| it.arguments[0].as_expression().and_then(static_string)).flatten();
        let callee = &it.callee;
        let require = matches!(callee, Expression::Identifier(id) if id.name == "require");
        if require && let Some(s) = single {
            self.push(s, ImportFlags { require: true, ..Default::default() });
        } else if require || matches!(callee, Expression::Identifier(id) if id.name == "define") {
            self.amd(&it.arguments);
        } else if let Some(s) = single {
            if self.detect.builtin_calls && callee_is(callee, "process.getBuiltinModule") {
                self.push(s, ImportFlags { builtin_call: true, ..Default::default() });
            } else if let Some(i) = self.detect.exotic.iter().position(|x| callee_is(callee, x)) {
                self.push(s, ImportFlags { exotic: (i + 1).min(255) as u8, ..Default::default() });
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        if let TSModuleReference::ExternalModuleReference(r) = &it.module_reference {
            self.push(
                r.expression.value.as_str(),
                ImportFlags { type_only: it.import_kind.is_type(), require: true, ..Default::default() },
            );
        }
    }

    fn visit_decorator(&mut self, it: &Decorator<'a>) {
        self.decorator_depth += 1;
        walk::walk_decorator(self, it);
        self.decorator_depth -= 1;
    }

    /// Angular `@Component({ templateUrl, styleUrl, styleUrls })`.
    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if self.decorator_depth > 0 {
            let urls: Vec<&str> = match it.key.static_name().as_deref() {
                Some("templateUrl" | "styleUrl") => static_string(&it.value).into_iter().collect(),
                Some("styleUrls") => match &it.value {
                    Expression::ArrayExpression(a) => {
                        a.elements.iter().filter_map(|e| e.as_expression().and_then(static_string)).collect()
                    }
                    _ => vec![],
                },
                _ => vec![],
            };
            for url in urls {
                // Angular resolves these relative to the component even without "./".
                let spec = if is_bare(url) { format!("./{url}") } else { url.to_string() };
                self.push(&spec, ImportFlags { resource: true, ..Default::default() });
            }
        }
        walk::walk_object_property(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        self.push(it.source.value.as_str(), ImportFlags { type_only: true, ..Default::default() });
        walk::walk_ts_import_type(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(src: &str) -> Vec<(String, ImportFlags)> {
        let alloc = Allocator::default();
        extract(&alloc, Path::new("x.ts"), src, &Detect::default()).0.into_iter().map(|(s, f)| (s.to_string(), f)).collect()
    }

    #[test]
    fn path_key_orders_like_path_cmp() {
        let names = ["/a/b", "/a.b", "/a/b/c", "/a-b/c", "/a/b.ts", "/a/bc", "/a/b-c/d", "/a", "/ab", "/a/B", "/a/_b"];
        let mut fast: Vec<&Path> = names.iter().map(Path::new).collect();
        let mut std = fast.clone();
        fast.sort_by_cached_key(|p| path_key(p));
        std.sort();
        assert_eq!(fast, std);
    }

    #[test]
    fn extracts_all_import_forms() {
        let got = specs(
            r#"
            import a from "a";
            import type { B } from "b";
            import { type C } from "c";
            export * from "d";
            export { e } from "e";
            const f = await import("f");
            const g = require("g");
            import h = require("h");
            type I = import("i").I;
            function inner() { return require(`j`); }
            "#,
        );
        let names: Vec<_> = got.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(names, ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
        assert!(!got[0].1.type_only);
        assert!(got[1].1.type_only && got[2].1.type_only && got[8].1.type_only);
        assert!(got[3].1.reexport && got[4].1.reexport);
        assert!(got[5].1.dynamic);
        assert!(got[6].1.require && got[7].1.require && got[9].1.require);
    }

    #[test]
    fn amd_directives_jsdoc_and_exotic_requires() {
        let alloc = Allocator::default();
        let src = r#"/// <reference path="e.d.ts" />
/// <reference types="node" />
/// <amd-dependency path="./legacy" />
define("id", ["./a", "require", "exports"], function (a) { require(["./b"], () => {}); });
/** @import { C } from "./c.js" */
/** @param {import("./d.js").D} x */
export const f = (x) => [module.require("./g"), process.getBuiltinModule("fs"), other.require("./no")];
"#;
        let plain: Vec<String> = extract(&alloc, Path::new("x.js"), src, &Detect::default()).0.into_iter().map(|(s, _)| s.to_string()).collect();
        assert_eq!(plain, ["./a", "./b", "./e.d.ts", "node", "./legacy"]);
        let detect = Detect { jsdoc: true, builtin_calls: true, exotic: vec!["module.require".into()] };
        let got = extract(&alloc, Path::new("x.js"), src, &detect).0;
        let names: Vec<&str> = got.iter().map(|(s, _)| &**s).collect();
        assert_eq!(names, ["./a", "./b", "./g", "fs", "./e.d.ts", "node", "./legacy", "./c.js", "./d.js"]);
        let f = |i: usize| got[i].1;
        assert!(f(0).amd && f(1).amd && f(2).exotic == 1 && f(3).builtin_call);
        assert!(f(4).triple_slash && f(6).triple_slash && f(6).amd);
        assert!(f(7).jsdoc && f(7).type_only && f(8).jsdoc);
        assert!(!f(0).is_import() && ImportFlags::default().is_import());
    }

    #[test]
    fn resolve_options_pick_conditions_fields_main_files_and_builtins() {
        let root = std::env::temp_dir().join(format!("detangle-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let w = |p: &str, t: &str| {
            let p = root.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        w("package.json", r#"{ "name": "r" }"#);
        w("node_modules/cond-pkg/package.json", r#"{ "name": "cond-pkg", "exports": { ".": { "browser": "./b.js", "import": "./i.js", "default": "./d.js" } } }"#);
        for f in ["b", "i", "d"] {
            w(&format!("node_modules/cond-pkg/{f}.js"), "");
        }
        w("node_modules/field-pkg/package.json", r#"{ "name": "field-pkg", "main": "main.js", "browser": { "./main.js": "./browser.js" } }"#);
        w("node_modules/field-pkg/main.js", "");
        w("node_modules/field-pkg/browser.js", "");
        w("src/dir/main.js", "");
        w("src/index.js", "");
        let root = dunce::canonicalize(&root).unwrap();
        let from = root.join("src/index.js");
        let resolved = |opts: &Options, spec: &str| -> String {
            let r = make_resolver(&root, opts).unwrap();
            match resolve(&r, &from, spec, None) {
                Some(Target::Local(p)) => p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"),
                Some(Target::Builtin(b)) => format!("builtin:{b}"),
                Some(Target::Npm(n)) => format!("npm:{n}"),
                other => format!("{other:?}"),
            }
        };
        let plain = Options::default();
        let mut browser = Options::default();
        browser.resolve.condition_names = Some(vec!["browser".into(), "import".into()]);
        browser.resolve.alias_fields = vec!["browser".into()];
        browser.resolve.main_files = Some(vec!["main".into(), "index".into()]);
        browser.resolve.builtins_add = vec!["electron".into()];
        let file = |opts: &Options, spec: &str| {
            let r = make_resolver(&root, opts).unwrap();
            r.resolve_file(&from, spec).map(|x| x.path().strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/")).unwrap_or_default()
        };
        assert_eq!(file(&plain, "cond-pkg"), "node_modules/cond-pkg/i.js");
        assert_eq!(file(&browser, "cond-pkg"), "node_modules/cond-pkg/b.js");
        assert_eq!(file(&plain, "field-pkg"), "node_modules/field-pkg/main.js");
        assert_eq!(file(&browser, "field-pkg"), "node_modules/field-pkg/browser.js");
        assert_eq!(resolved(&plain, "./dir"), "Some(Unresolved)");
        assert_eq!(resolved(&browser, "./dir"), "src/dir/main.js");
        assert_eq!(resolved(&plain, "electron"), "Some(Unresolved)");
        assert_eq!(resolved(&browser, "electron"), "builtin:electron");
        let mut only = Options::default();
        only.resolve.builtins = Some(vec!["vscode".into()]);
        assert_eq!(resolved(&only, "vscode"), "builtin:vscode");
        assert_eq!(resolved(&only, "fs"), "Some(Unresolved)");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn import_flags_round_trip_through_bits() {
        let f = ImportFlags { type_only: true, reexport: true, triple_slash: true, builtin_call: true, declares: true, ambient: true, exotic: 3, ..Default::default() };
        assert_eq!(ImportFlags::from_bits(f.to_bits()), f);
        assert_eq!(ImportFlags::from_bits(ImportFlags::default().to_bits()), ImportFlags::default());
    }

    #[test]
    fn angular_component_resources() {
        let got = specs(
            r#"
            import { Component } from "@angular/core";
            @Component({
              selector: "app-root",
              templateUrl: "./app.component.html",
              styleUrls: ["./app.component.css", "theme.scss"],
            })
            export class AppComponent { config = { templateUrl: "not-a-decorator" }; }
            "#,
        );
        let res: Vec<_> = got.iter().filter(|(_, f)| f.resource).map(|(s, _)| s.as_str()).collect();
        assert_eq!(res, ["./app.component.html", "./app.component.css", "./theme.scss"]);
    }

    #[test]
    fn vue_and_svelte_scripts() {
        let alloc = Allocator::default();
        let vue = "<template><Child/></template>\n<script setup lang=\"ts\">\nimport Child from './Child.vue'\nimport type { P } from './types'\n</script>\n";
        let (got, errors) = extract(&alloc, Path::new("A.vue"), vue, &Detect::default());
        assert_eq!(errors, 0);
        assert_eq!(got.iter().map(|(s, _)| &**s).collect::<Vec<_>>(), ["./Child.vue", "./types"]);
        assert!(got[1].1.type_only);
        let svelte = "<script>\n  import Button from './Button.svelte';\n  $: doubled = count * 2;\n</script>\n<Button />";
        let (got, errors) = extract(&alloc, Path::new("B.svelte"), svelte, &Detect::default());
        assert_eq!((got.len(), errors), (1, 0));
    }

    /// Incremental updates must always agree with a fresh full scan.
    #[test]
    fn incremental_matches_full_scan() {
        let tmp = std::env::temp_dir().join(format!("detangle-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src/feat")).unwrap();
        let root = dunce::canonicalize(&tmp).unwrap();
        let w = |rel: &str, body: &str| std::fs::write(root.join(rel), body).unwrap();
        let snapshot = |s: &Session| -> Vec<String> {
            let mut v: Vec<String> = s
                .files()
                .iter()
                .flat_map(|f| {
                    let from = f.path.strip_prefix(&root).unwrap().display().to_string();
                    let mut v: Vec<String> =
                        f.imports.iter().map(|i| format!("{from}: {} -> {:?}", i.specifier, i.target)).collect();
                    v.push(format!("{from} (file)"));
                    v
                })
                .map(|l| l.replace(&root.display().to_string(), "<root>"))
                .collect();
            v.sort();
            v
        };
        let opts = Options::default();
        let src = root.join("src");
        w("src/a.ts", "import './b'; import './c'; import './feat/x';");
        w("src/b.ts", "export {}");
        w("src/feat/x.ts", "import '../b'");
        let mut s = Session::new(&root, &src, &opts).unwrap();

        let mut step = |name: &str, changed: &[&str], expect_walk: bool, expect_graph: bool| {
            let paths: Vec<PathBuf> = changed.iter().map(|p| root.join(p)).collect();
            s.update(&paths).unwrap();
            assert_eq!(s.work.walked, expect_walk, "{name}: walked");
            assert_eq!(s.work.graph_changed, expect_graph, "{name}: graph changed");
            let fresh = Session::new(&root, &src, &opts).unwrap();
            assert_eq!(snapshot(&s), snapshot(&fresh), "{name}: incremental != full");
        };

        w("src/b.ts", "import './a'");
        step("edit", &["src/b.ts"], false, true);
        w("src/b.ts", "import './a'; const x = 1;");
        step("edit without import changes", &["src/b.ts"], false, false);
        w("src/b.ts", "import './a'; const = ;");
        step("new parse error", &["src/b.ts"], false, true);
        w("src/c.ts", "export {}"); // a.ts's './c' now resolves
        step("add file", &["src/c.ts"], true, true);
        std::fs::remove_file(root.join("src/b.ts")).unwrap(); // './b' now unresolved
        step("delete file", &["src/b.ts"], true, true);
        std::fs::rename(root.join("src/feat"), root.join("src/feature")).unwrap();
        step("rename dir", &["src/feat", "src/feature"], true, true);
        w("src/a.ts", "import './c'; import './x';");
        w("src/a.ts", "import './c'; import './y';"); // same size, same instant
        step("same-size edit", &["src/a.ts"], false, true);
        w("src/tmp.ts", "import './c'");
        std::fs::rename(root.join("src/tmp.ts"), root.join("src/c.ts")).unwrap(); // atomic save
        step("atomic save", &["src/tmp.ts", "src/c.ts"], false, true); // file set unchanged: no walk
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn jsx_in_plain_js_files() {
        let alloc = Allocator::default();
        let src = "import Button from './Button';\nexport default () => <div><Button /></div>;\n";
        for file in ["App.js", "App.mjs", "App.cjs", "App.jsx"] {
            let (got, errors) = extract(&alloc, Path::new(file), src, &Detect::default());
            assert_eq!((got.len(), errors), (1, 0), "{file}");
        }
        // TS keeps `<T>x` casts working.
        let (_, errors) = extract(&alloc, Path::new("a.ts"), "const x = <number>y;", &Detect::default());
        assert_eq!(errors, 0);
    }

    #[test]
    fn package_names() {
        assert_eq!(package_name("react"), "react");
        assert_eq!(package_name("react-dom/client"), "react-dom");
        assert_eq!(package_name("@scope/pkg/deep/x"), "@scope/pkg");
        assert_eq!(package_name("@scope/pkg"), "@scope/pkg");
    }

    /// A test project in a fresh temp directory.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str, files: &[(&str, &str)]) -> Tmp {
            let dir = std::env::temp_dir().join(format!("detangle-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let t = Tmp(dunce::canonicalize(&dir).unwrap());
            for (rel, body) in files {
                t.write(rel, body);
            }
            t
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
        fn write(&self, rel: &str, body: &str) {
            let p = self.path(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        fn session(&self) -> Session {
            Session::new(&self.0, &self.0, &Options::default()).unwrap()
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every file and resolved import, relative to the root, sorted.
    fn snapshot(s: &Session, root: &Path) -> Vec<String> {
        // Stripped as paths, not replaced in text: Debug output escapes
        // Windows backslashes.
        let target = |t: &Target| match t {
            Target::Local(p) => format!("Local({})", p.strip_prefix(root).unwrap_or(p).display()),
            t => format!("{t:?}"),
        };
        let mut v: Vec<String> = s
            .files()
            .iter()
            .flat_map(|f| {
                let from = f.path.strip_prefix(root).unwrap().display().to_string();
                let mut v: Vec<String> = f.imports.iter().map(|i| format!("{from}: {} -> {}", i.specifier, target(&i.target))).collect();
                v.push(format!("{from} ({} parse errors)", f.parse_errors));
                v
            })
            .collect();
        v.sort();
        v
    }

    /// `s` must equal a fresh scan of `t`'s files with `buffers` written
    /// over them: a copy of the project on disk, so the check doesn't rely
    /// on overlays at all.
    fn assert_matches_disk_plus(s: &Session, t: &Tmp, buffers: &[(&str, &str)]) {
        let copy = Tmp::new(&format!("{}-copy", t.0.file_name().unwrap().to_string_lossy()), &[]);
        for entry in WalkBuilder::new(&t.0).hidden(false).build().flatten() {
            let rel = entry.path().strip_prefix(&t.0).unwrap();
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                copy.write(&rel.to_string_lossy(), &std::fs::read_to_string(entry.path()).unwrap());
            }
        }
        for (rel, body) in buffers {
            copy.write(rel, body);
        }
        assert_eq!(snapshot(s, &t.0), snapshot(&copy.session(), &copy.0));
    }

    const A: &str = "import './b';";

    #[test]
    fn overlay_equal_to_disk_changes_nothing() {
        let t = Tmp::new("overlay-same", &[("src/a.ts", A), ("src/b.ts", "")]);
        let mut s = t.session();
        assert!(!s.overlay(&t.path("src/a.ts"), A));
        assert!(!s.work.graph_changed);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    #[test]
    fn overlay_adds_an_import() {
        let t = Tmp::new("overlay-add", &[("src/a.ts", A), ("src/b.ts", ""), ("src/c.ts", "")]);
        let mut s = t.session();
        let buffer = "import './b'; import './c';";
        assert!(s.overlay(&t.path("src/a.ts"), buffer));
        assert!(s.work.graph_changed);
        assert_eq!(s.work.reresolved, 1);
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", buffer)]);
        // A syntax error counts too.
        assert!(s.overlay(&t.path("src/a.ts"), "import './b'; import ("));
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", "import './b'; import (")]);
    }

    /// After an alias regex failed, the per-directory memo holds targets
    /// resolved without regex aliases; the retry must not reuse them. One
    /// thread, so every resolve shares a memo.
    #[test]
    fn an_alias_regex_failure_is_forgotten_by_the_next_change() {
        let ok = "import '@x/ok';";
        // The failing import comes first: `@x/ok` is then resolved without its alias.
        let failing = format!("import '@x/{}b';\n{ok}", "a".repeat(40));
        let t = Tmp::new("alias-retry", &[("src/a.ts", ok), ("src/ok.ts", "")]);
        let opts = Options { aliases: [("^@x/(?:(a+)(?!z))+c$|^@x/".to_string(), "./src/".to_string())].into(), ..Default::default() };
        let a = t.path("src/a.ts");
        let through_alias = |s: &Session| {
            let f = s.files().iter().find(|f| f.path == a).unwrap();
            f.imports.iter().any(|i| &*i.specifier == "@x/ok" && i.target == Target::Local(t.path("src/ok.ts")))
        };
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            let mut s = Session::new(&t.0, &t.0, &opts).unwrap();
            assert!(s.problem().is_none() && through_alias(&s));

            // A save.
            t.write("src/a.ts", &failing);
            s.update(std::slice::from_ref(&a)).unwrap();
            assert!(s.problem().unwrap().starts_with("alias: regex"), "{:?}", s.problem());
            s.update(std::slice::from_ref(&a)).unwrap();
            assert!(s.problem().is_some(), "the retry fails again while the import is there");
            t.write("src/a.ts", ok);
            s.update(std::slice::from_ref(&a)).unwrap();
            assert!(s.problem().is_none() && through_alias(&s));
            assert!(s.work.graph_changed);
            assert_eq!(s.work.reresolved, s.files().len());

            // An editor buffer.
            assert!(s.overlay(&a, &failing));
            assert!(s.problem().is_some());
            assert!(!s.overlay(&a, &failing), "an unchanged buffer leaves the failure in place");
            assert!(s.problem().is_some());
            assert!(s.overlay(&a, ok));
            assert!(s.problem().is_none() && through_alias(&s));
            assert_eq!(s.work.reresolved, s.files().len());
        });
    }

    #[test]
    fn overlay_then_saved_to_disk() {
        let t = Tmp::new("overlay-save", &[("src/a.ts", A), ("src/b.ts", ""), ("src/c.ts", "")]);
        let mut s = t.session();
        let buffer = "import './c';";
        s.overlay(&t.path("src/a.ts"), buffer);
        t.write("src/a.ts", buffer);
        s.update(&[t.path("src/a.ts")]).unwrap();
        assert_matches_disk_plus(&s, &t, &[]);
        // The file is plain disk content again: a later structural update re-reads it.
        assert!(!s.files()[s.index[&t.path("src/a.ts")]].overlaid);
    }

    #[test]
    fn overlay_then_disk_reverted() {
        let t = Tmp::new("overlay-revert", &[("src/a.ts", A), ("src/b.ts", ""), ("src/c.ts", "")]);
        let mut s = t.session();
        s.overlay(&t.path("src/a.ts"), "import './c';");
        // e.g. `git checkout src/a.ts`: an event for the file, disk content wins.
        t.write("src/a.ts", A);
        s.update(&[t.path("src/a.ts")]).unwrap();
        assert!(s.work.graph_changed);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    #[test]
    fn overlays_survive_other_files_changing() {
        let t = Tmp::new("overlay-survive", &[("src/a.ts", A), ("src/b.ts", ""), ("src/c.ts", "export {}")]);
        let mut s = t.session();
        let a = "import './b'; import './new';";
        s.overlay(&t.path("src/a.ts"), a);
        // Another file is added (structural: every file re-resolved, and
        // a's buffer import of './new' now resolves).
        t.write("src/new.ts", "");
        s.update(&[t.path("src/new.ts")]).unwrap();
        assert!(s.work.walked);
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", a)]);
        // Another file is saved (incremental).
        t.write("src/c.ts", "import './b';");
        s.update(&[t.path("src/c.ts")]).unwrap();
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", a)]);
        // A second buffer.
        let b = "import './c';";
        s.overlay(&t.path("src/b.ts"), b);
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", a), ("src/b.ts", b)]);
        // A directory event over an unchanged file set (same-set structural).
        s.update(&[t.path("src")]).unwrap();
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", a), ("src/b.ts", b)]);
    }

    #[test]
    fn admit_adds_a_new_file() {
        let t = Tmp::new("admit", &[("src/a.ts", "import './new';")]);
        let mut s = t.session();
        t.write("src/new.ts", "import './a';");
        let new = t.path("src/new.ts");
        assert!(!s.contains(&new));
        assert!(s.eligible(&new));
        s.admit(&new).unwrap();
        assert!(s.contains(&new) && s.work.graph_changed);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    #[test]
    fn eligible_applies_the_walks_rules() {
        let t = Tmp::new(
            "eligible",
            &[
                (".gitignore", "dist/\n*.gen.ts\n"),
                ("src/a.ts", ""),
                ("src/x.gen.ts", ""),
                ("dist/out.ts", ""),
                (".hidden/h.ts", ""),
                ("node_modules/p/index.ts", ""),
                ("src/readme.md", ""),
                ("vendor/v.ts", ""),
            ],
        );
        let opts = Options { exclude: vec!["vendor/**".into()], ..Default::default() };
        let s = Session::new(&t.0, &t.path("src"), &opts).unwrap();
        let eligible = |rel: &str| s.eligible(&t.path(rel));
        assert!(eligible("src/a.ts"));
        for rel in ["src/x.gen.ts", "dist/out.ts", ".hidden/h.ts", "node_modules/p/index.ts", "src/readme.md", "src/missing.ts"] {
            assert!(!eligible(rel), "{rel}");
        }
        // Outside the scanned directory, or excluded by a glob.
        let whole = Session::new(&t.0, &t.0, &opts).unwrap();
        assert!(!s.eligible(&t.path("vendor/v.ts")) && !whole.eligible(&t.path("vendor/v.ts")));
        assert!(whole.eligible(&t.path("src/a.ts")) && !whole.eligible(&t.path("dist/out.ts")));
    }

    #[test]
    fn refresh_resolution_sees_installed_packages() {
        let t = Tmp::new("refresh", &[("package.json", "{}"), ("src/a.ts", "import 'pkg';")]);
        let mut s = t.session();
        let a = t.path("src/a.ts");
        s.overlay(&a, "import 'pkg'; import 'other';");
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", "import 'pkg'; import 'other';")]);
        // `npm install pkg other`.
        t.write("node_modules/pkg/package.json", r#"{ "name": "pkg", "main": "index.js" }"#);
        t.write("node_modules/pkg/index.js", "");
        t.write("node_modules/other/index.js", "");
        s.refresh_resolution().unwrap();
        assert!(s.work.graph_changed && !s.work.walked && s.work.reparsed == 0);
        let targets: Vec<&Target> = s.files()[0].imports.iter().map(|i| &i.target).collect();
        assert_eq!(targets, [&Target::Npm("pkg".into()), &Target::Npm("other".into())]);
        // The overlay was kept, and the result is what a fresh scan finds.
        assert_matches_disk_plus(&s, &t, &[("src/a.ts", "import 'pkg'; import 'other';")]);
        s.refresh_resolution().unwrap();
        assert!(!s.work.graph_changed);
    }

    /// Which tsconfig governs a file is asked of the resolver once for the
    /// file, and whether a tsconfig fails to load once for the tsconfig:
    /// both for as long as the resolver lives, and the next one asks again.
    #[test]
    fn the_tsconfig_above_a_file_is_asked_once_for_each_resolver() {
        let t = Tmp::new(
            "tsconfig-once",
            &[
                ("tsconfig.json", r#"{ "extends": "missing-base/tsconfig.json", "compilerOptions": { "baseUrl": "." } }"#),
                ("src/a.ts", "import 'src/b';"),
                ("src/b.ts", ""),
                ("app/tsconfig.json", r#"{ "compilerOptions": { "customConditions": ["source"] } }"#),
                ("app/c.ts", ""),
                ("lib/tsconfig.json", "{}"),
                ("lib/d.ts", ""),
            ],
        );
        let (a, c, d) = (t.path("src/a.ts"), t.path("app/c.ts"), t.path("lib/d.ts"));
        let old = make_resolver(&t.0, &Options::default()).unwrap();
        assert!(old.unloadable_above(&a) && old.main.find_tsconfig(&a).is_err());
        assert!(!old.unloadable_above(&c) && !old.unloadable_above(&d) && old.main.find_tsconfig(&d).is_ok());
        // Where the resolver doesn't start from the nearest tsconfig.json, it is asked itself.
        assert!(!old.unloadable_above(&t.path("src/node_modules/p/a.ts")) && !old.unloadable_above(&t.path("src/a.ts?raw")));
        let manual = Options { tsconfig: Some("lib/tsconfig.json".into()), ..Default::default() };
        assert!(!make_resolver(&t.0, &manual).unwrap().unloadable_above(&a));
        // The conditions of a file's tsconfig, file after file and again.
        let conditions = |r: &Resolvers, file: &Path| r.variant(file).map(|v| v.main.options().condition_names[0].clone());
        for _ in 0..2 {
            assert_eq!((conditions(&old, &c), conditions(&old, &d), conditions(&old, &a)), (Some("source".into()), None, None));
        }
        // The imports resolve as they did: with the failed tsconfig's own baseUrl.
        let s = t.session();
        assert_eq!(s.files().iter().find(|f| f.path == a).unwrap().imports[0].target, Target::Local(t.path("src/b.ts")));
        // The tsconfigs change: the next resolver finds them as they are.
        t.write("tsconfig.json", r#"{ "compilerOptions": { "baseUrl": "." } }"#);
        t.write("app/tsconfig.json", "{}");
        t.write("lib/tsconfig.json", r#"{ "compilerOptions": { "customConditions": ["built"] } }"#);
        let new = make_resolver(&t.0, &Options::default()).unwrap();
        assert!(!new.unloadable_above(&a));
        assert_eq!((conditions(&new, &c), conditions(&new, &d), conditions(&new, &a)), (None, Some("built".into()), None));
    }

    /// What a resolver has asked the disk it keeps for as long as it lives:
    /// a package installed or a package.json written later is seen by the
    /// next resolver, which `refresh_resolution` and a change to the set of
    /// files make.
    #[test]
    fn what_the_disk_has_is_asked_once_for_each_resolver() {
        let t = Tmp::new("disk", &[("package.json", r#"{ "name": "root" }"#), ("packages/a/package.json", "not json"), ("packages/a/src/a.ts", ""), ("packages/b/src/b.ts", "")]);
        let (a, b) = (t.path("packages/a/src/a.ts"), t.path("packages/b/src/b.ts"));
        let old = make_resolver(&t.0, &Options::default()).unwrap();
        assert!(old.installed_dir(&a, "pkg").is_none() && !old.has_entry(&a, "pkg"));
        // The nearest package.json, as far up as the root; one that isn't JSON says nothing.
        let manifest = |r: &Resolvers, dir: &Path| r.disk.manifest_above(dir, &r.root).map(|m| (m.dir.clone(), m.json.as_ref().map(|j| j["name"].clone())));
        assert_eq!(manifest(&old, a.parent().unwrap()), Some((t.path("packages/a"), None)));
        assert_eq!(manifest(&old, b.parent().unwrap()), Some((t.0.clone(), Some("root".into()))));
        assert_eq!(manifest(&old, t.0.parent().unwrap()), None);
        // Whether a file is an ES module, by the nearest package.json that can be read.
        t.write("packages/c/package.json", r#"{ "type": "module" }"#);
        let (c, d) = (t.path("packages/c/src/deep/c.js"), t.path("packages/a/src/d.js"));
        assert!(is_es_module(&old, &c) && !is_es_module(&old, &d) && !is_es_module(&old, &b) && in_es_module_package(&c) && !in_es_module_package(&d));
        assert!(is_es_module(&old, &t.path("packages/a/x.mts")) && !is_es_module(&old, &t.path("packages/c/x.cjs")));
        t.write("packages/c/src/package.json", r#"{ "type": "commonjs" }"#);
        t.write("package.json", r#"{ "name": "root", "type": "module" }"#);
        assert!(is_es_module(&old, &c) && !is_es_module(&old, &b));
        // What a directory lists for TypeScript: its tsconfigs, in order, and the declarations in view.
        for (path, text) in [("tsconfig.json", "{}"), ("tsconfig.build.json", "{}"), ("env.d.ts", ""), (".hidden.d.ts", ""), ("x.d.css", ""), ("y.ts", "")] {
            t.write(&format!("packages/a/{path}"), text);
        }
        let listed = |r: &Resolvers| (r.disk.listed(&t.path("packages/a")).tsconfigs.clone(), r.disk.listed(&t.path("packages/a")).declarations.clone());
        let before = (vec![t.path("packages/a/tsconfig.build.json"), t.path("packages/a/tsconfig.json")], vec![t.path("packages/a/env.d.ts")]);
        assert_eq!(listed(&old), before);
        assert!(old.disk.listed(&t.path("packages/none")).tsconfigs.is_empty());
        t.write("packages/a/tsconfig.app.json", "{}");
        t.write("packages/a/more.d.mts", "");
        // An install, and a package.json for b.
        t.write("node_modules/pkg/index.js", "");
        t.write("packages/a/node_modules/pkg/index.js", "");
        t.write("packages/a/node_modules/other/index.js", "");
        t.write("packages/b/package.json", r#"{ "name": "b" }"#);
        assert!(old.installed_dir(&a, "pkg").is_none() && !old.has_entry(&a, "pkg"));
        assert_eq!(manifest(&old, b.parent().unwrap()), Some((t.0.clone(), Some("root".into()))));
        let new = make_resolver(&t.0, &Options::default()).unwrap();
        // Nearest first, as Node looks.
        assert_eq!(new.installed_dir(&a, "pkg"), Some(t.path("packages/a/node_modules/pkg")));
        assert_eq!(new.installed_dir(&b, "pkg"), Some(t.path("node_modules/pkg")));
        assert!(new.has_entry(&a, "other") && !new.has_entry(&b, "other") && new.installed_dir(&b, "other").is_none());
        assert_eq!(manifest(&new, b.parent().unwrap()), Some((t.path("packages/b"), Some("b".into()))));
        assert!(!is_es_module(&new, &c) && is_es_module(&new, &t.path("src/x.js")) && !is_es_module(&new, &b));
        assert_eq!(listed(&old), before);
        let (tsconfigs, mut declarations) = listed(&new);
        declarations.sort();
        assert_eq!(tsconfigs, ["tsconfig.app.json", "tsconfig.build.json", "tsconfig.json"].map(|n| t.path("packages/a").join(n)));
        assert_eq!(declarations, [t.path("packages/a/env.d.ts"), t.path("packages/a/more.d.mts")]);
    }

    /// A `declare module` that comes or goes changes how other files'
    /// imports resolve: in an editor buffer, in a saved file, with a file
    /// deleted, and with a package installed.
    #[test]
    fn a_scheme_in_front_of_a_relative_path_names_a_file() {
        assert_eq!(scheme_path("url:./gone.css"), Some("./gone.css"));
        assert_eq!(scheme_path("bundle-text:../a.css?inline"), Some("../a.css"));
        assert_eq!(scheme_path("web-worker:./worker"), Some("./worker"));
        // No one file: a glob, a name that isn't a path, a plain relative import.
        assert_eq!(scheme_path("url:../pages/**/*.{png,jpg}"), None);
        assert_eq!(scheme_path("virtual:pages/a"), None);
        assert_eq!(scheme_path("./gone.css"), None);
    }

    #[test]
    fn ambient_declarations_follow_every_kind_of_change() {
        let import = "import 'virtual:x'; import 'virtual:pkg';";
        let declare = "declare module 'virtual:x' {}";
        let t = Tmp::new("ambient-live", &[("package.json", "{}"), ("tsconfig.json", "{}"), ("src/a.ts", import), ("src/x.d.ts", ""), ("src/env.d.ts", "/// <reference types=\"pkg/client\" />")]);
        let mut s = t.session();
        let targets = |s: &Session| -> Vec<Target> { s.files().iter().find(|f| f.path.ends_with("a.ts")).unwrap().imports.iter().map(|i| i.target.clone()).collect() };
        let x = t.path("src/x.d.ts");
        assert_eq!(targets(&s), [Target::Unresolved, Target::Unresolved]);
        // Declared in an editor buffer: the import in a.ts, a file that
        // didn't change, resolves to the declaring file.
        assert!(s.overlay(&x, declare));
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [Target::Local(x.clone()), Target::Unresolved]);
        assert_matches_disk_plus(&s, &t, &[("src/x.d.ts", declare)]);
        // The buffer made into an augmentation declares nothing.
        assert!(s.overlay(&x, "export {}; declare module 'virtual:x' {}"));
        assert_eq!(targets(&s), [Target::Unresolved, Target::Unresolved]);
        // Saved to disk.
        t.write("src/x.d.ts", declare);
        s.update(std::slice::from_ref(&x)).unwrap();
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [Target::Local(x.clone()), Target::Unresolved]);
        assert_matches_disk_plus(&s, &t, &[]);
        // An unrelated save changes nothing.
        t.write("src/a.ts", &format!("{import} "));
        s.update(&[t.path("src/a.ts")]).unwrap();
        assert!(!s.work.graph_changed);
        assert_eq!(targets(&s), [Target::Local(x.clone()), Target::Unresolved]);
        // A package that declares a module is installed.
        t.write("node_modules/pkg/package.json", r#"{ "name": "pkg", "exports": { "./client": { "types": "./client.d.ts" } } }"#);
        t.write("node_modules/pkg/client.d.ts", "declare module 'virtual:pkg' {}");
        s.refresh_resolution().unwrap();
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [Target::Local(x.clone()), Target::Npm("pkg".into())]);
        assert_matches_disk_plus(&s, &t, &[]);
        // The declaring file is deleted.
        std::fs::remove_file(&x).unwrap();
        s.update(std::slice::from_ref(&x)).unwrap();
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [Target::Unresolved, Target::Npm("pkg".into())]);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    /// A file that a tsconfig doesn't name has that tsconfig's
    /// `customConditions` for as long as a named file imports it.
    #[test]
    fn a_package_by_name_is_asked_again_for_the_next_directory() {
        let t = Tmp::new(
            "redirectable",
            &[
                ("package.json", r#"{ "workspaces": ["packages/*"] }"#),
                ("packages/lib/package.json", r#"{ "name": "lib", "exports": "./dist/index.js" }"#),
                ("packages/app/package.json", r#"{ "name": "app" }"#),
                ("packages/app/src/a.ts", "import { a } from 'lib'; import { b } from 'lib/sub'; import { c } from 'gone';"),
                ("packages/app/src/b.ts", "import { a } from 'lib';"),
                // Nearer than the workspace's link, and not the project's own.
                ("tools/node_modules/lib/README", ""),
                ("tools/x.ts", "import { a } from 'lib';"),
            ],
        );
        let s = t.session();
        let mut carried = OwnPackages::default();
        let found: Vec<_> = s.files().iter().map(|f| redirectable(&s.resolver, &mut carried, f)).collect();
        // What is kept from one file to the next changes nothing.
        assert_eq!(found, s.files().iter().map(|f| redirectable(&s.resolver, &mut OwnPackages::default(), f)).collect::<Vec<_>>());
        let of = |name: &str| found[s.files().iter().position(|f| f.path.ends_with(name)).unwrap()].clone();
        let lib = t.path("packages/lib");
        assert_eq!(of("a.ts"), [(0, lib.clone()), (1, lib.clone())]);
        assert_eq!(of("b.ts"), [(0, lib)]);
        assert_eq!(of("x.ts"), []);
    }

    #[test]
    fn reached_conditions_follow_the_import_that_reaches_the_file() {
        let lib = r#"{ "name": "lib", "exports": { ".": { "source": "./src/index.ts", "default": "./dist/index.js" } } }"#;
        let tsconfig = r#"{ "compilerOptions": { "allowJs": true, "customConditions": ["source"] }, "include": ["src/**/*.ts"] }"#;
        let (import, nothing) = ("import './page.js';", "export {};");
        let t = Tmp::new(
            "conditions-live",
            &[
                ("package.json", r#"{ "workspaces": ["packages/*"] }"#),
                ("packages/lib/package.json", lib),
                ("packages/lib/src/index.ts", ""),
                ("packages/app/package.json", r#"{ "name": "app" }"#),
                ("packages/app/tsconfig.json", tsconfig),
                ("packages/app/src/main.ts", import),
                ("packages/app/src/page.js", "import 'lib';"),
            ],
        );
        let mut s = t.session();
        let target = |s: &Session| s.files().iter().find(|f| f.path.ends_with("page.js")).unwrap().imports[0].target.clone();
        let source = Target::Local(t.path("packages/lib/src/index.ts"));
        let main = t.path("packages/app/src/main.ts");
        assert_eq!(target(&s), source);
        // The import goes, in an editor buffer: page.js, a file that didn't
        // change, is a script for Node again.
        assert!(s.overlay(&main, nothing));
        assert_eq!(target(&s), Target::Unresolved);
        assert_matches_disk_plus(&s, &t, &[("packages/app/src/main.ts", nothing)]);
        assert!(s.overlay(&main, import));
        assert_eq!(target(&s), source);
        // Saved to disk, and back.
        t.write("packages/app/src/main.ts", nothing);
        s.update(std::slice::from_ref(&main)).unwrap();
        assert!(s.work.graph_changed);
        assert_eq!(target(&s), Target::Unresolved);
        assert_matches_disk_plus(&s, &t, &[]);
        t.write("packages/app/src/main.ts", import);
        s.update(std::slice::from_ref(&main)).unwrap();
        assert_eq!((target(&s), s.work.reresolved), (source.clone(), s.files().len()));
        // An unrelated save changes nothing.
        t.write("packages/app/src/main.ts", &format!("{import} "));
        s.update(std::slice::from_ref(&main)).unwrap();
        assert!(!s.work.graph_changed);
        assert_eq!(target(&s), source);
        // The reached file itself is saved.
        let page = t.path("packages/app/src/page.js");
        t.write("packages/app/src/page.js", "import 'lib'; ");
        s.update(std::slice::from_ref(&page)).unwrap();
        assert!(!s.work.graph_changed);
        assert_eq!(target(&s), source);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    /// An import that a program elsewhere in the project resolves follows
    /// what the program holds: in an editor buffer, in a saved file, and
    /// with a file deleted, also when the importing file didn't change.
    #[test]
    fn imports_resolved_by_a_program_follow_every_kind_of_change() {
        let paths = r#"{ "compilerOptions": { "paths": { "@x/core": ["../core/index.ts"], "virtual:x": ["../core/index.ts"] } }, "include": ["*.ts"] }"#;
        let t = Tmp::new(
            "programs-live",
            &[
                ("package.json", "{}"),
                ("lib/tsconfig.json", r#"{ "include": ["src"] }"#),
                ("lib/src/a.ts", "import '@x/core'; import 'virtual:x';"),
                ("lib/src/env.d.ts", "declare module 'virtual:x' {}"),
                ("core/index.ts", "export {};"),
                ("test/tsconfig.json", paths),
                ("test/a.test.ts", "export {};"),
            ],
        );
        let mut s = t.session();
        let targets = |s: &Session| -> Vec<Target> { s.files().iter().find(|f| f.path.ends_with("a.ts")).unwrap().imports.iter().map(|i| i.target.clone()).collect() };
        let (test, core, env) = (t.path("test/a.test.ts"), Target::Local(t.path("core/index.ts")), Target::Local(t.path("lib/src/env.d.ts")));
        // The test program doesn't hold a.ts: only the declaration answers.
        assert_eq!(targets(&s), [Target::Unresolved, env.clone()]);
        // It does once the test imports it, in an editor buffer: a.ts, which
        // didn't change, takes the program's alias, before the declaration.
        assert!(s.overlay(&test, "import '../lib/src/a';"));
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [core.clone(), core.clone()]);
        assert_matches_disk_plus(&s, &t, &[("test/a.test.ts", "import '../lib/src/a';")]);
        // The buffer without the import again.
        assert!(s.overlay(&test, "export {}; "));
        assert_eq!(targets(&s), [Target::Unresolved, env.clone()]);
        // Saved to disk.
        t.write("test/a.test.ts", "import '../lib/src/a';");
        s.update(std::slice::from_ref(&test)).unwrap();
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [core.clone(), core.clone()]);
        assert_matches_disk_plus(&s, &t, &[]);
        // An unrelated save changes nothing.
        t.write("core/index.ts", "export {}; ");
        s.update(&[t.path("core/index.ts")]).unwrap();
        assert!(!s.work.graph_changed);
        assert_eq!(targets(&s), [core.clone(), core]);
        // The test is deleted.
        std::fs::remove_file(&test).unwrap();
        s.update(std::slice::from_ref(&test)).unwrap();
        assert!(s.work.graph_changed);
        assert_eq!(targets(&s), [Target::Unresolved, env]);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    /// The `paths` of a program that holds a file come before the
    /// `customConditions` of one that reaches it, as in TypeScript, also
    /// when the conditions answered first and the file didn't change.
    #[test]
    fn a_programs_paths_come_before_the_conditions_of_another() {
        let lib = r#"{ "name": "lib", "exports": { ".": { "source": "./src/index.ts", "default": "./dist/index.js" } } }"#;
        let app = r#"{ "compilerOptions": { "allowJs": true, "customConditions": ["source"] }, "include": ["src/**/*.ts"] }"#;
        let checks = r#"{ "compilerOptions": { "allowJs": true, "paths": { "lib": ["../packages/lib/alt.ts"] } }, "include": ["*.ts"] }"#;
        let import = "import '../packages/app/src/main';";
        let t = Tmp::new(
            "programs-conditions",
            &[
                ("package.json", r#"{ "workspaces": ["packages/*"] }"#),
                ("packages/lib/package.json", lib),
                ("packages/lib/src/index.ts", ""),
                ("packages/lib/alt.ts", "export {};"),
                ("packages/app/package.json", r#"{ "name": "app" }"#),
                ("packages/app/tsconfig.json", app),
                ("packages/app/src/main.ts", "import './page.js';"),
                ("packages/app/src/page.js", "import 'lib';"),
                ("checks/tsconfig.json", checks),
                ("checks/entry.ts", "export {};"),
            ],
        );
        let mut s = t.session();
        let target = |s: &Session| s.files().iter().find(|f| f.path.ends_with("page.js")).unwrap().imports[0].target.clone();
        let (source, alt) = (Target::Local(t.path("packages/lib/src/index.ts")), Target::Local(t.path("packages/lib/alt.ts")));
        let entry = t.path("checks/entry.ts");
        // Only the program above page.js reaches it: its conditions answer.
        assert_eq!(target(&s), source);
        // The program with the alias holds it too, once its entry imports main.ts.
        assert!(s.overlay(&entry, import));
        assert_eq!(target(&s), alt);
        assert_matches_disk_plus(&s, &t, &[("checks/entry.ts", import)]);
        assert!(s.overlay(&entry, "export {}; "));
        assert_eq!(target(&s), source);
        t.write("checks/entry.ts", import);
        s.update(std::slice::from_ref(&entry)).unwrap();
        assert_eq!(target(&s), alt);
        assert_matches_disk_plus(&s, &t, &[]);
    }

    /// The request for a package's own directory ends in `/` whatever the
    /// platform's separator is: after a `\` the resolver doesn't read the
    /// directory's package.json, and `main` or `types` go unseen.
    #[test]
    fn a_package_directory_request_ends_in_a_slash() {
        for base in [r"C:\repo\packages\plain", "/repo/packages/plain"] {
            assert_eq!(source_request(Path::new(base), ""), format!("{base}/"));
            assert!(source_request(Path::new(base), "extra").ends_with("extra"));
        }
    }

    /// A workspace package linked into node_modules whose entry points are
    /// build output that doesn't exist yet (a fresh clone, installed, not
    /// built). With `exports` it resolves through them only, as for Node
    /// and the compiler: the entry that isn't built and a subpath are
    /// unresolved, whatever file of that name lies in its folder. Without
    /// `exports` it is its index file, and a subpath is a file in it. An
    /// installed package with the same broken entry stays unresolved.
    #[cfg(unix)]
    #[test]
    fn unbuilt_workspace_packages_follow_their_exports() {
        let unbuilt = r#"{ "name": "@x/lib", "main": "./dist/index.js", "exports": { ".": "./dist/index.js", "./*": { "types": "./dist/types/*.d.ts" } } }"#;
        let t = Tmp::new(
            "unbuilt",
            &[
                ("package.json", r#"{ "workspaces": ["packages/*", "examples/*"] }"#),
                ("packages/lib/package.json", unbuilt),
                ("packages/lib/index.ts", "export const lib = 1;"),
                ("packages/lib/types.ts", "export type T = 1;"),
                ("packages/plain/package.json", r#"{ "name": "@x/plain", "main": "./dist/index.js" }"#),
                ("packages/plain/index.ts", "export const plain = 1;"),
                ("packages/plain/types.ts", "export type T = 1;"),
                // A sibling file named like the package directory mustn't win.
                ("packages/plain.ts", "export const sibling = 1;"),
                ("examples/app/package.json", r#"{ "name": "app" }"#),
                (
                    "examples/app/src/a.ts",
                    "import '@x/lib'; import type { T } from '@x/lib/types'; import '@x/plain'; import type { T } from '@x/plain/types'; import '@x/broken'; import '@x/plain/missing';",
                ),
                ("node_modules/@x/broken/package.json", &unbuilt.replace("@x/lib", "@x/broken")),
                ("node_modules/@x/broken/index.js", ""),
            ],
        );
        for name in ["lib", "plain"] {
            std::os::unix::fs::symlink(format!("../../packages/{name}"), t.path(&format!("node_modules/@x/{name}"))).unwrap();
        }
        let targets = |s: &Session| -> Vec<(String, String)> {
            let a = s.files().iter().find(|f| f.path.ends_with("src/a.ts")).unwrap();
            a.imports
                .iter()
                .map(|i| {
                    let target = match &i.target {
                        Target::Local(p) => format!("local {}", p.strip_prefix(&t.0).unwrap().display()),
                        other => format!("{other:?}"),
                    };
                    (i.specifier.to_string(), target)
                })
                .collect()
        };
        let want = |plain: &str, types: &str| {
            vec![
                ("@x/lib".to_string(), "Unresolved".to_string()),
                ("@x/lib/types".to_string(), "Unresolved".to_string()),
                ("@x/plain".to_string(), plain.to_string()),
                ("@x/plain/types".to_string(), types.to_string()),
                ("@x/broken".to_string(), "Unresolved".to_string()),
                ("@x/plain/missing".to_string(), "Unresolved".to_string()),
            ]
        };
        assert_eq!(targets(&t.session()), want("local packages/plain/index.ts", "local packages/plain/types.ts"));
        // With preserve_symlinks, the link is kept, as for a built package:
        // the import is of an npm package, not a local file.
        let mut opts = Options::default();
        opts.resolve.preserve_symlinks = true;
        let s = Session::new(&t.0, &t.0, &opts).unwrap();
        assert_eq!(targets(&s), want("Npm(\"@x/plain\")", "Npm(\"@x/plain\")"));
    }

    #[test]
    fn member_dirs() {
        let t = Tmp::new("member-dirs", &[("src/a/b.ts", ""), (".next/package.json", "{}")]);
        let s = t.session();
        assert!(s.is_member_dir(&t.0) && s.is_member_dir(&t.path("src")) && s.is_member_dir(&t.path("src/a")));
        assert!(!s.is_member_dir(&t.path(".next")) && !s.is_member_dir(&t.path("src/a/b")));
    }

    /// What an import resolves to can hang on the importing file, not only
    /// on its directory and tsconfig: the program that names the file,
    /// whether it is an ES module, and whether Node alone reads it. In
    /// whichever order the files of a directory come, each has its own answer.
    #[test]
    fn files_of_one_directory_have_their_own_answers_in_any_order() {
        let lock = "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      lib:\n        specifier: workspace:*\n        version: link:packages/lib\n\n  app:\n    dependencies:\n      lib:\n        specifier: workspace:*\n        version: link:../packages/lib/build\n\n  packages/lib: {}\n";
        let own = "import 'own';";
        let t = Tmp::new(
            "dir-memo",
            &[
                ("pnpm-lock.yaml", lock),
                ("pnpm-workspace.yaml", "packages: ['app', 'packages/*']\n"),
                ("package.json", r#"{ "name": "root" }"#),
                // A package's import of its own output: by program, and by the kind of module.
                ("own/package.json", r#"{ "name": "own", "type": "module", "exports": { ".": { "import": "./dist/index.js", "require": "./dist/legacy.cjs" } } }"#),
                ("own/tsconfig.json", r#"{ "compilerOptions": { "module": "nodenext" } }"#),
                ("own/tsconfig.build.json", r#"{ "compilerOptions": { "module": "nodenext", "rootDir": "src", "outDir": "dist" }, "include": ["src"], "exclude": ["**/*.test.ts"] }"#),
                ("own/src/index.ts", ""),
                ("own/src/legacy.cts", ""),
                ("own/src/a.ts", own),
                ("own/src/a.test.ts", own),
                ("own/src/b.cts", own),
                // A list of targets, and `module-sync`: TypeScript's reading and Node's.
                ("node_modules/list/package.json", r#"{ "name": "list", "exports": { "./*": ["./gone/*.js", "./there/*.js"] } }"#),
                ("node_modules/list/there/x.js", ""),
                ("node_modules/sync/package.json", r#"{ "name": "sync", "exports": { ".": { "module-sync": "./index.js" } } }"#),
                ("node_modules/sync/index.js", ""),
                ("plain/a.ts", "import 'list/x'; import 'sync';"),
                ("plain/b.js", "import 'list/x'; import 'sync';"),
                // A package past a nearer link to a directory that isn't there: an ES module names its file in full.
                ("packages/lib/package.json", r#"{ "name": "lib" }"#),
                ("packages/lib/sub.ts", ""),
                ("app/package.json", r#"{ "name": "app" }"#),
                ("app/tsconfig.json", r#"{ "compilerOptions": { "module": "nodenext" } }"#),
                ("app/m.mts", "import 'lib/sub';"),
                ("app/c.cts", "import 'lib/sub';"),
            ],
        );
        let (local, npm) = (|rel: &str| Target::Local(t.path(rel)), |name: &str| Target::Npm(name.into()));
        let expected = [
            ("own/src/a.ts", vec![local("own/src/index.ts")]),
            ("own/src/a.test.ts", vec![Target::Unresolved]),
            ("own/src/b.cts", vec![local("own/src/legacy.cts")]),
            ("plain/a.ts", vec![npm("list"), Target::Unresolved]),
            ("plain/b.js", vec![Target::Unresolved, npm("sync")]),
            ("app/m.mts", vec![Target::Unresolved]),
            ("app/c.cts", vec![local("packages/lib/sub.ts")]),
        ];
        // Each file alone, with a resolver of its own, then every order of two.
        let resolve = |rels: &[&str]| -> Vec<Vec<Target>> {
            let resolver = make_resolver(&t.0, &Options::default()).unwrap();
            let targets = |rel: &&str| {
                let (mut f, _) = parse_file(t.path(rel), None, None, &Detect::default());
                f.resolve(&resolver);
                f.imports.into_iter().map(|i| i.target).collect()
            };
            rels.iter().map(targets).collect()
        };
        for (file, targets) in &expected {
            assert_eq!(resolve(&[file]), std::slice::from_ref(targets), "{file}");
            for (other, others) in &expected {
                assert_eq!(resolve(&[file, other, file]), [targets.clone(), others.clone(), targets.clone()], "{file}, then {other}");
            }
        }
    }

    /// A declaration file that the scan leaves out (git ignores `env.d.ts`)
    /// is in a program all the same: created, changed and deleted, it
    /// changes what other files' imports resolve to, as for a new scan.
    #[test]
    fn declaration_files_that_are_not_scanned_follow_every_kind_of_change() {
        let t = Tmp::new(
            "unscanned-live",
            &[
                (".gitignore", "env.d.ts\nruntime.d.ts\n"),
                ("package.json", "{}"),
                ("tsconfig.json", r#"{ "compilerOptions": { "types": ["./runtime.d.ts"] }, "include": ["src"] }"#),
                ("src/a.ts", "import 'virtual:x'; import 'virtual:y'; import 'virtual:z';"),
                ("src/b.ts", ""),
            ],
        );
        let (env, runtime, a) = (t.path("src/env.d.ts"), t.path("runtime.d.ts"), t.path("src/a.ts"));
        let targets = |s: &Session| -> Vec<Target> { s.files().iter().find(|f| f.path == a).unwrap().imports.iter().map(|i| i.target.clone()).collect() };
        let mut s = t.session();
        let none = Target::Unresolved;
        let steps: [(&Path, Option<&str>, [Target; 3]); 6] = [
            (&env, Some("declare module 'virtual:x' {}"), [Target::Local(env.clone()), none.clone(), none.clone()]),
            (&env, Some("declare module 'virtual:y' {}"), [none.clone(), Target::Local(env.clone()), none.clone()]),
            (&runtime, Some("declare module 'virtual:z' {}"), [none.clone(), Target::Local(env.clone()), Target::Local(runtime.clone())]),
            (&env, None, [none.clone(), none.clone(), Target::Local(runtime.clone())]),
            (&runtime, Some("declare module 'virtual:x' {}"), [Target::Local(runtime.clone()), none.clone(), none.clone()]),
            (&runtime, None, [none.clone(), none.clone(), none.clone()]),
        ];
        assert_eq!(targets(&s), [none.clone(), none.clone(), none]);
        for (at, (path, text, want)) in steps.into_iter().enumerate() {
            match text {
                Some(text) => std::fs::write(path, text).unwrap(),
                None => std::fs::remove_file(path).unwrap(),
            }
            s.update(&[path.to_path_buf()]).unwrap();
            assert_eq!(targets(&s), want, "step {at}");
            assert!(s.work.graph_changed, "step {at}");
            assert_eq!(snapshot(&s, &t.0), snapshot(&t.session(), &t.0), "step {at}");
        }
        // One that declares nothing an import asks for changes nothing.
        std::fs::write(&env, "declare module 'virtual:other' {}").unwrap();
        s.update(std::slice::from_ref(&env)).unwrap();
        assert!(!s.work.graph_changed);
        // A scanned file keeps the resolver, and is resolved alone.
        let resolver = s.resolver.id;
        t.write("src/b.ts", "export {};");
        s.update(&[t.path("src/b.ts")]).unwrap();
        assert_eq!((s.resolver.id, s.work.reresolved), (resolver, 1));
    }

    /// The source behind an import of built output that is ignored is known
    /// after every kind of change, as in a new scan.
    #[test]
    fn the_source_of_built_output_follows_every_kind_of_change() {
        let tsconfig = r#"{ "compilerOptions": { "outDir": "dist", "rootDir": "src" }, "include": ["src"] }"#;
        let t = Tmp::new(
            "built-live",
            &[
                (".gitignore", "dist/\n"),
                ("package.json", r#"{ "workspaces": ["packages/*"] }"#),
                ("packages/a/src/index.ts", "import 'b';"),
                ("packages/b/package.json", r#"{ "name": "b", "exports": "./dist/index.js" }"#),
                ("packages/b/tsconfig.json", tsconfig),
                ("packages/b/src/index.ts", ""),
                ("packages/b/dist/index.js", ""),
            ],
        );
        let (a, b) = (t.path("packages/a/src/index.ts"), t.path("packages/b/src/index.ts"));
        let output = Target::Local(t.path("packages/b/dist/index.js"));
        let check = |s: &Session, source: Option<(usize, &Path)>| {
            let of = |s: &Session| s.files().iter().find(|f| f.path == a).map(|f| (f.imports.clone(), f.sources.clone())).unwrap();
            let (imports, sources) = of(s);
            assert_eq!(imports.iter().filter(|i| i.target == output).count(), 1);
            assert_eq!(sources, source.map(|(at, path)| (at, path.to_path_buf())).into_iter().collect::<Vec<_>>());
        };
        let mut s = t.session();
        check(&s, Some((0, &b)));
        // The source is saved, then the importing file.
        t.write("packages/b/src/index.ts", "export {};");
        s.update(std::slice::from_ref(&b)).unwrap();
        assert!(!s.work.graph_changed);
        check(&s, Some((0, &b)));
        t.write("packages/a/src/index.ts", "import './more'; import 'b';");
        s.update(std::slice::from_ref(&a)).unwrap();
        check(&s, Some((1, &b)));
        // In an editor buffer, and with a new resolver.
        assert!(s.overlay(&a, "import 'b'; import './more';"));
        check(&s, Some((0, &b)));
        s.refresh_resolution().unwrap();
        check(&s, Some((0, &b)));
        // The source goes away, and comes back as another file.
        std::fs::remove_file(&b).unwrap();
        s.update(std::slice::from_ref(&b)).unwrap();
        check(&s, None);
        let tsx = t.path("packages/b/src/index.tsx");
        t.write("packages/b/src/index.tsx", "");
        s.update(std::slice::from_ref(&tsx)).unwrap();
        check(&s, Some((0, &tsx)));
    }

    /// An import that a `declare module` answered last time takes the
    /// conditions of a program that has come to hold its file, as a new
    /// scan has it: the conditions come before the declarations.
    #[test]
    fn conditions_come_before_the_declaration_that_answered_last_time() {
        let lib = r#"{ "name": "lib", "exports": { ".": { "source": "./src/index.ts", "default": "./dist/index.js" } } }"#;
        let conditions = r#"{ "compilerOptions": { "allowJs": true, "customConditions": ["source"] }, "include": ["src/**/*.ts"] }"#;
        for (name, program, entry, import) in [("above", "packages/app", "packages/app/src/main.ts", "import './page.js';"), ("elsewhere", "tools", "tools/src/main.ts", "import '../../packages/app/src/page.js';")] {
            let t = Tmp::new(
                &format!("conditions-ambient-{name}"),
                &[
                    ("package.json", r#"{ "workspaces": ["packages/*"] }"#),
                    ("packages/lib/package.json", lib),
                    ("packages/lib/src/index.ts", ""),
                    ("packages/app/package.json", r#"{ "name": "app" }"#),
                    ("packages/app/tsconfig.page.json", r#"{ "compilerOptions": { "allowJs": true }, "files": ["src/page.js", "types/lib.d.ts"] }"#),
                    ("packages/app/types/lib.d.ts", "declare module 'lib' {}"),
                    ("packages/app/src/page.js", "import 'lib';"),
                    (&format!("{program}/tsconfig.json"), conditions),
                    (entry, "export {};"),
                ],
            );
            let mut s = t.session();
            let of = |s: &Session| s.files().iter().find(|f| f.path.ends_with("page.js")).map(|f| (f.imports[0].target.clone(), f.imports[0].flags.ambient)).unwrap();
            let (declared, source) = ((Target::Local(t.path("packages/app/types/lib.d.ts")), true), (Target::Local(t.path("packages/lib/src/index.ts")), false));
            assert_eq!(of(&s), declared, "{name}");
            // The program comes to hold page.js, which didn't change, and lets go of it.
            for _ in 0..2 {
                assert!(s.overlay(&t.path(entry), import));
                assert_eq!(of(&s), source, "{name}");
                assert_matches_disk_plus(&s, &t, &[(entry, import)]);
                assert!(s.overlay(&t.path(entry), "export {};"));
                assert_eq!(of(&s), declared, "{name}");
            }
        }
    }
}
