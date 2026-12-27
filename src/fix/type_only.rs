//! Marks an import `import type` when the importing file only uses the
//! imported names as types, and a re-export `export type` when the names
//! are types where they are declared. TypeScript already erases such an
//! import at compile time; saying so in the syntax takes the edge out of the
//! runtime graph without changing what runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use oxc_span::Span;

use super::exports::{Exports, ModuleExports, ReexportDecl, Source};
use super::model::{Edit, FileModel, ImportDecl, ImportName, Imported, apply_edits, is_typescript};
use super::{Candidate, Ctx};

pub const KIND: &str = "type-only";

pub fn propose(ctx: &Ctx) -> Vec<Candidate> {
    let g = ctx.graph;
    let mut exports = Exports::new(g);
    let star_syntax = typescript_major(&g.root).is_some_and(|v| v >= 5);
    let mut kept = HashMap::new();
    let mut out = vec![];
    for &e in &ctx.targets {
        let edge = &g.edges[e];
        if edge.flags.type_only {
            continue;
        }
        let path = g.root.join(&g.modules[edge.from].id);
        if !is_typescript(&path) || keeps_unused_imports(&path, &g.root, &mut kept) {
            continue;
        }
        let Some(source) = ctx.read(&path) else { continue };
        let model = FileModel::parse(&path, &source);
        if model.parse_errors > 0 {
            continue;
        }
        let specifiers: Vec<&str> = edge.imports().into_iter().filter(|(_, f)| !f.type_only).map(|(s, _)| s).collect();
        let decls: Vec<&ImportDecl> =
            model.imports.iter().filter(|d| !d.type_only && specifiers.contains(&d.specifier.as_str())).collect();
        // Every value import of the target has to become type-only, or the
        // edge stays; anything else behind the edge (a require, a dynamic
        // import) is found out when the graph is rebuilt.
        if !decls.iter().all(|d| convertible(d)) {
            continue;
        }
        let mut edits: Vec<Edit> = decls.iter().flat_map(|d| rewrite(d, &source)).collect();
        let mut passed_on = false;
        if edge.flags.reexport {
            // What the file passes on from the target: types there, or not.
            let own = ModuleExports::parse(&path, &source);
            let Some(package) = exports.package_of(edge.to) else { continue };
            let reexports: Vec<&ReexportDecl> =
                own.reexports.iter().filter(|d| !d.type_only && specifiers.contains(&d.specifier.as_str())).collect();
            let all_types = reexports.iter().all(|d| {
                !d.names.is_empty()
                    && d.names.iter().all(|n| {
                        let name = if n.imported == "default" { Imported::Default } else { Imported::Named(n.imported.clone()) };
                        n.inline_type || exports.origin(edge.to, &name, &package).is_some_and(|o| o.type_only)
                    })
            });
            let stars: Vec<_> =
                own.star_decls.iter().filter(|(_, s, ty, _)| !ty && specifiers.contains(&s.as_str())).collect();
            if !all_types || (!stars.is_empty() && !(star_syntax && only_types(&mut exports, edge.to, &package, 0))) {
                continue;
            }
            passed_on = !reexports.is_empty() || !stars.is_empty();
            for d in reexports {
                edits.push(Edit::insert(d.span.start + "export".len() as u32, " type"));
                edits.extend(d.names.iter().filter_map(|n| n.type_modifier).map(|m| Edit::new(m, "")));
            }
            edits.extend(stars.iter().map(|(span, ..)| Edit::insert(span.start + "export".len() as u32, " type")));
        }
        if edits.is_empty() {
            continue;
        }
        let Some(text) = apply_edits(&source, edits) else { continue };
        let (from, to) = (&g.modules[edge.from].id, &g.modules[edge.to].id);
        let what = match (decls.is_empty(), passed_on) {
            (false, false) => format!("import {to} as types only"),
            (true, _) => format!("re-export {to} as types only"),
            (false, true) => format!("import and re-export {to} as types only"),
        };
        out.push(Candidate {
            kind: KIND,
            key: format!("{KIND}:{from}:{to}"),
            summary: format!("{from}: {what}"),
            writes: vec![(path, Some(text))],
        });
    }
    out
}

/// Whether the tsconfig nearest to the file keeps an import whose names are
/// only used as types (`verbatimModuleSyntax`, `importsNotUsedAsValues`,
/// `preserveValueImports`, set there or in a config it extends): there the
/// import still loads its module, and `import type` would stop that.
pub(crate) fn keeps_unused_imports(file: &Path, root: &Path, memo: &mut HashMap<PathBuf, bool>) -> bool {
    let Some(dir) = file.parent() else { return false };
    if let Some(&known) = memo.get(dir) {
        return known;
    }
    let config = dir.ancestors().take_while(|d| d.starts_with(root)).map(|d| d.join("tsconfig.json")).find(|p| p.is_file());
    let keeps = config.is_some_and(|p| {
        let option = |name: &str| crate::tsconfig_fallback::compiler_option(&p, name);
        option("verbatimModuleSyntax").is_some_and(|v| v == true)
            || option("preserveValueImports").is_some_and(|v| v == true)
            || option("importsNotUsedAsValues").is_some_and(|v| v == "preserve" || v == "error")
    });
    memo.insert(dir.to_path_buf(), keeps);
    keeps
}

/// `keeps_unused_imports` for the other rewrites: wherever the nearest
/// tsconfig is, remembered for the run.
pub(crate) fn keeps_imports(file: &Path) -> bool {
    thread_local! {
        static MEMO: std::cell::RefCell<HashMap<PathBuf, bool>> = std::cell::RefCell::new(HashMap::new());
    }
    let top = file.ancestors().last().unwrap_or(Path::new(""));
    MEMO.with(|m| keeps_unused_imports(file, top, &mut m.borrow_mut()))
}

/// The major version of the project's TypeScript (`export type *` needs 5).
fn typescript_major(root: &Path) -> Option<u32> {
    let dir = root.ancestors().find(|d| d.join("node_modules/typescript/package.json").is_file())?;
    let text = std::fs::read_to_string(dir.join("node_modules/typescript/package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get("version")?.as_str()?.split('.').next()?.parse().ok()
}

/// Whether everything the module exports is a type.
fn only_types(exports: &mut Exports, module: usize, package: &Path, depth: usize) -> bool {
    let Some(m) = exports.of(module) else { return false };
    if m.opaque || depth > 16 || (m.named.is_empty() && m.stars.is_empty()) {
        return false;
    }
    m.named.iter().filter(|(name, _)| *name != "default").all(|(name, e)| {
        e.type_only
            || (e.source != Source::Local && exports.origin(module, &Imported::Named(name.clone()), package).is_some_and(|o| o.type_only))
    }) && m.stars.iter().all(|(specifier, ty)| {
        *ty || exports.resolve(module, specifier).is_some_and(|next| {
            exports.package_of(next).as_deref() == Some(package) && only_types(exports, next, package, depth + 1)
        })
    })
}

/// Whether the file uses the name, and only as a type. An unused name is
/// left alone: it may be a JSX factory or kept for its module's side
/// effects. So is a type annotation inside a class with decorators: with
/// `emitDecoratorMetadata` the compiler emits it as a value
/// (`design:paramtypes`), and an `import type` would turn it into `Object`.
pub fn used_as_type_only(n: &ImportName) -> bool {
    n.value_refs == 0 && n.type_refs > 0 && n.decorated_refs == 0
}

/// Whether every name the declaration binds is used, and only as a type.
fn convertible(d: &ImportDecl) -> bool {
    !d.bare && !d.names.is_empty() && d.names.iter().all(|n| n.inline_type || used_as_type_only(n))
}

fn rewrite(d: &ImportDecl, source: &str) -> Vec<Edit> {
    let default = d.names.iter().find(|n| n.imported == Imported::Default);
    let rest: Vec<_> = d.names.iter().filter(|n| n.imported != Imported::Default).collect();
    if let (Some(default), false) = (default, rest.is_empty()) {
        // `import type D, { A }` isn't allowed: one statement each.
        let quote = &source[d.source_span.start as usize..d.source_span.end as usize];
        let tail = &source[d.source_span.end as usize..d.span.end as usize];
        let clause = if rest[0].imported == Imported::Namespace {
            format!("* as {}", rest[0].local)
        } else {
            let names: Vec<String> = rest
                .iter()
                .map(|n| {
                    let from = n.type_modifier.map_or(n.span.start, |m| m.end) as usize;
                    source[from..n.span.end as usize].to_string()
                })
                .collect();
            format!("{{ {} }}", names.join(", "))
        };
        let line = &source[source[..d.span.start as usize].rfind('\n').map_or(0, |i| i + 1)..d.span.start as usize];
        let indent = if line.trim().is_empty() { line } else { "" };
        let nl = if source.contains("\r\n") { "\r\n" } else { "\n" };
        let text = format!("import type {} from {quote}{tail}{nl}{indent}import type {clause} from {quote}{tail}", default.local);
        return vec![Edit::new(d.span, text)];
    }
    let mut edits = vec![Edit::insert(d.span.start + "import".len() as u32, " type")];
    edits.extend(d.names.iter().filter_map(|n| n.type_modifier).map(|m: Span| Edit::new(m, "")));
    edits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(src: &str) -> Option<String> {
        let m = FileModel::parse(Path::new("a.ts"), src);
        if !m.imports.iter().all(convertible) {
            return None;
        }
        apply_edits(src, m.imports.iter().flat_map(|d| rewrite(d, src)).collect())
    }

    #[test]
    fn rewrites_each_import_shape() {
        assert_eq!(fix("import { A, type B as C } from './b';\nlet x: A | C;").unwrap(), "import type { A, B as C } from './b';\nlet x: A | C;");
        assert_eq!(fix("import * as b from \"./b\";\nlet x: b.T;").unwrap(), "import type * as b from \"./b\";\nlet x: b.T;");
        assert_eq!(
            fix("import D, { A } from './b';\nlet x: A | D;").unwrap(),
            "import type D from './b';\nimport type { A } from './b';\nlet x: A | D;"
        );
    }

    #[test]
    fn keeps_line_endings_indentation_and_a_byte_order_mark() {
        assert_eq!(
            fix("\u{feff}import D, { A } from './b';\r\nlet x: A | D;\r\n").unwrap(),
            "\u{feff}import type D from './b';\r\nimport type { A } from './b';\r\nlet x: A | D;\r\n"
        );
        assert_eq!(fix("\u{feff}import { A } from './b';\nlet x: A;").unwrap(), "\u{feff}import type { A } from './b';\nlet x: A;");
    }

    #[test]
    fn respects_a_tsconfig_that_keeps_unused_imports() {
        let dir = std::env::temp_dir().join(format!("detangle-type-only-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("tsconfig.json"), "{ \"compilerOptions\": { \"importsNotUsedAsValues\" : \"preserve\" } }").unwrap();
        assert!(keeps_unused_imports(&dir.join("src/deep/a.ts"), &dir, &mut HashMap::new()));
        std::fs::write(dir.join("src/tsconfig.json"), "{ \"compilerOptions\": { \"importsNotUsedAsValues\": \"remove\", \"preserveValueImports\": false } }").unwrap();
        assert!(!keeps_unused_imports(&dir.join("src/deep/a.ts"), &dir, &mut HashMap::new()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_values_and_unused_names() {
        assert!(fix("import { A } from './b';\nnew A();").is_none());
        assert!(fix("import { A } from './b';").is_none());
        assert!(fix("import './b';").is_none());
    }
}
