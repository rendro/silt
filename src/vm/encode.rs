//! Writing a value as data: `json.stringify`, `json.pretty`,
//! `json.encode`, `json.Encode.encode`, `toml.stringify`, `toml.pretty` and the
//! parameters of a postgres statement.
//!
//! A value is written by the one writer (`builtins::data`), but a record
//! or variant of a type the program wrote a `json.Encode` impl for is
//! written as the `json.Value` the impl's `encode` gives, wherever it is
//! inside the value. The impl is silt code, so writing such a value is a
//! frame ([`Calls`]): the writer leaves a hole for each such part, the
//! frame calls the impl for each, in the order the writer came to them,
//! and then fills the holes with what the impls gave. A program with no
//! written `json.Encode` impl, and a value with no such part, takes no
//! frame.
//!
//! A key of a map that is no `String` is written as its shown text, so
//! one of a type with a written `Display` impl (or that holds a value of
//! one) is shown by the impl ([`Vm::show_each`]), before any `encode`
//! runs.

use std::cell::Cell;

use super::runtime::Step;
use super::show::{Calls, Parts, Written};
use super::{Vm, VmError};
use crate::builtins::data::{self, Data, Format, Holes, Impls, Part};
use crate::bytecode::Globals;
use crate::value::Value;

impl Vm {
    /// `value` as data in `format`, for `caller`, and go on with `then`,
    /// which gets it, or the error of the part the format has no form
    /// for (`toml.stringify` makes a `TomlError` of it): at once when no
    /// written `json.Encode` impl has a part in it, else as a frame that
    /// calls the impls first. An error of an impl is the program's.
    pub(crate) fn encode(
        &mut self,
        caller: &str,
        format: Format,
        value: &Value,
        then: impl FnOnce(&mut Vm, Result<Data, VmError>) -> Result<Step, VmError> + Send + 'static,
    ) -> Result<Step, VmError> {
        // Only a value that can hold a record or a variant is asked about
        // in a wider table.
        let holds_parts = matches!(
            value,
            Value::Record(_) | Value::Variant(_) | Value::List(_) | Value::Tuple(_) | Value::Map(_)
        );
        let shown = self.shown_table();
        let shown = shown.as_deref();
        let found = self.find_parts(Globals::any_encoded, holds_parts, |vm, table| {
            vm.with_holes(caller, format, Some(table), shown, value)
        });
        let found = match found {
            Some((_, found)) => found,
            None => self.with_holes(caller, format, None, shown, value).0,
        };
        let (mut data, Holes { parts, keys }) = match found {
            Ok(found) => found,
            Err(error) => return then(self, Err(error)),
        };
        if parts.is_empty() && keys.is_empty() {
            return then(self, Ok(data));
        }
        let calls = parts
            .iter()
            .map(|part| Ok((part.value.clone(), part.slot, self.written_encode(part)?)))
            .collect::<Result<Parts, VmError>>()?;
        let caller = caller.to_string();
        let encode = move |_: &mut Vm, texts: Vec<String>| {
            Ok(Calls::step(Written::Encode, calls, move |vm, encoded| {
                let filled = data::fill(&caller, format, &mut data, &parts, &encoded, &texts);
                then(vm, filled.map(|()| data))
            }))
        };
        self.show_each(keys.into_iter(), Vec::new(), Box::new(encode))
    }

    /// `value` as data with a hole for each part that a written
    /// `json.Encode` impl of the table `encoded` writes, and for each key
    /// that a written `Display` impl of the table `shown` shows, and
    /// those; and whether a record or variant the writer came to has no
    /// written `json.Encode` impl in the table.
    fn with_holes(
        &self,
        caller: &str,
        format: Format,
        encoded: Option<&Globals>,
        shown: Option<&Globals>,
        value: &Value,
    ) -> (Result<(Data, Holes), VmError>, bool) {
        let unwritten = Cell::new(false);
        let encode = |part: &Value| {
            let ty = match part {
                Value::Record(record) => record.type_id(),
                Value::Variant(variant) => variant.type_id(),
                _ => return None,
            };
            let slot = encoded.and_then(|table| table.encoded(ty));
            unwritten.set(unwritten.get() || slot.is_none());
            slot
        };
        let key_text = |key: &Value| self.key_text(shown, key);
        let impls = Impls {
            encode: &encode,
            key_text: &key_text,
        };
        let found = data::data_with_holes(caller, format, value, &impls);
        (found, unwritten.get())
    }

    /// Each of `values` as data in `format`, for `caller` (the
    /// parameters of a postgres statement, each written at a
    /// parameter's place), as [`Vm::encode`] writes one, and go on with
    /// `then`, which gets them, or the first error of the writer.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(crate) fn encode_each(
        &mut self,
        caller: &'static str,
        format: Format,
        values: Vec<Value>,
        then: impl FnOnce(&mut Vm, Result<Vec<Data>, VmError>) -> Result<Step, VmError> + Send + 'static,
    ) -> Result<Step, VmError> {
        type Each =
            Box<dyn FnOnce(&mut Vm, Result<Vec<Data>, VmError>) -> Result<Step, VmError> + Send>;
        fn next(
            vm: &mut Vm,
            (caller, format): (&'static str, Format),
            mut values: std::vec::IntoIter<Value>,
            mut written: Vec<Data>,
            then: Each,
        ) -> Result<Step, VmError> {
            let Some(value) = values.next() else {
                return then(vm, Ok(written));
            };
            vm.encode(caller, format, &value, move |vm, data| match data {
                Ok(data) => {
                    written.push(data);
                    next(vm, (caller, format), values, written, then)
                }
                Err(error) => then(vm, Err(error)),
            })
        }
        let written = Vec::with_capacity(values.len());
        next(
            self,
            (caller, format),
            values.into_iter(),
            written,
            Box::new(then),
        )
    }

    /// `value` as a `json.Value`, for `caller` (`json.encode`, a call of
    /// `encode` on a value whose type has no written impl): the
    /// `json.Value` of the data it is written as, written impls
    /// included.
    pub(crate) fn encode_json(
        &mut self,
        caller: &'static str,
        value: &Value,
    ) -> Result<Step, VmError> {
        self.encode(caller, Format::Json, value, move |_, data| {
            let json = crate::builtins::json::json_value_of(caller, &data?)?;
            Ok(Step::Done(json))
        })
    }

    /// The `encode` the program wrote for the type of `part`.
    ///
    /// An impl of `json.Encode` is written in the module that declares
    /// its type, and a module's functions are set before any of its code
    /// runs, so a value of the type is never there before the impl is:
    /// an impl that is not set yet is a bug of silt, and said so.
    fn written_encode(&self, part: &Part) -> Result<Value, VmError> {
        self.global(part.slot).cloned().ok_or_else(|| {
            VmError::type_confusion(format!(
                "the `encode` written for '{}' is called before it is set",
                self.user_facing_type_name(&part.value)
            ))
        })
    }
}
