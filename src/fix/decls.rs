//! The top-level statements of a file, as `fix` needs them to move a
//! declaration to another module: what each one declares, which other
//! top-level names it uses (and how), and whether evaluating it when the
//! module loads does anything but define a name.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::GetSpan;

use super::model::{FileModel, is_typescript, source_type};

/// How one statement uses a top-level name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Use {
    pub value: bool,
    pub ty: bool,
    /// Read or written while the module loads (not inside a function body).
    pub eager: bool,
    pub write: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Import,
    /// A declaration (with or without `export`).
    Decl,
    /// `export { a, b as c }`
    ExportList,
    /// `export ... from`
    ReExport,
    /// Anything else: code that runs when the module loads, `export default`.
    Other,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    /// The statement.
    pub start: usize,
    pub end: usize,
    /// With the comments above it, from the start of the line to the end of
    /// the statement's last line (newline included).
    pub full_start: usize,
    pub full_end: usize,
    /// Where the declaration begins, after any `export`.
    pub decl_start: usize,
    pub names: Vec<String>,
    /// Written `export const ...`.
    pub exported: bool,
    /// An interface or a type alias: nothing of it exists at run time.
    pub type_decl: bool,
    /// Loading the module only defines the names: no call, no assignment.
    pub inert: bool,
    /// Uses `import.meta`, `require` or `import()`, which depend on where
    /// the code is.
    pub located: bool,
    /// Contains JSX: with the classic transform it needs `React` in scope,
    /// which no reference shows.
    pub jsx: bool,
    /// Names called (or constructed) as the module loads. The statement is
    /// only as inert as those calls are: a library's constructor or factory
    /// builds a value, a function of the project may do anything.
    pub calls: Vec<String>,
    pub uses: BTreeMap<String, Use>,
}

/// `export [type] * [as name] from "specifier"`
#[derive(Debug, Clone)]
pub struct StarExport {
    pub end: usize,
    pub specifier: String,
    pub quoted: String,
    pub type_only: bool,
    /// `export * as name`
    pub named: bool,
}

/// `export [type] { a, b as c } from "specifier"`
#[derive(Debug, Clone)]
pub struct ReExport {
    pub start: usize,
    pub end: usize,
    pub specifier: String,
    pub type_only: bool,
    /// The specifiers as written.
    pub names: Vec<String>,
    /// The string literal, quotes included.
    pub quoted: String,
}

#[derive(Debug, Default)]
pub struct Decls {
    pub source: String,
    pub typescript: bool,
    /// TypeScript whose compiler drops an import only used for types (see
    /// `type_only::keeps_unused_imports`): such a use is no runtime dependency.
    pub erases: bool,
    pub model: FileModel,
    pub items: Vec<Item>,
    /// Name → the statements that declare it (several for overloads and
    /// merged declarations).
    pub declared: BTreeMap<String, Vec<usize>>,
    /// Local name of an import → (declaration, name) in `model.imports`.
    pub bindings: HashMap<String, (usize, usize)>,
    /// `export { local as exported }` without a source.
    pub list_exports: Vec<(String, String)>,
    /// `export { imported as exported } from "specifier"`: (exported, imported, specifier).
    pub reexports: Vec<(String, String, String)>,
    /// Each `export * from` statement.
    pub stars: Vec<StarExport>,
    /// Each `export { ... } from` statement, to add a name to it.
    pub reexport_decls: Vec<ReExport>,
    /// `export default`, `export =` or `export * from`.
    pub has_default_export: bool,
    /// Comments at the top of the file that belong to the file rather than
    /// to its first statement (licence, `@ts-nocheck`, ...), and directives.
    pub header: String,
    /// Usable: parsed without errors, no decorators.
    pub ok: bool,
}

fn inert_callee(e: &Expression) -> bool {
    const NEW: &[&str] = &[
        "Map", "Set", "WeakMap", "WeakSet", "RegExp", "Array", "Object", "Error", "Uint8Array", "Uint16Array", "Uint32Array", "Int8Array",
        "Int16Array", "Int32Array", "Float32Array", "Float64Array",
    ];
    matches!(e.without_parentheses(), Expression::Identifier(id) if NEW.contains(&id.name.as_str()))
}

fn inert_call(e: &Expression) -> bool {
    const CALLS: &[&str] = &[
        "Object.freeze", "Object.keys", "Object.values", "Object.entries", "Object.fromEntries", "Object.create", "Symbol", "Symbol.for",
        "String", "Number", "Boolean", "BigInt", "Array.from", "Array.of", "Math.max", "Math.min", "Math.pow", "Math.sqrt", "Math.floor",
        "Math.ceil", "Math.round", "Math.abs", "Math.cos", "Math.sin", "Math.tan", "Math.atan2", "Math.log", "Math.exp", "String.raw",
        "Number.parseInt", "Number.parseFloat", "parseInt", "parseFloat",
    ];
    match e.without_parentheses() {
        Expression::Identifier(id) => CALLS.contains(&id.name.as_str()),
        Expression::StaticMemberExpression(m) => match m.object.without_parentheses() {
            Expression::Identifier(o) => CALLS.contains(&format!("{}.{}", o.name, m.property.name).as_str()),
            _ => false,
        },
        _ => false,
    }
}

/// The name a call goes through: `a` in `a(...)`, `a.b(...)`, `a.b().c(...)`.
/// The arguments on the way have to be inert themselves.
fn call_root<'e>(e: &'e Expression, calls: &mut Vec<String>) -> Option<&'e str> {
    match e.without_parentheses() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(m) => call_root(&m.object, calls),
        Expression::CallExpression(c) if !c.optional && c.arguments.iter().all(|a| a.as_expression().is_some_and(|a| inert_with(a, calls))) => {
            call_root(&c.callee, calls)
        }
        _ => None,
    }
}

fn inert_key(k: &PropertyKey, computed: bool, calls: &mut Vec<String>) -> bool {
    !computed || k.as_expression().is_some_and(|k| inert_with(k, calls))
}

fn inert_class(c: &Class, calls: &mut Vec<String>) -> bool {
    if !c.decorators.is_empty() || c.declare {
        return false;
    }
    if c.super_class.as_ref().is_some_and(|s| !matches!(s.without_parentheses(), Expression::Identifier(_))) {
        return false;
    }
    c.body.body.iter().all(|el| match el {
        ClassElement::StaticBlock(_) => false,
        ClassElement::MethodDefinition(m) => m.decorators.is_empty() && inert_key(&m.key, m.computed, calls),
        ClassElement::PropertyDefinition(p) => {
            p.decorators.is_empty()
                && inert_key(&p.key, p.computed, calls)
                && (!p.r#static || p.value.as_ref().is_none_or(|v| inert_with(v, calls)))
        }
        ClassElement::AccessorProperty(p) => {
            p.decorators.is_empty()
                && inert_key(&p.key, p.computed, calls)
                && (!p.r#static || p.value.as_ref().is_none_or(|v| inert_with(v, calls)))
        }
        ClassElement::TSIndexSignature(_) => true,
    })
}

/// Whether evaluating the expression can't run code of the project or
/// change anything: literals, functions, and plain data built from them.
/// Reading a name is allowed (who may read what, and when, is the caller's
/// business: see `Use::eager`).
pub fn inert(e: &Expression) -> bool {
    let mut calls = vec![];
    inert_with(e, &mut calls) && calls.is_empty()
}

/// As `inert`, but a call or `new` that goes through a plain name is let
/// through and the name recorded in `calls`: whether calling it early is
/// harmless depends on what the name is (see `Item::calls`).
fn inert_with(e: &Expression, calls: &mut Vec<String>) -> bool {
    match e {
        Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::Identifier(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::FunctionExpression(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.iter().all(|e| inert_with(e, calls)),
        Expression::TaggedTemplateExpression(t) => {
            let ok = t.quasi.expressions.iter().all(|e| inert_with(e, calls));
            ok && match call_root(&t.tag, calls) {
                Some(root) => {
                    calls.push(root.to_string());
                    true
                }
                None => false,
            }
        }
        Expression::ClassExpression(c) => inert_class(c, calls),
        Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
            ArrayExpressionElement::SpreadElement(s) => inert_with(&s.argument, calls),
            ArrayExpressionElement::Elision(_) => true,
            _ => el.as_expression().is_some_and(|e| inert_with(e, calls)),
        }),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => inert_key(&p.key, p.computed, calls) && inert_with(&p.value, calls),
            ObjectPropertyKind::SpreadProperty(s) => inert_with(&s.argument, calls),
        }),
        Expression::UnaryExpression(u) => u.operator != oxc_syntax::operator::UnaryOperator::Delete && inert_with(&u.argument, calls),
        Expression::BinaryExpression(b) => inert_with(&b.left, calls) && inert_with(&b.right, calls),
        Expression::LogicalExpression(b) => inert_with(&b.left, calls) && inert_with(&b.right, calls),
        Expression::ConditionalExpression(c) => inert_with(&c.test, calls) && inert_with(&c.consequent, calls) && inert_with(&c.alternate, calls),
        Expression::ParenthesizedExpression(p) => inert_with(&p.expression, calls),
        Expression::StaticMemberExpression(m) => inert_with(&m.object, calls),
        Expression::ComputedMemberExpression(m) => inert_with(&m.object, calls) && inert_with(&m.expression, calls),
        Expression::TSAsExpression(t) => inert_with(&t.expression, calls),
        Expression::TSSatisfiesExpression(t) => inert_with(&t.expression, calls),
        Expression::TSNonNullExpression(t) => inert_with(&t.expression, calls),
        Expression::TSTypeAssertion(t) => inert_with(&t.expression, calls),
        Expression::NewExpression(n) => {
            n.arguments.iter().all(|a| a.as_expression().is_some_and(|a| inert_with(a, calls)))
                && (inert_callee(&n.callee)
                    || match call_root(&n.callee, calls) {
                        Some(root) => {
                            calls.push(root.to_string());
                            true
                        }
                        None => false,
                    })
        }
        Expression::CallExpression(c) => {
            !c.optional
                && c.arguments.iter().all(|a| a.as_expression().is_some_and(|a| inert_with(a, calls)))
                && (inert_call(&c.callee)
                    || match call_root(&c.callee, calls) {
                        Some(root) => {
                            calls.push(root.to_string());
                            true
                        }
                        None => false,
                    })
        }
        _ => false,
    }
}

struct Info {
    names: Vec<String>,
    type_decl: bool,
    inert: bool,
    calls: Vec<String>,
}

fn declaration(d: &Declaration) -> Info {
    let mut calls = vec![];
    let none = || Info { names: vec![], type_decl: false, inert: false, calls: vec![] };
    let (id, type_decl, inert): (&BindingIdentifier, bool, bool) = match d {
        Declaration::FunctionDeclaration(f) => match &f.id {
            Some(id) => (id, false, !f.declare),
            None => return none(),
        },
        Declaration::ClassDeclaration(c) => match &c.id {
            Some(id) => (id, false, inert_class(c, &mut calls)),
            None => return none(),
        },
        Declaration::TSTypeAliasDeclaration(t) => (&t.id, true, !t.declare),
        Declaration::TSInterfaceDeclaration(t) => (&t.id, true, !t.declare),
        Declaration::TSEnumDeclaration(t) => (&t.id, false, !t.declare && t.body.members.iter().all(|m| m.initializer.as_ref().is_none_or(inert))),
        Declaration::VariableDeclaration(v) => {
            let mut names = vec![];
            let mut ok = !v.declare && matches!(v.kind, VariableDeclarationKind::Const | VariableDeclarationKind::Let | VariableDeclarationKind::Var);
            for d in &v.declarations {
                match &d.id {
                    BindingPattern::BindingIdentifier(id) => names.push(id.name.to_string()),
                    _ => ok = false,
                }
                ok &= match &d.init {
                    Some(init) => inert_with(init, &mut calls),
                    // `let cache;`: assigned later, by code that has to move with it.
                    None => v.kind != VariableDeclarationKind::Const,
                };
            }
            return Info { names, type_decl: false, inert: ok, calls };
        }
        _ => return none(),
    };
    Info { names: vec![id.name.to_string()], type_decl, inert, calls }
}

/// The comments directly above `start` (no blank line between), and the
/// start of the line the first of them is on.
fn leading(source: &str, comments: &[Comment], mut start: usize) -> usize {
    let own_line = |at: usize| source[..at].rfind('\n').map_or(0, |i| i + 1);
    loop {
        let i = comments.partition_point(|c| (c.span.end as usize) <= start);
        let Some(c) = i.checked_sub(1).map(|i| &comments[i]) else { break };
        let (cs, ce) = (c.span.start as usize, c.span.end as usize);
        let gap = &source[ce..start];
        let line = own_line(cs);
        if !gap.trim().is_empty() || gap.matches('\n').count() > 1 || !source[line..cs].trim().is_empty() {
            break;
        }
        start = cs;
    }
    let line = own_line(start);
    if source[line..start].trim().is_empty() { line } else { start }
}

/// The end of the statement's last line: a trailing `// comment` and the
/// newline belong to it, when nothing else is on the line.
fn trailing(source: &str, end: usize) -> usize {
    let rest = &source[end..];
    let line_end = rest.find('\n').map_or(rest.len(), |i| i + 1);
    let tail = rest[..line_end].trim();
    if tail.is_empty() || tail.starts_with("//") { end + line_end } else { end }
}

/// Whether the node is evaluated when the module loads: inside a function
/// body nothing runs until the function is called (unless it's called on
/// the spot).
fn runs_at_load(nodes: &oxc_semantic::AstNodes, id: oxc_syntax::node::NodeId) -> bool {
    let mut prev: Option<oxc_span::Span> = None;
    let mut pending = false;
    for k in nodes.ancestor_kinds(id) {
        if pending {
            let called = match k {
                AstKind::ParenthesizedExpression(_) => {
                    prev = Some(k.span());
                    continue;
                }
                AstKind::CallExpression(c) => prev.is_some_and(|p| c.callee.span() == p),
                _ => false,
            };
            if !called {
                return false;
            }
            pending = false;
        }
        match k {
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                pending = true;
                prev = Some(k.span());
            }
            AstKind::PropertyDefinition(p) if !p.r#static => return false,
            _ => {}
        }
    }
    !pending
}

impl Decls {
    pub fn parse(path: &Path, source: &str) -> Decls {
        let mut out = Decls {
            source: source.to_string(),
            typescript: is_typescript(path),
            erases: is_typescript(path) && !super::type_only::keeps_imports(path),
            model: FileModel::parse(path, source),
            ..Default::default()
        };
        if out.model.parse_errors > 0 || out.model.has_decorators {
            return out;
        }
        let alloc = Allocator::default();
        let ret = Parser::new(&alloc, source, source_type(path)).parse();
        if ret.panicked || !ret.diagnostics.is_empty() {
            return out;
        }
        let program = &ret.program;
        let source_code = source;
        let source_text = |s: &str, span: oxc_span::Span| s[span.start as usize..span.end as usize].to_string();
        let sem = SemanticBuilder::new().with_build_nodes(true).build(program).semantic;
        let (scoping, nodes) = (sem.scoping(), sem.nodes());
        for (d, decl) in out.model.imports.iter().enumerate() {
            for (n, name) in decl.names.iter().enumerate() {
                out.bindings.insert(name.local.clone(), (d, n));
            }
        }
        for stmt in &program.body {
            let span = stmt.span();
            let (start, end) = (span.start as usize, span.end as usize);
            let mut item = Item {
                kind: Kind::Other,
                start,
                end,
                full_start: leading(source, &program.comments, start),
                full_end: trailing(source, end),
                decl_start: start,
                names: vec![],
                exported: false,
                type_decl: false,
                inert: false,
                located: false,
                jsx: false,
                calls: vec![],
                uses: BTreeMap::new(),
            };
            let decl = match stmt {
                Statement::ImportDeclaration(_) => {
                    item.kind = Kind::Import;
                    None
                }
                Statement::ExportAllDeclaration(e) => {
                    item.kind = Kind::ReExport;
                    out.has_default_export = true;
                    out.stars.push(StarExport {
                        end,
                        specifier: e.source.value.to_string(),
                        quoted: source[e.source.span.start as usize..e.source.span.end as usize].to_string(),
                        type_only: e.export_kind.is_type(),
                        named: e.exported.is_some(),
                    });
                    None
                }
                Statement::ExportDefaultDeclaration(_) | Statement::TSExportAssignment(_) => {
                    out.has_default_export = true;
                    None
                }
                Statement::ExportNamedDeclaration(e) => {
                    if let Some(source) = &e.source {
                        item.kind = Kind::ReExport;
                        for s in &e.specifiers {
                            out.reexports.push((s.exported.name().to_string(), s.local.name().to_string(), source.value.to_string()));
                        }
                        if !e.specifiers.is_empty() && e.with_clause.is_none() {
                            out.reexport_decls.push(ReExport {
                                start,
                                end,
                                specifier: source.value.to_string(),
                                type_only: e.export_kind.is_type(),
                                names: e.specifiers.iter().map(|s| source_text(source_code, s.span)).collect(),
                                quoted: source_text(source_code, source.span),
                            });
                        }
                    } else if e.declaration.is_none() {
                        item.kind = Kind::ExportList;
                        for s in &e.specifiers {
                            out.list_exports.push((s.local.name().to_string(), s.exported.name().to_string()));
                        }
                    }
                    item.exported = e.declaration.is_some();
                    e.declaration.as_ref()
                }
                _ => stmt.as_declaration(),
            };
            if let Some(d) = decl {
                let info = declaration(d);
                item.decl_start = d.span().start as usize;
                if !info.names.is_empty() {
                    item.kind = Kind::Decl;
                }
                item.names = info.names;
                item.type_decl = info.type_decl;
                item.inert = info.inert;
                item.calls = info.calls;
            }
            out.items.push(item);
        }
        let item_at = |items: &[Item], at: usize| -> Option<usize> {
            let i = items.partition_point(|it| it.end <= at);
            (i < items.len() && items[i].start <= at).then_some(i)
        };
        let root = scoping.root_scope_id();
        for (name, &sym) in scoping.get_bindings(root) {
            let name = name.as_str();
            // Every statement that binds the name (a `var` in a block, an
            // overload, a merged interface) is tied to it.
            let spans = std::iter::once(scoping.symbol_span(sym)).chain(scoping.symbol_redeclarations(sym).iter().map(|r| r.span));
            for s in spans {
                if let Some(i) = item_at(&out.items, s.start as usize)
                    && out.items[i].kind != Kind::Import
                    && !out.items[i].names.iter().any(|n| n == name)
                {
                    out.items[i].names.push(name.to_string());
                    // Not one of the shapes `declaration` vouches for.
                    out.items[i].inert = false;
                }
            }
            for r in scoping.get_resolved_references(sym) {
                let at = nodes.kind(r.node_id()).span().start as usize;
                let Some(i) = item_at(&out.items, at) else { continue };
                let flags = r.flags();
                let value = flags.is_value();
                let eager = value && runs_at_load(nodes, r.node_id());
                let u = out.items[i].uses.entry(name.to_string()).or_default();
                u.value |= value;
                u.ty |= !value;
                u.eager |= eager;
                u.write |= flags.is_write();
            }
        }
        // A global read as the module loads (`window.x`, `globalThis.y`) can
        // depend on code that ran before: such a statement stays put. What
        // the language defines and build-time constants are the same at any
        // time, and so is `typeof x`.
        const STABLE: &[&str] = &[
            "undefined", "NaN", "Infinity", "Math", "Number", "String", "Boolean", "Symbol", "Object", "Array", "JSON", "BigInt", "Map", "Set",
            "WeakMap", "WeakSet", "RegExp", "Error", "TypeError", "RangeError", "Promise", "Uint8Array", "Uint16Array", "Uint32Array",
            "Int8Array", "Int16Array", "Int32Array", "Float32Array", "Float64Array", "parseInt", "parseFloat",
        ];
        for (name, refs) in scoping.root_unresolved_references() {
            let name = name.as_str();
            let constant = name.len() > 4 && name.starts_with("__") && name.ends_with("__") && !name.chars().any(char::is_lowercase);
            if STABLE.contains(&name) || constant {
                continue;
            }
            for &id in refs {
                let r = scoping.get_reference(id);
                let type_of = matches!(nodes.parent_kind(r.node_id()), AstKind::UnaryExpression(u) if u.operator == oxc_syntax::operator::UnaryOperator::Typeof);
                if r.flags().is_value()
                    && !type_of
                    && runs_at_load(nodes, r.node_id())
                    && let Some(i) = item_at(&out.items, nodes.kind(r.node_id()).span().start as usize)
                {
                    out.items[i].inert = false;
                }
            }
        }
        for (i, item) in out.items.iter().enumerate() {
            for n in &item.names {
                out.declared.entry(n.clone()).or_default().push(i);
            }
        }
        for n in nodes.iter() {
            let located = match n.kind() {
                // `import.meta.env` is the same everywhere.
                AstKind::MetaProperty(_) => {
                    !matches!(nodes.parent_kind(n.id()), AstKind::StaticMemberExpression(m) if m.property.name == "env")
                }
                AstKind::ImportExpression(_) => true,
                AstKind::IdentifierReference(id) => matches!(id.name.as_str(), "require" | "__dirname" | "__filename"),
                _ => false,
            };
            if located && let Some(i) = item_at(&out.items, n.kind().span().start as usize) {
                out.items[i].located = true;
            }
            if matches!(n.kind(), AstKind::JSXElement(_) | AstKind::JSXFragment(_))
                && let Some(i) = item_at(&out.items, n.kind().span().start as usize)
            {
                out.items[i].jsx = true;
            }
        }
        // The header: comments before the first statement that a blank line
        // separates from it, or that speak for the whole file.
        let first = program.directives.first().map(|d| d.span.start).or(program.body.first().map(|s| s.span().start)).unwrap_or(0) as usize;
        let mut header_end = 0;
        for c in program.comments.iter().take_while(|c| (c.span.end as usize) <= first) {
            let (cs, ce) = (c.span.start as usize, c.span.end as usize);
            let text = source[cs..ce].to_ascii_lowercase();
            let file_wide = ["copyright", "license", "licence", "@ts-nocheck", "@flow", "@jsx", "@format", "spdx"].iter().any(|k| text.contains(k))
                || (text.contains("eslint-disable") && !text.contains("eslint-disable-next-line") && !text.contains("eslint-disable-line"));
            let after = &source[ce..first];
            let next_break = after.find(|ch: char| !ch.is_whitespace()).unwrap_or(after.len());
            if file_wide || after[..next_break].matches('\n').count() > 1 {
                header_end = ce;
            }
        }
        let mut header = source[..header_end].trim_start_matches('\u{feff}').to_string();
        if !header.is_empty() {
            header.push_str("\n\n");
        }
        for d in &program.directives {
            header.push_str(&source[d.span.start as usize..d.span.end as usize]);
            header.push('\n');
        }
        if !program.directives.is_empty() {
            header.push('\n');
        }
        out.header = header;
        out.ok = program.hashbang.is_none();
        out
    }

    /// The statement's text with its comments.
    pub fn text(&self, i: usize) -> &str {
        &self.source[self.items[i].full_start..self.items[i].full_end]
    }

    /// Whether the name is exported, under its own name.
    pub fn exports(&self, name: &str) -> bool {
        self.declared.get(name).is_some_and(|d| d.iter().any(|&i| self.items[i].exported))
            || self.list_exports.iter().any(|(l, e)| l == name && e == name)
    }

    /// Whether the name is exported under another name as well (or only).
    pub fn exports_renamed(&self, name: &str) -> bool {
        self.list_exports.iter().any(|(l, e)| l == name && e != name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decls(src: &str) -> Decls {
        Decls::parse(Path::new("a.ts"), src)
    }

    fn item<'a>(d: &'a Decls, name: &str) -> &'a Item {
        &d.items[d.declared[name][0]]
    }

    #[test]
    fn tells_inert_declarations_from_code_that_runs() {
        let d = decls(
            "import { dep, Base } from './dep';\n\
             export function f() { return dep() + K; }\n\
             const K = 1;\n\
             export const arrow = () => f();\n\
             const table = { a: [1, 2], b: K, c: `x${K}` } as const;\n\
             export type T = { k: typeof K };\n\
             interface I { t: T }\n\
             enum E { A, B = K }\n\
             const made = dep();\n\
             let counter = 0;\n\
             let later: number | undefined;\n\
             export function bump() { counter++; }\n\
             class C extends Base { static x = 1; m() { return f(); } }\n\
             class D { static { f(); } }\n\
             const s = new Set([1, 2]);\n\
             const { a, b } = table;\n\
             f();\n",
        );
        assert!(d.ok);
        for n in ["f", "K", "arrow", "table", "T", "I", "E", "counter", "later", "bump", "C", "s"] {
            assert!(item(&d, n).inert, "{n} is inert");
        }
        for n in ["D", "a"] {
            assert!(!item(&d, n).inert, "{n} runs code");
        }
        // A call through a name: as inert as the name's owner is.
        assert!(item(&d, "made").inert && item(&d, "made").calls == ["dep"]);
        assert!(item(&d, "f").calls.is_empty());
        assert!(item(&d, "T").type_decl && item(&d, "I").type_decl && !item(&d, "E").type_decl);
        assert!(item(&d, "f").exported && !item(&d, "K").exported);
        // Uses: f reads K and dep lazily; table reads K as the module loads.
        let f = item(&d, "f");
        assert_eq!(f.uses["K"], Use { value: true, ty: false, eager: false, write: false });
        assert!(f.uses["dep"].value && !f.uses["dep"].eager);
        assert!(item(&d, "table").uses["K"].eager);
        assert_eq!(item(&d, "T").uses["K"], Use { value: false, ty: true, eager: false, write: false });
        assert!(item(&d, "bump").uses["counter"].write);
        assert!(item(&d, "made").uses["dep"].eager);
        assert!(item(&d, "C").uses["f"].value && !item(&d, "C").uses["f"].eager);
        let last = d.items.last().unwrap();
        assert!(last.kind == Kind::Other && last.uses["f"].eager);
    }

    #[test]
    fn a_function_called_on_the_spot_runs_as_the_module_loads() {
        let d = decls("const K = 1;\nconst v = (() => K)();\nconst w = () => (() => K)();\n");
        assert!(item(&d, "v").uses["K"].eager);
        assert!(!item(&d, "w").uses["K"].eager);
    }

    #[test]
    fn reading_a_global_as_the_module_loads_is_not_inert() {
        let d = decls(
            "(globalThis as any).cfg ??= {};\nexport const cfg = (globalThis as any).cfg;\nconst w = window.innerWidth;\n\
             const browser = typeof window !== 'undefined';\nconst dev = __DEV__ ? 1 : Math.PI;\nconst lazy = () => document.title;\n",
        );
        assert!(!item(&d, "cfg").inert && !item(&d, "w").inert);
        assert!(item(&d, "browser").inert && item(&d, "dev").inert && item(&d, "lazy").inert);
    }

    #[test]
    fn overloads_and_merged_declarations_share_a_name() {
        let d = decls(
            "export function f(a: string): void;\nexport function f(a: number): void;\nexport function f(a: any) {}\n\
             interface M { a: 1 }\ninterface M { b: 2 }\n",
        );
        assert_eq!(d.declared["f"].len(), 3);
        assert_eq!(d.declared["M"].len(), 2);
    }

    #[test]
    fn comments_travel_with_their_statement_and_the_header_stays() {
        let src = "/* Copyright X */\n\n// about the import\nimport { a } from './a';\n\n/**\n * Doc.\n */\n// eslint-disable-next-line\nexport const x = a; // trailing\nconst y = 1; const z = 2;\n";
        let d = decls(src);
        assert_eq!(d.header, "/* Copyright X */\n\n");
        assert_eq!(d.text(d.declared["x"][0]), "/**\n * Doc.\n */\n// eslint-disable-next-line\nexport const x = a; // trailing\n");
        assert_eq!(d.text(d.declared["y"][0]), "const y = 1;");
        let d = decls("'use client';\nimport { a } from './a';\nexport const x = a;\n");
        assert_eq!(d.header, "'use client';\n\n");
    }

    #[test]
    fn export_lists_and_code_tied_to_its_place() {
        let d = decls("const a = 1;\nconst b = () => import('./x');\nconst c = () => import.meta.url;\nexport { a, b as bee };\nexport default a;\n");
        assert!(d.exports("a") && !d.exports("b") && d.exports_renamed("b"));
        assert!(d.has_default_export);
        assert!(!item(&d, "a").located && item(&d, "b").located && item(&d, "c").located);
        assert_eq!(d.items[3].kind, Kind::ExportList);
        assert!(d.items[3].uses.contains_key("a"));
    }

    #[test]
    fn calls_through_a_name_are_recorded() {
        let d = decls(
            "import { z } from 'zod';\nimport styled from 'styled';\nimport { G } from 'g';\n\
             const schema = z.object({ a: z.string().optional() });\nconst Box = styled.div`color: red;`;\n\
             class S { static g = new G(); static m = new Map(); }\nconst no = z.a[0]();\nconst env = import.meta.env.DEV;\n\
             export { x as y } from './x';\n",
        );
        assert_eq!(item(&d, "schema").calls, ["z", "z"]);
        assert_eq!(item(&d, "Box").calls, ["styled"]);
        assert!(item(&d, "S").inert && item(&d, "S").calls == ["G"]);
        assert!(!item(&d, "no").inert);
        assert!(!item(&d, "env").located);
        assert_eq!(d.reexports, [("y".to_string(), "x".to_string(), "./x".to_string())]);
    }

    #[test]
    fn files_it_cant_vouch_for_are_not_ok() {
        assert!(!decls("const = ;").ok);
        assert!(!decls("@dec class A {}\n").ok);
    }
}
