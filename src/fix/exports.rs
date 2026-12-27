//! What a module exports, and where each exported name comes from: declared
//! in the module itself, or passed on from another one (`export * from`,
//! `export { x } from`, or an import that is exported again). `barrel` uses
//! it to find the module that really defines a name an index file hands out.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_span::{GetSpan, Span};

use super::model::{Imported, rewritable, source_type};
use crate::graph::{Graph, ModuleKind};

/// Where an exported name comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Declared in this module.
    Local,
    /// Another module's export, by the specifier this module wrote.
    From { specifier: String, imported: Imported },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    pub source: Source,
    /// Exported with a `type` modifier, or a type declaration.
    pub type_only: bool,
}

/// One specifier of an `export { ... } from` statement.
#[derive(Debug, Clone)]
pub struct ReexportName {
    /// The name in the other module (`default` included).
    pub imported: String,
    pub exported: String,
    /// The whole specifier (`type A as B`).
    pub span: Span,
    pub inline_type: bool,
    /// Where the inline `type ` modifier is, to delete it.
    pub type_modifier: Option<Span>,
}

/// An `export { ... } from '...'` statement.
#[derive(Debug, Clone)]
pub struct ReexportDecl {
    /// The whole statement.
    pub span: Span,
    pub specifier: String,
    /// The string literal, quotes included.
    pub source_span: Span,
    /// `export type { ... } from`
    pub type_only: bool,
    pub names: Vec<ReexportName>,
}

#[derive(Debug, Default)]
pub struct ModuleExports {
    /// By exported name; the default export is `default`.
    pub named: BTreeMap<String, Export>,
    /// `export * from '...'`: (specifier, written `export type *`).
    pub stars: Vec<(String, bool)>,
    /// The export list can't be known from the syntax (CommonJS, `export =`,
    /// a file that doesn't parse).
    pub opaque: bool,
    /// Nothing anyone could miss happens when the module is loaded, except
    /// loading what it imports: it holds only imports, re-exports, types,
    /// functions, classes and variables set to plain values. No call, no
    /// assignment, no side-effect import.
    pub pure: bool,
    /// Every `export { ... } from` statement, for rewriting.
    pub reexports: Vec<ReexportDecl>,
    /// Every `export * from` statement: (statement, specifier, `export type *`, `as` name).
    pub star_decls: Vec<(Span, String, bool, Option<String>)>,
}

fn imported_of(name: &str) -> Imported {
    if name == "default" { Imported::Default } else { Imported::Named(name.to_string()) }
}

/// `module.exports = ...`, `exports.x = ...`, `module.exports.x = ...`.
fn is_commonjs_export(e: &Expression) -> bool {
    let Expression::AssignmentExpression(a) = e else { return false };
    let mut target = match &a.left {
        AssignmentTarget::StaticMemberExpression(m) => &m.object,
        AssignmentTarget::ComputedMemberExpression(m) => &m.object,
        _ => return false,
    };
    if let AssignmentTarget::StaticMemberExpression(m) = &a.left
        && m.property.name == "exports"
        && matches!(&m.object, Expression::Identifier(id) if id.name == "module")
    {
        return true;
    }
    loop {
        match target {
            Expression::Identifier(id) => return id.name == "exports",
            Expression::StaticMemberExpression(m) => {
                if m.property.name == "exports" && matches!(&m.object, Expression::Identifier(id) if id.name == "module") {
                    return true;
                }
                target = &m.object;
            }
            _ => return false,
        }
    }
}

/// Whether evaluating the expression does nothing but produce a value: no
/// call, no assignment, nothing that could run somebody's code.
fn inert(e: &Expression) -> bool {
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
        Expression::TemplateLiteral(t) => t.expressions.iter().all(inert),
        Expression::ArrayExpression(a) => a.elements.iter().all(|el| match el {
            ArrayExpressionElement::SpreadElement(_) => false,
            ArrayExpressionElement::Elision(_) => true,
            other => other.as_expression().is_some_and(inert),
        }),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => (!p.computed || p.key.as_expression().is_some_and(inert)) && inert(&p.value),
            ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        Expression::UnaryExpression(u) => !matches!(u.operator, UnaryOperator::Delete) && inert(&u.argument),
        Expression::BinaryExpression(b) => inert(&b.left) && inert(&b.right),
        Expression::LogicalExpression(b) => inert(&b.left) && inert(&b.right),
        Expression::ConditionalExpression(c) => inert(&c.test) && inert(&c.consequent) && inert(&c.alternate),
        Expression::ParenthesizedExpression(p) => inert(&p.expression),
        Expression::TSAsExpression(t) => inert(&t.expression),
        Expression::TSSatisfiesExpression(t) => inert(&t.expression),
        Expression::TSNonNullExpression(t) => inert(&t.expression),
        Expression::TSTypeAssertion(t) => inert(&t.expression),
        Expression::ClassExpression(c) => inert_class(c),
        _ => false,
    }
}

/// A class whose definition runs no code: no decorator, no static
/// initializer, nothing computed, and a plain name to extend.
fn inert_class(c: &Class) -> bool {
    c.decorators.is_empty()
        && c.super_class.as_ref().is_none_or(|s| matches!(s, Expression::Identifier(_)))
        && c.body.body.iter().all(|el| match el {
            ClassElement::StaticBlock(_) => false,
            ClassElement::MethodDefinition(m) => m.decorators.is_empty() && !m.computed,
            ClassElement::PropertyDefinition(p) => {
                p.decorators.is_empty() && !p.computed && (!p.r#static || p.value.as_ref().is_none_or(inert))
            }
            ClassElement::AccessorProperty(p) => {
                p.decorators.is_empty() && !p.computed && (!p.r#static || p.value.as_ref().is_none_or(inert))
            }
            ClassElement::TSIndexSignature(_) => true,
        })
}

/// A declaration that, when the module loads, does nothing anyone could
/// miss: a type, a function, a class, a variable set to a plain value.
fn inert_declaration(d: &Declaration) -> bool {
    if d.is_type() || d.declare() {
        return true;
    }
    match d {
        Declaration::FunctionDeclaration(_) => true,
        Declaration::ClassDeclaration(c) => inert_class(c),
        // Destructuring can run a default or a getter.
        Declaration::VariableDeclaration(v) => {
            v.declarations.iter().all(|d| d.id.get_binding_identifier().is_some() && d.init.as_ref().is_none_or(inert))
        }
        Declaration::TSEnumDeclaration(e) => e.body.members.iter().all(|m| m.initializer.as_ref().is_none_or(inert)),
        _ => false,
    }
}

impl ModuleExports {
    pub fn parse(path: &Path, source: &str) -> ModuleExports {
        let mut m = ModuleExports { pure: true, ..Default::default() };
        if !rewritable(path) {
            // A component file, a declaration file, a stylesheet: importable,
            // but what it exports isn't read here.
            m.opaque = true;
            m.pure = false;
            return m;
        }
        let alloc = Allocator::default();
        let ret = Parser::new(&alloc, source, source_type(path)).parse();
        if ret.panicked || !ret.diagnostics.is_empty() {
            m.opaque = true;
            m.pure = false;
            return m;
        }
        // Local name → what it was imported as.
        let mut imports: HashMap<&str, (&str, Imported, bool)> = HashMap::new();
        for stmt in &ret.program.body {
            let Statement::ImportDeclaration(d) = stmt else { continue };
            for s in d.specifiers.iter().flatten() {
                let (imported, local, ty) = match s {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        (imported_of(s.imported.name().as_str()), &s.local, s.import_kind.is_type())
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (Imported::Default, &s.local, false),
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (Imported::Namespace, &s.local, false),
                };
                imports.insert(local.name.as_str(), (d.source.value.as_str(), imported, ty || d.import_kind.is_type()));
            }
        }
        let local = |m: &mut ModuleExports, name: &str, type_only: bool| {
            // A value and a type may share a name (a class and an interface):
            // the value wins.
            match m.named.get_mut(name) {
                Some(e) => e.type_only &= type_only,
                None => {
                    m.named.insert(name.to_string(), Export { source: Source::Local, type_only });
                }
            }
        };
        for stmt in &ret.program.body {
            match stmt {
                Statement::ImportDeclaration(d) => {
                    // `import './x'` (and `import {} from './x'`) is there for its effect.
                    if d.specifiers.as_ref().is_none_or(|s| s.is_empty()) && !d.import_kind.is_type() {
                        m.pure = false;
                    }
                }
                Statement::ExportAllDeclaration(d) => {
                    let spec = d.source.value.to_string();
                    let ty = d.export_kind.is_type();
                    m.star_decls.push((d.span, spec.clone(), ty, d.exported.as_ref().map(|e| e.name().to_string())));
                    match &d.exported {
                        None => m.stars.push((spec, ty)),
                        Some(name) => {
                            m.named.insert(
                                name.name().to_string(),
                                Export { source: Source::From { specifier: spec, imported: Imported::Namespace }, type_only: ty },
                            );
                        }
                    }
                }
                Statement::ExportNamedDeclaration(d) => {
                    let decl_type = d.export_kind.is_type();
                    if let Some(src) = &d.source {
                        let mut names = vec![];
                        for s in &d.specifiers {
                            let inline = s.export_kind.is_type();
                            names.push(ReexportName {
                                imported: s.local.name().to_string(),
                                exported: s.exported.name().to_string(),
                                span: s.span,
                                inline_type: inline,
                                type_modifier: inline.then(|| Span::new(s.span.start, s.local.span().start)),
                            });
                            m.named.insert(
                                s.exported.name().to_string(),
                                Export {
                                    source: Source::From {
                                        specifier: src.value.to_string(),
                                        imported: imported_of(s.local.name().as_str()),
                                    },
                                    type_only: decl_type || inline,
                                },
                            );
                        }
                        m.reexports.push(ReexportDecl {
                            span: d.span,
                            specifier: src.value.to_string(),
                            source_span: src.span,
                            type_only: decl_type,
                            names,
                        });
                    } else if let Some(decl) = &d.declaration {
                        let ty = decl.is_type();
                        if !inert_declaration(decl) {
                            m.pure = false;
                        }
                        match decl {
                            Declaration::VariableDeclaration(v) => {
                                for d in &v.declarations {
                                    for id in d.id.get_binding_identifiers() {
                                        local(&mut m, id.name.as_str(), false);
                                    }
                                }
                            }
                            other => {
                                if let Some(id) = other.id() {
                                    local(&mut m, id.name.as_str(), ty);
                                }
                            }
                        }
                    } else {
                        for s in &d.specifiers {
                            let ty = decl_type || s.export_kind.is_type();
                            let exported = s.exported.name().to_string();
                            match imports.get(s.local.name().as_str()) {
                                Some((spec, imported, import_ty)) => {
                                    m.named.insert(
                                        exported,
                                        Export {
                                            source: Source::From { specifier: spec.to_string(), imported: imported.clone() },
                                            type_only: ty || *import_ty,
                                        },
                                    );
                                }
                                None => local(&mut m, &exported, ty),
                            }
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(d) => {
                    let from = match &d.declaration {
                        // `export default value` exports what `value` held as
                        // the module loaded, not the binding: only a type
                        // is the same thing imported directly.
                        ExportDefaultDeclarationKind::Identifier(id) => imports.get(id.name.as_str()).filter(|(_, _, ty)| *ty),
                        _ => None,
                    };
                    match from {
                        Some((spec, imported, ty)) => {
                            m.named.insert(
                                "default".into(),
                                Export { source: Source::From { specifier: spec.to_string(), imported: imported.clone() }, type_only: *ty },
                            );
                        }
                        None => {
                            let ty = matches!(d.declaration, ExportDefaultDeclarationKind::TSInterfaceDeclaration(_));
                            let inert = match &d.declaration {
                                ExportDefaultDeclarationKind::FunctionDeclaration(_) => true,
                                ExportDefaultDeclarationKind::ClassDeclaration(c) => inert_class(c),
                                other => other.as_expression().is_some_and(inert),
                            };
                            if !ty && !inert {
                                m.pure = false;
                            }
                            local(&mut m, "default", ty);
                        }
                    }
                }
                Statement::TSExportAssignment(_) => {
                    m.opaque = true;
                    m.pure = false;
                }
                Statement::TSTypeAliasDeclaration(_) | Statement::TSInterfaceDeclaration(_) | Statement::EmptyStatement(_) => {}
                Statement::ExpressionStatement(e) => {
                    if is_commonjs_export(&e.expression) {
                        m.opaque = true;
                    }
                    m.pure = false;
                }
                other => {
                    if !other.as_declaration().is_some_and(inert_declaration) {
                        m.pure = false;
                    }
                }
            }
        }
        m
    }
}

/// The module that defines a name, and what the name is called there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// Index into the graph's modules.
    pub module: usize,
    pub imported: Imported,
    /// Somewhere on the way the name was exported as a type only.
    pub type_only: bool,
}

/// Follows re-exports through the modules of one graph, reading each module
/// once.
pub struct Exports<'g> {
    graph: &'g Graph,
    cache: HashMap<usize, Option<std::rc::Rc<ModuleExports>>>,
    packages: HashMap<PathBuf, Option<PathBuf>>,
}

impl<'g> Exports<'g> {
    pub fn new(graph: &'g Graph) -> Self {
        Exports { graph, cache: HashMap::new(), packages: HashMap::new() }
    }

    pub fn path(&self, module: usize) -> PathBuf {
        self.graph.root.join(&self.graph.modules[module].id)
    }

    /// The module's exports (`None`: it isn't a file of this project).
    pub fn of(&mut self, module: usize) -> Option<std::rc::Rc<ModuleExports>> {
        if let Some(m) = self.cache.get(&module) {
            return m.clone();
        }
        let m = &self.graph.modules[module];
        let parsed = (m.kind == ModuleKind::Local).then(|| {
            let path = self.path(module);
            match std::fs::read_to_string(&path).ok() {
                Some(source) => ModuleExports::parse(&path, &source),
                None => ModuleExports { opaque: true, ..Default::default() },
            }
        });
        let parsed = parsed.map(std::rc::Rc::new);
        self.cache.insert(module, parsed.clone());
        parsed
    }

    /// The module a specifier written in `from` leads to, as the graph
    /// resolved it.
    pub fn resolve(&self, from: usize, specifier: &str) -> Option<usize> {
        let g = self.graph;
        g.out[from].iter().map(|&e| &g.edges[e]).find(|e| e.imports().iter().any(|(s, _)| *s == specifier)).map(|e| e.to)
    }

    /// The directory of the nearest package.json at or above the module.
    pub fn package_of(&mut self, module: usize) -> Option<PathBuf> {
        let path = self.path(module);
        let dir = path.parent()?.to_path_buf();
        self.package_dir(&dir)
    }

    fn package_dir(&mut self, dir: &Path) -> Option<PathBuf> {
        if let Some(p) = self.packages.get(dir) {
            return p.clone();
        }
        let found = if dir.join("package.json").is_file() {
            Some(dir.to_path_buf())
        } else if dir == self.graph.root {
            // No package.json up to the root: the project is one unit.
            Some(dir.to_path_buf())
        } else {
            match dir.parent() {
                Some(up) if dir.starts_with(&self.graph.root) => self.package_dir(up),
                _ => None,
            }
        };
        self.packages.insert(dir.to_path_buf(), found.clone());
        found
    }

    /// Where `name` exported by `module` is defined, following re-exports
    /// for as long as they stay inside `package`. `None`: the module doesn't
    /// export the name as far as can be told, or it is ambiguous.
    pub fn origin(&mut self, module: usize, name: &Imported, package: &Path) -> Option<Origin> {
        self.origin_in(module, name, package, &mut HashSet::new())
    }

    fn origin_in(&mut self, module: usize, name: &Imported, package: &Path, seen: &mut HashSet<(usize, String)>) -> Option<Origin> {
        let key = match name {
            Imported::Named(n) => n.clone(),
            Imported::Default => "default".into(),
            // The module itself, as a namespace object.
            Imported::Namespace => return Some(Origin { module, imported: Imported::Namespace, type_only: false }),
        };
        if !seen.insert((module, key.clone())) {
            return None;
        }
        let exports = self.of(module)?;
        if exports.opaque {
            return None;
        }
        if let Some(e) = exports.named.get(&key) {
            let here = Origin { module, imported: name.clone(), type_only: e.type_only };
            let Source::From { specifier, imported } = &e.source else { return Some(here) };
            // Stop where the chain leaves the package, or the project.
            let Some(next) = self.resolve(module, specifier) else { return Some(here) };
            if self.graph.modules[next].kind != ModuleKind::Local || self.package_of(next).as_deref() != Some(package) {
                return Some(here);
            }
            let direct = Origin { module: next, imported: imported.clone(), type_only: e.type_only };
            if *imported == Imported::Namespace {
                return Some(direct);
            }
            return Some(match self.origin_in(next, imported, package, seen) {
                Some(mut deeper) => {
                    deeper.type_only |= e.type_only;
                    deeper
                }
                // `next` exports it in a way that isn't followed further
                // (CommonJS, a component file): that is still where this
                // module gets it from.
                None => direct,
            });
        }
        if key == "default" {
            // `export *` doesn't pass a default export on.
            return None;
        }
        let mut found: Option<Origin> = None;
        for (specifier, star_type) in &exports.stars {
            // A star whose names can't be read (another package, CommonJS)
            // is passed over: were the name its too, the two would clash and
            // the code wouldn't compile as it is.
            let Some(next) = self.resolve(module, specifier) else { continue };
            if self.graph.modules[next].kind != ModuleKind::Local || self.package_of(next).as_deref() != Some(package) {
                continue;
            }
            if let Some(mut o) = self.origin_in(next, name, package, seen) {
                o.type_only |= *star_type;
                match &found {
                    Some(f) if (f.module, &f.imported) != (o.module, &o.imported) => return None,
                    _ => found = Some(o),
                }
            }
        }
        found
    }
}

/// The spans of a file's comments.
pub fn comments(path: &Path, source: &str) -> Vec<Span> {
    let alloc = Allocator::default();
    let ret = Parser::new(&alloc, source, source_type(path)).parse();
    ret.program.comments.iter().map(|c| c.span).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exports(src: &str) -> ModuleExports {
        ModuleExports::parse(Path::new("index.ts"), src)
    }

    fn from(spec: &str, imported: Imported) -> Source {
        Source::From { specifier: spec.into(), imported }
    }

    #[test]
    fn reads_every_export_form() {
        let m = exports(
            "import d, { a as b, type T } from './x';\nimport * as ns from './n';\n\
             export * from './s';\nexport * as all from './s2';\n\
             export { p, q as r, default as dflt, type U } from './y';\nexport type { V } from './z';\n\
             export { b as c, d, ns, T };\nexport default d;\n",
        );
        assert!(m.pure && !m.opaque);
        assert_eq!(m.stars, vec![("./s".to_string(), false)]);
        let src = |n: &str| m.named[n].source.clone();
        assert_eq!(src("all"), from("./s2", Imported::Namespace));
        assert_eq!(src("p"), from("./y", Imported::Named("p".into())));
        assert_eq!(src("r"), from("./y", Imported::Named("q".into())));
        assert_eq!(src("dflt"), from("./y", Imported::Default));
        assert!(m.named["U"].type_only && m.named["V"].type_only && m.named["T"].type_only);
        assert_eq!(src("c"), from("./x", Imported::Named("a".into())));
        assert_eq!(src("d"), from("./x", Imported::Default));
        assert_eq!(src("ns"), from("./n", Imported::Namespace));
        // `export default d` is what `d` held as the module loaded: its own export.
        assert_eq!(src("default"), Source::Local);
        assert_eq!(m.reexports.len(), 2);
    }

    #[test]
    fn tells_local_declarations_and_purity() {
        let d = exports("export const { a, b: [c] } = o;");
        assert!(!d.pure, "destructuring can run a default or a getter");
        assert_eq!((&d.named["a"].source, &d.named["c"].source), (&Source::Local, &Source::Local));
        let m = exports("export const a = 1, c = [2];\nexport function f() {}\nexport interface I {}\nexport class I {}\nexport type T = 1;");
        assert!(m.pure, "declarations that run nothing");
        assert!(exports("import * as a from './a';\nexport const all = [a, { a, n: -1, s: `x` }];\nexport default class extends Base { static n = 1; m() { go(); } }\nenum E { A = 1 }").pure);
        for code in ["export const x = make();", "export const x = [...xs];", "export class C { static x = make(); }", "@dec class C {}", "export class C extends mixin(B) {}", "export let x = a.b;", "x = 1;", "if (a) b();", "export default make();", "export const { x = make() } = {};"] {
            assert!(!exports(code).pure, "{code}");
        }
        for n in ["a", "c", "f", "I", "T"] {
            assert_eq!(m.named[n].source, Source::Local, "{n}");
        }
        assert!(m.named["T"].type_only && !m.named["I"].type_only);
        assert!(exports("export type A = 1;\nexport interface B {}\ndeclare const x: number;\nexport * from './a';").pure);
        assert!(!exports("import './polyfill';\nexport * from './a';").pure);
        assert!(!exports("export * from './a';\nsetup();").pure);
        assert!(exports("module.exports = { a: 1 };").opaque);
        assert!(exports("exports.a = 1;").opaque);
        assert!(exports("export = foo;").opaque);
        assert!(exports("export const = ;").opaque, "a file that doesn't parse");
        assert!(ModuleExports::parse(Path::new("a.vue"), "<script>export default {}</script>").opaque);
    }
}
