//! The fields of record types. A named record's fields are the
//! checker's ([`RecordFields`], from the session's analysis of the
//! module).

use std::collections::HashMap;

use crate::intern::{Symbol, resolve};
use crate::types::Type;

/// The fields of each record type a module sees, by the name it is
/// written with (`ModuleAnalysis::record_fields`).
pub(super) type RecordFields = HashMap<crate::types::TypeRef, Vec<(Symbol, Type)>>;

/// The fields of a declared record type, each with its type, from the
/// checker's records.
pub(super) fn record_field_types(ty: &Type, records: &RecordFields) -> Option<Vec<(Symbol, Type)>> {
    match ty {
        Type::Generic(name, _) => records.get(name).cloned(),
        _ => None,
    }
}

/// Given a type, return the record fields if it is (or wraps) a record type.
/// A named record's fields are the checker's.
pub(super) fn record_fields_from_type(
    ty: &Type,
    records: &RecordFields,
) -> Option<Vec<(String, Type)>> {
    let fields = match ty {
        Type::Generic(name, _) => records.get(name)?.clone(),
        _ => return None,
    };
    Some(fields.into_iter().map(|(n, t)| (resolve(n), t)).collect())
}
