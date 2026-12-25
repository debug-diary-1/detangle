//! Marks an import `import type` when the importing file only uses the
//! imported names as types. TypeScript already erases such an import at
//! compile time; saying so in the syntax takes the edge out of the runtime
//! graph without changing what runs.

use oxc_span::Span;

use super::model::{Edit, FileModel, ImportDecl, ImportName, Imported, apply_edits, is_typescript};
use super::{Candidate, Ctx};

pub const KIND: &str = "type-only";

pub fn propose(ctx: &Ctx) -> Vec<Candidate> {
    let g = ctx.graph;
    let mut out = vec![];
    for &e in &ctx.targets {
        let edge = &g.edges[e];
        if edge.flags.type_only {
            continue;
        }
        let path = g.root.join(&g.modules[edge.from].id);
        if !is_typescript(&path) {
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
        // edge stays; anything else behind the edge (a require, a re-export,
        // a dynamic import) is found out when the graph is rebuilt.
        if decls.is_empty() || !decls.iter().all(|d| convertible(d)) {
            continue;
        }
        let edits: Vec<Edit> = decls.iter().flat_map(|d| rewrite(d, &source)).collect();
        let Some(text) = apply_edits(&source, edits) else { continue };
        let (from, to) = (&g.modules[edge.from].id, &g.modules[edge.to].id);
        out.push(Candidate {
            kind: KIND,
            key: format!("{KIND}:{from}:{to}"),
            summary: format!("{from}: import {to} as types only"),
            writes: vec![(path, Some(text))],
        });
    }
    out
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
        let text = format!("import type {} from {quote}{tail}\nimport type {clause} from {quote}{tail}", default.local);
        return vec![Edit::new(d.span, text)];
    }
    let mut edits = vec![Edit::insert(d.span.start + "import".len() as u32, " type")];
    edits.extend(d.names.iter().filter_map(|n| n.type_modifier).map(|m: Span| Edit::new(m, "")));
    edits
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
    fn leaves_values_and_unused_names() {
        assert!(fix("import { A } from './b';\nnew A();").is_none());
        assert!(fix("import { A } from './b';").is_none());
        assert!(fix("import './b';").is_none());
    }
}
