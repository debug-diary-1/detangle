//! Imports past an index file. When a module imports names from a module
//! that merely passes them on (`export * from`, `export { x } from`, an
//! import exported again), the import is rewritten to name the modules that
//! define them, so the importer no longer depends on everything the index
//! file gathers.
//!
//! What it never does: reach into another package (the importer, the index
//! file and the defining module share their nearest package.json), bypass a
//! module that does anything but re-export, or touch a side-effect import, a
//! namespace import, or an import with a comment or a suppression attached.
//! Bypassing an index file changes which modules load, and in which order;
//! that is what the project's tests are run for.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use oxc_span::Span;

use super::exports::{Exports, ReexportDecl, comments};
use super::model::{Edit, FileModel, ImportDecl, Imported, apply_edits, is_typescript, rewritable};
use super::type_only::used_as_type_only;
use super::{Candidate, Ctx};
use crate::graph::{Graph, ModuleKind};
use crate::scan::is_bare;

pub const KIND: &str = "direct-import";

/// Extensions a specifier may leave out, or write the JavaScript way.
const SCRIPT_EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

/// A comment on the line above that binds to the statement below it.
const SUPPRESSIONS: &[&str] =
    &["@ts-ignore", "@ts-expect-error", "@ts-nocheck", "eslint-disable", "prettier-ignore", "biome-ignore", "istanbul ignore", "c8 ignore", "v8 ignore"];

/// How a file writes the extension of what it imports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Ext {
    /// `./x` for x.ts
    None,
    /// `./x.js` for x.ts
    Js,
    /// `./x.ts` for x.ts
    Exact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Style {
    ext: Ext,
    /// Writes `./dir/index` rather than `./dir`.
    index: bool,
}

/// `dir/file.ext` → (`dir/file`, `ext`); a declaration file's extension is `d.ts`.
fn split_ext(id: &str) -> (&str, &str) {
    let name_at = id.rfind('/').map_or(0, |i| i + 1);
    let name = &id[name_at..];
    for d in [".d.ts", ".d.mts", ".d.cts"] {
        if let Some(stem) = name.strip_suffix(d) {
            return (&id[..name_at + stem.len()], &d[1..]);
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => (&id[..name_at + i], &name[i + 1..]),
        _ => (id, ""),
    }
}

fn last_segment(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// The style of one existing import: `specifier` as written, and the module
/// it resolved to.
fn style_of(specifier: &str, target_id: &str) -> Option<(Ext, Option<bool>)> {
    let (target_stem, target_ext) = split_ext(target_id);
    if !SCRIPT_EXTS.contains(&target_ext) {
        return None;
    }
    let (_, spec_ext) = split_ext(specifier);
    let is_index = last_segment(target_stem) == "index";
    if !SCRIPT_EXTS.contains(&spec_ext) {
        return Some((Ext::None, is_index.then(|| last_segment(specifier) == "index")));
    }
    let ext = if spec_ext == target_ext && matches!(target_ext, "ts" | "tsx" | "mts" | "cts") { Ext::Exact } else { Ext::Js };
    Some((ext, None))
}

/// The style of a module's own relative imports, if it has any.
fn style_in(g: &Graph, module: usize) -> Option<Style> {
    let mut ext: HashMap<Ext, usize> = HashMap::new();
    let (mut explicit, mut implicit) = (0, 0);
    for &e in &g.out[module] {
        let edge = &g.edges[e];
        if g.modules[edge.to].kind != ModuleKind::Local {
            continue;
        }
        for (spec, flags) in edge.imports() {
            if !spec.starts_with('.') || flags.resource || flags.jsdoc || flags.triple_slash {
                continue;
            }
            if let Some((x, index)) = style_of(spec, &g.modules[edge.to].id) {
                *ext.entry(x).or_default() += 1;
                match index {
                    Some(true) => explicit += 1,
                    Some(false) => implicit += 1,
                    None => {}
                }
            }
        }
    }
    let ext = [Ext::None, Ext::Js, Ext::Exact].into_iter().filter(|x| ext.contains_key(x)).max_by_key(|x| ext[x])?;
    Some(Style { ext, index: explicit > implicit })
}

/// A module's path from the root the way a specifier with this style would
/// end: `src/dir` for src/dir/index.ts, `src/x.js` for src/x.ts.
fn written(id: &str, style: Style, root: &Path) -> String {
    let (stem, ext) = split_ext(id);
    let script = SCRIPT_EXTS.contains(&ext) || ext.starts_with("d.");
    if !script {
        return id.to_string();
    }
    let js = match ext {
        "mts" | "mjs" | "d.mts" => "mjs",
        "cts" | "cjs" | "d.cts" => "cjs",
        "jsx" => "jsx",
        _ => "js",
    };
    match style.ext {
        Ext::Exact if !ext.starts_with("d.") => id.to_string(),
        Ext::Js | Ext::Exact => format!("{stem}.{js}"),
        Ext::None if matches!(js, "mjs" | "cjs") => format!("{stem}.{js}"),
        Ext::None => {
            let Some(dir) = stem.strip_suffix("/index") else { return stem.to_string() };
            // A file next to the directory, named like it, would be found first.
            let shadowed = ["ts", "tsx", "js", "jsx", "json", "d.ts"].iter().any(|e| root.join(format!("{dir}.{e}")).is_file());
            if style.index || shadowed { stem.to_string() } else { dir.to_string() }
        }
    }
}

/// The relative specifier from the module `from_id` to the path `to`
/// (both from the root, `/`-separated).
fn relative(from_id: &str, to: &str) -> String {
    let from: Vec<&str> = from_id.split('/').collect();
    let from = &from[..from.len() - 1];
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from.iter().zip(to_parts.iter()).take_while(|(a, b)| a == b).count();
    // Never the whole of `to`: its last segment names the module.
    let common = common.min(to_parts.len().saturating_sub(1));
    let ups = from.len() - common;
    let mut out = if ups == 0 { "./".to_string() } else { "../".repeat(ups) };
    out.push_str(&to_parts[common..].join("/"));
    out
}

/// One name of a rewritten statement, as it is called in the module that
/// defines it.
#[derive(Debug, Clone)]
struct Piece {
    imported: Imported,
    /// The binding in the importer (for an export: the exported name).
    local: String,
    /// Written with an inline `type` modifier.
    inline_type: bool,
    /// Marked as a type, or (in a TypeScript file) only ever used as one.
    as_type: bool,
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$') && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// Where a name is to be imported from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// A module of the importer's package, by its path.
    Module(usize),
    /// Another package, by the specifier the index file itself uses for it.
    Outside { module: usize, specifier: String },
}

/// What one statement is to become: per defining module (or `None`: the
/// index file itself, for what has to stay), the names from it.
struct Split {
    /// The statement being replaced.
    span: Span,
    export: bool,
    type_only: bool,
    groups: Vec<(Option<Target>, Vec<Piece>)>,
}

impl Split {
    fn add(&mut self, target: Option<Target>, piece: Piece) {
        match self.groups.iter_mut().find(|(t, _)| *t == target) {
            Some((_, pieces)) => pieces.push(piece),
            None => self.groups.push((target, vec![piece])),
        }
    }
}

/// How the statements of a file are laid out.
struct Layout<'s> {
    source: &'s str,
    newline: &'static str,
}

impl<'s> Layout<'s> {
    fn of(source: &'s str) -> Self {
        Layout { source, newline: if source.contains("\r\n") { "\r\n" } else { "\n" } }
    }

    fn text(&self, span: Span) -> &'s str {
        &self.source[span.start as usize..span.end as usize]
    }

    fn line_start(&self, at: u32) -> usize {
        self.source[..at as usize].rfind('\n').map_or(0, |i| i + 1)
    }

    /// The whitespace the statement's line starts with.
    fn indent(&self, span: Span) -> &'s str {
        let line = &self.source[self.line_start(span.start)..span.start as usize];
        if line.trim().is_empty() { line } else { "" }
    }

    /// Whether the file's one-line imports and exports are written `{a}`
    /// rather than `{ a }`.
    fn tight_braces(&self) -> bool {
        let (mut tight, mut spaced) = (0, 0);
        for line in self.source.lines().filter(|l| l.starts_with("import ") || l.starts_with("export ")) {
            if let Some(i) = line.find('{').filter(|_| line.contains('}')) {
                match line[i + 1..].chars().next() {
                    Some(' ') => spaced += 1,
                    Some('}') | None => {}
                    Some(_) => tight += 1,
                }
            }
        }
        tight > spaced
    }

    /// The line above the statement, when it is a comment that binds to it.
    fn suppressed(&self, span: Span) -> bool {
        let start = self.line_start(span.start);
        let above = self.source[..start].trim_end_matches(['\n', '\r']).rsplit('\n').next().unwrap_or("");
        let line_end = self.source[span.end as usize..].find('\n').map_or(self.source.len(), |i| span.end as usize + i);
        let after = &self.source[span.end as usize..line_end];
        SUPPRESSIONS.iter().any(|s| above.contains(s) || after.contains(s))
    }
}

/// How the statement being replaced is written.
#[derive(Clone, Copy)]
struct Format<'a> {
    /// The whitespace before the statement.
    indent: &'a str,
    /// One more level of it.
    unit: &'a str,
    /// What goes inside the braces: a space for `{ a }`, nothing for `{a}`.
    pad: &'a str,
    /// A comma after the last name of a statement that spans lines.
    trailing_comma: bool,
    nl: &'a str,
}

/// One statement, on one line if it fits and one name a line if not.
fn statement(head: &str, names: &[String], tail: &str, f: &Format) -> String {
    let Format { indent, unit, pad, trailing_comma, nl } = *f;
    let one = format!("{head}{{{pad}{}{pad}}}{tail}", names.join(", "));
    if indent.len() + one.len() <= 80 || names.len() < 2 {
        return one;
    }
    let mut s = format!("{head}{{{nl}");
    for (i, n) in names.iter().enumerate() {
        let comma = if trailing_comma || i + 1 < names.len() { "," } else { "" };
        s.push_str(&format!("{indent}{unit}{n}{comma}{nl}"));
    }
    s.push_str(&format!("{indent}}}{tail}"));
    s
}

struct Rewriter<'a, 'g> {
    graph: &'g Graph,
    exports: &'a mut Exports<'g>,
    /// Specifiers with a prefix that stands for a directory (`@/x` for
    /// `src/x`), as some import in the project shows: (prefix, directory) → seen.
    aliases: &'a mut HashMap<(String, String), bool>,
}

impl Rewriter<'_, '_> {
    /// Whether some other import in the project is written `prefix + rest`
    /// for the module at `dir + rest`.
    fn alias_in_use(&mut self, prefix: &str, dir: &str, except: usize) -> bool {
        let key = (prefix.to_string(), dir.to_string());
        if let Some(&known) = self.aliases.get(&key) {
            return known;
        }
        let g = self.graph;
        let found = g.edges.iter().any(|e| {
            e.to != except
                && g.modules[e.to].kind == ModuleKind::Local
                && e.imports().iter().any(|(spec, _)| {
                    is_bare(spec)
                        && spec.strip_prefix(prefix).is_some_and(|rest| {
                            !rest.is_empty()
                                && style_of(spec, &g.modules[e.to].id).is_some_and(|(ext, index)| {
                                    let style = Style { ext, index: index.unwrap_or(false) };
                                    written(&g.modules[e.to].id, style, &g.root) == format!("{dir}{rest}")
                                })
                        })
                })
        });
        self.aliases.insert(key, found);
        found
    }

    /// The specifier for `target` in `from`, which so far wrote `original`
    /// for `barrel`.
    fn specifier(&mut self, from: usize, barrel: usize, original: &str, target: usize) -> String {
        let g = self.graph;
        let id = |m: usize| g.modules[m].id.as_str();
        if is_bare(original) {
            // `@/components` for src/components/index.ts: keep the prefix
            // when it visibly stands for a directory.
            if let Some((ext, index)) = style_of(original, id(barrel)) {
                let style = Style { ext, index: index.unwrap_or(false) };
                let was = written(id(barrel), style, &g.root);
                let (a, b): (Vec<&str>, Vec<&str>) = (original.split('/').collect(), was.split('/').collect());
                let shared = a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count();
                if shared > 0 {
                    let join = |parts: &[&str]| if parts.is_empty() { String::new() } else { format!("{}/", parts.join("/")) };
                    let (prefix, dir) = (join(&a[..a.len() - shared]), join(&b[..b.len() - shared]));
                    let to = written(id(target), style, &g.root);
                    if let Some(rest) = to.strip_prefix(&dir).filter(|_| !dir.is_empty() || !prefix.is_empty())
                        && !rest.is_empty()
                        && self.alias_in_use(&prefix, &dir, barrel)
                    {
                        return format!("{prefix}{rest}");
                    }
                }
            }
        }
        let style = style_in(g, from)
            .or_else(|| style_in(g, barrel))
            .unwrap_or(Style { ext: Ext::None, index: false });
        let mut to = written(id(target), style, &g.root);
        if id(from).starts_with(&format!("{to}/")) {
            // An index file in this directory or above it: say so.
            to = written(id(target), Style { index: true, ..style }, &g.root);
        }
        relative(id(from), &to)
    }

    /// Where a name the importer takes from `barrel` should come from
    /// instead, and what it is called there: `None` when it has to stay.
    fn bypass(&mut self, barrel: usize, name: &Imported, package: &Path) -> Option<(Target, Imported)> {
        let (mut at, mut imported) = (barrel, name.clone());
        let mut seen = vec![];
        // Only a plain index file is passed over: nothing may be lost by
        // not loading it.
        while let Some(exports) = self.exports.of(at) {
            if exports.opaque || !exports.pure {
                break;
            }
            if seen.contains(&(at, imported.clone())) {
                // Re-exports that go round in a circle.
                return None;
            }
            seen.push((at, imported.clone()));
            match self.step(at, &imported, package) {
                Some((Target::Module(next), name)) => (at, imported) = (next, name),
                Some(outside) => return Some(outside),
                None => break,
            }
            if imported == Imported::Namespace {
                break;
            }
        }
        (at != barrel).then_some((Target::Module(at), imported))
    }

    /// Where `module` gets `name` from, and its name there: a module of the
    /// same package, or a package it names.
    fn step(&mut self, module: usize, name: &Imported, package: &Path) -> Option<(Target, Imported)> {
        use super::exports::Source;
        let exports = self.exports.of(module)?;
        let key = match name {
            Imported::Named(n) => n.as_str(),
            Imported::Default => "default",
            Imported::Namespace => return None,
        };
        let inside = |this: &mut Self, m: usize| {
            this.graph.modules[m].kind == ModuleKind::Local && this.exports.package_of(m).as_deref() == Some(package)
        };
        // What the index file takes from another package by its name, the
        // importer (in the index file's package) can take the same way.
        let outside = |m: usize, specifier: &str| Target::Outside { module: m, specifier: specifier.to_string() };
        if let Some(e) = exports.named.get(key) {
            let Source::From { specifier, imported } = &e.source else { return None };
            let next = self.exports.resolve(module, specifier)?;
            if inside(self, next) {
                return Some((Target::Module(next), imported.clone()));
            }
            let named = is_bare(specifier) && self.graph.modules[next].kind != ModuleKind::Unresolved;
            return named.then(|| (outside(next, specifier), imported.clone()));
        }
        for (specifier, _) in &exports.stars {
            let Some(next) = self.exports.resolve(module, specifier) else { continue };
            if self.graph.modules[next].kind != ModuleKind::Local {
                continue;
            }
            if inside(self, next) {
                if self.exports.origin(next, name, package).is_some() {
                    return Some((Target::Module(next), name.clone()));
                }
            } else if is_bare(specifier)
                && let Some(theirs) = self.exports.package_of(next)
                && self.exports.origin(next, name, &theirs).is_some()
            {
                // A package of this workspace, whose source says it has the name.
                return Some((outside(next, specifier), name.clone()));
            }
        }
        None
    }

    /// The new contents of `from` with its imports from `barrel` taken to
    /// the modules that define the names, and those modules.
    fn rewrite(&mut self, from: usize, barrel: usize, edge: usize) -> Option<(String, BTreeSet<usize>)> {
        let g = self.graph;
        let (fm, bm) = (&g.modules[from], &g.modules[barrel]);
        if from == barrel || fm.kind != ModuleKind::Local || bm.kind != ModuleKind::Local || !fm.scanned || fm.parse_errors > 0 {
            return None;
        }
        let path = g.root.join(&fm.id);
        if !rewritable(&path) {
            return None;
        }
        let package = self.exports.package_of(from)?;
        if self.exports.package_of(barrel).as_deref() != Some(&package) {
            return None;
        }
        let imports = g.edges[edge].imports();
        // A require or a dynamic import of the index file keeps the
        // dependency whatever happens to the import statements.
        if imports.iter().any(|(_, f)| !f.is_import() || f.resource || f.jsdoc) {
            return None;
        }
        let specifiers: BTreeSet<&str> = imports.iter().map(|(s, _)| *s).collect();
        let source = std::fs::read_to_string(&path).ok()?;
        let model = FileModel::parse(&path, &source);
        if model.parse_errors > 0 {
            return None;
        }
        let own = super::exports::ModuleExports::parse(&path, &source);
        if own.star_decls.iter().any(|(_, s, _, name)| name.is_none() && specifiers.contains(s.as_str())) {
            // `export * from './index'` can't name what it passes on.
            return None;
        }
        let layout = Layout::of(&source);
        let comment_spans = comments(&path, &source);
        let untouchable =
            |span: Span| layout.suppressed(span) || comment_spans.iter().any(|c| c.start >= span.start && c.end <= span.end);

        let mut splits: Vec<(Split, &str, Span)> = vec![];
        for d in model.imports.iter().filter(|d| specifiers.contains(d.specifier.as_str())) {
            let split = self.split_import(d, barrel, &package, is_typescript(&path) && !super::type_only::keeps_imports(&path))?;
            if untouchable(d.span) {
                return None;
            }
            splits.push((split, &d.specifier, d.source_span));
        }
        for d in own.reexports.iter().filter(|d| specifiers.contains(d.specifier.as_str())) {
            let split = self.split_reexport(d, barrel, &package)?;
            if untouchable(d.span) {
                return None;
            }
            splits.push((split, &d.specifier, d.source_span));
        }
        // Something has to leave the index file, and no value may stay.
        if splits.is_empty() || splits.iter().all(|(s, _, _)| s.groups.iter().all(|(t, _)| t.is_none())) {
            return None;
        }

        let mut targets = BTreeSet::new();
        let mut edits = vec![];
        // Existing imports of the defining modules, to add names to rather
        // than import a module twice.
        let rewritten: Vec<Span> = splits.iter().map(|(s, _, _)| s.span).collect();
        let mut extended: HashMap<usize, String> = HashMap::new();
        for (split, original, source_span) in &splits {
            let quote = &layout.text(*source_span)[..1];
            let tail_at = source_span.end as usize;
            let tail = &source[tail_at..split.span.end as usize];
            if !matches!(tail.trim(), "" | ";") {
                // Import attributes (`with { type: 'json' }`) stay as they are.
                return None;
            }
            let indent = layout.indent(split.span);
            let text = layout.text(split.span);
            let unit = text
                .split('\n')
                .nth(1)
                .map(|l| &l[..l.len() - l.trim_start().len()])
                .filter(|u| u.len() > indent.len())
                .map_or("  ", |u| &u[indent.len()..]);
            // `{a}` or `{ a }`, a comma after the last name or none: as the
            // statement has it, or (when it can't tell) the file's others.
            let multiline = text.contains('\n');
            let tight = if multiline || !text.contains('{') { layout.tight_braces() } else { !text.contains("{ ") };
            let trailing_comma = !multiline || text[..text.rfind('}').unwrap_or(text.len())].trim_end().ends_with(',');
            let format = Format { indent, unit, pad: if tight { "" } else { " " }, trailing_comma, nl: layout.newline };
            let mut statements: Vec<String> = vec![];
            for (target, pieces) in &split.groups {
                let spec = match target {
                    None => original.to_string(),
                    Some(Target::Outside { module, specifier }) => {
                        targets.insert(*module);
                        specifier.clone()
                    }
                    Some(Target::Module(t)) => {
                        targets.insert(*t);
                        self.specifier(from, barrel, original, *t)
                    }
                };
                let from_clause = format!(" from {quote}{spec}{quote}{tail}");
                let mut pieces: Vec<&Piece> = pieces.iter().collect();
                let all_type = split.type_only || pieces.iter().all(|p| p.as_type);
                if !split.export
                    && let Some(t) = target
                {
                    // Names that fit an import the file already has go there.
                    let host = model.imports.iter().find(|d| {
                        !rewritten.contains(&d.span)
                            && d.type_only == all_type
                            && !d.bare
                            && !d.names.is_empty()
                            && d.names.iter().all(|n| n.imported != Imported::Namespace)
                            && match t {
                                Target::Module(t) => self.exports.resolve(from, &d.specifier) == Some(*t),
                                Target::Outside { specifier, .. } => d.specifier == *specifier,
                            }
                            && !untouchable(d.span)
                            && matches!(source[d.source_span.end as usize..d.span.end as usize].trim(), "" | ";")
                    });
                    if let Some(host) = host {
                        let taken = |p: &Piece| host.names.iter().any(|n| n.local == p.local);
                        let named = |p: &Piece| {
                            let Imported::Named(name) = &p.imported else { return None };
                            let ty = if p.inline_type && !host.type_only { "type " } else { "" };
                            Some(if *name == p.local { format!("{ty}{name}") } else { format!("{ty}{name} as {}", p.local) })
                        };
                        let host_default = host.names.iter().find(|n| n.imported == Imported::Default);
                        match host.names.iter().rfind(|n| matches!(n.imported, Imported::Named(_))) {
                            Some(last) => {
                                // `import { a } from` → `import { a, b } from`
                                let before = &source[..last.span.start as usize];
                                let gap = &before[before.rfind([',', '{']).map_or(before.len(), |i| i + 1)..];
                                let sep = if gap.contains('\n') { format!(",{gap}") } else { ", ".to_string() };
                                let at = last.span.end as usize;
                                pieces.retain(|p| match named(p).filter(|_| !taken(p)) {
                                    Some(text) => {
                                        extended.entry(at).or_default().push_str(&format!("{sep}{text}"));
                                        false
                                    }
                                    None => true,
                                });
                                // `import { a } from` → `import D, { a } from`
                                let brace = source[host.span.start as usize..last.span.start as usize].find('{');
                                if let (None, false, Some(brace)) = (host_default, all_type, brace)
                                    && let Some(i) = pieces.iter().position(|p| p.imported == Imported::Default && !taken(p))
                                {
                                    let d = pieces.remove(i);
                                    extended.entry(host.span.start as usize + brace).or_default().push_str(&format!("{}, ", d.local));
                                }
                            }
                            None => {
                                // `import D from` → `import D, { a } from`
                                let names: Vec<String> = pieces.iter().filter(|p| !taken(p)).filter_map(|p| named(p)).collect();
                                if let (Some(d), false, false) = (host_default, all_type, names.is_empty()) {
                                    pieces.retain(|p| taken(p) || named(p).is_none());
                                    let pad = format.pad;
                                    extended
                                        .entry(d.span.end as usize)
                                        .or_default()
                                        .push_str(&format!(", {{{pad}{}{pad}}}", names.join(", ")));
                                }
                            }
                        }
                    }
                }
                statements.extend(render(split.export, all_type, &pieces, &from_clause, &format));
            }
            if statements.is_empty() {
                // Everything went into existing imports: the line goes.
                let start = layout.line_start(split.span.start);
                let blank_before = source[start..split.span.start as usize].trim().is_empty();
                let rest = &source[split.span.end as usize..];
                let line_end = rest.find('\n').map_or(rest.len(), |i| i + 1);
                if blank_before && rest[..line_end].trim().is_empty() {
                    edits.push(Edit { start, end: split.span.end as usize + line_end, text: String::new() });
                } else {
                    edits.push(Edit::new(split.span, ""));
                }
            } else {
                edits.push(Edit::new(split.span, statements.join(&format!("{}{indent}", layout.newline))));
            }
        }
        edits.extend(extended.into_iter().map(|(at, text)| Edit { start: at, end: at, text }));
        let text = apply_edits(&source, edits)?;
        (text != source).then_some((text, targets))
    }

    /// `erases`: a name the file only uses as a type costs no runtime
    /// dependency (TypeScript, and a tsconfig that drops such imports).
    fn split_import(&mut self, d: &ImportDecl, barrel: usize, package: &Path, erases: bool) -> Option<Split> {
        if d.bare || d.names.is_empty() {
            // `import './index'` is there for what loading it does.
            return None;
        }
        let mut split = Split { span: d.span, export: false, type_only: d.type_only, groups: vec![] };
        for n in &d.names {
            if n.imported == Imported::Namespace {
                return None;
            }
            let as_type = d.type_only || n.inline_type || (erases && used_as_type_only(n));
            let (target, imported) = match self.bypass(barrel, &n.imported, package) {
                Some((target, imported)) => (Some(target), imported),
                // A type may stay behind: it costs no runtime dependency.
                None if as_type => (None, n.imported.clone()),
                None => return None,
            };
            if matches!(&imported, Imported::Named(name) if !is_identifier(name)) {
                return None;
            }
            split.add(target, Piece { imported, local: n.local.clone(), inline_type: n.inline_type, as_type });
        }
        Some(split)
    }

    fn split_reexport(&mut self, d: &ReexportDecl, barrel: usize, package: &Path) -> Option<Split> {
        if d.names.is_empty() {
            return None;
        }
        let mut split = Split { span: d.span, export: true, type_only: d.type_only, groups: vec![] };
        for n in &d.names {
            if !is_identifier(&n.imported) || !is_identifier(&n.exported) {
                return None;
            }
            let name = if n.imported == "default" { Imported::Default } else { Imported::Named(n.imported.clone()) };
            let (target, imported) = match self.bypass(barrel, &name, package) {
                Some((target, imported)) => (Some(target), imported),
                None if d.type_only || n.inline_type => (None, name),
                None => return None,
            };
            if matches!(&imported, Imported::Named(name) if !is_identifier(name)) {
                return None;
            }
            let as_type = d.type_only || n.inline_type;
            split.add(target, Piece { imported, local: n.exported.clone(), inline_type: n.inline_type, as_type });
        }
        Some(split)
    }
}

/// The statements for the names one module provides.
fn render(export: bool, all_type: bool, pieces: &[&Piece], from_clause: &str, f: &Format) -> Vec<String> {
    let mut out = vec![];
    let named = |p: &Piece, with_type: bool| {
        let ty = if with_type && p.inline_type { "type " } else { "" };
        match &p.imported {
            Imported::Named(n) if *n == p.local => format!("{ty}{n}"),
            Imported::Named(n) => format!("{ty}{n} as {}", p.local),
            Imported::Default if p.local == "default" => format!("{ty}default"),
            Imported::Default => format!("{ty}default as {}", p.local),
            Imported::Namespace => unreachable!("a namespace is its own statement"),
        }
    };
    let namespaces: Vec<&&Piece> = pieces.iter().filter(|p| p.imported == Imported::Namespace).collect();
    let rest: Vec<&&Piece> = pieces.iter().filter(|p| p.imported != Imported::Namespace).collect();
    if export {
        if !rest.is_empty() {
            // `export { type A }` alone keeps no value: say `export type`.
            let head = if all_type { "export type " } else { "export " };
            let names: Vec<String> = rest.iter().map(|p| named(p, !all_type)).collect();
            out.push(statement(head, &names, from_clause, f));
        }
        for p in namespaces {
            let ty = if all_type { "type " } else { "" };
            out.push(format!("export {ty}* as {}{from_clause}", p.local));
        }
        return out;
    }
    // `import type D, { A }` isn't allowed, and an inline `type` can't mark
    // a default import: those get a statement each.
    let names: Vec<String> = rest.iter().filter(|p| p.imported != Imported::Default).map(|p| named(p, !all_type)).collect();
    let mut joined = false;
    for d in rest.iter().filter(|p| p.imported == Imported::Default) {
        if all_type {
            out.push(format!("import type {}{from_clause}", d.local));
        } else if !joined && !names.is_empty() {
            joined = true;
            out.push(statement(&format!("import {}, ", d.local), &names, from_clause, f));
        } else {
            out.push(format!("import {}{from_clause}", d.local));
        }
    }
    if !joined && !names.is_empty() {
        out.push(statement(if all_type { "import type " } else { "import " }, &names, from_clause, f));
    }
    for p in namespaces {
        let ty = if all_type { "type " } else { "" };
        out.push(format!("import {ty}* as {}{from_clause}", p.local));
    }
    out
}

pub fn propose(ctx: &Ctx) -> Vec<Candidate> {
    let g = ctx.graph;
    let mut exports = Exports::new(g);
    let mut aliases = HashMap::new();
    let mut rewriter = Rewriter { graph: g, exports: &mut exports, aliases: &mut aliases };
    let mut single = vec![];
    // Per index file: the importers that can do without it.
    let mut by_barrel: BTreeMap<usize, Vec<(usize, String)>> = BTreeMap::new();
    for &e in &ctx.targets {
        let edge = &g.edges[e];
        let Some((text, targets)) = rewriter.rewrite(edge.from, edge.to, e) else { continue };
        let (from, to) = (&g.modules[edge.from].id, &g.modules[edge.to].id);
        let names: Vec<&str> = targets.iter().map(|&t| g.modules[t].id.as_str()).collect();
        single.push(Candidate {
            kind: KIND,
            key: format!("{KIND}:{from}:{to}"),
            summary: format!("{from}: import from {} instead of through {to}", names.join(", ")),
            writes: vec![(g.root.join(from), Some(text.clone()))],
        });
        by_barrel.entry(edge.to).or_default().push((edge.from, text));
    }
    // One importer going direct may leave the cycle as it is while all of
    // them together take the index file out of it: that is tried first, and
    // each importer on its own after.
    let mut out = vec![];
    for (barrel, importers) in by_barrel {
        if importers.len() < 2 {
            continue;
        }
        let to = &g.modules[barrel].id;
        let files: Vec<&str> = importers.iter().map(|(m, _)| g.modules[*m].id.as_str()).collect();
        out.push(Candidate {
            kind: KIND,
            key: format!("{KIND}:*:{to}:{}", files.join(",")),
            summary: format!("{} files: import from the defining modules instead of through {to}", importers.len()),
            writes: importers.iter().map(|(m, text)| (g.root.join(&g.modules[*m].id), Some(text.clone()))).collect(),
        });
    }
    out.extend(single);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_specifiers() {
        assert_eq!(relative("src/a.ts", "src/b"), "./b");
        assert_eq!(relative("src/a/b.ts", "src/c/d"), "../c/d");
        assert_eq!(relative("src/a/b/c.ts", "src/x"), "../../x");
        assert_eq!(relative("a.ts", "lib/x.js"), "./lib/x.js");
        assert_eq!(relative("src/a/b.ts", "src/a"), "../a");
    }

    #[test]
    fn styles_are_read_from_existing_imports() {
        assert_eq!(style_of("./x", "src/x.ts"), Some((Ext::None, None)));
        assert_eq!(style_of("./x.js", "src/x.ts"), Some((Ext::Js, None)));
        assert_eq!(style_of("./x.ts", "src/x.ts"), Some((Ext::Exact, None)));
        assert_eq!(style_of("./x.js", "src/x.js"), Some((Ext::Js, None)));
        assert_eq!(style_of("./dir", "src/dir/index.ts"), Some((Ext::None, Some(false))));
        assert_eq!(style_of("./dir/index", "src/dir/index.ts"), Some((Ext::None, Some(true))));
        assert_eq!(style_of("./x.vue", "src/x.vue"), None);
    }

    #[test]
    fn modules_are_written_in_the_files_style() {
        let root = Path::new("/nonexistent");
        let s = |ext, index| Style { ext, index };
        assert_eq!(written("src/x.ts", s(Ext::None, false), root), "src/x");
        assert_eq!(written("src/x.tsx", s(Ext::Js, false), root), "src/x.js");
        assert_eq!(written("src/x.mts", s(Ext::Js, false), root), "src/x.mjs");
        assert_eq!(written("src/x.ts", s(Ext::Exact, false), root), "src/x.ts");
        assert_eq!(written("src/d/index.ts", s(Ext::None, false), root), "src/d");
        assert_eq!(written("src/d/index.ts", s(Ext::None, true), root), "src/d/index");
        assert_eq!(written("src/d/index.ts", s(Ext::Js, false), root), "src/d/index.js");
        assert_eq!(written("src/x.vue", s(Ext::None, false), root), "src/x.vue");
        assert_eq!(written("src/x.d.ts", s(Ext::None, false), root), "src/x");
    }

    #[test]
    fn long_statements_break_one_name_a_line() {
        let names: Vec<String> = ["alpha", "beta"].iter().map(|s| s.to_string()).collect();
        let f = Format { indent: "", unit: "  ", pad: " ", trailing_comma: true, nl: "\n" };
        assert_eq!(statement("import ", &names, " from './x'", &f), "import { alpha, beta } from './x'");
        assert_eq!(statement("import ", &names, " from './x'", &Format { pad: "", ..f }), "import {alpha, beta} from './x'");
        let long = " from './a/very/long/path/that/goes/on/and/on/and/on/until/the/line/is/too/long'";
        assert_eq!(statement("import ", &names, long, &f), format!("import {{\n  alpha,\n  beta,\n}}{long}"));
        let bare = Format { trailing_comma: false, unit: "\t", ..f };
        assert_eq!(statement("import ", &names, long, &bare), format!("import {{\n\talpha,\n\tbeta\n}}{long}"));
    }
}
