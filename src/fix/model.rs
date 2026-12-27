//! What `fix` knows about one source file beyond the scanner's specifier
//! list: each import declaration, the names it binds and how the file uses
//! them (as values or only as types).

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};

/// A replacement of `start..end` (byte offsets) with `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

impl Edit {
    pub fn new(span: Span, text: impl Into<String>) -> Self {
        Edit { start: span.start as usize, end: span.end as usize, text: text.into() }
    }

    pub fn insert(at: u32, text: impl Into<String>) -> Self {
        Edit { start: at as usize, end: at as usize, text: text.into() }
    }
}

/// Applies non-overlapping edits. Returns `None` when two of them overlap.
pub fn apply_edits(source: &str, mut edits: Vec<Edit>) -> Option<String> {
    edits.sort_by_key(|e| (e.start, e.end));
    let mut out = String::with_capacity(source.len() + edits.iter().map(|e| e.text.len()).sum::<usize>());
    let mut at = 0;
    for e in &edits {
        if e.start < at || e.end < e.start || e.end > source.len() {
            return None;
        }
        out.push_str(&source[at..e.start]);
        out.push_str(&e.text);
        at = e.end;
    }
    out.push_str(&source[at..]);
    Some(out)
}

/// How a name is imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Imported {
    /// `import { name as local }`
    Named(String),
    /// `import local from`
    Default,
    /// `import * as local from`
    Namespace,
}

#[derive(Debug, Clone)]
pub struct ImportName {
    pub imported: Imported,
    pub local: String,
    /// The whole specifier (`type A as B`).
    pub span: Span,
    /// Written with an inline `type` modifier.
    pub inline_type: bool,
    /// Where the inline `type ` modifier is, to delete it.
    pub type_modifier: Option<Span>,
    /// References to the binding that read or write a value.
    pub value_refs: usize,
    /// References in type positions (including `typeof x` in a type).
    pub type_refs: usize,
    /// Of `type_refs`, those inside a class that uses decorators: with
    /// `emitDecoratorMetadata` the compiler may turn such an annotation into
    /// a runtime reference.
    pub decorated_refs: usize,
}

#[derive(Debug, Clone)]
pub struct ImportDecl {
    /// The whole statement.
    pub span: Span,
    pub specifier: String,
    /// The string literal, quotes included.
    pub source_span: Span,
    /// `import type ...`
    pub type_only: bool,
    pub names: Vec<ImportName>,
    /// `import './x'`: no import clause at all.
    pub bare: bool,
}

#[derive(Debug, Default)]
pub struct FileModel {
    pub imports: Vec<ImportDecl>,
    /// The file uses decorators: with `emitDecoratorMetadata` a type
    /// annotation can be a runtime reference.
    pub has_decorators: bool,
    pub parse_errors: usize,
}

/// Whether `fix` rewrites this kind of file. Single-file components and
/// declaration files are left alone.
pub fn rewritable(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    matches!(ext, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
        && !name.ends_with(".d.ts")
        && !name.ends_with(".d.mts")
        && !name.ends_with(".d.cts")
}

pub fn is_typescript(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("ts" | "tsx" | "mts" | "cts"))
}

pub fn source_type(path: &Path) -> SourceType {
    let st = SourceType::from_path(path).unwrap_or_default();
    if st.is_javascript() { st.with_jsx(true) } else { st }
}

impl FileModel {
    pub fn parse(path: &Path, source: &str) -> FileModel {
        let alloc = Allocator::default();
        let ret = Parser::new(&alloc, source, source_type(path)).parse();
        let mut model = FileModel { parse_errors: ret.diagnostics.len(), ..Default::default() };
        if ret.panicked {
            model.parse_errors = model.parse_errors.max(1);
            return model;
        }
        let sem = SemanticBuilder::new().with_build_nodes(true).build(&ret.program).semantic;
        let scoping = sem.scoping();
        model.has_decorators = sem.nodes().iter().any(|n| matches!(n.kind(), AstKind::Class(c) if uses_decorators(c)));
        let has_decorators = model.has_decorators;
        let refs = |id: &BindingIdentifier| -> (usize, usize, usize) {
            let Some(sym) = id.symbol_id.get() else { return (1, 0, 0) };
            let (mut value, mut ty, mut decorated) = (0, 0, 0);
            for r in scoping.get_resolved_references(sym) {
                if r.flags().is_value() {
                    value += 1;
                    continue;
                }
                ty += 1;
                if has_decorators && sem.nodes().ancestor_kinds(r.node_id()).any(|k| matches!(k, AstKind::Class(c) if uses_decorators(c))) {
                    decorated += 1;
                }
            }
            (value, ty, decorated)
        };
        for stmt in &ret.program.body {
            let Statement::ImportDeclaration(d) = stmt else { continue };
            let mut names = vec![];
            for s in d.specifiers.iter().flatten() {
                let (imported, local, inline_type, type_modifier) = match s {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let inline = s.import_kind.is_type();
                        let modifier = inline.then(|| Span::new(s.span.start, s.imported.span().start));
                        (Imported::Named(s.imported.name().to_string()), &s.local, inline, modifier)
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (Imported::Default, &s.local, false, None),
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (Imported::Namespace, &s.local, false, None),
                };
                let (value_refs, type_refs, decorated_refs) = refs(local);
                names.push(ImportName {
                    imported,
                    local: local.name.to_string(),
                    span: s.span(),
                    inline_type,
                    type_modifier,
                    value_refs,
                    type_refs,
                    decorated_refs,
                });
            }
            model.imports.push(ImportDecl {
                span: d.span,
                specifier: d.source.value.to_string(),
                source_span: d.source.span,
                type_only: d.import_kind.is_type(),
                bare: d.specifiers.is_none(),
                names,
            });
        }
        model
    }
}

/// Whether the class, a member of it or a parameter of one carries a decorator.
fn uses_decorators(c: &Class) -> bool {
    let params = |f: &Function| f.params.items.iter().any(|p| !p.decorators.is_empty());
    !c.decorators.is_empty()
        || c.body.body.iter().any(|e| match e {
            ClassElement::MethodDefinition(m) => !m.decorators.is_empty() || params(&m.value),
            ClassElement::PropertyDefinition(p) => !p.decorators.is_empty(),
            ClassElement::AccessorProperty(p) => !p.decorators.is_empty(),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(src: &str) -> FileModel {
        FileModel::parse(Path::new("a.ts"), src)
    }

    #[test]
    fn counts_value_and_type_uses() {
        let m = model(
            "import { A, B, C, type D } from './b';\nimport E from './e';\n\
             let x: A; let y: typeof B = C; export { E };\nexport type Z = D;\n",
        );
        let n = &m.imports[0].names;
        assert_eq!((n[0].value_refs, n[0].type_refs), (0, 1), "A is a type");
        assert_eq!(n[1].value_refs, 0, "typeof in a type position is not a value use");
        assert_eq!(n[2].value_refs, 1, "C is read");
        assert!(n[3].inline_type && n[3].type_modifier.is_some());
        assert!(m.imports[1].names[0].value_refs > 0, "a re-exported binding may be a value");
    }

    #[test]
    fn tells_annotations_inside_a_class_with_decorators() {
        let m = model(
            "import { A, B, C } from './b';\n@dec class X { constructor(a: A) {} }\nclass Y { m(@inject() b: B) {} }\nclass Z { m(c: C) {} }\nlet c: A;",
        );
        let n = &m.imports[0].names;
        assert_eq!((n[0].type_refs, n[0].decorated_refs), (2, 1));
        assert_eq!((n[1].type_refs, n[1].decorated_refs), (1, 1));
        assert_eq!((n[2].type_refs, n[2].decorated_refs), (1, 0));
    }

    #[test]
    fn edits_apply_in_order_and_reject_overlap() {
        let s = "abcdef";
        let out = apply_edits(s, vec![Edit { start: 4, end: 5, text: "X".into() }, Edit { start: 0, end: 1, text: "".into() }]);
        assert_eq!(out.as_deref(), Some("bcdXf"));
        assert!(apply_edits(s, vec![Edit { start: 0, end: 3, text: "".into() }, Edit { start: 2, end: 4, text: "".into() }]).is_none());
    }
}
