//! Hover on a trait's name: its signature (the trait's header and its
//! methods, without their default bodies) and its documentation, as a
//! type shows its declaration. And hover on a type of a builtin module,
//! which no file declares: its declaration and its documentation.

use crate::ast::{
    Decl, FnDecl, PatternKind, TraitDecl, TypeBody, TypeDecl, TypeExpr, TypeExprKind,
};
use crate::builtins::registry::docs::{
    Qualify, opaque_declaration, signature, trait_declaration, type_declaration, type_expr,
};
use crate::defs::{DefKind, Res, TraitId, TypeId};
use crate::intern::resolve;
use crate::source::Span;

use super::Server;
use super::state::Document;

impl Server {
    /// What hover shows for the trait `id` in the session of the open
    /// document `doc`: the trait's signature, and below it its doc
    /// comment (one of silt's own: its documentation).
    pub(super) fn trait_hover_text(&self, doc: &Document, id: TraitId) -> Option<String> {
        let (session, _) = self.session_of(doc)?;
        let def = session.defs().get(id.0);
        let (signature, doc_text) = if def.module.is_builtin() || !def.span.is_in_source() {
            let (decl, q) = self.trait_decl(doc, id)?;
            match q {
                // A trait of the prelude: the checker's declaration.
                None => (trait_declaration(&decl, None, true), decl.doc.clone()),
                // A builtin module's (`json.Encode`): the declaration of
                // the registry, and its section of the module's page.
                // It is written as a program names it: the trait and the
                // module's types with the module (`json.Value`).
                Some(q) => {
                    let section = self
                        .builtin_docs
                        .get(&format!("{}.{}", q.module, decl.name));
                    (
                        trait_declaration(&decl, Some(&q), true),
                        section.map(|s| below_signature(s)),
                    )
                }
            }
        } else {
            let analysis = session.module_analysis(def.module)?;
            let decl = declared(&analysis.ast.decls, |t| t.name_span == def.span)?;
            (session.declared_text(id.0, true)?, decl.doc.clone())
        };
        let mut value = super::conversions::code_block(&signature);
        if let Some(text) = doc_text.filter(|text| !text.is_empty()) {
            value.push_str(&format!("\n\n---\n\n{text}"));
        }
        Some(value)
    }
}

impl Server {
    /// The declaration of the trait `id` in the session of the open
    /// document `doc`, with how a builtin module's names are written
    /// (`None` for a trait of a file or of the prelude).
    fn trait_decl(&self, doc: &Document, id: TraitId) -> Option<(TraitDecl, Option<Qualify>)> {
        let (session, _) = self.session_of(doc)?;
        let def = session.defs().get(id.0);
        if !def.module.is_builtin() && def.span.is_in_source() {
            let analysis = session.module_analysis(def.module)?;
            let decl = declared(&analysis.ast.decls, |t| t.name_span == def.span)?;
            return Some((decl.clone(), None));
        }
        let (name, module) = crate::defs::builtin_trait_of_id(id.0)?;
        match module {
            None => crate::typechecker::builtin_trait_decls()
                .into_iter()
                .find(|t| resolve(t.name) == name)
                .map(|decl| (decl, None)),
            Some(module) => {
                let registry = crate::builtins::registry::registry();
                let of = registry.modules.iter().find(|m| m.name == module)?;
                let program = crate::builtins::registry::parse(of.traits);
                let decl = declared(&program.decls, |t| resolve(t.name) == name)?;
                Some((decl.clone(), Some(Qualify::of(of))))
            }
        }
    }

    /// The trait `prefix` names in the open document `doc` (`Greet`, a
    /// trait of the prelude, `m.Greet` through an imported module), as
    /// the module's analysis binds it.
    pub(super) fn trait_written(&self, doc: &Document, prefix: &str) -> Option<TraitId> {
        use crate::typechecker::names::Binding;
        let scope = &self.checked_module(doc)?.scope;
        let (session, _) = self.session_of(doc)?;
        let (_, builtin) = crate::typechecker::names::builtins();
        let binding = match prefix.split_once('.') {
            None => {
                let name = crate::intern::intern(prefix);
                (scope.values.get(&name))
                    .or_else(|| scope.types.get(&name))
                    .or_else(|| builtin.prelude.values.get(&name))
                    .or_else(|| builtin.prelude.types.get(&name))
            }
            Some((m, t)) => {
                let Some(Binding::Module(id)) = scope.values.get(&crate::intern::intern(m)) else {
                    return None;
                };
                let exports = match id.is_builtin() {
                    true => builtin.modules.get(id),
                    false => session.module_analysis(*id).map(|a| &a.scope.exports),
                }?;
                let name = crate::intern::intern(t);
                exports
                    .values
                    .get(&name)
                    .or_else(|| exports.types.get(&name))
            }
        };
        let Some(Binding::Def(id)) = binding else {
            return None;
        };
        match session.defs().get(*id).kind {
            crate::defs::DefKind::Trait(t) => Some(t),
            _ => None,
        }
    }

    /// The methods of the trait `id` a program calls through it
    /// (`Greet.greet(x)`): those that take a value of the type, but
    /// `Display`'s and `Equal`'s, each with its signature.
    pub(super) fn trait_call_methods(&self, doc: &Document, id: TraitId) -> Vec<TraitMethod> {
        let Some((decl, q)) = self.trait_decl(doc, id) else {
            return Vec::new();
        };
        let uncalled = crate::defs::builtin_trait_of_id(id.0)
            .is_some_and(|(name, _)| matches!(name, "Display" | "Equal"));
        decl.methods
            .iter()
            .filter(|f| !uncalled && takes_self(f))
            .map(|f| trait_method(q.as_ref(), f))
            .collect()
    }

    /// The trait `res` names, its methods that make a value of a type (called on
    /// the type), and what it names as its supertraits.
    pub(super) fn trait_maker_methods(
        &self,
        doc: &Document,
        res: Option<Res>,
    ) -> Option<(TraitId, Vec<TraitMethod>, Vec<Option<Res>>)> {
        let (session, _) = self.session_of(doc)?;
        let Some(Res::Def(id)) = res else {
            return None;
        };
        let DefKind::Trait(tr) = session.defs().get(id).kind else {
            return None;
        };
        let (decl, q) = self.trait_decl(doc, tr)?;
        let made = decl.methods.iter().filter(|f| !takes_self(f));
        Some((
            tr,
            made.map(|f| trait_method(q.as_ref(), f)).collect(),
            decl.supertraits.iter().map(|above| above.res).collect(),
        ))
    }

    /// What hover shows on the name of a method or a field where a trait, an
    /// impl or a type of the open document `doc` declares it at byte
    /// `cursor`: the declaration, and the doc comment (an impl's method
    /// without one has its trait's).
    pub(super) fn member_declaration_hover(
        &self,
        doc: &Document,
        cursor: usize,
    ) -> Option<(String, Option<String>)> {
        let on = |span: Span| (span.start as usize..span.end as usize).contains(&cursor);
        let method = |methods: &[FnDecl]| -> Option<TraitMethod> {
            (methods.iter().find(|f| on(f.name_span))).map(|f| trait_method(None, f))
        };
        doc.program
            .as_ref()?
            .decls
            .iter()
            .find_map(|decl| match decl {
                Decl::Trait(t) => method(&t.methods).map(|m| (m.label, m.doc)),
                Decl::TraitImpl(ti) => method(&ti.methods).map(|m| {
                    let of_trait = || match ti.trait_res {
                        Some(Res::Def(tr)) => {
                            let (decl, _) = self.trait_decl(doc, TraitId(tr))?;
                            decl.methods.iter().find(|f| f.name == m.name)?.doc.clone()
                        }
                        _ => None,
                    };
                    (m.label, m.doc.or_else(of_trait))
                }),
                Decl::Type(TypeDecl {
                    name,
                    body: TypeBody::Record(fields),
                    ..
                }) => (fields.iter().find(|f| on(f.name_span))).map(|f| {
                    (
                        format!("{name}.{}: {}", f.name, type_expr(None, &f.ty)),
                        None,
                    )
                }),
                _ => None,
            })
    }

    /// The methods called on the type `ty` (`Int.empty()`), those that
    /// make a value of it, of each trait an impl gives it, each with its
    /// signature.
    pub(super) fn type_maker_methods(&self, doc: &Document, ty: TypeId) -> Vec<TraitMethod> {
        let Some(session) = (doc.module.as_ref())
            .and_then(|module| self.projects.get(&module.project))
            .map(|project| &project.session)
        else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (tr, name) in session.tables().makers_of(ty) {
            let Some((decl, q)) = self.trait_decl(doc, tr) else {
                continue;
            };
            if let Some(f) = decl.methods.iter().find(|f| f.name == name) {
                found.push(trait_method(q.as_ref(), f));
            }
        }
        found
    }
}

/// A method of a trait as a call through the trait shows it.
pub(super) struct TraitMethod {
    pub(super) name: crate::intern::Symbol,
    /// `fn greet(self) -> String`.
    pub(super) label: String,
    /// Where each parameter is in `label`.
    pub(super) params: Vec<[u32; 2]>,
    pub(super) doc: Option<String>,
}

/// Whether the method `f` takes a value of the trait's type: a
/// parameter `self`, or one of type `Self`.
fn takes_self(f: &FnDecl) -> bool {
    f.params.iter().any(|p| {
        matches!(&p.pattern.kind, PatternKind::Ident(name) if resolve(*name) == "self")
            || matches!(
                &p.ty,
                Some(TypeExpr {
                    kind: TypeExprKind::SelfType,
                    ..
                })
            )
    })
}

/// The method `f` as `method` writes it, with where each parameter is.
fn trait_method(q: Option<&Qualify>, f: &FnDecl) -> TraitMethod {
    let (label, params) = signature("fn ", f, q);
    TraitMethod {
        name: f.name,
        label,
        params,
        doc: f.doc.clone(),
    }
}

impl Server {
    /// What hover shows for silt's own type `id`: its declaration as the
    /// registry has it (a builtin module's written as a program names
    /// it: `json.Value`), the line of the impls the workspace writes for
    /// it, and below them its documentation, if it has any (no type of
    /// the prelude has).
    pub(super) fn builtin_type_hover_text(&self, doc: &Document, id: TypeId) -> Option<String> {
        let (session, _) = self.session_of(doc)?;
        let def = session.defs().get(id.0);
        let name = resolve(def.name);
        let impls = (self.impls_line(doc, id)).map_or(String::new(), |line| format!("\n\n{line}"));
        let Some(module) = def.module.builtin_name() else {
            return prelude_type_declaration(&name)
                .map(|text| super::conversions::code_block(&text) + &impls);
        };
        let registry = crate::builtins::registry::registry();
        let of = registry.modules.iter().find(|m| m.name == module)?;
        let q = Qualify::of(of);
        let program = crate::builtins::registry::parse(of.types);
        let declaration = match program.decls.iter().find_map(|decl| match decl {
            Decl::Type(td) if resolve(td.name) == name => Some(td),
            _ => None,
        }) {
            Some(td) => type_declaration(td, Some(&q), true),
            // An opaque handle: its name and its type arguments.
            None => {
                let (_, arity) = of.opaque.iter().find(|(opaque, _)| *opaque == name)?;
                opaque_declaration(&format!("{module}.{name}"), *arity)
            }
        };
        let mut value = super::conversions::code_block(&declaration) + &impls;
        if let Some(text) = crate::builtins::registry::docs::type_docs()
            .get(&format!("{module}.{name}"))
            .map(|section| below_signature(section))
            .filter(|text| !text.is_empty())
        {
            value.push_str(&format!("\n\n---\n\n{text}"));
        }
        Some(value)
    }
}

/// The declaration of the prelude's type `name`: an enum's
/// (`Option(a)`), one variant a line; another's its name and its type
/// parameters (`type Int`, `type Map(k, v)`). `None` for a name no
/// program writes (`TypeOf`).
fn prelude_type_declaration(name: &str) -> Option<String> {
    let program = crate::builtins::registry::parse(crate::builtins::registry::PRELUDE_TYPES);
    if let Some(td) = program.decls.iter().find_map(|decl| match decl {
        Decl::Type(td) if resolve(td.name) == name => Some(td),
        _ => None,
    }) {
        return Some(type_declaration(td, None, true));
    }
    let params = match crate::types::builtins::lookup(name)?.arity? {
        0 => "",
        1 => "(a)",
        2 => "(k, v)",
        _ => return None,
    };
    Some(format!("type {name}{params}"))
}

/// The fields of silt's own variant `qualified` (`Some` of the prelude,
/// `channel.Message` of a module), each type as a program writes it (`a`,
/// `io.IoError`), as an enum of a program has its variants' fields.
/// `None` when no builtin enum declares the variant.
pub(super) fn builtin_variant_fields(qualified: &str) -> Option<Vec<String>> {
    let (source, q, name) = match qualified.split_once('.') {
        Some((module, name)) => {
            let registry = crate::builtins::registry::registry();
            let of = registry.modules.iter().find(|m| m.name == module)?;
            (of.types, Some(Qualify::of(of)), name)
        }
        None => (crate::builtins::registry::PRELUDE_TYPES, None, qualified),
    };
    let program = crate::builtins::registry::parse(source);
    program.decls.iter().find_map(|decl| match decl {
        Decl::Type(TypeDecl {
            body: TypeBody::Enum(variants),
            ..
        }) => (variants.iter().find(|v| resolve(v.name) == name))
            .map(|v| v.fields.iter().map(|f| type_expr(q.as_ref(), f)).collect()),
        _ => None,
    })
}

/// The trait of `decls` that `is` picks.
fn declared(decls: &[Decl], is: impl Fn(&TraitDecl) -> bool) -> Option<&TraitDecl> {
    decls.iter().find_map(|decl| match decl {
        Decl::Trait(t) if is(t) => Some(t),
        _ => None,
    })
}

/// A builtin module's section on its trait, without the declaration it
/// opens with (hover shows it above).
fn below_signature(section: &str) -> String {
    let rest = section.trim_start();
    let Some(after) = rest.strip_prefix("```") else {
        return section.to_string();
    };
    match after.split_once("\n```") {
        Some((_, below)) => below.trim().to_string(),
        None => section.to_string(),
    }
}
