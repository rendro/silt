//! Hindley-Milner type inference and checking for Silt.
//!
//! Inference is by unification, in the order the definitions refer to
//! each other:
//! - Type variables with levels; generalisation of a `let` that binds a
//!   value and of each group of top-level definitions
//! - Annotation variables that are rigid inside their declaration
//! - Exhaustiveness checking for match expressions
//! - Trait bounds: declared, inferred and owed at each use

mod arena;
mod builtin_checks;
mod builtin_env;
mod builtin_needs;
mod builtin_traits;
mod declare_fns;
mod declare_traits;
mod declare_types;
pub(crate) mod decodable;
mod env;
mod evidence;

/// Whether `d` is the warning of an alternative of an or-pattern that
/// never matches (`W0303`, `warn_unreachable_arms`): its arm has an
/// alternative that matches, which binds the same names.
pub(crate) fn is_dead_alternative(d: &crate::diagnostic::Diagnostic) -> bool {
    d.code == crate::diagnostic::Code::UnreachableArm && d.message.starts_with("this alternative ")
}

/// Whether the predicate `pred` of a scheme passes a dictionary: a trait
/// predicate of a trait that has them (the REPL compares those of two
/// schemes in order).
#[cfg(feature = "repl")]
pub(crate) fn passes_dictionary(pred: &crate::types::Pred) -> bool {
    evidence::passes_dictionary(pred)
}
mod exhaustiveness;
mod infer;
mod inference;
mod init_order;
mod json_decode;
pub(crate) mod names;
mod opaque;
mod order;
mod resolve;
mod scheme;
pub(crate) mod shape;
mod show;
mod solve;
mod structural;
mod tables;
pub(crate) mod typeexpr;
pub(crate) use show::{ModuleNames, written_builtin_member};
#[cfg(feature = "lsp")]
pub(crate) use typeexpr::type_expr_text;
mod unify;
mod unused;
// `pub(crate)`: `module::sibling_module_suggestion` reuses
// the shared did-you-mean threshold policy for import-path hints.
pub(crate) mod suggest;

pub(super) use std::collections::{BTreeSet, HashMap};

pub(super) use crate::ast::*;
pub(super) use crate::intern::{Symbol, intern, resolve};
pub(super) use crate::source::Span;
pub(super) use crate::types::*;

pub(crate) use crate::types::{Scheme, TraitKey, TyVar, Type, TypeRef};

use crate::diagnostic::{Code, Diagnostic, Severity};
#[cfg(any(feature = "lsp", test, feature = "test-hooks"))]
#[cfg(feature = "lsp")]
pub use builtin_env::builtin_member_type;
use builtin_env::*;
#[cfg(any(test, feature = "test-hooks"))]
pub use builtin_env::{
    __builtin_trait_registration_fingerprint, __trait_init_fingerprint_check_program,
};
pub(crate) use builtin_traits::builtin_trait_decls;
use builtin_traits::*;
use declare_fns::FnSig;
use env::TypeEnv;
use solve::{Goal, Origin, Wanted};
use std::rc::Rc;
pub(crate) use tables::*;
pub(crate) use unify::*;

// ── The type checker ────────────────────────────────────────────────

/// How a call `x.m(..)` (`receiver` is `x` as written) read `x`, for the
/// message of a call that gives a parameter whose type is `x`'s the
/// other kind of argument.
#[derive(Debug, Clone)]
pub(crate) enum Reading {
    /// A type that has `tr`, the one trait in sight whose method `method`
    /// makes a value.
    Type {
        receiver: String,
        tr: TraitKey,
        method: Symbol,
    },
    /// A record with a field `method`: each of `traits` has a method of
    /// that name that makes a value, and the call does not say which.
    Field {
        receiver: String,
        traits: Vec<TraitKey>,
        method: Symbol,
    },
}

#[derive(Clone, Default)]
pub(crate) struct TypeChecker {
    /// Accumulated type errors.
    pub errors: Vec<Diagnostic>,
    /// While the pattern of an arm of a `match` is checked: the texts of
    /// the mismatches the patterns of its earlier arms reported, which
    /// `unify_pattern` does not report again.
    pub(super) arm_mismatches: Option<std::collections::HashSet<String>>,
    /// The lowered alternatives of the or-pattern the last pattern
    /// checked is (also under `as`), for the warning of an alternative
    /// that never matches.
    last_alternatives: Option<Vec<exhaustiveness::Pat>>,
    /// The places that write a prelude variant's name bare, as a value,
    /// a call or a pattern (`Stop`, `Stop(n)`), with the name and, for
    /// a value or a call, the type whose variant the name is: where a
    /// variant of the program by that name hides the prelude's, a
    /// mismatch there says how to reach the prelude's
    /// (`help_for_hidden_prelude_variants`).
    pub(super) prelude_variant_uses: Vec<(Span, Symbol, Option<Symbol>)>,
    /// The places of the arms' bodies of each `match` of two or more
    /// arms: a mismatch at a hidden prelude variant's name in one arm
    /// makes the other arms' mismatches, which get its help too
    /// (`help_for_hidden_prelude_variants`).
    pub(super) match_arm_bodies: Vec<Vec<Span>>,
    /// The bounds in scope: for each annotation variable of a declaration
    /// whose body was or is being checked (by the variable it is in the
    /// declaration's scheme), the traits its `where` clauses declare and
    /// their supertraits, each with its trait arguments (`[Int]` for
    /// `where a: TryInto(Int)`), as the declaration's scheme writes them.
    /// A rigid variable has the methods of these.
    pub(super) bounds: HashMap<TyVar, Vec<(TraitKey, Vec<Type>)>>,
    /// Of `bounds`, the ones a `where` clause writes, without the
    /// supertraits they bring: what a help that adds a bound lists.
    pub(super) written_bounds: HashMap<TyVar, Vec<(TraitKey, Vec<Type>)>>,
    /// The expected return type of the enclosing function (if any).
    pub(super) current_return_type: Option<Type>,
    /// The type the next expression checked is to be, when its place
    /// says (a function's declared result, for its body): a block hands
    /// it to its last expression, a `match` checks each arm against it.
    /// Any other expression drops it.
    pub(super) wanted_result: Option<Type>,
    /// The `wanted_result` of the block or `match` being checked, taken
    /// by `infer_expr` for it.
    pub(super) wanted_here: Option<Type>,
    /// The function whose body is being checked, when it is declared to
    /// return `Never`: a `return` in it is an error.
    pub(super) never_fn: Option<Symbol>,
    /// The types of the module being checked that have a written
    /// `Display`, `json.Encode` or `json.Decode` impl, each with the
    /// trait, known before the impls are registered: such a type has
    /// the trait by that impl, not by its structure.
    pub(super) written: std::collections::HashSet<(TraitKey, TypeRef)>,
    /// What each place was refused for, said once there.
    pub(super) refused: std::collections::HashSet<(Span, Refused)>,
    /// The place of each decoder's refusal: a missing trait of what the
    /// call that refused returns is no error of its own
    /// (`drop_errors_of_refused_calls`).
    pub(super) refused_calls: Vec<Span>,
    /// Each call, by its place, with the type it returns.
    pub(super) call_results: Vec<(Span, Type)>,
    /// Each missing structural trait reported, by its place and
    /// message, with the trait and the type that lacks it.
    pub(super) trait_reports: Vec<(Span, String, TraitKey, Type)>,
    /// The types found to lack `json.Decode`, reported once the
    /// module's bodies are checked (`settle_decode_gaps`): what asks it
    /// of a declared bound is known then.
    pub(super) decode_gaps: Vec<json_decode::DecodeGap>,
    /// The decodes owed by a call through a trait that has `json.Decode`
    /// among its supertraits on a known type (`decoded_through_type`):
    /// settled after the others, where nothing else said at the call
    /// that the type is not decoded.
    pub(super) decodes_through_calls: Vec<json_decode::DecodeGap>,
    /// The places of type arguments that name a generic type alone
    /// (`List`): a type with its arguments left open, which no decoder
    /// decodes.
    pub(super) open_type_arguments: std::collections::HashSet<Span>,
    /// The type variables of a generic type's name used as a value
    /// (`let t = List`), and of each use of what holds it: its value
    /// names the type alone, which no decoder decodes, whatever the
    /// checker learns of the variables.
    pub(super) open_vars: std::collections::HashSet<TyVar>,
    /// The generic alias written alone each variable of `open_vars` is
    /// of (`L` of `id(L)`): what a decoder's refusal names.
    pub(super) open_var_names: HashMap<TyVar, Symbol>,
    /// The names the code gives the type variables of a type it writes
    /// as a type argument (`t` of `W(t)`), by the argument's place.
    pub(super) written_var_names: HashMap<Span, Vec<(TyVar, Symbol)>>,
    /// The place of the type argument whose refusal is being written: its
    /// variables are shown by those names (`written_names`).
    pub(super) shown_at: std::cell::Cell<Option<Span>>,
    /// The types known in full a decoder took, judged once
    /// (`decode_refusal`).
    pub(super) decoded_types:
        std::cell::RefCell<std::collections::HashSet<builtin_checks::DecodedKey>>,
    /// The module's functions that can take a parameter for a type
    /// (every function but `main` and a REPL entry's): a use refused as
    /// needing its type in full outside one says that nothing decides
    /// the type (`settle_in_full_refusals`).
    pub(super) fn_spans: Vec<FnSite>,
    /// The closures of the module's bodies, each with the type variables
    /// the signature of the function it is in writes: a use in a closure
    /// refused as needing its type in full names no letter the program
    /// did not write (`settle_in_full_refusals`).
    pub(super) closure_spans: Vec<(Span, Vec<Symbol>)>,
    pub(super) written_vars: Vec<Symbol>,
    /// The definitions a call passes a decoded type to on the way to the
    /// one whose body decodes it, by the argument that gives the type
    /// (`boxed` of `twice(boxed, Bool)`): links of a note.
    pub(super) passed_to: HashMap<Span, Vec<Symbol>>,
    /// The route of a type with a written `json.Decode` impl a function
    /// hands on, by the argument that gives it: the note of a refusal of
    /// a part the impl asks (`R(Int)` of `get(s, GI(R(Int)))`).
    pub(super) header_routes: HashMap<Span, Asker>,
    /// The name each argument that is a name writes, by its place: a
    /// function a call passes on as a value is a link of a note.
    pub(super) arg_names: HashMap<Span, Symbol>,
    /// The parameters with no annotation of closures, each with the
    /// closure's span and its type: an impl a use cannot decide from
    /// them is decided from a value's type, which a help names
    /// (`undecided_trait_args`).
    pub(super) closure_params: Vec<(Span, Symbol, Type)>,
    /// The closures a `let` keeps of one type for their later use to
    /// decide their decode (`decodes_by_its_values`), by their spans.
    pub(super) decided_closures: Vec<Span>,
    /// The type variables a scope's end fixed to `()` because nothing
    /// decided them (`println([])`): no decoder is given such a part.
    pub(super) defaulted_vars: std::collections::HashSet<TyVar>,
    /// The type variables a value that never is met (`tg(todo())`):
    /// nothing decides them by it, and the refusal of a bound on one
    /// says how to give the value a type.
    pub(super) met_never: std::collections::HashSet<TyVar>,
    /// The type variables of names a pattern bound to a value whose
    /// type was still unknown and that no value that never is had met
    /// (`Some(x)` of `none()`): an open value of the program, which a
    /// type nothing decides may come from instead (`never_alone`).
    pub(super) open_bindings: Vec<TyVar>,
    /// Each decoder's use, kept before the types are final: its place,
    /// the decoder, and the types of the names of types alone and the
    /// held type variables of what it is given
    /// (`refuse_undecided_decoder_types`).
    pub(super) decoder_uses: Vec<json_decode::DecoderUse>,
    /// The places a decode of the type a use gives is owed at, as the
    /// checker places it: the argument that gives the type (or the
    /// callee of a method called through its trait).
    pub(super) decode_places: std::collections::HashSet<Span>,
    /// A generic type or alias written alone in a type argument, as
    /// written, with the head of the type it names, by the argument's
    /// place (`L` of `List(L)`, `Box` given to `p(s, type t)`): what a
    /// decoder's refusal there names.
    /// (No head: an alias of a type with no arguments, `type K(a) =
    /// Int`.)
    pub(super) bare_written: HashMap<Span, (Symbol, Option<TypeRef>)>,
    /// The function whose body is being checked, and the names of its
    /// parameters (`_` for one bound by a pattern): what an error about a
    /// parameter writes as a call of it.
    pub(super) checked_fn: Option<(Symbol, Vec<(Symbol, bool)>)>,
    /// What each body asks `json.Decode` of its annotation variable for
    /// (`Asked`), by the variable's representative.
    pub(super) bound_askers: HashMap<TyVar, Asker>,
    /// The type each decoder of the module is given, by the place that
    /// gives it (`json.parse(s, Box(a))`: `Box(a)`).
    pub(super) decoded_at: HashMap<Span, Type>,
    /// Of an annotation variable a decoder is given inside a type: that
    /// type (`Box(a)`), which a use that refuses what it gives the
    /// variable names whole.
    pub(super) bound_within: HashMap<TyVar, Type>,
    /// Of an annotation variable a body hands to a decoder (`false`) or
    /// an encoder (`true`): each route it takes there (`OwnerRoute`).
    /// The module of the definition that decodes or encodes it, if that
    /// is another module's on every route (`mail.load(s, Box(a))`:
    /// `mail`), decodes or encodes its opaque types wherever it is called
    /// from (`route_owner`).
    pub(super) owner_routes: HashMap<(TyVar, bool), Vec<(json_decode::OwnerRoute, Option<Asker>)>>,
    /// While a use owes the `json.Encode` bound of a definition of the
    /// module on its variable: that variable, which the use hands the
    /// type it gives to; and so, by the evidence of what the use owes.
    pub(super) encode_passing: Option<TyVar>,
    pub(super) encode_passed: HashMap<evidence::EvRef, TyVar>,
    /// The opaque encodings refused at a use of such a bound, with the
    /// variable and what the use calls: decided once the module's bodies
    /// are, by its owner.
    pub(super) encode_deferred: Vec<(Type, Span, TyVar, Option<Symbol>)>,
    /// While a use owes the `json.Encode` bound of another module's
    /// definition (or an earlier REPL input's): what that bound hands
    /// its type to (`TypeTables::def_encoders`); and so, by the evidence
    /// of what the use owes. A note of a refusal names the way.
    pub(super) encode_asked: Option<Asked>,
    pub(super) encode_asked_at: HashMap<evidence::EvRef, Asked>,
    /// A scheme variable with no annotation whose `json.Encode` its
    /// definition's body owes: what the body hands the type to, each
    /// with the modules of the definitions on that way, in the order of
    /// the body, for the note of a refusal at a use (`encoded_through`).
    pub(super) encode_askers: HashMap<TyVar, Vec<(Vec<crate::defs::ModuleId>, Asker)>>,
    /// While such a definition is instantiated: its
    /// `TypeTables::def_encoders`.
    pub(super) def_encoders_now: Option<HashMap<TyVar, Asked>>,
    /// While a definition of another module (or an earlier REPL input)
    /// is instantiated: the owners of each of its `json.Decode` and
    /// `json.Encode` bounds that has some (`TypeTables::def_owners`).
    pub(super) def_owners_now: Option<HashMap<(TyVar, bool), Vec<crate::defs::ModuleId>>>,
    /// Of each json bound a scheme takes from its value's uses, by its
    /// variable: the modules on every route it was owed by (a top-level
    /// `let`'s `TypeTables::def_owners`).
    pub(super) scheme_owners: HashMap<(TyVar, bool), Vec<crate::defs::ModuleId>>,
    /// Of each place of `decoded_at`: the module of the definition the
    /// type is given to, if another module's.
    pub(super) decoded_owner: HashMap<Span, Vec<crate::defs::ModuleId>>,
    /// As `decoded_owner`, of what is encoded at a place.
    pub(super) encoded_owner: HashMap<Span, Vec<crate::defs::ModuleId>>,
    /// And what another module's bound there hands it to (`encode_asked`),
    /// for a type variable inside what is encoded.
    pub(super) encoded_asked: HashMap<Span, Asked>,
    /// The variable of each `json.Decode` bound a trait declares for a
    /// method, with the variables it is in the module's impls of the
    /// method: what the trait's bound asks for is what they all ask for.
    pub(super) bound_impls: HashMap<TyVar, Vec<TyVar>>,
    /// The method each such bound is declared for, as a note names it
    /// (`Loader.load`).
    pub(super) bound_methods: HashMap<TyVar, Symbol>,
    /// The variable of each `json.Decode` bound of an impl's header,
    /// with the impl's trait and the name of its type: a use of the
    /// impl's methods gives the variable a type the impl decodes.
    pub(super) impl_decode_vars: HashMap<TyVar, (TraitKey, Symbol)>,
    /// Each name a `let` binds to another module's definition (`let
    /// oenc = other.enc`: `other.enc`), for the note of a refusal at a
    /// call of it (`through_let`).
    pub(super) let_links: HashMap<Symbol, Symbol>,
    /// The alias a use names the type a decoder is given by, at the
    /// place of the type argument.
    pub(super) decode_aliases: HashMap<Span, Symbol>,
    /// What the bodies ask of the annotation variables of their
    /// signatures for the builtins they give them to (`Pred::Builtin`),
    /// each by the variable's representative (`rigid_rep_var`).
    pub(super) builtin_needs: HashMap<(TyVar, Option<Symbol>), Vec<BuiltinCheck>>,
    /// What the walks for type variables in decoded types found, by the
    /// type walked (`TypeChecker::vars_under_options`):
    /// one decoded type is walked for each need it owes.
    pub(super) var_walks: std::cell::RefCell<json_decode::VarWalks>,
    /// Of each record or enum type asked, whether its definition gives
    /// it ever larger type arguments (`type_grows`).
    pub(super) growing_types: std::cell::RefCell<HashMap<crate::defs::TypeId, bool>>,
    /// Of each of `builtin_needs`, at its place: the functions and
    /// methods the body passes the variable through to the builtin, the
    /// first first (none where it gives it to the builtin itself).
    pub(super) need_paths: HashMap<(TyVar, Option<Symbol>), Vec<Vec<Symbol>>>,
    /// Of each of `builtin_needs`, at its place: the modules of the
    /// definitions of other modules the body gives the variable to, on
    /// the way to the builtin (`toml.parse` through `mail.load_toml`).
    pub(super) need_owners: HashMap<(TyVar, Option<Symbol>), Vec<Vec<crate::defs::ModuleId>>>,
    /// Of each of `builtin_needs`, at its place: the type the body gives
    /// the decoder with the variable inside it (`Box(a)` of
    /// `json.parse(s, Box(a))`), which a use judges whole.
    pub(super) need_within: HashMap<(TyVar, Option<Symbol>), Vec<Option<Type>>>,
    /// While the variables inside a type a decoder is given are owed
    /// (`owe_for_variables_inside`): that type.
    pub(super) owing_within: Option<Type>,
    /// The types given to an annotation variable of a signature, with
    /// the alias a use names one by (`Pred::Given`): checked when the
    /// module's bodies are (`settle_builtin_needs`). They are not
    /// `wanted`: nothing about them is decided before then, and a type
    /// still unknown would be looked at again and again.
    pub(super) given_waiting: Vec<builtin_needs::GivenUse>,
    /// The trait methods the bodies call on a value whose type is an
    /// annotation variable of their signature (`Pred::Via`), each by the
    /// variable's representative.
    pub(super) via_needs: HashMap<(TyVar, Option<Symbol>), Vec<builtin_needs::ViaNeed>>,
    /// Beside each of `via_needs`, how often it grew on its way
    /// (`TypeChecker::add_via_need`), and where each is, by a hash of
    /// its types.
    pub(super) via_growth: HashMap<(TyVar, Option<Symbol>), Vec<Rc<[u8]>>>,
    pub(super) via_index: HashMap<(TyVar, Option<Symbol>), HashMap<u64, Vec<usize>>>,
    /// The method body being checked, by `builtin_needs::body_key`: the
    /// needs it finds on a variable its trait's or impl's methods share
    /// are its own.
    pub(super) body_owner: Option<Symbol>,
    /// The trait whose default method body is being checked.
    pub(super) default_body_of: Option<TraitKey>,
    /// The calls of trait methods on values of known types, waiting for
    /// the module's bodies (`settle_builtin_needs`).
    pub(super) via_waiting: Vec<builtin_needs::ViaUse>,
    /// The instances a written `json.Decode` impl decodes that the one
    /// walk of a decoded type met (`Walked::asked`): what the impl's
    /// method asks of each is owed where the type is decoded
    /// (`owe_decode_bodies`).
    pub(super) met_by_impls: std::cell::RefCell<Vec<Type>>,
    /// The instances whose impl's `decode` is owed at a place
    /// (`owe_decode_body`), each once there.
    pub(super) owed_decode_bodies: HashMap<Span, Vec<Type>>,
    /// Whether the checks of what trait methods ask are being placed
    /// (`place_vias`), or gathered without their errors: an impl a
    /// check meets there owes nothing more, as what its method asks of
    /// the impl's own parameters is the method's need already.
    pub(super) placing_vias: bool,
    /// Whether the module's bodies are checked (`settle_builtin_needs`
    /// on): what a type of a body's annotation variables owes is known by
    /// now, and a bound can no longer be asked of them.
    pub(super) settling: bool,
    /// What each trait method asks at the types it is called with, and
    /// the calls being looked into (`leaves`).
    pub(super) leaf_memo: builtin_needs::LeafMemo,
    pub(super) leaf_busy: Vec<(TraitKey, Symbol, Type, Type)>,
    /// The methods in `leaf_busy` calling themselves at other types, by
    /// their outer rounds, with what their rounds looked into.
    pub(super) leaf_seen: Vec<builtin_needs::LeafRounds>,
    /// The outermost round in `leaf_busy` a call of `leaves` was cut at
    /// (looked into already, or grown too often): what is gathered above
    /// it is not kept in `leaf_memo`.
    pub(super) leaf_low: usize,
    /// Whether `leaves` gave up on the rounds of a method calling itself
    /// since it was last asked (`gave_up_at`).
    pub(super) leaf_gave_up: bool,
    /// The calls (trait, receiver, method type) whose rounds `leaves`
    /// gave up on, and the places refused for it.
    pub(super) leaf_given_up: Vec<(TraitKey, Type, Type)>,
    pub(super) gave_up_spans: Vec<Span>,
    pub(super) via_cache:
        HashMap<(TyVar, Option<Symbol>), std::rc::Rc<Vec<builtin_needs::ViaNeed>>>,
    /// The `wanted` goals of decoders whose type was unknown when they
    /// were owed, and the `given_waiting` uses not placed at the argument
    /// of their call: what `point_at_type_arguments` looks at.
    pub(super) waiting_decoders: Vec<usize>,
    /// The `wanted` calls of trait methods (`Pred::Via`) still owed.
    pub(super) waiting_vias: Vec<usize>,
    /// The variables (by representative and body) whose needs grew since
    /// `settle_builtin_needs` last looked.
    pub(super) grown_needs: Vec<(TyVar, Option<Symbol>)>,
    /// The places in `given_waiting` of the uses `point_at_type_arguments`
    /// has not placed yet: a use dropped from it leaves this too.
    pub(super) unplaced: Vec<usize>,
    /// The instantiations made so far, and the one under way: the
    /// `Pred::Given`s one owes are one use (`GivenUse::use_id`).
    pub(super) uses: usize,
    pub(super) use_id: usize,
    /// Where each open scope's `given_waiting` begins (as
    /// `wanted_marks`), and where the scope just left began
    /// (`given_closed`): what a definition is generalised over is the
    /// subject of only those.
    pub(super) given_marks: Vec<usize>,
    pub(super) given_closed: usize,
    /// The function being generalised (a `fn`, or a `let` of a
    /// closure), if it is one: it passes a type its parameters give on
    /// to a builtin, which a use of it then names in a note.
    pub(super) passing_on: Option<Symbol>,
    /// Whether the expression checked next is the callee of a call:
    /// `x.f` there is a call of the function a field holds, which waits
    /// for the type of `x` (`unknown_receiver`).
    pub(super) callee_position: bool,
    /// The accesses `x.m` that are no callee, by their span, as written:
    /// for a message about a method taken as a value.
    pub(super) method_values: HashMap<Span, String>,
    /// The name a `let` binds such an access to, by the access's span.
    pub(super) method_value_lets: HashMap<Span, Symbol>,
    /// The receiver and the name of the callee just checked, when it is
    /// `x.m` and the type of `x` is unknown: `check_call` lets the call
    /// wait (`Goal::Select`).
    pub(super) unknown_receiver: Option<(Type, Symbol, solve::ReadAt)>,
    /// The type variables of the plain `let`s without an annotation
    /// (`let v = fail("x")`), by the name each binds: what a field read
    /// that nothing decides says to annotate.
    pub(super) plain_let_vars: HashMap<TyVar, Symbol>,
    /// How `x.m(..)` made a parameter of a function or closure be read
    /// (`x`'s, or one whose type it shares, also through a call that
    /// passes it on), by the callee and the parameter's place, with the
    /// parameter's name and the function the call `x.m(..)` is in when it
    /// is another one (`go` for `fn again(y) { go(y) }`): what a call that
    /// gives the parameter the other kind of argument is told.
    /// The type variables a parameter holds as a type, which a call
    /// `t.zero()` made it (its `Self`), by the parameter's name: a dot
    /// after a value of such a type is no record's field.
    pub(super) type_holders: HashMap<TyVar, Symbol>,
    pub(super) readings:
        HashMap<(unused::Callee, usize), (Option<Symbol>, Reading, Option<Symbol>)>,
    /// How a call `x.m(..)` read a parameter of a closure that no `let`
    /// names (one given straight to a call): the parameter's type, its
    /// name and the reading. A later argument of that call of the other
    /// kind is told so (`misread_argument`).
    pub(super) closure_readings: Vec<(Type, Symbol, Reading)>,
    /// The parameters with no annotation of the functions and closures
    /// checked, by the span of their names, with their types: those that
    /// hold a type are the program's `held_types`.
    pub(super) held_params: Vec<(Span, Type)>,
    /// The types of the parameters with no annotation of the functions
    /// and closures checked, whatever their patterns: a type variable in
    /// one is decided at each call (`check_unresolved_in_block`).
    pub(super) unannotated_params: Vec<Type>,
    /// The arguments of the call whose callee, a method after a dot, is
    /// checked, as written (`1` of `Option(String).pure(1)`).
    pub(super) method_call_args: Option<String>,
    /// Whether the expression checked is a type before a dot (`Box(a)` of
    /// `Box(a).zero()`) or in one: a type variable of the signature among
    /// its arguments is a type.
    pub(super) type_receiver: bool,
    /// The tuple type that `Tuple(Int, Int)` before a dot means to
    /// write, `(Int, Int)`, while its callee `Tuple` (no value) is
    /// checked: the help of its error names it.
    pub(super) tuple_spelling: Option<(Span, String)>,
    /// Spans of `?` uses in the current fn/lambda body. When the
    /// body/return-type unify fails on a Result/Option return that `?`
    /// itself demanded, the diagnostic points back at the `?` site instead
    /// of leaving a bare header-located mismatch. Saved/restored around
    /// each fn body and lambda body, like `current_return_type`.
    pub(super) current_qmark_spans: Vec<Span>,
    /// The `return`s of each closure whose body is being checked, the
    /// innermost last: a closure's `return` ends the closure.
    pub(super) closure_returns: Vec<Vec<(Span, Type)>>,
    /// The closures with a `return`: the closure, its first `return`
    /// and the type it returns, and the mismatches of the closure's body
    /// with it. At the end of the function a mismatch of that type at
    /// the closure is one error, at the `return`
    /// (`settle_closure_returns`).
    pub(super) closure_return_misfits: Vec<(Span, Span, String, Vec<Span>)>,
    /// The function whose body is being checked.
    pub(super) current_fn: Option<Symbol>,
    /// The `?` uses that decided an open return type (an unannotated
    /// function's or a closure's), with the operand's type: a body that
    /// gives no Result or Option is then the `?`'s error.
    pub(super) qmark_decided: HashMap<Span, Type>,
    /// The uses that need one of several bounds of one trait of an
    /// annotation variable at arguments not known yet, checked at the
    /// end of the function's body (`settle_open_bound_uses`).
    pub(super) open_bound_uses: Vec<(RigidId, TraitKey, Vec<Type>, Origin)>,
    /// Names of function declarations that were synthesized by parser
    /// error recovery (Option B). Populated in register_fn_decl when the
    /// FnDecl has `is_recovery_stub == true`. Used by the `ExprKind::Call`
    /// arm to suppress cascade errors (arity/arg-type) — the real parse
    /// error already told the user what went wrong, so reporting N bogus
    /// "undefined variable 'f'" or "function expects 2 args, got 1"
    /// errors would just be noise.
    pub(super) recovery_stub_names: std::collections::HashSet<Symbol>,
    /// B2: span used by `resolve_type_expr` when reporting arity errors
    /// on user type annotations. Callers set this to the surrounding
    /// declaration's span (e.g. `f.span`) before calling resolve, and
    /// reset it afterward. Defaults to a sentinel zero-span when no
    /// caller has populated it.
    pub(super) current_type_anno_span: Option<Span>,
    /// The predicates the uses checked so far owe (`want`), in the order
    /// they were owed. One is solved once its subject is known; one whose
    /// subject `generalize` quantifies is the scheme's
    /// (`let f = constrained_fn`, `fn wrap(x) { constrained_fn(x) }`).
    pub(super) wanted: Vec<Wanted>,
    /// Where in `wanted` each open generalisation scope starts
    /// (`enter_level`), and where the one `exit_level` just left started.
    pub(super) wanted_marks: Vec<usize>,
    pub(super) closed_mark: usize,
    /// The use that names itself for the scheme instantiated next: a
    /// call (its span, the callee as written), a name used as a value.
    /// `instantiate` takes it.
    pub(super) named_use: Option<Origin>,
    /// The impl whose method's scheme is instantiated next: the
    /// predicates its header gives the scheme name it in their origin.
    /// `instantiate` takes it.
    pub(super) instance_header: Option<ImplKey>,
    /// In a REPL cell: the files (cells) of the checks taken up from the
    /// earlier cells (`take_up_waiting`).
    pub(super) taken_up: std::collections::HashSet<crate::source::FileId>,
    /// The expression being checked.
    pub(super) at: Span,
    /// The parameter types and the result type the closure literal
    /// checked next is expected to have: it is an argument of a call
    /// whose callee is known. The closure takes it.
    pub(super) expected_closure: Option<(Vec<Type>, Type)>,
    /// The annotation variables of the declaration whose body is being
    /// checked, by name: an annotation in the body that writes one of the
    /// names means the same variable.
    pub(super) sig_names: HashMap<Symbol, Type>,
    /// While the method of a type variable used as a type (`a.empty()`,
    /// no value named `a`) is looked up: the variable's name, for the
    /// messages.
    pub(super) var_as_type: Option<Symbol>,
    /// The type variables that stand for a type constructor (`m` of
    /// `m(Int)`), as their annotations wrote them.
    pub(super) constructor_vars: std::collections::HashSet<TyVar>,
    /// The variables of `type a` parameters: one a signature applies
    /// (`type m` with `-> m(a)`) is a type constructor.
    pub(super) type_param_vars: std::collections::HashSet<TyVar>,
    /// The traits of type constructors among the module's traits, settled
    /// before they are registered (`settle_trait_kinds`); every trait's
    /// kind is its `TraitInfo::constructor` after.
    pub(super) constructor_traits: std::collections::HashSet<TraitKey>,
    /// While the type declaration of this name is resolved, its
    /// parameters: they are types (`type parameter 'm' of 'Wrapped' is
    /// written with a type argument`).
    pub(super) declaring_type: Option<(Symbol, Vec<Symbol>)>,
    /// While the target of a type alias is resolved: the aliases in its
    /// parts stay as written (`Option(A)` keeps `A`, not what `A`
    /// stands for), so that a cycle through them names each alias.
    pub(super) alias_parts_as_written: bool,
    /// How many written types were refused for their size (an alias
    /// expanded past the limit, or the whole): a written type around one
    /// is that error as a whole.
    pub(super) size_refusals: usize,
    /// While a written type is resolved: `size_refusals` when it began.
    /// Of its parts too large, the first is reported (`expanded`).
    pub(super) written_told: Option<usize>,
    /// Whether `apply` refused to build a type for its size since the
    /// last such error was reported (`report_too_large`).
    pub(super) too_large: std::cell::Cell<bool>,
    /// Whether that error was reported in the declaration being checked
    /// (one is said of a declaration).
    pub(super) too_large_told: bool,
    /// The declarations whose check reported that error: their types are
    /// not reported again as they are written into the program
    /// (`resolve_decl_types`).
    pub(super) too_large_decls: std::collections::HashSet<Span>,
    /// Whether that error was reported anywhere in the program.
    pub(super) too_large_any: bool,
    /// Where a signature first writes each of its type constructor
    /// variables applied (`xs: m(Int)`), for the error of an annotation
    /// in its body that writes one without a type argument.
    pub(super) constructor_labels: HashMap<TyVar, Rc<str>>,
    /// Where a signature first writes each of its type variables without
    /// a type argument (`y: m`), for the error of an annotation in its
    /// body that applies one.
    pub(super) bare_labels: HashMap<TyVar, Rc<str>>,
    /// The functions and methods of more parameters and bounds than a
    /// function has (`refuse_past_bounds`), by the span of their body:
    /// the bodies are not checked.
    pub(super) refused_bodies: std::collections::HashSet<Span>,
    /// While a signature's annotations are resolved: its own check
    /// reports a variable written both ways (`check_signature_kinds`).
    pub(super) resolving_signature: bool,
    /// While a type variable's method is looked up as a descriptor's:
    /// its name, for the messages (`on \`a\``, not `on \`type a\``).
    pub(super) descriptor_var: Option<Symbol>,
    /// While the `decode` of a written `json.Decode` impl for a generic
    /// type is checked: the impl's type parameters, which the call
    /// gives as types (`a.decode(v)`: the compiler's `TypeArg`).
    pub(super) decode_params: Vec<Symbol>,
    /// While a method of an impl is checked: the type parameters of the
    /// impl's header, which no `type a` parameter can give.
    pub(super) header_params: Vec<Symbol>,
    /// While a method of an impl is checked: its trait, whose method
    /// declares the bounds of the method's own type variables (the impl
    /// may restate them, not add one).
    pub(super) impl_method_of: Option<TraitKey>,
    /// The type variables of `type a` parameters: they have a value
    /// where the code runs.
    pub(super) valued_vars: std::collections::HashSet<TyVar>,
    /// Each refusal of a use as needing its type in full, by its place
    /// and message (`in_full`), as `settle_in_full_refusals` reads it.
    pub(super) in_full: std::cell::RefCell<HashMap<(Span, String), InFull>>,
    /// The uses that give a decoder a type nothing decides, with their
    /// refusal (`settle_undecided_decodes`).
    pub(super) undecided_decodes: Vec<(Span, Diagnostic)>,
    /// The uses of a trait's method in the body being checked (calls,
    /// values, through the trait or a type), with the type `Self` stands
    /// for: checked once the body is, if the impl's dictionary carries its
    /// type (`refuse_type_without_value`).
    pub(super) full_type_uses: Vec<(Type, TraitKey, Symbol, Span)>,
    /// The uses of `full_type_uses` whose `Self` had a type variable of
    /// a body with no annotations, with the definition they are in:
    /// judged once every body is (`refuse_unheld_full_types`).
    pub(super) unheld_full_uses: Vec<(Type, TraitKey, Symbol, Span, Symbol)>,
    /// The uses of a definition with a bound whose impl's dictionary
    /// carries its type in full (`twice([x], s)`), its type with a type
    /// variable of a body with no annotations in it, with the callee and
    /// the definition they are in, if known: judged as
    /// `unheld_full_uses` are.
    pub(super) unheld_full_calls: Vec<(Type, ImplKey, Option<Symbol>, Span, Option<Symbol>)>,
    /// The receiver of each call through a trait, with the call's place,
    /// trait and method: a refusal the solver makes at the receiver is
    /// the call's (one error for the call).
    pub(super) full_type_receivers: HashMap<Span, (Span, TraitKey, Symbol)>,
    /// Each annotation variable of a declaration whose body was or is
    /// being checked, as its body sees it: rigid.
    pub(super) rigid_of: HashMap<TyVar, Type>,
    /// The type variables `let` annotations introduced: no `where`
    /// clause can bound one.
    pub(super) let_vars: std::collections::HashSet<TyVar>,
    /// Those of them a type written after `as` introduced.
    pub(super) ascribed_vars: std::collections::HashSet<TyVar>,
    /// The value of the `let` of no annotation being checked, while it
    /// is: an `as` that is all of it (`let h = (e as T)`) leaves the
    /// type variables it introduces rigid for the `let` to be general
    /// in (`ascribed`), as an annotation does.
    pub(super) let_value: Option<Span>,
    pub(super) ascribed: Vec<RigidId>,
    /// Where each annotation variable was first written: a mismatch
    /// against one shows it.
    pub(super) var_written: HashMap<TyVar, Span>,
    /// The self types of the impls for every function (`trait T for
    /// Fn`) and for every tuple (`trait T for Tuple`): a variable, with
    /// what it is ("function") and what is not known of it.
    pub(super) shape_vars: HashMap<TyVar, (&'static str, &'static str)>,
    /// The annotation variables with a `where` clause whose trait is
    /// unknown (reported): what bounds them is not known, so a method
    /// call or a bound owed on one is not reported as well.
    pub(super) unknown_bounds: std::collections::HashSet<TyVar>,
    /// The annotation variables of the functions of the group being
    /// inferred together, when it has several: each with the functions
    /// (by declaration) it is a variable of. Two of different functions
    /// may turn out to be one variable of the group
    /// (`same_in_group`); `rigid_alias` then says which one each stands
    /// for.
    pub(super) group_rigid: HashMap<TyVar, Vec<usize>>,
    pub(super) rigid_alias: HashMap<TyVar, RigidId>,
    /// The module's top-level `let`s, by the span of each, in the order
    /// they are initialised in (`init_order`).
    pub(super) let_order: Vec<Span>,
    /// Whether to keep what only an editor reads (`binders`).
    pub(super) for_editor: bool,
    /// For an editor: each name a pattern binds (a parameter's, a
    /// `let`'s, an arm's, a closure's), by the span of the name, with
    /// the type it binds; the last check of a pattern goes
    /// (`ModuleCheck::binders`).
    pub(super) binders: Vec<(Span, Type)>,
    /// Those of them, by the span of each, that are reported because
    /// they reach themselves.
    pub(super) let_rings: std::collections::HashSet<Span>,
    /// The top-level `let`s of a closure whose decode only its
    /// parameters' values decide: of one type, which a later use in
    /// the module decides (in a REPL cell, a use in the same entry).
    pub(super) decided_by_use: Vec<Span>,
    /// The variables of something defined outside every declaration that
    /// an annotation variable would escape into, said once each
    /// (`bind`).
    pub(super) escaped_vars: std::collections::HashSet<TyVar>,
    /// The type variables of an annotation or an `as` said to escape
    /// into a name defined outside it (`kept_in_declaration`): that name
    /// keeps the variable, and a mismatch of it (a call of a closure
    /// whose parameter took it) says nothing more.
    pub(super) escaped_rigids: std::collections::HashSet<TyVar>,
    /// What the use at each place a decode gap was refused at calls, as
    /// the program writes it (`again` of `Dec.again(..)`): a use nothing
    /// decides is named by it, not by the decoder inside.
    pub(super) use_callees: HashMap<Span, Symbol>,
    /// The signature of each method written in an impl of the module, as
    /// its body sees it, by the impl's type, the method and the trait,
    /// until the body is checked.
    pub(super) impl_sigs: HashMap<(TypeRef, Symbol, TraitKey, ImplArgs), FnSig>,
    /// Set by the inference of a call through a trait (`Greet.greet(x)`)
    /// whose argument of type `Self` was checked with the callee
    /// (`trait_receiver`): read by `check_call` right after the callee,
    /// the call's other arguments line up with the method's parameters
    /// after that one.
    pub(super) receiver_taken: bool,
    /// The trait whose method the field access being inferred calls,
    /// which `infer_expr` records on the access (`Expr::res`): the
    /// compiler keys the call by it.
    pub(super) method_trait: Option<TraitKey>,
    /// The type each call through a trait (`Greet.greet(x)`) gives the
    /// trait's `Self`, by the span of the access: the impl the call
    /// reaches is the one for that type (`resolve_all_types`).
    pub(super) trait_call_self: HashMap<Span, Type>,
    /// The argument of type `Self` of the call through a trait whose
    /// callee is being inferred, with its place (`check_call`).
    pub(super) trait_receiver: Option<(Type, Span)>,
    /// The type variables of each impl this module writes, by the names
    /// its header gives them (`trait Same for Box(a)`).
    pub(super) impl_var_names: HashMap<ImplKey, Vec<(TyVar, Symbol)>>,
    /// Of each call through a trait with parameters, by the place of its
    /// receiver: for each trait argument, the method's parameter whose
    /// type writes it (`through_trait`).
    pub(super) trait_arg_params: HashMap<Span, Vec<Option<usize>>>,
    /// Of each call through a trait with parameters, by the place of its
    /// receiver and a trait argument's index, the place of the argument
    /// that gives that trait argument: where a bound of the impl's header
    /// on it is owed.
    pub(super) trait_arg_spans: HashMap<(Span, usize), Span>,
    /// The key of the trait arguments of each impl the module writes,
    /// by the impl's span (`impl_args_key_of`).
    pub(super) impl_args_keys: HashMap<Span, ImplArgs>,
    /// The names the module binds definitions of other modules to (an
    /// item it imports, `import shapes.{ Area }`), for a help that
    /// writes one as the module does.
    pub(super) spelled: HashMap<crate::defs::DefId, Symbol>,
    /// The names the module binds the modules it imports to (`sh` for
    /// `import shapes as sh`).
    pub(super) module_spelled: HashMap<crate::defs::ModuleId, Symbol>,
    /// The module's guesses of what an unknown name meant (of the
    /// resolver's too, which it starts with).
    pub(super) guesser: std::cell::RefCell<suggest::Guesser>,
    /// See `names::Resolution::hidden_items`.
    pub(super) hidden_items: std::collections::HashSet<Span>,
    /// The traits the module names by its imports (`import m.{ T }`),
    /// and the modules it imports: their traits it sees too.
    pub(super) seen_traits: std::collections::HashSet<crate::defs::DefId>,
    pub(super) seen_modules: std::collections::HashSet<crate::defs::ModuleId>,
    /// The builtin modules the module imports, by any import: `import
    /// json`, `import json as j`, `import json.{ stringify }`. Their
    /// traits it sees (`json.Encode`), as it sees a `pub` trait of a
    /// module it imports anything of.
    pub(super) builtin_imports: std::collections::HashSet<crate::defs::ModuleId>,
    /// The modules the module checked imports, and theirs, and so on:
    /// the modules that are initialised before it, found when asked for.
    /// `None` for a REPL cell, which follows every earlier cell and what
    /// those imported.
    pub(super) reach: Option<Reach>,
    /// For a REPL cell, the cells of its session: for where an impl may
    /// be written they count as one module.
    pub(super) cells: std::sync::Arc<std::collections::HashSet<crate::defs::ModuleId>>,
    /// The session's definitions, which the resolver's `Res` slots
    /// name. `None` for a checker that has no program (the builtins).
    pub(super) defs: Option<std::sync::Arc<crate::defs::DefTable>>,
    /// The calls that stand as statements and whose type is still
    /// unknown (see `unused`), by the level of the variable each is:
    /// the scope that decides it.
    pub(super) statement_calls: Vec<Vec<unused::StatementCall>>,
    /// The types of statements left unknown because they are a trait
    /// argument a use waits for: a statement's `()` decides none.
    pub(super) statement_trait_args: std::collections::HashSet<TyVar>,
    /// The trait arguments a use was reported for leaving undecided:
    /// the type of a top-level `let` they are in is not reported again.
    pub(super) reported_trait_args: std::collections::HashSet<TyVar>,
    /// The functions and closures whose body is being checked,
    /// outermost first, each with its parameters' types.
    pub(super) fn_frames: Vec<unused::FnFrame>,
    /// What the next function or closure to be checked is the value of:
    /// the top-level definition, or the `let` of a block, that names it.
    pub(super) frame_owner: Option<unused::FrameOwner>,
    /// The statements whose type is being fixed to `()`, while what
    /// their scope owes is checked again (`recheck_fixed`).
    pub(super) fixed_statements: Vec<Span>,
    /// The parameters of the closures a body binds with `let` whose
    /// function type returns `()` because the closure calls them as a
    /// statement: by the `let`'s name, the parameter's index and the
    /// statement. (Those of a top-level definition are the session's:
    /// `Tables::statement_units`.)
    pub(super) local_statement_units: HashMap<Symbol, Vec<(usize, Span)>>,
    /// The module checked.
    pub(super) module: crate::defs::ModuleId,
    /// The variables of the uses of another module's definitions, each
    /// with that module: an opaque type of it may be decoded for such a
    /// variable, which the module's own code decodes.
    pub(super) use_owners: HashMap<TyVar, crate::defs::ModuleId>,
    /// The predicates, by their evidence, that a use of another module's
    /// definition owes for a variable of it (see `use_owners`), each with
    /// that module.
    pub(super) owed_for: HashMap<evidence::EvRef, crate::defs::ModuleId>,
    /// The module of the predicate being entered, for `owed_for`.
    pub(super) owing: Option<crate::defs::ModuleId>,
    /// With `owing`: the modules of the definitions further down the
    /// route of the predicate being entered (`owed_also`).
    pub(super) owing_also: Vec<crate::defs::ModuleId>,
    /// With `instantiating`: the modules whose definitions the bound
    /// being instantiated hands its type on to, on every route
    /// (`TypeTables::def_owners`).
    pub(super) instantiating_also: Vec<crate::defs::ModuleId>,
    /// With `owed_for`: the further modules on the route of a predicate,
    /// any of which decodes or encodes its own opaque types there.
    pub(super) owed_also: HashMap<evidence::EvRef, Vec<crate::defs::ModuleId>>,
    /// The module of the definition whose type is being instantiated
    /// for a use, while it is: its bounds are that module's.
    pub(super) instantiating: Option<crate::defs::ModuleId>,
    /// The module each predicate of the scheme generalised last owes
    /// for, by its index, if another module's definition owes it.
    pub(super) generalized_owners: Vec<Option<crate::defs::ModuleId>>,
    /// The schemes of the module's `let`s and functions that hold what
    /// uses of another module's definitions owe (`let g = mail.name_any`,
    /// `fn wrap(r) { mail.name_any(r) }`), by their first variable: the
    /// module of each predicate, by its index. A use of the `let` or the
    /// function is that module's, as a use of the definition is.
    pub(super) let_owners: HashMap<TyVar, Vec<Option<crate::defs::ModuleId>>>,
    /// Its name, for diagnostics.
    pub(super) module_name: Symbol,
    /// The types the module's own declarations declare, by name: what a
    /// declaration (which has no resolution of its own) and a name the
    /// checker writes itself refer to.
    pub(super) own_types: HashMap<Symbol, TypeRef>,
    /// The traits the module's own declarations declare, by name.
    pub(super) own_traits: HashMap<Symbol, TraitKey>,
    /// The path each module this one imports anything of is imported
    /// by here (`dep` for a dependency's root module, whatever the
    /// module calls itself), for a help that says which import to add.
    pub(super) import_paths: HashMap<crate::defs::ModuleId, Symbol>,
    /// The library module of each dependency of the module's package the
    /// session has, by its key (`ModuleContext::dependencies`).
    pub(super) dependency_keys: HashMap<crate::defs::ModuleId, Symbol>,
    /// The keys the packages the module's package depends on give their
    /// dependencies, the nearest first (`ModuleContext::farther_dependencies`).
    pub(super) farther_keys: Vec<FartherKey>,
    /// The module's text (`ModuleContext::text`), for a help that
    /// writes code as the file wrote it.
    pub(super) source_text: Option<std::sync::Arc<str>>,
    /// The start of each line of `source_text`, taken on first use: a
    /// warning that names a place by its line and column looks it up.
    pub(super) source_lines: std::cell::OnceCell<Vec<usize>>,
    /// The module's type declarations that are rejected (a reserved or
    /// builtin type's name): a use of one, or of a variant of one, is
    /// already reported, so it is an error type, silently.
    pub(super) rejected_types: std::collections::HashSet<TypeRef>,
    /// The traits refused at their declaration (`trait Int`, `trait Some`,
    /// a trait named like a variant of the module) that the module
    /// declares or imports (the resolver's `refused_traits`): an impl of
    /// one, or a call of one of its methods through its name
    /// (`Tables::refused_trait_methods`), is already reported.
    pub(super) refused_traits: std::collections::HashSet<Symbol>,
    /// Of those, the ones imported by item, with the module each was
    /// imported from (`names::ModuleScope::refused_imports`).
    pub(super) refused_imports: HashMap<Symbol, crate::defs::ModuleId>,
    /// The variants the module names bare, by name, each with its enum
    /// (`names::bare_variants`).
    pub(super) bare_variants: HashMap<Symbol, crate::defs::TypeId>,
    /// The traits of the module's rejected impls for every type
    /// (`trait T for a`): a type that lacks one is not reported again.
    pub(super) blanket_traits: std::collections::HashSet<TraitKey>,
    /// The traits and types this module wrote a duplicate impl of, or an
    /// impl whose trait arguments name an unknown type: its error is the
    /// one, and a use of the trait for the type says no more (whichever
    /// impl it meant).
    pub(super) duplicated_impls: std::collections::HashSet<(TraitKey, TypeRef)>,
    /// The impls of the module refused at their header, as written
    /// (`Program::refused_impls`), and (`refuse_impls`) by the trait and
    /// the type each would be for: a use of the trait for such a type is
    /// no error of its own.
    pub(super) refused_written: Vec<RefusedImpl>,
    pub(super) refused_impls: HashMap<(TraitKey, TypeRef), Vec<(Vec<Type>, Type)>>,
    /// The asks of the headers of impls of traits found by the value
    /// going on, each by the place of its use and the type it asks at
    /// (`verify_impl`): not made again inside themselves.
    pub(super) headers_asking: Vec<(ImplKey, Span, Type)>,
    /// The trait arguments each impl of the module writes, with the
    /// names of their type variables, for a message that names them.
    pub(super) impl_written: HashMap<ImplKey, declare_traits::WrittenImpl>,
    /// The impls of each trait for each type a use was matched against,
    /// as the matching reads them (`solve::ImplIndex`), kept for the
    /// module's other uses (`impls_fitting`).
    pub(super) impl_index:
        std::cell::RefCell<HashMap<(TraitKey, TypeRef), std::rc::Rc<solve::ImplIndex>>>,
    /// The impls of each trait for each type that a new impl of the
    /// module was compared with, by where the comparison starts
    /// (`declare_traits::MetIndex`).
    pub(super) impl_met_index: HashMap<(TraitKey, TypeRef), declare_traits::MetIndex>,
    /// Whether the module is a REPL cell: its `let`s are offered to the
    /// next cell, which may fix what is unknown of their types.
    pub(super) is_cell: bool,
    /// For a REPL input: what its own code would run with a dictionary
    /// no type decides (`Program::run_refusals`).
    pub(super) run_refusals: Vec<Diagnostic>,
    /// The types the module names by their names: in a REPL cell its
    /// own and those of the earlier cells not declared again since,
    /// which a message writes by their names.
    pub(super) named_types: std::collections::HashSet<crate::defs::DefId>,
    /// Whether the program is a host module's signatures: its
    /// functions have no bodies to check.
    pub(super) signatures_only: bool,
    /// Whether the declarations read are rows of the builtin registry.
    /// A row's text may say what a program's cannot: the type `Never`
    /// anywhere, and a result of a type no parameter fixes
    /// (`channel.new(capacity: Int) -> Channel(a)`).
    pub(super) registry_rows: bool,
    /// Whether the annotation being resolved is a function's return
    /// type that is `Never`, the one place a program may write it.
    pub(super) never_return: bool,
    /// What the checks of a session share; see [`Tables`]. Moved in
    /// for one module's check and out again after it.
    pub(super) tables: Tables,
    /// The evidence of the trait predicates the module's uses owe.
    pub(super) ev: evidence::Ledger,
}

impl TypeChecker {
    /// Refuse `count` past the limit `(what, max)` at `span`, with the
    /// wording of every compile limit.
    pub(super) fn refuse_past_limit(
        &mut self,
        count: usize,
        limit: (&'static str, usize),
        span: Span,
    ) {
        names::refuse_past_limit(count, limit, span, &mut self.errors);
    }
}

impl TypeChecker {
    pub(crate) fn new() -> Self {
        TypeChecker {
            leaf_low: usize::MAX,
            module_name: intern("main"),
            ..Default::default()
        }
    }

    /// The trait the module's own declaration `name` declares; a
    /// builtin trait's declaration (the builtin environment) declares
    /// the builtin trait.
    pub(super) fn own_trait(&self, name: Symbol) -> TraitKey {
        if let Some(t) = self.own_traits.get(&name) {
            return *t;
        }
        let id = crate::defs::builtin_trait_id(&resolve(name))
            .unwrap_or_else(|| panic!("the module declares a trait '{name}'"));
        TraitKey { id, name }
    }

    /// The type the module's own declaration `name` declares.
    pub(super) fn own_type(&self, name: Symbol) -> TypeRef {
        *self
            .own_types
            .get(&name)
            .unwrap_or_else(|| panic!("the module declares a type '{name}'"))
    }

    /// Enter the types the module's declarations declare, from the
    /// definitions the resolver entered for them.
    fn enter_own_types(&mut self) {
        let Some(defs) = &self.defs else {
            return;
        };
        let mut types = HashMap::new();
        let mut traits = HashMap::new();
        for id in defs.of_module(self.module) {
            let def = defs.get(*id);
            let name = def.name;
            match def.kind {
                crate::defs::DefKind::Type(ty) => {
                    types.insert(name, TypeRef { id: ty, name });
                }
                crate::defs::DefKind::TypeAlias => {
                    types.insert(
                        name,
                        TypeRef {
                            id: crate::defs::TypeId(*id),
                            name,
                        },
                    );
                }
                crate::defs::DefKind::Trait(t) => {
                    traits.insert(name, TraitKey { id: t, name });
                }
                _ => {}
            }
        }
        self.own_types = types;
        self.own_traits = traits;
    }

    /// Report each private record, enum or trait of the module that a
    /// public declaration names, so that an importer could use the
    /// declaration but never name what it uses: what a `pub fn` writes
    /// (parameter and return types, where-bounds) and the inferred parts
    /// of its scheme, a `pub let`'s type, a `pub type`'s fields, variants
    /// and alias target (not a `pub opaque type`'s, whose contents nothing
    /// outside sees), a `pub trait`'s supertraits, bounds and method
    /// signatures with their where-bounds. A name written is reported
    /// where it is written, a type inferred at the declaration's name.
    fn report_private_in_public(&mut self, program: &Program, env: &TypeEnv) {
        use crate::defs::{DefKind, Res, Vis};
        let Some(defs) = self.defs.clone() else {
            return;
        };
        let module = self.module;
        // (A type alias is transparent: a private one stands for a type
        // the importer can name.)
        let private = |id: crate::defs::DefId| {
            let def = defs.get(id);
            (def.module == module && def.vis == Vis::Private && def.kind != DefKind::TypeAlias)
                .then_some(def)
        };
        fn names(te: &TypeExpr, out: &mut Vec<(Option<Res>, Span)>) {
            match &te.kind {
                TypeExprKind::Named { name_span, .. } => out.push((te.res, *name_span)),
                TypeExprKind::Generic {
                    name_span, args, ..
                } => {
                    out.push((te.res, *name_span));
                    args.iter().for_each(|a| names(a, out));
                }
                TypeExprKind::Tuple(elems) => elems.iter().for_each(|e| names(e, out)),
                TypeExprKind::Function(params, ret) => {
                    params.iter().for_each(|p| names(p, out));
                    names(ret, out);
                }
                TypeExprKind::SelfType => {}
            }
        }
        fn signature(f: &FnDecl, out: &mut Vec<(Option<Res>, Span)>) {
            for te in (f.params.iter().filter_map(|p| p.ty.as_ref())).chain(&f.return_type) {
                names(te, out);
            }
            bounds(&f.where_clauses, out);
        }
        fn bounds(clauses: &[WhereClause], out: &mut Vec<(Option<Res>, Span)>) {
            for wc in clauses {
                out.push((wc.trait_res, wc.trait_name_span));
                wc.trait_args.iter().for_each(|a| names(a, out));
            }
        }
        // (Each impl by its place, looked up once per impl.)
        let impl_at: HashMap<Span, ImplKey> = (self.tables.trait_impl_spans.iter())
            .map(|(key, at)| (*at, *key))
            .collect();
        for decl in &program.decls {
            // What the declaration writes, the types of it to look into,
            // and the declaration as a message names it.
            let mut written: Vec<(Option<Res>, Span)> = Vec::new();
            let mut types: Vec<Type> = Vec::new();
            let (kind, name, name_span) = match decl {
                Decl::Fn(f) if f.is_pub => {
                    signature(f, &mut written);
                    types.extend(env.lookup(f.name).map(|scheme| scheme.ty.clone()));
                    ("fn", f.name, f.name_span)
                }
                Decl::Let { is_pub: true, .. } => {
                    for (name, span, _) in crate::parser::top_level_binders(decl) {
                        if let Some(scheme) = env.lookup(name) {
                            let types = [scheme.ty.clone()];
                            self.report_private_parts(&private, &[], &types, ("let", name, span));
                        }
                    }
                    continue;
                }
                Decl::Type(td) if td.is_pub && !td.is_opaque => {
                    match &td.body {
                        TypeBody::Enum(variants) => (variants.iter())
                            .flat_map(|v| &v.fields)
                            .for_each(|t| names(t, &mut written)),
                        TypeBody::Record(fields) => {
                            fields.iter().for_each(|f| names(&f.ty, &mut written))
                        }
                        TypeBody::Alias(target) => names(target, &mut written),
                    }
                    ("type", td.name, td.name_span)
                }
                Decl::Trait(t) if t.is_pub => {
                    for sup in &t.supertraits {
                        written.push((sup.res, sup.span));
                        sup.args.iter().for_each(|a| names(a, &mut written));
                    }
                    bounds(&t.param_where_clauses, &mut written);
                    t.methods.iter().for_each(|m| signature(m, &mut written));
                    let key = self.own_trait(t.name);
                    if let Some(info) = self.tables.traits.get(&key) {
                        types.extend(info.methods.iter().map(|(_, ty)| ty.clone()));
                    }
                    ("trait", t.name, t.name_span)
                }
                // An impl of a public trait for a public type is public:
                // what its header asks an importer owes.
                Decl::TraitImpl(ti) => {
                    let public = |res: Option<Res>| match res {
                        Some(Res::Def(id)) => private(id).is_none(),
                        _ => false,
                    };
                    // (The impl and what an alias it names stands for: `K(HA)`
                    // of `type HA = Hidden`; an impl for a private type
                    // through an alias is not public.)
                    let key = impl_at.get(&ti.span).copied();
                    let self_type = key.and_then(|key| self.tables.impl_self_types.get(&key));
                    let head = self_type.and_then(|ty| self.type_name_for_impl(ty));
                    if !public(ti.trait_res)
                        || !public(ti.target_res)
                        || head.is_some_and(|head| private(head.id.0).is_some())
                    {
                        continue;
                    }
                    // (A private type in its header too: `K(Hidden)`.)
                    (ti.trait_args.iter().chain(&ti.target_type_args))
                        .for_each(|a| names(a, &mut written));
                    bounds(&ti.where_clauses, &mut written);
                    if let Some(key) = key {
                        types.extend(self_type.cloned());
                        let args = self.tables.impl_trait_args.get(&key).into_iter().flatten();
                        types.extend(args.cloned());
                        for pred in self.tables.impl_preds.get(&key).into_iter().flatten() {
                            if let crate::types::Pred::Trait { args, .. } = pred {
                                types.extend(args.iter().cloned());
                            }
                        }
                    }
                    let header = format!(
                        "{} for {}",
                        Qualifier::written(ti.trait_module, ti.trait_name),
                        declare_traits::impl_target_written(ti)
                    );
                    ("impl", intern(&header), ti.header_span)
                }
                _ => continue,
            };
            self.report_private_parts(&private, &written, &types, (kind, name, name_span));
        }
    }

    /// `report_private_in_public` of one declaration (its kind, name and
    /// the place of its name): each private definition (`private`) it
    /// names, once, where it is `written` or else at its name for one of
    /// its `types`.
    fn report_private_parts<'d>(
        &mut self,
        private: &dyn Fn(crate::defs::DefId) -> Option<&'d crate::defs::Def>,
        written: &[(Option<crate::defs::Res>, Span)],
        types: &[Type],
        (kind, name, name_span): (&str, Symbol, Span),
    ) {
        let mut found: Vec<(crate::defs::DefId, Span)> = (written.iter())
            .filter_map(|(res, span)| match res {
                Some(crate::defs::Res::Def(id)) => Some((*id, *span)),
                _ => None,
            })
            .collect();
        for ty in types {
            let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
            let mut refs = Vec::new();
            ty.collect_refs(&mut refs);
            found.extend(refs.into_iter().map(|r| (r.id.0, name_span)));
        }
        let mut seen = std::collections::HashSet::new();
        for (id, span) in found {
            let Some(def) = private(id).filter(|_| seen.insert(id)) else {
                continue;
            };
            let what = match def.kind {
                crate::defs::DefKind::Trait(_) => "trait",
                _ => "type",
            };
            self.errors.push(
                Diagnostic::error(
                    Code::PrivateItem,
                    span,
                    format!("private {what} '{}' in public {kind} '{name}'", def.name),
                )
                .with_label(
                    def.span,
                    format!("'{}' is declared without `pub`", def.name),
                )
                .with_help(match kind {
                    // (An impl is public by its trait and its type.)
                    "impl" => format!("mark `{}` `pub`", def.name),
                    _ => format!("mark `{}` `pub`, or drop the `pub` of '{name}'", def.name),
                }),
            );
        }
    }

    /// A REPL cell takes up what the earlier cells left waiting for a
    /// type still unknown: if the cell decides the type, their checks are
    /// its to pass. (They stay the earlier cells' in the session's
    /// tables: a cell that is refused is forgotten, and the next one takes
    /// them up again.) A check in the body of a definition nothing can
    /// run any more is not taken up: the cell or an earlier one has
    /// defined its name again, and neither a definition still in reach nor
    /// code that ran (`CellDecl::ran`) refers to it: that code may have
    /// sent it to a task or kept it in a channel. What refers to a
    /// function by its name runs the newest: code that ran may be in the one
    /// that was the newest then, and in each one since.
    fn take_up_waiting(&mut self, program: &Program, earlier: &[(Symbol, crate::defs::DefId)]) {
        // No earlier cell left a check waiting (a session's usual
        // state): nothing to take up, and no walk over the declarations
        // of every earlier cell, so that an entry's check does not cost
        // more the more entries came before it.
        if (self.tables.waiting.iter())
            .all(|(module, w)| *module == self.module || w.wanted.is_empty())
        {
            self.taken_up = self.waiting_files();
            return;
        }
        #[cfg(all(test, feature = "repl"))]
        CELL_WALK_STEPS.with(|steps| {
            let walked = self
                .tables
                .waiting
                .values()
                .map(|w| w.decls.len())
                .sum::<usize>();
            steps.set(steps.get() + walked);
        });
        // What is in reach: the names this cell leaves as they were,
        // what the cell itself refers to, and what those refer to.
        let own = self.cell_decls(program);
        let redefined: Vec<Symbol> = program
            .decls
            .iter()
            .filter(|decl| matches!(decl, Decl::Fn(_) | Decl::Let { .. }))
            .flat_map(crate::parser::top_level_binders)
            .map(|(name, _, _)| name)
            .collect();
        let named = (earlier.iter())
            .filter(|(name, _)| !redefined.contains(name))
            .map(|(_, id)| *id);
        let before = (self.tables.waiting.iter()).filter(|(module, _)| **module != self.module);
        let cells = CellDecls::new(
            (before.clone())
                .flat_map(|(module, cell)| cell.decls.iter().map(|decl| (*module, decl)))
                .chain(own.iter().map(|decl| (self.module, decl)))
                .collect(),
        );
        let mut live = std::collections::HashSet::new();
        for (module, cell) in before.clone() {
            for decl in cell.decls.iter().filter(|decl| decl.ran) {
                cells.reach(&mut live, decl.refers.iter().copied(), *module);
            }
        }
        let refers = own.iter().flat_map(|decl| decl.refers.iter().copied());
        cells.reach(&mut live, named.chain(refers), self.module);
        for (_, waiting) in before {
            let waits = |span: &Span| {
                (waiting.decls.iter())
                    .filter(|decl| decl.span.contains(span))
                    .all(|decl| decl.ran || decl.defs.iter().any(|id| live.contains(id)))
            };
            self.wanted.extend(
                waiting
                    .wanted
                    .iter()
                    .filter(|w| waits(&w.origin.span))
                    .cloned(),
            );
        }
        self.taken_up = self.waiting_files();
    }

    /// The functions and `let`s of the cell `program`, each with what it
    /// defines and what its body refers to.
    fn cell_decls(&self, program: &Program) -> Vec<CellDecl> {
        let Some(defs) = &self.defs else {
            return Vec::new();
        };
        let mut decls = Vec::new();
        for decl in &program.decls {
            let (span, body, function, ran) = match decl {
                Decl::Fn(f) => {
                    let statements = crate::program::is_cell_name(&resolve(f.name));
                    (f.span, &f.body, Some(f.name), statements)
                }
                Decl::Let { span, value, .. } => {
                    let plain = value.is_syntactic_value(Some(defs), &mut |_| {});
                    (*span, value, None, !plain)
                }
                _ => continue,
            };
            let names: Vec<Symbol> = crate::parser::top_level_binders(decl)
                .into_iter()
                .map(|(name, _, _)| name)
                .collect();
            let own: Vec<crate::defs::DefId> = defs
                .of_module(self.module)
                .iter()
                .copied()
                .filter(|id| names.contains(&defs.get(*id).name))
                .collect();
            let mut refers = Vec::new();
            order::references_in_expr(body, &mut |mention| {
                if let Some(crate::defs::Res::Def(id)) = mention.res
                    && !refers.contains(&id)
                {
                    refers.push(id);
                }
            });
            decls.push(CellDecl {
                span: Span {
                    file: span.file,
                    start: span.start.min(body.span.start),
                    end: span.end.max(body.span.end),
                },
                function,
                defs: own,
                refers,
                ran,
            });
        }
        decls
    }

    /// Leave what this cell's own checks still wait for to the cells
    /// after it.
    fn leave_waiting(&mut self, program: &Program) {
        let earlier = std::mem::take(&mut self.taken_up);
        let own = |span: &Span| !earlier.contains(&span.file);
        let wanted: Vec<_> = std::mem::take(&mut self.wanted)
            .into_iter()
            .filter(|w| !w.solved && own(&w.origin.span))
            .collect();
        let mut waits = Vec::new();
        for w in wanted {
            match self.runs_now_undecided(&w) {
                Some(error) => self.run_refusals.push(error),
                None => waits.push(w),
            }
        }
        let waiting = Waiting {
            decls: self.cell_decls(program),
            wanted: waits,
        };
        self.tables.waiting.insert(self.module, waiting);
    }

    /// The refusal of a check the cell would leave waiting that its own
    /// code needs now: a trait passed with a dictionary, owed on a type
    /// nothing has decided, by code outside every function and closure
    /// of the cell (`list.sum([])`, `let z = s([])`). That code runs when
    /// the cell does, before any later cell can decide the type, so it is
    /// refused as in a file. (In a function or closure it waits: a later
    /// cell may decide the type before the code runs.)
    fn runs_now_undecided(&self, w: &Wanted) -> Option<Diagnostic> {
        let Goal::Pred(Pred::Trait {
            tr, args, subject, ..
        }) = &w.goal
        else {
            return None;
        };
        let span = w.origin.span;
        if w.in_scheme
            || !evidence::has_dictionary(*tr)
            || !matches!(self.apply(subject), Type::Var(_))
            || self.fn_spans.iter().any(|site| site.span.contains(&span))
            || self.closure_spans.iter().any(|(at, _)| at.contains(&span))
        {
            return None;
        }
        let bound = self.show_bound(*tr, args);
        let what = match w.origin.callee {
            Some(callee) => format!("this use of '{callee}'"),
            None => "this".to_string(),
        };
        Some(
            Diagnostic::error(
                Code::AmbiguousType,
                span,
                format!("cannot infer the type {what} needs to implement trait '{bound}'"),
            )
            .with_help("annotate the value it is given"),
        )
    }

    /// A check an earlier cell left waiting that this cell fails is this
    /// cell's error: it is reported at the cell, which is the input
    /// dropped, with the earlier cell's check as a label.
    fn report_at_cell(&mut self, program: &Program) {
        // (The cell's first declarations are the session's: the imports
        // of what the earlier cells bind.)
        let Some(at) =
            program.decls.iter().map(Decl::span).rfind(|span| {
                span.file != Span::BUILTIN.file && !self.taken_up.contains(&span.file)
            })
        else {
            return;
        };
        for error in &mut self.errors {
            if error.span.file == at.file || !self.taken_up.contains(&error.span.file) {
                continue;
            }
            let earlier = std::mem::replace(&mut error.span, at);
            let check = std::mem::take(&mut error.message);
            error.message =
                format!("this input gives a value a type an earlier input does not allow: {check}");
            error.labels.insert(0, (earlier, check));
            error
                .notes
                .push("this input is dropped; the earlier one stands".to_string());
        }
    }

    /// The files of what is waiting: each REPL cell is a file of its own.
    fn waiting_files(&self) -> std::collections::HashSet<crate::source::FileId> {
        self.wanted.iter().map(|w| w.origin.span.file).collect()
    }

    /// Report each top-level `let` whose type the module's check leaves
    /// partly unknown (`let ch = channel.new(1)` when nothing in the
    /// module sends on it). A module's check is where its types are
    /// decided: an importer would fix the rest of a `pub let`, and two
    /// importers could fix it two ways; a private one is reached through
    /// the module's public functions just the same. The declaration is
    /// where it is reported. A REPL cell is exempt: the next cell may
    /// decide it. But not of a closure whose decode its later use
    /// decides (`decided_by_use`): its code is made with the cell, which
    /// decodes the type it has then.
    fn report_unknown_let_types(&mut self, program: &Program, env: &TypeEnv) {
        for decl in &program.decls {
            let Decl::Let { is_pub, span, .. } = decl else {
                continue;
            };
            if self.is_cell && !self.decided_by_use.contains(span) {
                continue;
            }
            let decided_by_use = self.decided_by_use.contains(span);
            let let_span = *span;
            // (A `let` that needs its own value is reported for that:
            // its type is unknown because of it.)
            if self.let_rings.contains(span) {
                continue;
            }
            // (A REPL entry's `let`s are public to the next entries.)
            let (what, keyword, why) = match is_pub {
                _ if self.is_cell => ("top-level let", "let", "nothing in the entry decides it"),
                true => (
                    "public let",
                    "pub let",
                    "a module that imports it cannot decide it",
                ),
                false => ("top-level let", "let", "nothing in the module decides it"),
            };
            for (name, span, _) in crate::parser::top_level_binders(decl) {
                let Some(scheme) = env.lookup(name).cloned() else {
                    continue;
                };
                let ty = self.apply(&scheme.ty);
                if free_vars_in(&ty).iter().all(|v| scheme.vars.contains(v)) {
                    continue;
                }
                // (A trait argument nothing decides, or a variable an
                // annotation variable would escape into: that error says
                // it.)
                if (free_vars_in(&ty).iter())
                    .any(|v| self.reported_trait_args.contains(v) || self.escaped_vars.contains(v))
                {
                    continue;
                }
                self.errors.push(
                    Diagnostic::error(
                        Code::AmbiguousType,
                        span,
                        format!(
                            "the type of {what} '{name}' is not fully known here: {}",
                            self.show_type(&ty)
                        ),
                    )
                    .with_help(format!(
                        "annotate it, e.g. `{keyword} {name}: <type> = ...`: {why}"
                    )),
                );
                // (A closure's decode nothing decides is this one fault:
                // what its body's decode reported is said by it.)
                if decided_by_use {
                    let reported = self.errors.len() - 1;
                    let mut index = 0;
                    self.errors.retain(|e| {
                        let inside = e.span.file == let_span.file
                            && let_span.start <= e.span.start
                            && e.span.end <= let_span.end;
                        let keep = index >= reported
                            || !(inside
                                && matches!(e.code, Code::AmbiguousType | Code::InvalidMethodCall));
                        index += 1;
                        keep
                    });
                }
            }
        }
    }

    // ── Check a full program ────────────────────────────────────────

    /// Check `program` in `env`, the module's top-level scope over the
    /// builtin one, and return that scope. What the module imports is
    /// in the session's tables, under each definition's id: the
    /// resolver wrote on each name what it names.
    pub(super) fn check_program_in(&mut self, program: &mut Program, mut env: TypeEnv) -> TypeEnv {
        self.enter_own_types();
        // (Each import's path by the module it names: by the module's
        // binding, or by the definitions of its items.)
        for decl in &program.decls {
            let Decl::Import(target, _) = decl else {
                continue;
            };
            let (path, bound): (Symbol, Vec<Symbol>) = match target {
                crate::ast::ImportTarget::Module(module) => (*module, vec![*module]),
                crate::ast::ImportTarget::Alias(module, alias, _) => (*module, vec![*alias]),
                crate::ast::ImportTarget::Items(module, items) => {
                    (*module, items.iter().map(|(item, _)| *item).collect())
                }
            };
            let of_module = (self.module_spelled.iter())
                .filter(|(_, binding)| bound.contains(binding))
                .map(|(id, _)| *id);
            let of_items = (self.spelled.iter())
                .filter(|(_, binding)| bound.contains(binding))
                .filter_map(|(id, _)| self.def(*id).map(|def| def.module));
            for module in of_module.chain(of_items).collect::<Vec<_>>() {
                self.import_paths.entry(module).or_insert(path);
            }
        }

        // First pass: pre-register every type name with a placeholder
        // body. This makes recursive type references (e.g.
        // `type Expr { Add(Expr, Expr), ... }`) resolve during variant /
        // field type resolution — without this, the unknown-type
        // check would reject the self-reference
        // because `self.tables.enums` / `self.tables.records` don't contain the name
        // until after the body is processed. The real registration loop
        // below overwrites the placeholders.
        for decl in &program.decls {
            if let Decl::Type(td) = decl {
                let ty = self.own_type(td.name);
                // A declaration `register_type_decl` rejects declares
                // nothing: what names it or its variants is not checked.
                if rejected_type_name(&resolve(td.name)) {
                    self.rejected_types.insert(ty);
                    continue;
                }
                match &td.body {
                    TypeBody::Enum(_) => {
                        self.tables.enums.entry(ty).or_insert_with(|| EnumInfo {
                            variants: Vec::new(),
                            params: td.params.clone(),
                            param_var_ids: Vec::new(),
                        });
                    }
                    TypeBody::Record(_) => {
                        self.tables.records.entry(ty).or_default();
                        // A generic record's arity is the length of its
                        // parameter vars: placeholders, so a field naming
                        // the record (`kids: List(Tree(a))`) or another
                        // generic record of the module resolves.
                        if !td.params.is_empty() {
                            let vars = td.params.iter().map(|_| self.fresh_tv().1).collect();
                            self.tables.record_param_var_ids.insert(ty, vars);
                        }
                    }
                    TypeBody::Alias(_) => {
                        // Phase D: alias names are pre-registered into
                        // the local fast-path set so a forward reference
                        // (`type A = B; type B = ...`) doesn't trip the
                        // unknown-type guard in `resolve_type_expr_inner`
                        // when the second pass resolves the first
                        // alias's target. The arity is also recorded here
                        // (final value won't change between this pass and
                        // the real registration).
                        self.tables.type_aliases.insert(ty);
                        self.tables.type_alias_arity.insert(ty, td.params.len());
                    }
                }
            }
        }
        // First pass: register all type declarations
        for decl in &program.decls {
            if let Decl::Type(td) = decl {
                self.register_type_decl(td, &mut env);
            }
        }
        // A record's fields and an enum's variants are read from the
        // tables wherever a value of the type is used (and a variant's
        // constructor from its scheme): with every alias of the module
        // declared, an alias a field's type names (declared before or
        // after the type) is written out. An alias is judged again first:
        // one it names may be declared after it.
        for decl in &program.decls {
            if let Decl::Type(td) = decl
                && let TypeBody::Alias(target) = &td.body
            {
                self.judge_alias_size(self.own_type(td.name), target.span);
            }
        }
        for decl in &program.decls {
            let Decl::Type(td) = decl else { continue };
            let ty = self.own_type(td.name);
            match &td.body {
                TypeBody::Record(written) => {
                    if let Some(info) = self.tables.records.get(&ty).cloned() {
                        let fields = (info.fields.iter())
                            .map(|(n, t)| {
                                let at = written.iter().find(|f| f.name == *n);
                                (*n, self.expanded(t, at.map_or(td.span, |f| f.ty.span)))
                            })
                            .collect();
                        if let Some(info) = self.tables.records.get_mut(&ty) {
                            info.fields = fields;
                        }
                    }
                }
                TypeBody::Enum(written) => {
                    if let Some(info) = self.tables.enums.get(&ty).cloned() {
                        let variants = (info.variants.iter())
                            .map(|v| {
                                let at = written.iter().find(|w| w.name == v.name);
                                VariantInfo {
                                    name: v.name,
                                    field_types: (v.field_types.iter().enumerate())
                                        .map(|(i, t)| {
                                            let field = at.and_then(|w| w.fields.get(i));
                                            self.expanded(t, field.map_or(td.span, |f| f.span))
                                        })
                                        .collect(),
                                }
                            })
                            .collect();
                        if let Some(info) = self.tables.enums.get_mut(&ty) {
                            info.variants = variants;
                        }
                    }
                    for id in self.variant_resolutions(ty).values() {
                        let crate::defs::Res::Def(id) = id else {
                            continue;
                        };
                        if let Some(scheme) = self.tables.schemes.get(id).cloned() {
                            let ty = crate::types::canonical::canonicalize(
                                &self.tables.resolver,
                                &scheme.ty,
                            );
                            self.tables.schemes.insert(*id, Scheme { ty, ..scheme });
                        }
                    }
                }
                TypeBody::Alias(_) => {}
            }
        }

        // The declarations and the bodies are checked one level deep:
        // what a signature leaves out and what a body leaves unknown are
        // variables of that level, generalised when the definitions that
        // share them are done.
        self.enter_level();

        // Second pass: the trait declarations, before any impl of them,
        // each of its kind.
        self.settle_trait_kinds(&program.decls);
        for decl in &program.decls {
            if let Decl::Trait(t) = decl {
                self.register_trait_decl_user(t);
            }
        }
        self.refuse_supertrait_cycles(&program.decls);
        self.refuse_impls();
        // Each supertrait is given as many arguments as it has
        // parameters: checked where it is written, once every trait of
        // the module is declared.
        for decl in &program.decls {
            if let Decl::Trait(t) = decl {
                self.check_trait_arity(t);
            }
        }

        // 2b: which of the module's types have the structural traits.
        // Hand-written impls of the sealed traits are rejected first.
        self.reject_sealed_trait_impls(&mut program.decls);
        self.settle_structural_traits(&program.decls);

        // 2c: the signatures of the functions and of the impls' methods.
        let mut sigs: Vec<Option<FnSig>> = Vec::with_capacity(program.decls.len());
        for decl in &program.decls {
            sigs.push(match decl {
                Decl::Fn(f) => Some(self.register_fn_decl(f, &mut env)),
                Decl::TraitImpl(ti) => {
                    self.register_trait_impl(ti);
                    None
                }
                _ => None,
            });
        }
        // Validate trait implementations against their declarations
        self.validate_trait_impls();

        // Third pass: the functions and the top-level `let`s, in the
        // order they refer to each other, callees first. Each group that
        // refers to itself is inferred together and then generalised.
        for component in self.definition_order(&program.decls, &sigs) {
            self.check_component(&mut program.decls, &sigs, &component, &mut env);
        }

        // Fourth pass: the bodies of the impls' methods and of the
        // traits' default methods. Their signatures are complete, so
        // nothing above waited for them.
        self.check_decl_bodies(&mut program.decls, &mut env);
        self.exit_level();

        // A statement leaves no value unused.
        let fixed = self.fix_statement_calls(true);
        self.recheck_fixed(&fixed, |checker| checker.solve_wanted(0));
        self.check_unused_values(program);

        // Detect unresolved type variables on let-binding values where
        // the user did not provide a type annotation.
        self.check_unresolved_let_types(program);

        // After all passes, resolve any remaining type variables in annotations
        self.refuse_unheld_full_types(&env);
        self.keep_decoder_uses(program);
        self.resolve_all_types(program);
        self.write_held_types(program);
        self.write_evidence(program, &env);

        // The order the top-level `let`s are initialised in: what each
        // call means is known now.
        self.let_order = self.init_order(&program.decls, &env);

        // (A type too large that a pass after the declarations' checks
        // met, of no expression: said of the program, unless one was.)
        self.too_large_told = self.too_large_any;
        self.report_too_large(program.decls.first().map_or_else(Span::default, Decl::span));
        self.drop_repeated_errors();
        env
    }

    /// Check one group of top-level definitions that refer to each other
    /// (or one definition alone): bind each with the type its
    /// declaration gives it, check the bodies and the values against
    /// those, and generalise what is left unknown. A function with a
    /// complete signature is bound with its scheme already.
    fn check_component(
        &mut self,
        decls: &mut [Decl],
        sigs: &[Option<FnSig>],
        component: &order::Component,
        env: &mut TypeEnv,
    ) {
        self.too_large_told = false;
        // Inside the group each definition has one type.
        self.group_rigid.clear();
        if component.members.len() > 1 {
            for &i in &component.members {
                for r in sigs[i].iter().flat_map(|sig| &sig.rigid) {
                    self.group_rigid.insert(r.var, vec![i]);
                }
            }
        }
        let mut awaited: Vec<(Symbol, Type)> = Vec::new();
        // (Where each name is in `awaited`: a `let` of a group of n
        // looked through all n.)
        let mut awaited_at: HashMap<Symbol, Vec<usize>> = HashMap::new();
        for &i in &component.members {
            match (&decls[i], &sigs[i]) {
                (Decl::Fn(f), Some(sig)) if !sig.complete => {
                    env.define(f.name, Scheme::mono(sig.ty()));
                }
                // A `let` the group reaches before its value is checked.
                (Decl::Let { pattern, .. }, _) if component.cyclic => {
                    for name in pattern.binder_names() {
                        let ty = self.fresh_var();
                        env.define(name, Scheme::mono(ty.clone()));
                        awaited_at.entry(name).or_default().push(awaited.len());
                        awaited.push((name, ty));
                    }
                }
                _ => {}
            }
        }

        // The `let`s of the group, with whether each is generalised.
        // (And whether its value is a closure.)
        let mut lets: Vec<(Vec<Symbol>, bool, Span, bool)> = Vec::new();
        for &i in &component.members {
            match (&mut decls[i], &sigs[i]) {
                // Parser-recovery stubs are skipped: their empty body is
                // not user code and must not produce diagnostics. A host
                // module's functions have no bodies.
                (Decl::Fn(f), Some(sig)) => {
                    if !f.is_recovery_stub
                        && !self.signatures_only
                        && !self.refused_bodies.contains(&f.body.span)
                    {
                        self.frame_owner = Some(unused::FrameOwner::TopLevel(f.name));
                        self.check_body(f, sig, env);
                    }
                }
                (
                    Decl::Let {
                        value,
                        pattern,
                        ty,
                        span,
                        ..
                    },
                    _,
                ) => {
                    let names = pattern.binder_names();
                    self.note_let_link(pattern, value);
                    let owed_from = self.wanted.len();
                    let is_value =
                        self.check_top_level_let(pattern, ty.as_ref(), value, *span, env);
                    // (A `return` in a closure of a top-level `let` is
                    // settled here, not at the next function.)
                    self.settle_closure_returns();
                    // A closure whose decode only its parameters' values
                    // decide is of one type, which its later use decides,
                    // as in a function's body (`infer_stmt`).
                    let decided_by_use =
                        value.is_closure_literal() && self.decodes_by_its_values(owed_from);
                    if decided_by_use {
                        self.decided_by_use.push(*span);
                        self.decided_closures.push(value.span);
                    }
                    let is_value = is_value && !decided_by_use;
                    // (`let top = go`: a call of `top` reads its parameters
                    // as `go` does.)
                    if let PatternKind::Ident(name) = pattern.kind
                        && let Some(of) = Self::callee_named(value)
                        && let Some(to) = self.callee_of(unused::FrameOwner::TopLevel(name))
                    {
                        self.copy_readings((of, inference::written_name(value)), to);
                    }
                    // (Those of its names, in the order they were awaited.)
                    let mut at: Vec<usize> = (names.iter())
                        .flat_map(|name| awaited_at.get(name).into_iter().flatten().copied())
                        .collect();
                    at.sort_unstable();
                    at.dedup();
                    for (name, awaited_ty) in at.into_iter().map(|k| &awaited[k]) {
                        if let Some(bound) = env.lookup(*name).cloned() {
                            self.unify(&bound.ty, awaited_ty, *span);
                        }
                    }
                    let closure = value.is_closure_literal();
                    lets.push((names, is_value, *span, closure));
                }
                _ => {}
            }
        }
        // What the bodies left for later: a variable they could not
        // decide may be decided now.
        self.solve_wanted(0);

        // Generalise. What a `let` that is not a value leaves unknown
        // stays unknown for everything that mentions it.
        self.exit_level();
        for (names, is_value, span, _) in &lets {
            for name in names {
                let Some(bound) = env.lookup(*name).cloned() else {
                    continue;
                };
                if *is_value {
                    continue;
                }
                self.keep_monomorphic(&bound.ty);
                // A function of the group gave it the type of one of
                // its annotation variables (see `TypeChecker::bind`).
                if let Some(r) = rigid_in(&self.apply(&bound.ty)) {
                    self.error(
                        Code::TypeMismatch,
                        format!(
                            "the type variable `{0}` would escape its declaration: \
                             `{name}` is defined outside it and cannot have a type that \
                             mentions `{0}`",
                            r.name
                        ),
                        *span,
                    );
                    env.define(*name, Scheme::mono(Type::Error));
                }
            }
        }
        // A definition's type may mention an annotation variable of
        // another function of the group: the bounds are the group's, each
        // on the variable its own stands for.
        let bounds: Vec<Pred> = component
            .members
            .iter()
            .filter_map(|&i| sigs[i].as_ref())
            .flat_map(|sig| sig.bounds.iter().cloned())
            .map(|pred| {
                let rep = |subject: Type| match subject {
                    Type::Var(var) => Type::Var(self.rigid_rep_var(var)),
                    other => other,
                };
                match pred {
                    Pred::Trait {
                        tr,
                        args,
                        subject,
                        asker,
                    } => Pred::Trait {
                        tr,
                        args,
                        subject: rep(subject),
                        asker,
                    },
                    Pred::Builtin {
                        check,
                        subject,
                        passer,
                    } => Pred::Builtin {
                        check,
                        subject: rep(subject),
                        passer,
                    },
                    Pred::Given {
                        subject,
                        given,
                        written,
                        passer,
                        body,
                        group,
                    } => Pred::Given {
                        subject: rep(subject),
                        given: self.rigid_rep_var(given),
                        written,
                        passer,
                        body,
                        group,
                    },
                    via @ Pred::Via { .. } => via,
                }
            })
            .collect();
        for &i in &component.members {
            if let (Decl::Fn(f), Some(sig)) = (&decls[i], &sigs[i])
                && !sig.complete
            {
                self.passing_on = Some(f.name);
                let mut scheme = self.generalize_fn(&sig.ty(), &bounds);
                self.passing_on = None;
                // A return type written is held to its parameters as it
                // is read (`register_fn_decl`); one inferred, here. (The
                // function of a REPL entry's statements is no function a
                // program calls: its value is shown.)
                if f.return_type.is_none()
                    && !f.is_recovery_stub
                    && !crate::program::is_cell_name(&resolve(f.name))
                {
                    self.return_only_variables(&mut scheme, f.name, f.span);
                }
                env.define(f.name, scheme);
            }
        }
        for (names, is_value, _, closure) in &lets {
            if *is_value {
                for name in names {
                    // (A name the pattern failed to bind may be bound
                    // by something else, with a scheme of its own.)
                    if let Some(bound) = env.lookup(*name).cloned()
                        && bound.vars.is_empty()
                    {
                        self.passing_on = closure.then_some(*name);
                        let scheme = self.generalize_fn(&bound.ty, &bounds);
                        self.passing_on = None;
                        env.define(*name, scheme);
                    }
                }
            }
        }
        self.group_rigid.clear();
        self.settle_bounds();
        self.local_statement_units.clear();
        self.enter_level();
        // (A type too large that no expression of the group reported.)
        if let Some(&first) = component.members.first() {
            self.report_too_large(decls[first].span());
        }
        if self.too_large_told {
            let spans = component.members.iter().map(|&i| decls[i].span());
            self.too_large_decls.extend(spans);
        }
    }

    /// Check a top-level `let`: its value against its annotation, and
    /// bind its pattern's names, each with the type the value gives it.
    /// Returns whether the value is a syntactic value: the `let` is then
    /// generalised with the group it is checked in.
    fn check_top_level_let(
        &mut self,
        pattern: &mut Pattern,
        ty: Option<&TypeExpr>,
        value: &mut Expr,
        span: Span,
        env: &mut TypeEnv,
    ) -> bool {
        let is_value = value.is_syntactic_value(self.defs.as_deref(), &mut |_| {});
        if let PatternKind::Ident(name) = &pattern.kind
            && value.is_closure_literal()
        {
            self.frame_owner = Some(unused::FrameOwner::TopLevel(*name));
        }
        if let (PatternKind::Ident(name), ExprKind::FieldAccess(..)) = (&pattern.kind, &value.kind)
        {
            self.method_value_lets.insert(value.span, *name);
        }
        // (The type variables of an `as` that is all of the value are
        // rigid; one that generalises is general in them, as in an
        // annotation's.)
        let outer = self.let_value.take();
        if ty.is_none() {
            self.let_value = Some(value.span);
        }
        let mut val_ty = self.infer_expr(value, env);
        self.let_value = outer;
        if let Some(te) = ty {
            // (A type variable the annotation introduces is rigid; a
            // `let` that generalises is general in it, like a function
            // in its signature's.)
            let (declared, _) = self.resolve_let_annotation(te);
            self.unify(&val_ty, &declared, span);
            // The names are of the declared type, whatever the value's:
            // a value that never is, a value of unknown type and one not
            // of the declared type (reported here) alike (see
            // `infer_stmt`).
            val_ty = declared;
        }
        if let PatternKind::Ident(name) = &pattern.kind {
            env.define(*name, Scheme::mono(self.apply(&val_ty)));
        } else {
            // A top-level `let` has no failure branch either:
            // the pattern must be irrefutable.
            self.check_pattern(
                pattern,
                &val_ty,
                env,
                span,
                infer::pattern::PatternMode::Binding(infer::pattern::BindingSite::Let),
            );
        }
        is_value
    }

    /// Keep one of each diagnostic: the same message at the same span
    /// with the same severity is reported once. The passes can reach one
    /// node more than once, and a repeated line tells the reader nothing
    /// new. Run once, after every
    /// pass, so no pass sees a shortened error list.
    fn drop_repeated_errors(&mut self) {
        let mut seen: std::collections::HashSet<(std::string::String, Span, bool)> =
            std::collections::HashSet::new();
        self.errors
            .retain(|e| seen.insert((e.message.clone(), e.span, e.severity == Severity::Warning)));
    }

    // ── Check declaration bodies ──────────────────────────────────────

    /// Type check the body of every method written in an impl of
    /// `decls`, and of every default method of a trait of `decls`,
    /// against `env`.
    ///
    /// An impl's method is checked against the signature its trait
    /// gives it (`register_trait_impl` keeps it in `impl_sigs`, by the
    /// canonical head of the impl's target: `List` for a
    /// user alias of `List(..)`, `()` for the unit type).
    ///
    /// A default method is checked once, in its trait: `Self` is rigid
    /// there, bounded by the trait and its supertraits, so the body may
    /// use what those promise and nothing an impl's type happens to
    /// have.
    pub(super) fn check_decl_bodies(&mut self, decls: &mut [Decl], env: &mut TypeEnv) {
        // Each body one level deep: its variables are a declaration's,
        // not an outer value's, and what waits for one of them is dropped
        // with it.
        for decl in decls.iter_mut() {
            match decl {
                Decl::TraitImpl(ti) => {
                    let (Some(target), Some(trait_key)) =
                        (self.impl_target(ti), self.impl_trait(ti))
                    else {
                        continue;
                    };
                    let args = self.impl_args_key_of(ti);
                    for method in ti.methods.iter_mut() {
                        let Some(sig) =
                            (self.impl_sigs).remove(&(target, method.name, trait_key, args))
                        else {
                            continue;
                        };
                        // (A parser-recovery stub's empty body is not
                        // user code, here as for a function; a refused
                        // method's does not run.)
                        if !method.is_recovery_stub
                            && !self.refused_bodies.contains(&method.body.span)
                        {
                            let owner = impl_owner((trait_key, target, args));
                            self.body_owner =
                                Some(builtin_needs::body_key(trait_key, &owner, method.name));
                            let bounds = self.method_body_bounds(
                                (trait_key, target, args),
                                method.name,
                                &sig.bounds,
                            );
                            self.ev.methods.insert(method.body.span, bounds);
                            self.header_params = ti.target_param_names.clone();
                            self.impl_method_of = Some(trait_key);
                            if Self::is_decode(trait_key) {
                                self.decode_params = ti.target_param_names.clone();
                            } else if crate::defs::has_dictionary(trait_key.id)
                                && ti.instance.is_none()
                            {
                                // (The dictionary of an impl of a program's
                                // trait whose header asks `json.Decode` of a
                                // parameter carries its type in full: it
                                // gives the parameters so bound.)
                                self.decode_params = (ti.where_clauses.iter())
                                    .filter(|wc| {
                                        self.named_trait(wc.trait_res, wc.trait_name)
                                            .is_some_and(Self::is_decode)
                                    })
                                    .map(|wc| wc.type_param)
                                    .collect();
                            }
                            self.check_method_body(method, &sig, env);
                            self.decode_params.clear();
                            self.header_params.clear();
                            self.impl_method_of = None;
                            self.body_owner = None;
                        }
                    }
                }
                Decl::Trait(t) => {
                    for method in t
                        .methods
                        .iter_mut()
                        .filter(|m| !m.is_signature_only && !m.is_recovery_stub)
                    {
                        // (A refused default method does not run.)
                        if self.refused_bodies.contains(&method.body.span) {
                            continue;
                        }
                        let Some(sig) = self.default_method_sig(t.name, method.name) else {
                            continue;
                        };
                        let key = self.own_trait(t.name);
                        self.body_owner = Some(builtin_needs::body_key(key, "", method.name));
                        self.default_body_of = Some(key);
                        self.check_method_body(method, &sig, env);
                        self.default_body_of = None;
                        self.body_owner = None;
                    }
                }
                _ => {}
            }
        }
    }

    fn check_method_body(&mut self, method: &mut FnDecl, sig: &FnSig, env: &mut TypeEnv) {
        self.too_large_told = false;
        self.enter_level();
        self.check_body(method, sig, env);
        self.solve_wanted(0);
        self.exit_level();
        self.settle_bounds();
        self.local_statement_units.clear();
        self.report_too_large(method.span);
        if self.too_large_told {
            self.too_large_decls.insert(method.span);
        }
    }
}

// ── Helper functions ────────────────────────────────────────────────

/// Whether a type declaration of this name is rejected: `TypeOf`, the
/// type system's own, or the name of a builtin scalar or container type
/// of the prelude.
fn rejected_type_name(name: &str) -> bool {
    name == "TypeOf" || crate::types::builtins::is_prelude_name(name)
}

pub(crate) use crate::types::canonical::{canonical_head, head_of_canon as head_of};

/// A function's signature as an editor writes it. (The language server
/// reads it, and the REPL's `:doc`.)
#[derive(Debug, Clone)]
#[cfg_attr(not(any(feature = "lsp", feature = "repl")), allow(dead_code))]
pub struct Signature {
    /// `fn twice(xs: m(Int)) -> m(Int) where m: Functor`, as the module
    /// that declares the function writes it.
    pub text: String,
    /// Whether the function's type holds a type variable of its own: an
    /// editor shows the signature of a generic function only.
    #[cfg_attr(not(feature = "lsp"), allow(dead_code))]
    pub generic: bool,
    /// The function's type, its variables by those names
    /// (`Fn(m(Int)) -> m(Int)`).
    pub ty: Type,
    /// The parts `Signature::written` writes the text from as another
    /// module writes its types and traits.
    pub parts: Box<SignatureParts>,
}

/// The parts of a [`Signature`]: the function's name, its parameters'
/// names (with whether each is a `type` parameter) and its bounds, each
/// variable's traits with their arguments.
#[derive(Debug, Clone)]
#[cfg_attr(not(any(feature = "lsp", feature = "repl")), allow(dead_code))]
pub struct SignatureParts {
    /// (The editor writes the function by it; `:doc` by the name asked.)
    #[cfg_attr(not(feature = "lsp"), allow(dead_code))]
    pub name: Symbol,
    pub params: Vec<(String, bool)>,
    pub bounds: Vec<(String, Vec<(TraitKey, Vec<Type>)>)>,
}

#[cfg(any(feature = "lsp", feature = "repl"))]
impl Signature {
    /// The text as a module writes it, the function called `name`
    /// (`fn twice`; `:doc` writes a `()` result too, as it does a
    /// builtin's): each type by `ty`, each
    /// trait by `tr` (the editor's names: `Session::written_type_name`,
    /// `Session::written_trait_name`).
    pub(crate) fn written(
        &self,
        name: &str,
        unit: bool,
        ty: &dyn Fn(&Type) -> String,
        tr: &dyn Fn(TraitKey) -> String,
    ) -> String {
        let Type::Fun(param_types, ret) = &self.ty else {
            return self.text.clone();
        };
        let params: Vec<String> = (self.parts.params.iter().zip(param_types))
            .map(|((param, is_type), t)| match is_type {
                true => format!("type {param}"),
                false => format!("{param}: {}", ty(t)),
            })
            .collect();
        let mut text = format!("{name}({})", params.join(", "));
        if unit || !matches!(**ret, Type::Unit) {
            text.push_str(&format!(" -> {}", ty(ret)));
        }
        if let Some(bounds) = self.written_bounds(ty, tr) {
            text.push_str(&format!(" where {bounds}"));
        }
        text
    }

    /// The bounds as a module writes them (`a: d.Area + Display`), or None
    /// where there are none.
    pub(crate) fn written_bounds(
        &self,
        ty: &dyn Fn(&Type) -> String,
        tr: &dyn Fn(TraitKey) -> String,
    ) -> Option<String> {
        let bounds: Vec<String> = (self.parts.bounds.iter())
            .map(|(subject, traits)| {
                let traits: Vec<String> = (traits.iter())
                    .map(|(t, args)| match args.is_empty() {
                        true => tr(*t),
                        false => {
                            let args: Vec<String> = args.iter().map(ty).collect();
                            format!("{}({})", tr(*t), args.join(", "))
                        }
                    })
                    .collect();
                format!("{subject}: {}", traits.join(" + "))
            })
            .collect();
        (!bounds.is_empty()).then(|| bounds.join(", "))
    }
}

/// What checking one module gives.
pub(crate) struct ModuleCheck {
    /// The module's errors and warnings.
    pub diagnostics: Vec<Diagnostic>,
    /// The inferred type of each top-level value the module binds by a
    /// declaration: its functions, its `let`s and the items it imports.
    pub top_level: HashMap<Symbol, Type>,
    /// The module's top-level `let`s, by the span of each, in the order
    /// they are initialised in: each after the `let`s its initialiser
    /// can reach, and in source order where nothing orders two.
    pub let_order: Vec<Span>,
    /// For each top-level `main` and test function whose error type has
    /// no `Display`, the error the session reports where it is an entry
    /// point (`TypeChecker::entry_errors_shown`).
    pub entry_display: HashMap<Symbol, Diagnostic>,
    /// How the module writes each other module of the program where it
    /// names one of its types (`ModuleWritten`), made when the editor asks
    /// (`ModuleNames::written`): for the editor, which writes types as the
    /// messages do. None unless `for_editor`.
    pub(crate) module_names: Option<ModuleNames>,
    /// The names the module binds the builtin modules it imports to
    /// (`TypeChecker::builtin_bindings`), for the session's helps.
    pub(crate) builtin_bindings: HashMap<crate::defs::ModuleId, Symbol>,
    /// The type of each name a pattern of the module binds, by the span
    /// of the name, as the check left it: for the editor's hover and
    /// hints (`TypeChecker::binders`). Empty unless `for_editor`.
    pub(crate) binders: HashMap<Span, Type>,
}

impl TypeChecker {
    /// The error an entry point returns, `main`'s or a test's `Err(e)`,
    /// is shown through `Display` (`error: <e>`, the test's failure):
    /// its type must have it, as `"{e}"` would ask, a written impl's
    /// bounds included. For each top-level `main` or `test_*` /
    /// `skip_test_*` (a `fn` or a `let`) whose error type lacks it, the
    /// error to report, by name. It is not reported here: the session
    /// reports it where the function is an entry point (`main` of the
    /// file run, a test of the file tested). A type the checker could
    /// not decide, or one left to the caller (`Result((), e)` with
    /// nothing deciding `e`), is let through.
    fn entry_errors_shown(
        &mut self,
        program: &Program,
        env: &TypeEnv,
    ) -> HashMap<Symbol, Diagnostic> {
        let mut found = HashMap::new();
        for decl in &program.decls {
            let (name, span) = match decl {
                Decl::Fn(f) => (
                    f.name,
                    f.return_type.as_ref().map_or(f.name_span, |ty| ty.span),
                ),
                Decl::Let { pattern, ty, .. } => match pattern.kind {
                    PatternKind::Ident(name) => {
                        (name, ty.as_ref().map_or(pattern.span, |ty| ty.span))
                    }
                    _ => continue,
                },
                _ => continue,
            };
            let text = resolve(name);
            let who = match () {
                _ if text == crate::program::ENTRY_POINT => EntryWho::Main,
                _ if crate::program::test_kind(&text).is_some() => EntryWho::Test(text),
                _ => continue,
            };
            let Some(scheme) = env.lookup(name) else {
                continue;
            };
            let Type::Fun(params, ret) = self.apply(&scheme.ty) else {
                continue;
            };
            let Type::Generic(result, args) = *ret else {
                continue;
            };
            let [_, error] = args.as_slice() else {
                continue;
            };
            if !params.is_empty() || !result.is_builtin("Result") || !free_vars_in(error).is_empty()
            {
                continue;
            }
            // The judgement `"{e}"` makes: by the type's structure, or
            // by its written impl and what that impl's header asks.
            let before = self.errors.len();
            self.want(
                Pred::Trait {
                    tr: TraitKey::builtin("Display"),
                    args: Vec::new(),
                    subject: error.clone(),
                    asker: None,
                },
                solve::Origin {
                    span,
                    callee: None,
                    op: None,
                    header: None,
                },
            );
            let lacks: Vec<Diagnostic> = self.errors.drain(before..).collect();
            let Some(first) = lacks.into_iter().next() else {
                continue;
            };
            let (code, message, help) = match who {
                EntryWho::Main => (
                    Code::MainSignature,
                    format!(
                        "the entry point 'main' must return an error that can be shown, but {}",
                        first.message
                    ),
                    "main's `Err(e)` is shown as `error: {e}`: return a String, or a type that \
                     has Display (by its structure, or by `trait Display for ...`)",
                ),
                EntryWho::Test(name) => (
                    Code::TestSignature,
                    format!(
                        "the test function '{name}' must return an error that can be shown, but \
                         {}",
                        first.message
                    ),
                    "a test's `Err(e)` is shown in its failure: return a String, or a type that \
                     has Display (by its structure, or by `trait Display for ...`)",
                ),
            };
            let mut d = Diagnostic::error(code, span, message);
            d.notes.extend(first.notes);
            d.help.extend(first.help);
            d.places = first.places;
            d.help.push(help.to_string());
            found.insert(name, d);
        }
        found
    }
}

/// Which entry point [`TypeChecker::entry_errors_shown`] looks at.
enum EntryWho {
    Main,
    Test(String),
}

/// The context a module is checked in, from the session.
pub(crate) struct ModuleContext<'a> {
    /// The module checked.
    pub(crate) module: crate::defs::ModuleId,
    /// The package it is of: a help offers an import of a module of the
    /// same package by its name.
    pub(crate) package: crate::package_graph::PackageId,
    /// The keys of the package's `[dependencies]` whose library module
    /// the session has, each with that module: a help offers an import
    /// of one by its key.
    pub(crate) dependencies: Vec<(Symbol, crate::defs::ModuleId)>,
    /// The keys of the `[dependencies]` of the packages the package
    /// depends on, directly or not, nearer ones first, each with the
    /// library module it names: what a message calls a module no import
    /// of the file can reach (`beta`, where the package depends on
    /// `alpha`, which depends on `beta`).
    pub(crate) farther_dependencies: Vec<FartherKey>,
    /// The name of the package, from its `silt.toml`, as messages write
    /// it (`Packages::shown_name`: told apart from another package of
    /// that name).
    pub(crate) package_name: Symbol,
    /// Its name, for diagnostics.
    pub(crate) module_name: Symbol,
    /// A file, a REPL cell, or an embedder's host module, whose
    /// functions are bodiless signatures.
    pub(crate) kind: names::ModuleKind,
    /// The modules it imports, and theirs, and so on, found when asked
    /// for. `None` for a REPL cell.
    pub(crate) reach: Option<Reach>,
    /// For a REPL cell, the cells of its session.
    pub(crate) cells: std::sync::Arc<std::collections::HashSet<crate::defs::ModuleId>>,
    /// The module's top-level names, from the resolver.
    pub(crate) scope: &'a names::ModuleScope,
    /// For a REPL cell, the values it imports from the earlier cells,
    /// with their definitions. Empty for any other module.
    pub(crate) earlier: &'a [(Symbol, crate::defs::DefId)],
    /// The session's definitions; the module is resolved already.
    pub(crate) defs: std::sync::Arc<crate::defs::DefTable>,
    /// What the checks of the session share. What the module adds to
    /// them is recorded, see [`Tables::forget`].
    pub(crate) tables: &'a mut Tables,
    /// Whether to keep what only an editor reads
    /// (`ModuleCheck::module_names`).
    pub(crate) for_editor: bool,
    /// The module's text, if it has one: a help may write code as the
    /// file wrote it.
    pub(crate) text: Option<std::sync::Arc<str>>,
    /// The resolver's guesses (`names::Resolution::guesser`).
    pub(crate) guesser: suggest::Guesser,
    /// See `names::Resolution::hidden_items`.
    pub(crate) hidden_items: std::collections::HashSet<Span>,
}

/// A key of the `[dependencies]` of a package that the package of the
/// module being checked depends on, directly or not
/// (`ModuleContext::farther_dependencies`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FartherKey {
    /// The key, which no import of the module would load anything else
    /// by.
    pub(crate) key: Symbol,
    /// The library module it names.
    pub(crate) library: crate::defs::ModuleId,
    /// The library of the dependency of the module's package through
    /// which the key's package is reached first, if the session has it.
    pub(crate) through: Option<crate::defs::ModuleId>,
}

/// The modules a module imports, and theirs, and so on: the modules that
/// are initialised before it. Found from the program's import edges
/// (`ModuleGraph::import_edges`) the first time a check asks (the hint
/// that a trait's module is not imported, the editor's module names),
/// then kept: a check that does not ask walks nothing. (Each check
/// walking all it reaches made a chain of n modules take time n squared.)
#[derive(Clone, Debug)]
pub(crate) struct Reach {
    module: crate::defs::ModuleId,
    edges: std::sync::Arc<HashMap<crate::defs::ModuleId, Vec<crate::defs::ModuleId>>>,
    found: std::cell::OnceCell<std::collections::HashSet<crate::defs::ModuleId>>,
}

impl Reach {
    pub(crate) fn new(
        module: crate::defs::ModuleId,
        edges: std::sync::Arc<HashMap<crate::defs::ModuleId, Vec<crate::defs::ModuleId>>>,
    ) -> Reach {
        Reach {
            module,
            edges,
            found: std::cell::OnceCell::new(),
        }
    }

    /// The modules reached, as `ModuleGraph::reach` finds them.
    pub(crate) fn get(&self) -> &std::collections::HashSet<crate::defs::ModuleId> {
        self.found.get_or_init(|| {
            let imports =
                |m: &crate::defs::ModuleId| self.edges.get(m).cloned().unwrap_or_default();
            let mut seen = std::collections::HashSet::new();
            let mut stack = imports(&self.module);
            while let Some(next) = stack.pop() {
                if seen.insert(next) {
                    stack.extend(imports(&next));
                }
            }
            seen
        })
    }
}

/// Check one module, which the resolver has resolved, against the
/// session's tables: the module's types, traits and impls join them,
/// and the scheme of each definition it declares is entered once it is
/// checked.
pub(crate) fn check_module(program: &mut Program, context: ModuleContext<'_>) -> ModuleCheck {
    let ModuleContext {
        module,
        package,
        dependencies,
        farther_dependencies,
        package_name,
        module_name,
        kind,
        reach,
        cells,
        scope,
        earlier,
        defs,
        tables,
        for_editor,
        text,
        guesser,
        hidden_items,
    } = context;
    tables.forget(module);
    tables.vars.begin(module);
    tables.begin_rows();
    let (mut checker, mut env) = builtin_env().start();
    tables.module_names.insert(module, module_name);
    tables.module_packages.insert(module, package);
    tables.package_names.insert(package, package_name);
    checker.tables = std::mem::take(tables);
    // A REPL cell that binds a name an earlier cell binds reads the
    // earlier value where its own is not bound yet (`let n = n + 1`):
    // what it imports from the earlier cells is in its scope by name.
    for (name, id) in earlier {
        let def = defs.get(*id);
        let scheme = match def.module.is_builtin() {
            true => builtin_scheme(def),
            false => checker.tables.schemes.get(id).cloned(),
        };
        if let Some(scheme) = scheme {
            env.define(*name, scheme);
        }
    }
    checker.signatures_only = kind == names::ModuleKind::Host;
    checker.for_editor = for_editor;
    checker.is_cell = kind == names::ModuleKind::Cell;
    checker.reach = reach;
    checker.cells = cells;
    checker.bare_variants = names::bare_variants(scope, &defs);
    checker.defs = Some(defs);
    checker.module = module;
    checker.module_name = module_name;
    checker.dependency_keys = dependencies.into_iter().map(|(key, m)| (m, key)).collect();
    checker.farther_keys = farther_dependencies;
    checker.source_text = text;
    checker.guesser = std::cell::RefCell::new(guesser);
    checker.hidden_items = hidden_items;
    checker.source_lines = std::cell::OnceCell::new();
    checker.refused_traits = scope.refused_traits.clone();
    checker.refused_written = program.refused_impls.clone();
    checker.refused_imports = scope.refused_imports.clone();
    for binding in scope.types.values() {
        if let names::Binding::Def(id) = binding {
            checker.seen_traits.insert(*id);
            checker.named_types.insert(*id);
        }
    }
    for binding in scope.values.values() {
        if let names::Binding::Module(id) = binding {
            checker.seen_modules.insert(*id);
        }
    }
    for (name, binding) in scope.types.iter().chain(scope.values.iter()) {
        match binding {
            names::Binding::Def(id) => {
                checker.spelled.entry(*id).or_insert(*name);
            }
            names::Binding::Module(id) => {
                checker.module_spelled.entry(*id).or_insert(*name);
            }
            _ => {}
        }
    }
    // A module imported twice (`import da`, then `import da as errs`) is
    // named by its first import, in messages and in the editor alike:
    // the bindings above come in no order.
    checker
        .module_spelled
        .extend(names::first_import_names(program, scope));
    // A builtin module is imported when the module binds a name of it,
    // or the module itself.
    for binding in scope.types.values().chain(scope.values.values()) {
        let module = match binding {
            names::Binding::Module(id) => Some(*id),
            names::Binding::Def(id) => checker.defs.as_ref().map(|defs| defs.get(*id).module),
            _ => None,
        };
        if let Some(module) = module.filter(|module| module.builtin_name().is_some()) {
            checker.builtin_imports.insert(module);
        }
    }
    if checker.is_cell {
        checker.take_up_waiting(program, earlier);
    }
    let env = checker.check_program_in(program, env);
    let entry_display = match kind {
        names::ModuleKind::File => checker.entry_errors_shown(program, &env),
        _ => HashMap::new(),
    };
    if checker.is_cell {
        checker.report_at_cell(program);
        checker.leave_waiting(program);
        program.run_refusals = std::mem::take(&mut checker.run_refusals);
    }
    checker.settle_builtin_needs();
    checker.settle_decode_gaps();
    checker.settle_encode_owners();
    checker.settle_undecided_decodes();
    checker.settle_in_full_refusals();
    checker.settle_decodes_through_calls();
    checker.refuse_undecided_decoder_types();
    // (What the impls the checks above met ask of the types they are at.)
    checker.place_vias();
    checker.record_def_owners(program, &env);
    checker.drop_errors_of_refused_calls();
    checker.drop_ambiguities_over_errors();
    checker.help_for_hidden_prelude_variants();
    checker.report_private_in_public(program, &env);
    checker.report_unknown_let_types(program, &env);
    checker.enter_schemes(&env);
    // The type of each top-level value: the module's own, by name; an
    // imported item, by its definition.
    let mut top_level = HashMap::new();
    for decl in &program.decls {
        let names: Vec<Symbol> = match decl {
            Decl::Fn(f) => vec![f.name],
            Decl::Let { .. } => crate::parser::top_level_binders(decl)
                .into_iter()
                .map(|(name, _, _)| name)
                .collect(),
            // (Not of a REPL cell, which imports every name of the cells
            // before it: nothing reads a cell's, and an entry costs no
            // more the more entries came before it.)
            Decl::Import(ImportTarget::Items(_, items), _) if !checker.is_cell => {
                items.iter().map(|(item, _)| *item).collect()
            }
            _ => Vec::new(),
        };
        for name in names {
            let def = match scope.values.get(&name) {
                Some(names::Binding::Def(id)) => Some(*id),
                _ => None,
            };
            let scheme = match def {
                Some(id) => checker.def_scheme(Some(crate::defs::Res::Def(id)), &env),
                None => env.lookup(name).cloned(),
            };
            if let Some(scheme) = scheme {
                // (A function's signature, by its definition: the REPL
                // reads one of a cell whose check it gave up.)
                if let (Decl::Fn(f), Some(id)) = (decl, def)
                    && let Some(signature) = checker.written_signature(f, &scheme)
                {
                    checker.tables.signatures.insert(id, signature);
                }
                top_level.insert(name, checker.apply(&scheme.ty));
            }
        }
    }
    // No check writes over a row of another module: `forget` removes
    // what a module's check entered, and nothing else.
    let overwritten = checker.tables.take_overwritten();
    debug_assert_eq!(
        overwritten, 0,
        "the check of '{module_name}' wrote over a row of another module"
    );
    if overwritten > 0 {
        let at = match program.decls.first() {
            Some(Decl::Fn(f)) => f.span,
            Some(Decl::Type(t)) => t.span,
            Some(Decl::Trait(t)) => t.span,
            Some(Decl::TraitImpl(i)) => i.span,
            Some(Decl::Import(_, span) | Decl::Let { span, .. }) => *span,
            None => Span::BUILTIN,
        };
        checker.errors.push(Diagnostic::error(
            Code::CompilerBug,
            at,
            format!(
                "compiler bug: the check of module '{module_name}' declared again what \
                 another module declares ({overwritten} of the session's rows); the earlier \
                 declarations stand"
            ),
        ));
    }
    // (Only for an editor: the commands read none of it, and on a long
    // chain of imports it costs as much as the check.)
    let builtin_bindings = checker.builtin_bindings();
    let module_names = for_editor.then(|| checker.module_names());
    let binders = (std::mem::take(&mut checker.binders).into_iter())
        .map(|(span, ty)| (span, checker.apply(&ty)))
        .collect();
    *tables = std::mem::take(&mut checker.tables);
    let rows = tables.take_rows();
    tables.rows.insert(module, rows);
    ModuleCheck {
        diagnostics: {
            // In source order: a check that waited for a type is
            // reported where it is, not when it was decided.
            // (Per file, the files in the order they first come up.)
            let mut files: Vec<crate::source::FileId> = Vec::new();
            for d in &checker.errors {
                if !files.contains(&d.span.file) {
                    files.push(d.span.file);
                }
            }
            checker
                .errors
                .sort_by_key(|d| (files.iter().position(|f| *f == d.span.file), d.span.start));
            checker.errors
        },
        top_level,
        let_order: checker.let_order,
        entry_display,
        module_names,
        builtin_bindings,
        binders,
    }
}

// ── Tests ───────────────────────────────────────────────────────────

/// Shared test helpers used by every submodule test suite in
/// `typechecker/`. Before the round-N dedupe, four near-identical
/// copies of `assert_no_errors` / `assert_has_error` / `check_errors`
/// lived in `mod.rs`, `inference.rs`, `exhaustiveness.rs`,
/// `resolve.rs`, and `builtins.rs` (~128 lines of duplication).
///
/// why: we picked the most-general signatures across those copies.
///   - `assert_has_error(input, expected)` — shortest param name
///     used in 3 of 4 copies; mod.rs used `expected_substring` but
///     the body is byte-identical.
///   - `check_errors` inlines `parse()` + `check()` (the mod.rs
///     copy split them into two helpers; the split had no external
///     callers, so we collapsed it).
///   - Panic messages are preserved in the dominant form
///     ("expected no type errors" / "expected error containing").
#[cfg(test)]
pub(super) mod test_helpers;

#[cfg(test)]
mod size_locks;

#[cfg(all(test, feature = "repl"))]
thread_local! {
    /// The declarations of earlier REPL cells that `take_up_waiting`
    /// walked on this thread: what an entry's check costs, for a test.
    static CELL_WALK_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// See `CELL_WALK_STEPS`.
#[cfg(all(test, feature = "repl"))]
pub(crate) fn cell_walk_steps() -> usize {
    CELL_WALK_STEPS.with(|steps| steps.get())
}

/// The functions and `let`s of a session's cells, each with its cell, in
/// the order of the cells.
struct CellDecls<'a> {
    decls: Vec<(crate::defs::ModuleId, &'a CellDecl)>,
    /// The declarations that define each definition.
    of: HashMap<crate::defs::DefId, Vec<usize>>,
    /// The definitions of each function's name.
    functions: HashMap<Symbol, Vec<usize>>,
}

impl<'a> CellDecls<'a> {
    fn new(decls: Vec<(crate::defs::ModuleId, &'a CellDecl)>) -> Self {
        let mut of: HashMap<_, Vec<usize>> = HashMap::new();
        let mut functions: HashMap<_, Vec<usize>> = HashMap::new();
        for (i, (_, decl)) in decls.iter().enumerate() {
            for id in &decl.defs {
                of.entry(*id).or_default().push(i);
            }
            if let Some(name) = decl.function {
                functions.entry(name).or_default().push(i);
            }
        }
        CellDecls {
            decls,
            of,
            functions,
        }
    }

    /// Add to `live` what code that runs from the cell `at` on reaches
    /// when it refers to `from`: that, what its declarations refer to,
    /// through any chain of them, and of each function the definition
    /// its name had at `at` and each one since (see
    /// `TypeChecker::take_up_waiting`). Code of earlier cells goes first:
    /// what it reaches a later one need not follow. So each definition is
    /// followed once, and a session whose functions call one another in a
    /// long chain costs no more than one whose chains are short; the
    /// number followed.
    fn reach(
        &self,
        live: &mut std::collections::HashSet<crate::defs::DefId>,
        from: impl Iterator<Item = crate::defs::DefId>,
        at: crate::defs::ModuleId,
    ) -> usize {
        let mut next: Vec<_> = from.filter(|id| live.insert(*id)).collect();
        let mut followed = 0;
        while let Some(id) = next.pop() {
            for &i in self.of.get(&id).into_iter().flatten() {
                followed += 1;
                let decl = self.decls[i].1;
                let again = decl.function.and_then(|name| {
                    let all = &self.functions[&name];
                    let then = all.partition_point(|&k| self.decls[k].0 <= at);
                    let after = all.partition_point(|&k| k <= i);
                    all.get(after.max(then.saturating_sub(1)))
                });
                let again = again.map_or(&[][..], |&k| &self.decls[k].1.defs);
                let reached = decl.refers.iter().chain(again).copied();
                next.extend(reached.filter(|id| live.insert(*id)));
            }
        }
        followed
    }
}

#[cfg(test)]
mod tests;

/// A refusal of a use as needing its type in full (`twice` needs the
/// type `Box(a)` in full here: `a` is known only by its type), as
/// `settle_in_full_refusals` reads it.
#[derive(Clone, Debug)]
pub(crate) struct InFull {
    /// The function or method the refusal names: `twice`, `again` of
    /// "method 'again' of trait 'Dec'"; none for a trait.
    pub(super) callee: Option<String>,
    /// The first letter it says is known only by its type.
    pub(super) letter: Symbol,
    /// The head of the type, if it has type arguments: `Box` of `Box(a)`.
    pub(super) head: Option<String>,
    /// Of a letter `Self`: the type with `t` written for it, `R(t)`.
    pub(super) self_as_t: Option<String>,
}

/// What a place was refused for, said once there (`TypeChecker::refused`):
/// a builtin's argument, a missing trait, `json.Decode` (each of the type
/// shown), an opaque type's encoding or decoding (by its message), a use
/// needing its type in full, a check a trait method asks (`apply_via`).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Refused {
    Argument(String),
    Trait(String),
    Decode(String),
    Opaque(String),
    InFull,
    Via(Symbol, Option<TypeRef>),
}

/// A function that can take a parameter for a type, as
/// `settle_in_full_refusals` reads it: its place, its name, its
/// parameters with their types, and the type variables its signature
/// writes.
#[derive(Clone, Debug)]
pub(crate) struct FnSite {
    pub(super) span: Span,
    pub(super) name: Symbol,
    pub(super) params: Vec<(Symbol, Type)>,
    pub(super) written: Vec<Symbol>,
}
