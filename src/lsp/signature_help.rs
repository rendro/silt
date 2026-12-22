//! `textDocument/signatureHelp` handler: the call the cursor is in is
//! read from the tokens in front of the cursor.

use lsp_types::{
    Documentation, ParameterInformation, ParameterLabel, SignatureHelp, SignatureInformation,
};

use crate::builtins::registry::docs::with_params;
use crate::intern::{intern, resolve};
use crate::lexer::{Tok, Token};
use crate::types::Type;

use super::Server;
use super::conversions::position_to_offset;
use super::local_bindings::nearest_local_binding_for;
use super::state::{DefInfo, Document, LocalBinding};
use super::workspace::{Named, Target};

impl Server {
    // ── Signature help ────────────────────────────────────────────

    pub(super) fn signature_help(
        &self,
        params: lsp_types::SignatureHelpParams,
    ) -> Option<SignatureHelp> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let doc = self.documents.get(uri)?;

        // The document's tokens that start in front of the cursor say
        // which call it is in: the lexer goes on behind an error, so a
        // call that is being typed (an argument that is no token yet, a
        // string that is not closed) has its tokens all the same. (A
        // token is what it is whatever follows it, so these are the
        // tokens of the text in front of the cursor, but for the one the
        // cursor is in, which opens and closes nothing: a closer is one
        // character, and the end of an interpolation starts behind its
        // brace.)
        let cursor = position_to_offset(&doc.source, &pos);
        let tokens = doc.tokens();
        let before = tokens.partition_point(|tok| (tok.span.start as usize) < cursor);
        let (fn_name, active_param, callee_at) = call_site(&tokens[..before])?;

        // `Tr.m(`: the method of the trait, as the trait declares it.
        if let Some((tr, method)) = fn_name.rsplit_once('.')
            && let Some(id) = self.trait_written(doc, tr)
        {
            let m = (self.trait_call_methods(doc, id).into_iter())
                .find(|m| resolve(m.name) == method)?;
            return Some(self.signature((m.label, m.params), m.doc, active_param));
        }

        // What the name called means where it is written, as hover finds
        // it: a local (or a parameter) that is spelled like a function is
        // not that function, and a definition is the one the name reaches.
        let (label, doc_text) = match self.callee(uri, doc, &fn_name, callee_at) {
            Callee::Local(ty) => {
                (local_signature(&self.written_here(doc, &ty?))?, None)
            }
            Callee::Own(def) => (self.def_signature(doc, &fn_name, def), def.doc.clone()),
            Callee::Definition(def) => (self.def_signature(doc, &fn_name, &def), def.doc),
            Callee::Builtin(name) => self.builtin_signature(&name)?,
            Callee::Unknown => {
                // No analysis says it: by the name, in definitions first,
                // then builtins.
                let fn_sym = intern(&fn_name);
                // A member of an imported module: `m.f(`, or `f(` with `f`
                // from `import m.{ f }`.
                let imported = match fn_name.split_once('.') {
                    Some((module, member)) => self
                        .imported_module(doc, intern(module))
                        .and_then(|mut view| view.definitions.remove(&intern(member))),
                    None => self
                        .item_module(doc, fn_sym)
                        .and_then(|mut view| view.definitions.remove(&fn_sym)),
                };
                match doc.definitions.get(&fn_sym).or(imported.as_ref()) {
                    Some(def) => (self.def_signature(doc, &fn_name, def), def.doc.clone()),
                    None => self.builtin_signature(&fn_name)?,
                }
            }
        };

        Some(self.signature(label, doc_text, active_param))
    }

    /// What the callee `fn_name`, whose last name starts at byte `at` of
    /// the open document `uri`, is.
    fn callee<'a>(
        &self,
        uri: &lsp_types::Uri,
        doc: &'a Document,
        fn_name: &str,
        at: usize,
    ) -> Callee<'a> {
        let local =
            |binding: Option<&LocalBinding>| Callee::Local(binding.and_then(|b| b.ty.clone()));
        // First what the document keeps: a local of the name in scope,
        // then one of its own definitions (which no import shadows). Only
        // a name that is neither (silt's own, an import's, a method) is
        // looked up in the analysis, whose walk of the whole document a
        // request would pay each time.
        if !fn_name.contains('.') {
            let sym = intern(fn_name);
            if let Some(binding) = nearest_local_binding_for(&doc.locals, sym, at) {
                return local(Some(binding));
            }
            if let Some(def) = doc.definitions.get(&sym) {
                return Callee::Own(def);
            }
        }
        match self.target_at(uri, at) {
            Some((_, Target::Local(binding))) => {
                local(doc.locals.iter().find(|b| b.binding_offset == binding))
            }
            // A method of a value (`x.m(`): no signature here.
            Some((_, Target::Method { .. })) => Callee::Local(None),
            // A field that holds a function (`p.f(`): its name has a
            // dot, so it is no local either.
            // (A module's alias is no callee: the name behind its dot is.)
            Some((_, Target::Field { .. } | Target::Alias { .. })) => Callee::Unknown,
            Some((_, Target::Defs(_))) => match self.builtin_at(uri, at) {
                Some(name) => Callee::Builtin(name),
                None => match self.named_at(uri, at) {
                    Named::Definition(def) => Callee::Definition(def),
                    Named::Local | Named::Other => Callee::Unknown,
                },
            },
            // (A text that has no analysis: a local of the name in scope
            // there is still the local.)
            None => match (!fn_name.contains('.'))
                .then(|| nearest_local_binding_for(&doc.locals, intern(fn_name), at))
                .flatten()
            {
                Some(binding) => local(Some(binding)),
                None => Callee::Unknown,
            },
        }
    }

    /// The signature of silt's own `name` (`list.map`, `println` of the
    /// prelude, a variant: `Some`, `channel.Message`), with each parameter
    /// where the signature writes it, and its stdlib markdown: its own
    /// section (of the globals page, for one of the prelude).
    fn builtin_signature(&self, name: &str) -> Option<(Label, Option<String>)> {
        let label = match crate::builtins::registry::registry().named(name) {
            Some(row) => row.qualified_signature(row.module)?,
            // A variant: as its enum declares it, `Some(a)`.
            None => {
                let fields = super::trait_hover::builtin_variant_fields(name)?;
                with_params(format!("{name}("), fields.into_iter())
            }
        };
        Some((label, self.builtin_docs.get(name).cloned()))
    }

    /// The definition `def`, a function or a variant called `name`, as the
    /// open document `doc` writes it: a variant as its enum declares it,
    /// `Rect(Float, Float)`; a function with its bounds, `fn m.f(a: Int)
    /// -> Int`; one no check typed with its parameters' names, `fn f(x)`.
    pub(super) fn def_signature(&self, doc: &Document, name: &str, def: &DefInfo) -> Label {
        if let Some(fields) = &def.fields {
            return with_params(format!("{name}("), fields.iter().cloned());
        }
        let name = format!("fn {name}");
        if let Some(signature) = &def.signature {
            return self.written_signature(doc, signature, &name, true);
        }
        let label = format!("{name}(");
        // (A `let` of a function names no parameters.)
        let Some(Type::Fun(params, ret)) = &def.ty else {
            return with_params(label, def.params.iter().cloned());
        };
        let params = params.iter().enumerate().map(|(i, ty)| {
            let param = def.params.get(i).map_or("_", String::as_str);
            match ty {
                // (`type a`, whose type is `TypeOf(a)`.)
                Type::Generic(head, args)
                    if head.is_builtin(crate::defs::TYPE_OF) && args.len() == 1 =>
                {
                    format!("type {param}")
                }
                _ => format!("{param}: {}", self.written_here(doc, ty)),
            }
        });
        let (text, ranges) = with_params(label, params);
        (format!("{text} -> {}", self.written_here(doc, ret)), ranges)
    }

    /// The help of a call of the signature `label`, documented by `doc_text`, at its parameter
    /// `active_param`.
    fn signature(
        &self,
        (label, params): Label,
        doc_text: Option<String>,
        active_param: u32,
    ) -> SignatureHelp {
        // A client that does not read label offsets gets each
        // parameter as its text, a substring of the label.
        let parameters = (params.into_iter())
            .map(|[start, end]| ParameterInformation {
                label: match self.label_offsets {
                    true => ParameterLabel::LabelOffsets([start, end]),
                    false => {
                        ParameterLabel::Simple(label[start as usize..end as usize].to_string())
                    }
                },
                documentation: None,
            })
            .collect();

        let documentation =
            doc_text.map(|d| Documentation::MarkupContent(super::conversions::markdown(d)));

        SignatureHelp {
            signatures: vec![SignatureInformation {
                label,
                documentation,
                parameters: Some(parameters),
                active_parameter: Some(active_param),
            }],
            active_signature: Some(0),
            active_parameter: Some(active_param),
        }
    }
}

// ── Signature help helpers ─────────────────────────────────────────

/// A signature's text and where each parameter is in it (byte offsets).
type Label = (String, Vec<[u32; 2]>);

/// What a call's callee is.
enum Callee<'a> {
    /// A local binding (or a parameter), of this type if it is known.
    Local(Option<Type>),
    /// A definition of the document itself, as it keeps it.
    Own(&'a DefInfo),
    /// A definition of a file.
    Definition(DefInfo),
    /// One of silt's own, by its qualified name (`list.map`, `Some`).
    Builtin(String),
    /// Nothing the analysis says.
    Unknown,
}

/// The signature of a local of the type `ty`, as hover writes the type
/// (`Fn(Int) -> Int`), each parameter's type a parameter; `None` for a
/// local that is no function.
fn local_signature(ty: &Type) -> Option<Label> {
    let Type::Fun(params, ret) = super::ast_walk::written_with_letters(ty) else {
        return None;
    };
    let (text, ranges) = with_params("Fn(".to_string(), params.iter().map(Type::to_string));
    Some((format!("{text} -> {ret}"), ranges))
}

/// The call that the end of `tokens` is in, as the name written in
/// front of its `(` (`f`, or `m.f`) and the number of its arguments
/// that are complete (the index of the one being written), the piped
/// value of `x |> f(` counted as the first, and the byte its last name
/// (`f`) starts at: the innermost `(` that is
/// not closed. A list, a record, a block or a string interpolation that
/// is open inside it is part of the argument being written, and its
/// commas are its own.
fn call_site(tokens: &[Tok]) -> Option<(String, u32, usize)> {
    #[derive(PartialEq)]
    enum Open {
        Paren,
        Bracket,
        Brace,
        Interpolation,
    }
    // Each delimiter that is open: its kind, its token, the commas
    // directly inside it.
    let mut open: Vec<(Open, usize, u32)> = Vec::new();
    for (index, tok) in tokens.iter().enumerate() {
        // A closer closes the innermost delimiter if it is of its kind;
        // one that is not (text that is being typed) closes nothing.
        let mut close = |kind: Open| {
            if open.last().is_some_and(|(top, ..)| *top == kind) {
                open.pop();
            }
        };
        match tok.kind {
            Token::RParen => close(Open::Paren),
            Token::RBracket => close(Open::Bracket),
            Token::RBrace => close(Open::Brace),
            Token::StringEnd(_) => close(Open::Interpolation),
            Token::LParen => open.push((Open::Paren, index, 0)),
            Token::LBracket | Token::HashBracket => open.push((Open::Bracket, index, 0)),
            Token::LBrace | Token::HashBrace => open.push((Open::Brace, index, 0)),
            Token::StringStart(_) => open.push((Open::Interpolation, index, 0)),
            Token::Comma => {
                if let Some((.., commas)) = open.last_mut() {
                    *commas += 1;
                }
            }
            _ => {}
        }
    }
    let (_, paren, commas) = open.iter().rev().find(|(kind, ..)| *kind == Open::Paren)?;
    let name_at = |index: Option<usize>| match index.and_then(|i| tokens.get(i)) {
        Some(Tok {
            kind: Token::Ident(name),
            ..
        }) => Some(resolve(*name)),
        _ => None,
    };
    let is_dot = |index: Option<usize>| {
        index
            .and_then(|i| tokens.get(i))
            .is_some_and(|tok| tok.kind == Token::Dot)
    };
    let name = name_at(paren.checked_sub(1))?;
    let at = tokens[paren - 1].span.start as usize;
    // The argument a pipe gives the call comes before those written.
    let piped = |path: usize| {
        let at = (paren.checked_sub(path + 1)).and_then(|i| tokens.get(i));
        commas + u32::from(at.is_some_and(|tok| tok.kind == Token::Pipe))
    };
    // `m.f(`: a member of a module, or `Tr.f(`, a method through its
    // trait; `m.Tr.f(`, through a trait of a module. A longer path is a
    // field of a value, which has no signature here.
    if is_dot(paren.checked_sub(2)) {
        let module = name_at(paren.checked_sub(3))?;
        if is_dot(paren.checked_sub(4)) {
            let outer = name_at(paren.checked_sub(5))?;
            if is_dot(paren.checked_sub(6)) {
                return None;
            }
            return Some((format!("{outer}.{module}.{name}"), piped(5), at));
        }
        return Some((format!("{module}.{name}"), piped(3), at));
    }
    Some((name, piped(1), at))
}
