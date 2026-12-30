// Collection functions for bytecode engine

use crate::lang::hot::r#type::HotResult;
use crate::lang::runtime::limits;
use crate::lang::runtime::vm::{CancellationState, FailureState};
use crate::val::JoinedText;
use crate::val::Val;
use crate::val::ValIndexMap;
use crate::val::ValVec;
use ahash::AHashSet;
use indexmap::IndexMap;
use std::sync::Arc;
// Removed placeholder sanitizer; placeholders are no longer emitted.
use crate::{check_limit, validate_args};

#[inline(always)]
pub fn fast_is_empty_vec(v: &[Val]) -> Val {
    Val::Bool(v.is_empty())
}

#[inline(always)]
pub fn fast_is_empty_str(s: &str) -> Val {
    Val::Bool(s.is_empty())
}

#[inline(always)]
pub fn fast_is_empty_map(m: &ValIndexMap) -> Val {
    Val::Bool(m.is_empty())
}

#[inline(always)]
pub fn fast_length_vec(v: &[Val]) -> Val {
    Val::Int(v.len() as i64)
}

#[inline(always)]
pub fn fast_length_str(s: &str) -> Val {
    Val::Int(s.chars().count() as i64)
}

#[inline(always)]
pub fn fast_length_map(m: &ValIndexMap) -> Val {
    Val::Int(m.len() as i64)
}

#[inline(always)]
pub fn fast_first_vec(v: &[Val]) -> Val {
    if v.is_empty() {
        Val::Null
    } else {
        v[0].clone()
    }
}

/// `items` without the first.
fn rest_of(items: Arc<ValVec>) -> Val {
    let len = items.len();
    Val::Vec(ValVec::cut(items, len.min(1)..len))
}

#[inline(always)]
pub fn fast_rest_vec(v: &Arc<ValVec>) -> Val {
    rest_of(Arc::clone(v))
}

/// [`fast_rest_vec`] for a Vec the caller gives up: the first item goes when
/// nothing else holds the Vec.
#[inline(always)]
pub fn fast_rest_vec_given(mut args: Vec<Val>) -> Val {
    match args.pop() {
        Some(Val::Vec(items)) => rest_of(items),
        // Not a Vec: the caller checks before calling.
        _ => Val::Null,
    }
}

#[inline(always)]
pub fn fast_get_vec_int(v: &[Val], i: i64) -> Val {
    if i < 0 {
        return Val::Null;
    }
    v.get(i as usize).cloned().unwrap_or(Val::Null)
}

#[inline(always)]
pub fn fast_get_map(m: &ValIndexMap, key: &Val) -> Val {
    m.get(key).cloned().unwrap_or(Val::Null)
}

/// `concat` of two strings short enough for it to join.
#[inline(always)]
pub fn fast_concat_str(a: &str, b: &str) -> Option<Val> {
    if !concat_str_fits(a, b) {
        return None;
    }
    let mut s = String::with_capacity(a.len() + b.len());
    s.push_str(a);
    s.push_str(b);
    Some(Val::from(s))
}

/// Whether `concat` may join two strings of these lengths.
#[inline(always)]
pub fn concat_str_fits(a: &str, b: &str) -> bool {
    a.len() + b.len() <= limits::max_string_bytes()
}

/// [`fast_concat_str`] for two strings the caller gives up: a long first one
/// is appended to in place when nothing else holds it.
pub fn fast_concat_str_given(mut args: Vec<Val>) -> Val {
    let mut joined = JoinedText::from_parts(&mut args);
    for arg in &args {
        if let Val::Str(text) = arg {
            joined.text.push_str(text);
        }
    }
    joined.into_val()
}

/// Whether `concat` may join two Vecs of these lengths.
#[inline(always)]
pub fn concat_fits(a: &[Val], b: &[Val]) -> bool {
    a.len() + b.len() <= limits::max_collection_size()
}

#[inline(always)]
pub fn fast_concat_vec(a: &[Val], b: &[Val]) -> Val {
    let mut result = Vec::with_capacity(a.len() + b.len());
    result.extend_from_slice(a);
    result.extend_from_slice(b);
    Val::vec(result)
}

/// [`fast_concat_vec`] for two Vecs the caller gives up: the first is
/// extended in place when nothing else holds it.
#[inline(always)]
pub fn fast_concat_vec_given(mut args: Vec<Val>) -> Val {
    match (args.pop(), args.pop()) {
        (Some(Val::Vec(b)), Some(Val::Vec(mut a))) => {
            crate::val::make_mut(&mut a).extend(b.iter().cloned());
            Val::Vec(a)
        }
        // Not two Vecs: the caller checks before calling.
        _ => Val::Null,
    }
}

/// Build an Int range [0..end) — the most common range call. Returns `None` if
/// the element count cannot be represented (so the caller falls back to the
/// hotlib `range` for exact semantics rather than silently yielding an empty
/// `Vec`).
#[inline(always)]
pub fn fast_range_1_int(end: i64) -> Option<Val> {
    build_int_range(0, end, 1).map(Val::vec)
}

/// Build an Int range [start..end) with step 1. Returns `None` on an
/// unrepresentable element count (see [`fast_range_1_int`]).
#[inline(always)]
pub fn fast_range_2_int(start: i64, end: i64) -> Option<Val> {
    build_int_range(start, end, 1).map(Val::vec)
}

/// Build an Int range [start..end) with explicit step.
#[inline(always)]
pub fn fast_range_3_int(start: i64, end: i64, step: i64) -> Option<Val> {
    build_int_range(start, end, step).map(Val::vec)
}

fn build_int_range(start: i64, end: i64, step: i64) -> Option<Vec<Val>> {
    let count = limits::range_element_count(start, end, step)?;
    let mut result = Vec::with_capacity(count);
    let mut current = start;
    if step > 0 {
        while current < end {
            result.push(Val::Int(current));
            // Use checked_add so a step that would overflow `i64` terminates
            // the loop instead of panicking in debug or wrapping in release.
            match current.checked_add(step) {
                Some(next) => current = next,
                None => break,
            }
        }
    } else {
        while current > end {
            result.push(Val::Int(current));
            match current.checked_add(step) {
                Some(next) => current = next,
                None => break,
            }
        }
    }
    Some(result)
}

pub(crate) enum PreparedFunction<'a> {
    Named(&'a str),
    /// A lambda, and the compiled code an earlier call ran it by.
    CallableVal(&'a Val, crate::lang::runtime::vm::LambdaCallCache),
    Invalid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OnErrDisposition {
    Force,
    Preserve,
}

pub(crate) fn parse_onerr_disposition(
    function_name: &str,
    args: &[Val],
    base_arity: usize,
) -> Result<OnErrDisposition, Val> {
    match args.len() {
        n if n == base_arity => Ok(OnErrDisposition::Force),
        n if n == base_arity + 1 => match &args[base_arity] {
            val if is_onerr_variant(val, "Force") => Ok(OnErrDisposition::Force),
            val if is_onerr_variant(val, "Preserve") => Ok(OnErrDisposition::Preserve),
            other => Err(Val::from(format!(
                "{} optional trailing argument must be OnErr.Force or OnErr.Preserve, got {:?}",
                function_name, other
            ))),
        },
        n => Err(Val::from(format!(
            "{} expects {} or {} arguments, got {}",
            function_name,
            base_arity,
            base_arity + 1,
            n
        ))),
    }
}

fn is_onerr_variant(val: &Val, variant: &str) -> bool {
    let names_variant = |name: &str| {
        name.strip_prefix("::hot::type/")
            .unwrap_or(name)
            .strip_prefix("OnErr.")
            == Some(variant)
    };
    match val {
        Val::Map(map) => {
            matches!(map.get(&Val::from("$type")), Some(Val::Str(type_str)) if names_variant(type_str))
        }
        Val::Str(s) => names_variant(s) || &**s == variant,
        _ => false,
    }
}

/// The `OnErr` that `val` is, if it is one. For a call to learn whether its
/// last argument is one, where `parse_onerr_disposition` would describe
/// whatever else it is in an error nobody reads.
pub(crate) fn onerr_disposition_of(val: &Val) -> Option<OnErrDisposition> {
    if is_onerr_variant(val, "Force") {
        Some(OnErrDisposition::Force)
    } else if is_onerr_variant(val, "Preserve") {
        Some(OnErrDisposition::Preserve)
    } else {
        None
    }
}

fn onerr_variant_val(variant: &str) -> Val {
    let mut map = ValIndexMap::default();
    map.insert(
        Val::from("$type"),
        Val::from(format!("::hot::type/OnErr.{}", variant)),
    );
    Val::map(map)
}

fn unwrap_ok_preserve_err(val: Val) -> Val {
    if let Val::Map(map) = &val
        && let Some(Val::Str(type_str)) = map.get(&Val::from("$type"))
        && &**type_str == "::hot::type/Result.Ok"
    {
        return map.get(&Val::from("$val")).cloned().unwrap_or(Val::Null);
    }

    val
}

pub(crate) fn apply_onerr_disposition(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    val: Val,
    disposition: OnErrDisposition,
) -> Result<Val, String> {
    match disposition {
        // Force consumes the callback's returned Result: Ok unwraps, Err halts.
        OnErrDisposition::Force => vm.unwrap_result_if_ok(&val).map_err(|err| err.to_string()),
        OnErrDisposition::Preserve => Ok(unwrap_ok_preserve_err(val)),
    }
}

pub(crate) fn prepare_function(function_val: &Val) -> PreparedFunction<'_> {
    let mut cur = function_val;
    loop {
        if let Val::Map(m) = cur
            && let Some(Val::Str(tn)) = m.get(&Val::from("$type"))
        {
            if &**tn == "::hot::type/Fn"
                && let Some(inner) = m.get(&Val::from("$val"))
            {
                cur = inner;
                continue;
            }
            if &**tn == "::hot::type/FunctionAlias"
                && let Some(Val::Str(target)) = m.get(&Val::from("$target"))
            {
                return PreparedFunction::Named(target);
            }
        }

        return match cur {
            Val::Str(name) => PreparedFunction::Named(name),
            Val::Box(boxed)
                if boxed
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    .is_some() =>
            {
                PreparedFunction::CallableVal(cur, Default::default())
            }
            Val::Box(boxed) => {
                if let Some(fr) = boxed
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                {
                    PreparedFunction::Named(fr.name())
                } else {
                    PreparedFunction::Invalid
                }
            }
            _ => PreparedFunction::Invalid,
        };
    }
}

fn call_prepared_with_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function: &PreparedFunction<'_>,
    arg: &Val,
) -> Result<Val, String> {
    call_prepared_with_vm_multi_args(vm, function, std::slice::from_ref(arg))
}

/// A callback's arguments, prepared for its parameters. Only a Result needs
/// preparing, so other arguments are borrowed as they are.
fn prepare_callback_args<'a>(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    target: crate::lang::runtime::vm::CallTarget<'_>,
    args: &'a [Val],
) -> crate::lang::runtime::vm::VmResult<std::borrow::Cow<'a, [Val]>> {
    if !args
        .iter()
        .any(crate::lang::runtime::vm::VirtualMachine::is_result_shaped)
    {
        return Ok(std::borrow::Cow::Borrowed(args));
    }
    vm.prepare_call_args(target, args.to_vec())
        .map(std::borrow::Cow::Owned)
}

fn call_prepared_with_vm_multi_args(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function: &PreparedFunction<'_>,
    args: &[Val],
) -> Result<Val, String> {
    use crate::lang::runtime::vm::CallTarget;
    // A callback's arguments are prepared as any call's are: a parameter
    // consumes a Result unless it is lazy or declared `Result`. A halt in
    // the callback stays a halt.
    let halted = |vm: &mut crate::lang::runtime::vm::VirtualMachine, kind: &str, vm_error| {
        vm.record_halt(&vm_error);
        format!("{}: {}", kind, vm_error)
    };
    match function {
        PreparedFunction::Named(name) => {
            if let Some(HotResult::Ok(value)) =
                crate::lang::runtime::vm::native_numeric_callback(name, args)
            {
                return Ok(value);
            }
            if let Some(function_id) = vm
                .find_best_user_function_overload(name, args)
                .map_err(|vm_error| halted(vm, "Compiled function call failed", vm_error))?
            {
                let args = prepare_callback_args(vm, CallTarget::Function(function_id), args)
                    .map_err(|vm_error| halted(vm, "Compiled function call failed", vm_error))?;
                return vm
                    .execute_compiled_user_function(function_id, &args)
                    .map_err(|vm_error| halted(vm, "Compiled function call failed", vm_error));
            }

            let args = prepare_callback_args(vm, CallTarget::Native(name), args)
                .map_err(|vm_error| halted(vm, "VM function call failed", vm_error))?;
            vm.execute_function_call_by_name(name, &args)
                .map_err(|vm_error| halted(vm, "VM function call failed", vm_error))
        }
        PreparedFunction::CallableVal(function_val, cache) => {
            let args = prepare_callback_args(vm, CallTarget::Value(function_val), args)
                .map_err(|vm_error| halted(vm, "Lambda execution failed", vm_error))?;
            let args =
                match vm.try_jit_lambda_call_given(function_val, args.into_owned(), Some(cache)) {
                    Ok(Ok(result)) => return Ok(result),
                    Ok(Err(args)) => args,
                    // A compiled callback that halted already ran: don't run it
                    // again in the interpreter.
                    Err(vm_error) => return Err(halted(vm, "Lambda execution failed", vm_error)),
                };

            vm.execute_lambda(function_val, &args)
                .map_err(|vm_error| halted(vm, "Lambda execution failed", vm_error))
        }
        PreparedFunction::Invalid => Err(
            "Invalid function type. Expected string function name, function reference, or lambda."
                .to_string(),
        ),
    }
}

/// [`call_prepared_with_vm_multi_args`] for a caller that gives its
/// arguments up, as `reduce` gives its accumulator: an interpreted callee
/// binds them by moving, so a collection among them is then held by that
/// binding alone and a writer the callee passes it to writes it in place.
/// Compiled code gets them as they are too, and writes in place as well.
fn call_prepared_given(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function: &PreparedFunction<'_>,
    args: Vec<Val>,
) -> Result<Val, String> {
    use crate::lang::runtime::vm::{CallTarget, VirtualMachine};
    let halted = |vm: &mut VirtualMachine, kind: &str, vm_error| {
        vm.record_halt(&vm_error);
        format!("{}: {}", kind, vm_error)
    };
    // Only a Result needs preparing for the callee's parameters.
    let prepare = |vm: &mut VirtualMachine, target: CallTarget<'_>, args: Vec<Val>| {
        if args.iter().any(VirtualMachine::is_result_shaped) {
            vm.prepare_call_args(target, args)
        } else {
            Ok(args)
        }
    };
    match function {
        PreparedFunction::Named(name) => {
            if let Some(HotResult::Ok(value)) =
                crate::lang::runtime::vm::native_numeric_callback(name, &args)
            {
                return Ok(value);
            }
            if let Some(function_id) = vm
                .find_best_user_function_overload(name, &args)
                .map_err(|vm_error| halted(vm, "Compiled function call failed", vm_error))?
            {
                let args = prepare(vm, CallTarget::Function(function_id), args)
                    .map_err(|vm_error| halted(vm, "Compiled function call failed", vm_error))?;
                return vm
                    .execute_compiled_user_function_given(function_id, args)
                    .map_err(|vm_error| halted(vm, "Compiled function call failed", vm_error));
            }

            let args = prepare(vm, CallTarget::Native(name), args)
                .map_err(|vm_error| halted(vm, "VM function call failed", vm_error))?;
            vm.execute_function_call_by_name(name, &args)
                .map_err(|vm_error| halted(vm, "VM function call failed", vm_error))
        }
        PreparedFunction::CallableVal(function_val, cache) => {
            let args = prepare(vm, CallTarget::Value(function_val), args)
                .map_err(|vm_error| halted(vm, "Lambda execution failed", vm_error))?;
            // Compiled code gets the arguments as they are, so it writes in
            // place what the interpreter would.
            let args = match vm.try_jit_lambda_call_given(function_val, args, Some(cache)) {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(back)) => back,
                // A compiled callback that halted already ran: don't
                // run it again in the interpreter.
                Err(vm_error) => {
                    return Err(halted(vm, "Lambda execution failed", vm_error));
                }
            };

            vm.execute_lambda_args(function_val, args.into())
                .map_err(|vm_error| halted(vm, "Lambda execution failed", vm_error))
        }
        PreparedFunction::Invalid => Err(
            "Invalid function type. Expected string function name, function reference, or lambda."
                .to_string(),
        ),
    }
}

/// How a callback gets the entries of a Map from the functions that call it
/// with one thing at a time (`some`, `all`, `find-first`, `for-each`,
/// `mapcat`).
#[derive(Clone, Copy, PartialEq)]
enum EntryArgs {
    /// `[key, value]`, to a callback that takes one argument.
    Pair,
    /// The key and the value, to a callback that takes two, as `map` and
    /// `filter` pass them.
    KeyAndValue,
}

impl EntryArgs {
    /// What `function` takes. A function that takes one argument as well as
    /// two gets the pair. `entry` is any entry of the Map.
    fn of(
        vm: &mut crate::lang::runtime::vm::VirtualMachine,
        function: &PreparedFunction<'_>,
        entry: (&Val, &Val),
    ) -> Self {
        let mut named = |name: &str| {
            let pair = [Val::vec_empty()];
            let both = [entry.0.clone(), entry.1.clone()];
            if !vm.takes_args(name, &pair) && vm.takes_args(name, &both) {
                Self::KeyAndValue
            } else {
                Self::Pair
            }
        };
        match function {
            PreparedFunction::Named(name) => named(name),
            PreparedFunction::CallableVal(value, _) => {
                let lambda = match value {
                    Val::Box(boxed) => boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>(),
                    _ => None,
                };
                match lambda {
                    Some(lambda) => match &lambda.overloads {
                        Some(name) => named(name),
                        None if lambda.parameters.len() == 2 => Self::KeyAndValue,
                        None => Self::Pair,
                    },
                    None => Self::Pair,
                }
            }
            PreparedFunction::Invalid => Self::Pair,
        }
    }
}

/// Call `function` with each entry of `map` in turn (see [`EntryArgs`]) and
/// its result with `disposition` applied, until `each` answers `Some`.
fn for_each_entry<T>(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function: &PreparedFunction<'_>,
    map: &ValIndexMap,
    disposition: OnErrDisposition,
    mut each: impl FnMut((&Val, &Val), Val) -> Result<Option<T>, String>,
) -> Result<Option<T>, String> {
    let Some(first) = map.iter().next() else {
        return Ok(None);
    };
    let entry_args = EntryArgs::of(vm, function, first);
    for (key, value) in map.iter() {
        let both = [key.clone(), value.clone()];
        let result = match entry_args {
            EntryArgs::Pair => call_prepared_with_vm(vm, function, &Val::vec(both.to_vec())),
            EntryArgs::KeyAndValue => call_prepared_with_vm_multi_args(vm, function, &both),
        }?;
        let result = apply_onerr_disposition(vm, result, disposition)?;
        if let Some(found) = each((key, value), result)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Helper function to call a function with VM context
pub fn call_function_with_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function_val: &Val,
    arg: &Val,
) -> Result<Val, String> {
    let function = prepare_function(function_val);
    call_prepared_with_vm(vm, &function, arg)
}

/// Count elements in a collection
pub fn count(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/count", args, 1);

    match crate::val::as_fields(&args[0]) {
        Val::Vec(v) => HotResult::Ok(Val::Int(v.len() as i64)),
        Val::Map(m) => HotResult::Ok(Val::Int(m.len() as i64)),
        Val::Str(s) => HotResult::Ok(Val::Int(s.chars().count() as i64)),
        _ => HotResult::Err(Val::from("count requires a collection")),
    }
}

/// Get first element of a collection
pub fn first(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/first", args, 1);

    match &args[0] {
        Val::Vec(v) => {
            if v.is_empty() {
                HotResult::Ok(Val::Null)
            } else {
                HotResult::Ok(v[0].clone())
            }
        }
        Val::Str(s) => match s.chars().next() {
            Some(c) => HotResult::Ok(Val::from(c.to_string())),
            None => HotResult::Ok(Val::Null),
        },
        _ => HotResult::Err(Val::from("first requires a collection")),
    }
}

/// Get last element of a collection
pub fn last(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/last", args, 1);

    match &args[0] {
        Val::Vec(v) => {
            if v.is_empty() {
                HotResult::Ok(Val::Null)
            } else {
                HotResult::Ok(v[v.len() - 1].clone())
            }
        }
        Val::Str(s) => match s.chars().last() {
            Some(c) => HotResult::Ok(Val::from(c.to_string())),
            None => HotResult::Ok(Val::Null),
        },
        _ => HotResult::Err(Val::from("last requires a collection")),
    }
}

/// Get nth element of a collection (0-indexed)
/// `s` without its first `n` characters, or empty when it has no more than
/// that. Stops after `n` characters, so it never costs the rest of `s`.
fn skip_chars(s: &str, n: usize) -> &str {
    let mut chars = s.chars();
    if n > 0 && chars.nth(n - 1).is_none() {
        return "";
    }
    chars.as_str()
}

/// The first `n` characters of `s`, or all of it when it has no more than that.
fn take_chars(s: &str, n: usize) -> &str {
    &s[..s.len() - skip_chars(s, n).len()]
}

pub fn nth(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/nth", args, 2);

    let index = match &args[1] {
        Val::Int(i) => *i as usize,
        _ => return HotResult::Err(Val::from("nth requires an integer index")),
    };

    match &args[0] {
        Val::Vec(v) => {
            if index < v.len() {
                HotResult::Ok(v[index].clone())
            } else {
                HotResult::Ok(Val::Null)
            }
        }
        Val::Str(s) => match s.chars().nth(index) {
            Some(c) => HotResult::Ok(Val::from(c.to_string())),
            None => HotResult::Ok(Val::Null),
        },
        _ => HotResult::Err(Val::from("nth requires a collection")),
    }
}

/// Add what one `mapcat` callback returned to `result`: the items of a Vec,
/// or any other value as it is.
fn push_flat(result: &mut Vec<Val>, value: Val) -> Result<(), String> {
    let added = match &value {
        Val::Vec(items) => items.len(),
        _ => 1,
    };
    crate::lang::runtime::limits::check_collection_size(
        "mapcat",
        result.len().saturating_add(added),
    )
    .map_err(|error| error.to_string())?;
    match value {
        Val::Vec(items) => result.extend(Arc::unwrap_or_clone(items)),
        single => result.push(single),
    }
    Ok(())
}

/// Map a function over a collection and concatenate the results
pub fn mapcat(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    let disposition = match parse_onerr_disposition("::hot::coll/mapcat", args, 2) {
        Ok(disposition) => disposition,
        Err(err) => return HotResult::Err(err),
    };

    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];

    tracing::debug!(
        "VM: mapcat_vm_aware called with collection: {:?}, function: {:?}",
        collection,
        function_val
    );

    // Null collections map to an empty vector.
    if matches!(collection, Val::Null) {
        tracing::debug!("VM: mapcat_vm_aware - collection is null, returning empty vector");
        return HotResult::Ok(Val::vec(vec![]));
    }

    match collection {
        Val::Vec(items) => {
            let function = prepare_function(function_val);
            let mut result = Vec::with_capacity(items.len());
            for item in items.iter() {
                let mapped = call_prepared_with_vm(vm, &function, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                    .and_then(|val| push_flat(&mut result, val));
                if let Err(err) = mapped {
                    return HotResult::Err(Val::from(format!(
                        "Mapcat function call failed: {}",
                        err
                    )));
                }
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Map(map) => {
            let function = prepare_function(function_val);
            let mut result = Vec::with_capacity(map.len());
            let mapped = for_each_entry(vm, &function, map, disposition, |_, val| {
                push_flat(&mut result, val).map(|()| None::<()>)
            });
            match mapped {
                Ok(_) => HotResult::Ok(Val::vec(result)),
                Err(err) => {
                    HotResult::Err(Val::from(format!("Mapcat function call failed: {}", err)))
                }
            }
        }
        _ => HotResult::Err(Val::from("mapcat requires a collection")),
    }
}

/// Helper function to call a function with VM context using multiple arguments
pub fn call_function_with_vm_multi_args(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function_val: &Val,
    args: &[Val],
) -> Result<Val, String> {
    let function = prepare_function(function_val);
    call_prepared_with_vm_multi_args(vm, &function, args)
}

/// Filter a collection using a predicate function (VM-aware version)
pub fn filter(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/filter expects 2 arguments, got {}",
            args.len()
        )));
    }

    // Enforce coll-first ordering: (coll, predicate)
    let collection = crate::val::as_fields(&args[0]);
    let predicate_val = &args[1];

    tracing::debug!(
        "VM: filter called with collection: {:?}, predicate: {:?}",
        collection,
        predicate_val
    );

    // Null collections map to an empty vector.
    if matches!(collection, Val::Null) {
        tracing::debug!("VM: filter - collection is null, returning empty vector");
        return HotResult::Ok(Val::vec(vec![]));
    }

    match collection {
        Val::Vec(items) => {
            let predicate = prepare_function(predicate_val);
            let mut result = Vec::with_capacity(items.len());

            // Apply predicate to each item and keep those that return truthy
            for item in items.iter() {
                // Call the predicate function with the item using VM context
                let predicate_result = match call_prepared_with_vm(vm, &predicate, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Filter predicate call failed: {}",
                            err
                        )));
                    }
                };

                // Check if result is truthy using the standardized is_truthy method
                let is_truthy = predicate_result.is_truthy();

                // Debug logging for test functions
                if let Val::Str(item_str) = item
                    && item_str.starts_with("test-")
                {
                    tracing::debug!(
                        "VM: filter predicate result for '{}': {:?} (truthy: {})",
                        item_str,
                        predicate_result,
                        is_truthy
                    );
                }

                if is_truthy {
                    result.push(item.clone());
                }
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Map(map) => {
            let predicate = prepare_function(predicate_val);
            let mut result = Vec::with_capacity(map.len());

            // Apply predicate to each key-value pair and keep those that return truthy
            for (key, value) in map.iter() {
                // Call the predicate function with key and value using VM context
                let predicate_result = match call_prepared_with_vm_multi_args(
                    vm,
                    &predicate,
                    &[key.clone(), value.clone()],
                )
                .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Filter predicate call failed: {}",
                            err
                        )));
                    }
                };

                // Check if result is truthy using the standardized is_truthy method
                let is_truthy = predicate_result.is_truthy();

                if is_truthy {
                    // Include the key-value pair as a vector [key, value]
                    result.push(Val::vec(vec![key.clone(), value.clone()]));
                }
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Str(s) => {
            let predicate = prepare_function(predicate_val);
            let mut result = Vec::new();

            // Apply predicate to each character and keep those that return truthy
            for ch in s.chars() {
                let char_val = Val::from(ch.to_string());

                // Call the predicate function with the character using VM context
                let predicate_result = match call_prepared_with_vm(vm, &predicate, &char_val)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Filter predicate call failed: {}",
                            err
                        )));
                    }
                };

                // Check if result is truthy using the standardized is_truthy method
                let is_truthy = predicate_result.is_truthy();

                if is_truthy {
                    result.push(char_val);
                }
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Box(boxed) => {
            // Check if it's an iterator
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                let predicate = prepare_function(predicate_val);
                let mut result = Vec::new();

                // Iterate over all values from the iterator
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "Filter: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "Filter: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }

                    // Apply the predicate to each value
                    let predicate_result = match call_prepared_with_vm(vm, &predicate, &value)
                        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                    {
                        Ok(val) => val,
                        Err(err) => {
                            return HotResult::Err(Val::from(format!(
                                "Filter predicate call failed: {}",
                                err
                            )));
                        }
                    };

                    if predicate_result.is_truthy() {
                        check_limit!(limits::check_collection_size("filter", result.len() + 1));
                        result.push(value);
                    }
                }

                HotResult::Ok(Val::vec(result))
            } else {
                HotResult::Err(Val::from(
                    "Filter function expects a collection (Vec, Map, Str, or Iter)".to_string(),
                ))
            }
        }
        _ => HotResult::Err(Val::from(
            "Filter function expects a collection (Vec, Map, Str, or Iter)".to_string(),
        )),
    }
}

/// Map a function over a collection
/// This is a simplified version that works with basic collections
/// Map function over a collection (VM-aware version)
pub fn map(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    let disposition = match parse_onerr_disposition("::hot::coll/map", args, 2) {
        Ok(disposition) => disposition,
        Err(err) => return HotResult::Err(err),
    };

    // Enforce coll-first ordering: (coll, func)
    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];

    tracing::debug!(
        "VM: map_vm_aware called with collection: {:?}, function: {:?}",
        collection,
        function_val
    );

    // Null collections map to an empty vector.
    if matches!(collection, Val::Null) {
        tracing::debug!("VM: map_vm_aware - collection is null, returning empty vector");
        return HotResult::Ok(Val::vec(vec![]));
    }

    match collection {
        Val::Vec(items) => {
            let function = prepare_function(function_val);
            let mut result = Vec::with_capacity(items.len());

            // Apply function to each item
            for item in items.iter() {
                // Call the function with the item using VM context
                let function_result = match call_prepared_with_vm(vm, &function, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Map function call failed: {}",
                            err
                        )));
                    }
                };

                result.push(function_result);
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Map(map) => {
            let function = prepare_function(function_val);
            let mut result = Vec::with_capacity(map.len());

            // Apply function to each key-value pair
            for (key, value) in map.iter() {
                // Call the function with key and value using VM context
                let function_result = match call_prepared_with_vm_multi_args(
                    vm,
                    &function,
                    &[key.clone(), value.clone()],
                )
                .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Map function call failed: {}",
                            err
                        )));
                    }
                };

                result.push(function_result);
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Str(s) => {
            let function = prepare_function(function_val);
            let mut result = Vec::new();

            // Apply function to each character
            for ch in s.chars() {
                let char_val = Val::from(ch.to_string());

                // Call the function with the character using VM context
                let function_result = match call_prepared_with_vm(vm, &function, &char_val)
                    .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Map function call failed: {}",
                            err
                        )));
                    }
                };

                result.push(function_result);
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Box(boxed) => {
            // Check if it's an iterator
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                let function = prepare_function(function_val);
                let mut result = Vec::new();

                // Iterate over all values from the iterator
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "Map: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "Map: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }

                    // Apply the function to each value
                    let function_result = match call_prepared_with_vm(vm, &function, &value)
                        .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                    {
                        Ok(val) => val,
                        Err(err) => {
                            return HotResult::Err(Val::from(format!(
                                "Map function call failed: {}",
                                err
                            )));
                        }
                    };

                    check_limit!(limits::check_collection_size("map", result.len() + 1));
                    result.push(function_result);
                }

                HotResult::Ok(Val::vec(result))
            } else {
                HotResult::Err(Val::from(
                    "Map function expects a collection (Vec, Map, Str, or Iter)".to_string(),
                ))
            }
        }
        _ => HotResult::Err(Val::from(
            "Map function expects a collection (Vec, Map, Str, or Iter)".to_string(),
        )),
    }
}

/// Get the length of a collection
pub fn length(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/length", args, 1);

    match collection_length(&args[0]) {
        Some(len) => HotResult::Ok(Val::Int(len as i64)),
        None => HotResult::Err(Val::from(
            "length expects collection (Vec, Map, Str, or Bytes)".to_string(),
        )),
    }
}

/// What `length` gives `val`: its element count, or `None` when it isn't a
/// collection. Compiled code counts with it too.
pub fn collection_length(val: &Val) -> Option<usize> {
    match crate::val::as_collection(val)? {
        Val::Vec(v) => Some(v.len()),
        Val::Map(m) => Some(m.len()),
        Val::Str(s) => Some(s.chars().count()),
        Val::Bytes(b) => Some(b.len()),
        _ => None,
    }
}

/// Get a value from a collection by key/index
/// Works on Map (by key), Vec (by index), Str (by index), and Bytes (by index)
/// 2-arity: get(coll, key) - returns null if not found
/// 3-arity: get(coll, key, not-found) - returns not-found value if not found
pub fn get(args: &[Val]) -> HotResult<Val> {
    if args.len() < 2 || args.len() > 3 {
        return HotResult::Err(Val::from(
            "::hot::coll/get expects 2 or 3 arguments (coll, key, [not-found])".to_string(),
        ));
    }

    let Some(coll) = crate::val::as_collection(&args[0]) else {
        return HotResult::Err(Val::from(
            "::hot::coll/get expects a collection (Map, Vec, Str, or Bytes)".to_string(),
        ));
    };
    let key = &args[1];
    let not_found = if args.len() == 3 {
        args[2].clone()
    } else {
        Val::Null
    };

    match coll {
        Val::Map(m) => {
            // Map lookup by key
            match m.get(key) {
                Some(v) => HotResult::Ok(v.clone()),
                None => HotResult::Ok(not_found),
            }
        }
        Val::Vec(v) => {
            // Vec lookup by integer index
            let index = match key {
                Val::Int(i) => {
                    if *i < 0 {
                        return HotResult::Ok(not_found);
                    }
                    *i as usize
                }
                _ => {
                    return HotResult::Err(Val::from(
                        "::hot::coll/get: Vec index must be an Int".to_string(),
                    ));
                }
            };
            match v.get(index) {
                Some(val) => HotResult::Ok(val.clone()),
                None => HotResult::Ok(not_found),
            }
        }
        Val::Str(s) => {
            // Str lookup by integer index, returns single character string
            let index = match key {
                Val::Int(i) => {
                    if *i < 0 {
                        return HotResult::Ok(not_found);
                    }
                    *i as usize
                }
                _ => {
                    return HotResult::Err(Val::from(
                        "::hot::coll/get: Str index must be an Int".to_string(),
                    ));
                }
            };
            match s.chars().nth(index) {
                Some(c) => HotResult::Ok(Val::from(c.to_string())),
                None => HotResult::Ok(not_found),
            }
        }
        Val::Bytes(b) => {
            // Bytes lookup by integer index, returns single byte as Int
            let index = match key {
                Val::Int(i) => {
                    if *i < 0 {
                        return HotResult::Ok(not_found);
                    }
                    *i as usize
                }
                _ => {
                    return HotResult::Err(Val::from(
                        "::hot::coll/get: Bytes index must be an Int".to_string(),
                    ));
                }
            };
            match b.get(index) {
                Some(byte) => HotResult::Ok(Val::Int(*byte as i64)),
                None => HotResult::Ok(not_found),
            }
        }
        _ => HotResult::Err(Val::from(
            "::hot::coll/get expects collection (Map, Vec, Str, or Bytes)".to_string(),
        )),
    }
}

/// A writer that takes its arguments by value. It writes its first argument
/// in place when nothing else holds that collection's storage, and on a copy
/// otherwise (`Arc::make_mut`), so a caller that still holds the collection
/// keeps its contents.
pub type OwningFn = fn(Vec<Val>) -> HotResult<Val>;

/// The by-value form of the native `name`, for a caller that owns `args`.
/// Each has a borrowing form of the same name in the hotlib map, which copies
/// its arguments and calls this one.
pub fn owning_writer(name: &str, args: &[Val]) -> Option<OwningFn> {
    match name {
        "::hot::coll/assoc" => Some(assoc_owned),
        "::hot::coll/concat" if !concat_converts(args) => Some(concat_owned),
        "::hot::coll/assoc-in" => Some(assoc_in_owned),
        "::hot::coll/merge" => Some(merge_owned),
        "::hot::coll/delete" => Some(delete_owned),
        _ => None,
    }
}

/// Associate a key-value pair with a map, returning a new map
/// Works only on Map. Creates a new map with the key-value pair added.
/// A constructed value keeps its type, like deep-path assignment.
pub fn assoc(args: &[Val]) -> HotResult<Val> {
    assoc_owned(args.to_vec())
}

/// [`assoc`] on arguments it owns: the map is written in place when nothing
/// else holds it.
pub fn assoc_owned(mut args: Vec<Val>) -> HotResult<Val> {
    if args.len() != 3 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/assoc expects 3 arguments (map, key, value), got {}",
            args.len()
        )));
    }
    crate::validate_expansion!("assoc map key", std::slice::from_ref(&args[1]));

    let (Some(value), Some(key), Some(mut map)) = (args.pop(), args.pop(), args.pop()) else {
        return HotResult::Err(Val::from("::hot::coll/assoc expects 3 arguments"));
    };
    match crate::val::with_fields_mut(&mut map, |fields| {
        fields.insert(key, value);
    }) {
        Some(()) => HotResult::Ok(map),
        None => HotResult::Err(Val::from(
            "::hot::coll/assoc expects a Map as the first argument".to_string(),
        )),
    }
}

/// Whether `concat` has to turn an argument into text, or look at its type,
/// to join these: a type of the program can say how its values read as a Str.
/// Strings, numbers, bytes, bools and nulls don't, nor do Vecs or Bytes on
/// their own.
pub(crate) fn concat_converts(args: &[Val]) -> bool {
    let text = args.iter().any(|arg| matches!(arg, Val::Str(_)));
    args.iter().any(|arg| match arg {
        Val::Str(_) | Val::Int(_) | Val::Dec(_) | Val::Bool(_) | Val::Byte(_) | Val::Null => false,
        Val::Vec(_) | Val::Bytes(_) => text,
        Val::Map(_) | Val::Box(_) => true,
    })
}

/// Concatenate collections. With a string among them, the others join it as
/// `Str(value)` reads.
pub fn concat_in_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    // A value of a declared type over a Str (`UserId("a")`) is a string.
    let text = args
        .iter()
        .any(|arg| matches!(crate::val::as_scalar(arg), Val::Str(_)));
    if !text || !concat_converts(args) {
        return concat(args);
    }
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        parts.push(match arg {
            Val::Str(_) | Val::Byte(_) | Val::Null => arg.clone(),
            _ => match text_of(vm, arg) {
                Ok(text) => text,
                Err(error) => return HotResult::Err(error),
            },
        });
    }
    concat_owned(parts)
}

/// `Str(value)`, as a call of it in Hot answers.
fn text_of(vm: &mut crate::lang::runtime::vm::VirtualMachine, value: &Val) -> Result<Val, Val> {
    match crate::lang::hot::r#type::str_constructor(vm, std::slice::from_ref(value)) {
        HotResult::Ok(text) => vm
            .unwrap_result_if_ok(&text)
            .map_err(|error| Val::from(error.to_string())),
        HotResult::Err(error) => Err(error),
    }
}

/// Concatenate collections that need no conversion (see [`concat_converts`]).
pub fn concat(args: &[Val]) -> HotResult<Val> {
    concat_owned(args.to_vec())
}

/// [`concat`] on arguments it owns: the first Vec or Bytes, or a long first
/// string, is extended in place when nothing else holds it.
pub fn concat_owned(mut args: Vec<Val>) -> HotResult<Val> {
    if args.len() < 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/concat expects at least 2 arguments, got {}",
            args.len()
        )));
    }

    // Null arguments are ignored.
    let all = |takes: fn(&Val) -> bool| args.iter().all(|arg| takes(arg) || *arg == Val::Null);
    if args.iter().any(|arg| matches!(arg, Val::Str(_))) {
        let mut result = JoinedText::from_parts(&mut args);
        for arg in &args {
            let text = match arg {
                Val::Str(text) => text.clone(),
                Val::Null => continue,
                // A byte joins a string as its number.
                Val::Byte(byte) => byte.to_string().into(),
                other => {
                    match crate::lang::hot::r#type::str_internal(std::slice::from_ref(other)) {
                        HotResult::Ok(Val::Str(text)) => text,
                        HotResult::Ok(other) => other.to_string().into(),
                        HotResult::Err(error) => return HotResult::Err(error),
                    }
                }
            };
            check_limit!(limits::check_string_bytes(
                "concat",
                result.text.len().saturating_add(text.len())
            ));
            result.text.push_str(&text);
        }
        HotResult::Ok(result.into_val())
    } else if all(|arg| matches!(arg, Val::Bytes(_))) {
        let bytes: usize = args
            .iter()
            .map(|arg| match arg {
                Val::Bytes(bytes) => bytes.len(),
                _ => 0,
            })
            .sum();
        check_limit!(limits::check_alloc_bytes("concat", bytes));
        let mut parts = args.into_iter().filter(|arg| !matches!(arg, Val::Null));
        let Some(Val::Bytes(mut result)) = parts.next() else {
            return HotResult::Ok(Val::bytes(Vec::new()));
        };
        let bytes = crate::val::make_mut(&mut result);
        for part in parts {
            if let Val::Bytes(more) = part {
                bytes.extend(more.iter());
            }
        }
        HotResult::Ok(Val::Bytes(result))
    } else if all(|arg| matches!(arg, Val::Vec(_))) {
        let items: usize = args
            .iter()
            .map(|arg| match arg {
                Val::Vec(items) => items.len(),
                _ => 0,
            })
            .sum();
        check_limit!(limits::check_collection_size("concat", items));
        let mut parts = args.into_iter().filter(|arg| !matches!(arg, Val::Null));
        let Some(Val::Vec(mut result)) = parts.next() else {
            return HotResult::Ok(Val::vec(Vec::new()));
        };
        let items = crate::val::make_mut(&mut result);
        for part in parts {
            if let Val::Vec(more) = part {
                items.extend(more.iter().cloned());
            }
        }
        HotResult::Ok(Val::Vec(result))
    } else {
        tracing::error!("VM: concat unsupported argument mix: {:?}", args);
        HotResult::Err(Val::from(
            "concat expects all arguments to be strings, vectors, or bytes".to_string(),
        ))
    }
}

// first and last functions are already defined above

/// Merge two maps
pub fn merge(args: &[Val]) -> HotResult<Val> {
    merge_owned(args.to_vec())
}

/// [`merge`] on arguments it owns: the left map is written in place when
/// nothing else holds it.
///
/// The merge walks the right map and reaches into the left one only at the
/// keys the right one has, so the right map's shape bounds the work and is
/// the one measured. Measuring the left one too would read all of a map on
/// every merge into it, which is what writing it in place avoids.
pub fn merge_owned(mut args: Vec<Val>) -> HotResult<Val> {
    validate_args!("::hot::coll/merge", &args, 2);
    crate::validate_expansion!("deep merge", &args[1..2]);

    match (
        crate::val::as_fields(&args[0]),
        crate::val::as_fields(&args[1]),
    ) {
        (Val::Map(_), Val::Map(_)) => {
            let (Some(right), Some(left)) = (args.pop(), args.pop()) else {
                return HotResult::Err(Val::from("merge expects two maps"));
            };
            HotResult::Ok(merge_fields(left, &right))
        }
        _ => HotResult::Err(Val::from("merge expects two maps")),
    }
}

/// `Val::merge`'s deep merge, seen through constructed values: a typed value
/// merges its fields and keeps its type (`merge(server, {port: 2})` is still
/// a `Server`). The left map's key order wins, and a non-map right value
/// replaces the left one. The left value is written in place, at every
/// level, where nothing else holds it.
fn merge_fields(mut a: Val, b: &Val) -> Val {
    let Val::Map(right) = crate::val::as_fields(b) else {
        return b.clone();
    };
    let merged = crate::val::with_fields_mut(&mut a, |left| {
        for (key, value) in right.iter() {
            match left.get_mut(key) {
                Some(existing) => {
                    let taken = std::mem::replace(existing, Val::Null);
                    *existing = merge_fields(taken, value);
                }
                None => {
                    left.insert(key.clone(), value.clone());
                }
            }
        }
    });
    match merged {
        Some(()) => a,
        None => b.clone(),
    }
}

pub fn reduce(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 3 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/reduce expects 3 arguments, got {}",
            args.len()
        )));
    }

    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];
    let init_val = &args[2];

    tracing::debug!(
        "VM: reduce_vm_aware called with collection: {:?}, function: {:?}, init: {:?}",
        collection,
        function_val,
        init_val
    );

    // Null collections reduce to the initial value.
    if matches!(collection, Val::Null) {
        tracing::debug!("VM: reduce_vm_aware - collection is null, returning init value");
        return HotResult::Ok(init_val.clone());
    }

    let function = prepare_function(function_val);
    match collection {
        Val::Vec(items) => {
            let mut accumulator = init_val.clone();

            for item in items.iter() {
                // The accumulator is the reducer's to keep: nothing here
                // holds it while the reducer runs.
                let given = std::mem::replace(&mut accumulator, Val::Null);
                let function_result =
                    match call_prepared_given(vm, &function, vec![given, item.clone()])
                        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                    {
                        Ok(val) => val,
                        Err(err) => {
                            return HotResult::Err(Val::from(format!(
                                "Reduce function call failed: {}",
                                err
                            )));
                        }
                    };

                if is_reduced(&function_result) {
                    return HotResult::Ok(unwrap_reduced(function_result));
                }

                accumulator = function_result;
            }

            HotResult::Ok(accumulator)
        }
        Val::Map(map) => {
            let mut accumulator = init_val.clone();

            for (key, value) in map.iter() {
                let pair = Val::vec(vec![key.clone(), value.clone()]);
                let given = std::mem::replace(&mut accumulator, Val::Null);
                let function_result = match call_prepared_given(vm, &function, vec![given, pair])
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Reduce function call failed: {}",
                            err
                        )));
                    }
                };

                if is_reduced(&function_result) {
                    return HotResult::Ok(unwrap_reduced(function_result));
                }

                accumulator = function_result;
            }

            HotResult::Ok(accumulator)
        }
        Val::Box(boxed) => {
            // Check if it's an iterator
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                let mut accumulator = init_val.clone();

                // Iterate over all values from the iterator
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "Reduce: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "Reduce: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }
                    let given = std::mem::replace(&mut accumulator, Val::Null);
                    let function_result =
                        match call_prepared_given(vm, &function, vec![given, value]).and_then(
                            |val| apply_onerr_disposition(vm, val, OnErrDisposition::Force),
                        ) {
                            Ok(val) => val,
                            Err(err) => {
                                return HotResult::Err(Val::from(format!(
                                    "Reduce function call failed: {}",
                                    err
                                )));
                            }
                        };

                    if is_reduced(&function_result) {
                        return HotResult::Ok(unwrap_reduced(function_result));
                    }

                    accumulator = function_result;
                }

                HotResult::Ok(accumulator)
            } else {
                HotResult::Err(Val::from(
                    "Reduce requires a collection (Vec, Map, or Iter)".to_string(),
                ))
            }
        }
        _ => HotResult::Err(Val::from(
            "Reduce requires a collection (Vec, Map, or Iter)".to_string(),
        )),
    }
}

/// Check if any element in the collection satisfies the predicate (VM-aware version)
pub fn some(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/some expects 2 arguments, got {}",
            args.len()
        )));
    }

    let collection = crate::val::as_fields(&args[0]);
    let predicate_val = &args[1];

    tracing::debug!(
        "VM: some_vm_aware called with collection: {:?}, predicate: {:?}",
        collection,
        predicate_val
    );

    // Special debug for calls from is-test
    if matches!(collection, Val::Null) {
        tracing::debug!(
            "VM: some_vm_aware received NULL collection - this suggests a variable scoping issue"
        );
    }

    // Handle null collection - return false
    if matches!(collection, Val::Null) {
        tracing::debug!("VM: some_vm_aware - collection is null, returning false");
        return HotResult::Ok(Val::Bool(false));
    }

    let predicate = prepare_function(predicate_val);
    match collection {
        Val::Vec(items) => {
            // Apply predicate to each item and return true if any is truthy
            for item in items.iter() {
                // Call the predicate with the item using VM context
                let predicate_result = match call_prepared_with_vm(vm, &predicate, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Some predicate call failed: {}",
                            err
                        )));
                    }
                };

                // Check if the result is truthy
                if is_truthy(&predicate_result) {
                    return HotResult::Ok(Val::Bool(true));
                }
            }

            HotResult::Ok(Val::Bool(false))
        }
        Val::Map(map) => {
            let found = for_each_entry(vm, &predicate, map, OnErrDisposition::Force, |_, val| {
                Ok(is_truthy(&val).then_some(()))
            });
            match found {
                Ok(found) => HotResult::Ok(Val::Bool(found.is_some())),
                Err(err) => {
                    HotResult::Err(Val::from(format!("Some predicate call failed: {}", err)))
                }
            }
        }
        Val::Box(boxed) => {
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "some: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "some: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }

                    let predicate_result = match call_prepared_with_vm(vm, &predicate, &value)
                        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                    {
                        Ok(val) => val,
                        Err(err) => {
                            return HotResult::Err(Val::from(format!(
                                "Some predicate call failed: {}",
                                err
                            )));
                        }
                    };

                    if is_truthy(&predicate_result) {
                        return HotResult::Ok(Val::Bool(true));
                    }
                }

                HotResult::Ok(Val::Bool(false))
            } else {
                HotResult::Err(Val::from("some requires a collection (Vec, Map, or Iter)"))
            }
        }
        _ => HotResult::Err(Val::from("some requires a collection (Vec, Map, or Iter)")),
    }
}

/// Helper function to check if a value is truthy (the language-wide
/// Val::is_truthy semantics: only false, null, and Err are falsy).
fn is_truthy(val: &Val) -> bool {
    val.is_truthy()
}

/// Check if a value is a Reduced wrapper (short-circuit signal for reduce).
fn is_reduced(val: &Val) -> bool {
    if let Val::Map(m) = val
        && let Some(Val::Str(tn)) = m.get(&Val::from("$type"))
    {
        return &**tn == "::hot::coll/Reduced";
    }
    false
}

/// Unwrap a Reduced value, extracting the inner value from $val.value.
fn unwrap_reduced(val: Val) -> Val {
    if let Val::Map(m) = &val
        && let Some(Val::Map(inner_map)) = m.get(&Val::from("$val"))
        && let Some(inner) = inner_map.get(&Val::from("value"))
    {
        return inner.clone();
    }
    val
}

/// Find the first element in a collection that satisfies a predicate (short-circuits).
pub fn find_first(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/find_first expects 2 arguments, got {}",
            args.len()
        )));
    }

    let collection = crate::val::as_fields(&args[0]);
    let predicate_val = &args[1];

    if matches!(collection, Val::Null) {
        return HotResult::Ok(Val::Null);
    }

    let predicate = prepare_function(predicate_val);
    match collection {
        Val::Vec(items) => {
            for item in items.iter() {
                let predicate_result = match call_prepared_with_vm(vm, &predicate, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(val) => val,
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "find-first predicate call failed: {}",
                            err
                        )));
                    }
                };

                if is_truthy(&predicate_result) {
                    return HotResult::Ok(item.clone());
                }
            }

            HotResult::Ok(Val::Null)
        }
        Val::Map(map) => {
            let found = for_each_entry(
                vm,
                &predicate,
                map,
                OnErrDisposition::Force,
                |(key, value), val| {
                    Ok(is_truthy(&val).then(|| Val::vec(vec![key.clone(), value.clone()])))
                },
            );
            match found {
                Ok(found) => HotResult::Ok(found.unwrap_or(Val::Null)),
                Err(err) => HotResult::Err(Val::from(format!(
                    "find-first predicate call failed: {}",
                    err
                ))),
            }
        }
        Val::Box(boxed) => {
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "find-first: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "find-first: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }

                    let predicate_result = match call_prepared_with_vm(vm, &predicate, &value)
                        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                    {
                        Ok(val) => val,
                        Err(err) => {
                            return HotResult::Err(Val::from(format!(
                                "find-first predicate call failed: {}",
                                err
                            )));
                        }
                    };

                    if is_truthy(&predicate_result) {
                        return HotResult::Ok(value);
                    }
                }

                HotResult::Ok(Val::Null)
            } else {
                HotResult::Err(Val::from(
                    "find-first requires a collection (Vec, Map, or Iter)",
                ))
            }
        }
        _ => HotResult::Err(Val::from(
            "find-first requires a collection (Vec, Map, or Iter)",
        )),
    }
}

/// Apply a function to each element for its side effects; results are
/// forced through the strict-argument law (a callback Err halts, matching
/// `map`'s default) and then discarded. Accepts Vec, Map, Str, or Iter —
/// iterators are pulled lazily, so infinite sources work with `take`-style
/// callbacks that stop externally.
pub fn for_each(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::iter/for-each expects 2 arguments, got {}",
            args.len()
        )));
    }

    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];

    if matches!(collection, Val::Null) {
        return HotResult::Ok(Val::Null);
    }

    let function = prepare_function(function_val);
    let run = |vm: &mut crate::lang::runtime::vm::VirtualMachine, item: &Val| -> Result<(), Val> {
        match call_prepared_with_vm(vm, &function, item)
            .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
        {
            Ok(_) => Ok(()),
            Err(err) => Err(Val::from(format!("for-each function call failed: {}", err))),
        }
    };

    match collection {
        Val::Vec(items) => {
            for item in items.iter() {
                if let Err(e) = run(vm, item) {
                    return HotResult::Err(e);
                }
            }
            HotResult::Ok(Val::Null)
        }
        Val::Map(map) => {
            let done = for_each_entry(vm, &function, map, OnErrDisposition::Force, |_, _| {
                Ok(None::<()>)
            });
            match done {
                Ok(_) => HotResult::Ok(Val::Null),
                Err(err) => {
                    HotResult::Err(Val::from(format!("for-each function call failed: {}", err)))
                }
            }
        }
        Val::Str(s) => {
            for ch in s.chars() {
                let char_val = Val::from(ch.to_string());
                if let Err(e) = run(vm, &char_val) {
                    return HotResult::Err(e);
                }
            }
            HotResult::Ok(Val::Null)
        }
        Val::Box(boxed) => {
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "for-each: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "for-each: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }

                    if let Err(e) = run(vm, &value) {
                        return HotResult::Err(e);
                    }
                }

                HotResult::Ok(Val::Null)
            } else {
                HotResult::Err(Val::from(
                    "for-each requires a collection (Vec, Map, Str, or Iter)",
                ))
            }
        }
        _ => HotResult::Err(Val::from(
            "for-each requires a collection (Vec, Map, Str, or Iter)",
        )),
    }
}

/// Parallel map function with TRUE parallel execution using tokio
pub fn pmap(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    let disposition = match parse_onerr_disposition("::hot::coll/pmap", args, 2) {
        Ok(disposition) => disposition,
        Err(err) => return HotResult::Err(err),
    };

    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];
    let thread_count = vm.get_thread_count();

    tracing::debug!(
        "VM: pmap called with thread_count = {}, executing in parallel",
        thread_count
    );

    // Check if we're in a tokio runtime
    let has_runtime = tokio::runtime::Handle::try_current().is_ok();

    // pmap shares `map`'s failure contract: unhandled `fail()` / `cancel()`
    // in a per-item call propagates. The only difference is that pmap
    // first lets in-flight parallel work complete before propagating,
    // and always propagates the lowest-indexed halt so the observed
    // failure is deterministic regardless of scheduling.
    if !has_runtime {
        tracing::debug!("pmap: No tokio runtime available, running sequentially");
        return match collection {
            Val::Vec(items) => pmap_vec(vm, function_val, items, thread_count, disposition),
            Val::Map(map_val) => pmap_map(vm, function_val, map_val, thread_count, disposition),
            Val::Str(s) => pmap_str(vm, function_val, s, thread_count, disposition),
            _ => HotResult::Err(Val::from(format!(
                "::hot::coll/pmap expects collection (Vec, Map, or Str), got {:?}",
                collection
            ))),
        };
    }

    match collection {
        Val::Vec(items) => pmap_vec(vm, function_val, items, thread_count, disposition),
        Val::Map(map_val) => pmap_map(vm, function_val, map_val, thread_count, disposition),
        Val::Str(s) => pmap_str(vm, function_val, s, thread_count, disposition),
        _ => HotResult::Err(Val::from(format!(
            "::hot::coll/pmap expects collection (Vec, Map, or Str), got {:?}",
            collection
        ))),
    }
}

#[cfg(test)]
thread_local! {
    /// Worker threads `pmap` has started from this thread, so a test can
    /// tell a parallel run from a sequential one.
    pub(crate) static PMAP_WORKERS_STARTED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[derive(Clone)]
enum PmapHaltKind {
    Fail,
    Cancel,
}

#[derive(Clone)]
struct PmapHalt {
    msg: String,
    data: Val,
    kind: PmapHaltKind,
}

/// Parallel map over vector
fn pmap_vec(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function_val: &Val,
    items: &[Val],
    thread_count: usize,
    disposition: OnErrDisposition,
) -> HotResult<Val> {
    if items.is_empty() {
        return HotResult::Ok(Val::vec(vec![]));
    }

    // Callers using `pmap` for small I/O-bound batches (e.g. 2-3 HTTP/LLM calls)
    // expect concurrent execution up to `thread_count`, so a run's own VM
    // gives even two items their workers. Inside a `parallel` branch or
    // another `pmap`'s worker, a collection under two chunks' worth stays
    // sequential, as it was at every level before: a function that reaches
    // itself through a small `pmap` would otherwise multiply threads, and
    // their VMs, at each level of its recursion.
    let nested_small = vm.parallel_depth() > 0 && items.len() < thread_count.saturating_mul(2);
    if items.len() <= 1 || thread_count <= 1 || nested_small {
        let onerr = match disposition {
            OnErrDisposition::Force => onerr_variant_val("Force"),
            OnErrDisposition::Preserve => onerr_variant_val("Preserve"),
        };
        return map(vm, &[Val::vec(items.to_vec()), function_val.clone(), onerr]);
    }

    // Calculate chunk size
    let chunk_size = items.len().div_ceil(thread_count);

    // Workers are fresh VMs without this call's frames, so the callback
    // takes the captures it couldn't resolve at creation from here.
    let function_val_clone = vm.with_captures_resolved(function_val);

    // What each worker's VM starts with.
    let host_context = std::sync::Arc::new(vm.host_context_snapshot());
    let fork = match vm.fork(host_context.clone()) {
        Ok(fork) => std::sync::Arc::new(fork),
        Err(error) => return HotResult::Err(Val::from(error.to_string())),
    };

    // pmap mirrors `map`'s failure contract with a batch-completion twist:
    //   * Each worker runs its chunk; if a per-item call halts via `fail()`
    //     or `cancel()`, the worker stops that chunk early and records the
    //     halt (kind + msg + data + local index).
    //   * Other in-flight workers continue processing their own chunks so
    //     parallel work is not silently discarded.
    //   * After all workers join, the lowest-input-index halt (chunk
    //     order, then within-chunk order) is propagated on the parent VM
    //     via `set_failure` / `set_cancellation`, and we return
    //     HotResult::Err. The user observes the same halt they would
    //     have observed from a sequential `map`.
    //   * If no halt occurred, results are flattened in input order and
    //     returned as a Vec. Per-item `Result.Err` *values* (e.g. the
    //     callback explicitly returned a `Result.Err` via `if-err`)
    //     survive in the output just like `map`.
    //
    // To recover per item, the callback should use `if-err` (or
    // `try-call`) internally — same idiom as `map`.

    // Run the chunks on threads of their own, for true CPU parallelism.
    // We use parking_lot::Mutex so a panic inside a worker thread can't poison
    // the shared error/results slots and force the parent into a failure path.
    use parking_lot::Mutex;
    use std::sync::Arc as StdArc;

    // Capture Tokio runtime handle and CPU/blocking scopes so spawned threads
    // park the parent's RunSlot during native I/O and honor task-wait capacity.
    let tokio_handle = tokio::runtime::Handle::try_current().ok();
    let run_slot = crate::run_slots::current_run_slot();
    let blocking_pool = super::native_io::blocking_pool();
    // Preserve the caller's bundle resources across OS threads. In particular,
    // an empty scoped registry must not turn into the process-global registry.
    let resource_registry = crate::lang::hot::resource::get_registry();
    let tool_registry = crate::lang::hot::internal_mcp::get_registry();
    let skill_registry = crate::lang::hot::internal_skill::get_registry();
    let test_harness = crate::lang::hot::test::current_harness();

    // Store results with chunk index to preserve order. Each entry is
    // (chunk_idx, values_produced_before_halt, optional halt, what the
    // worker changed in the run's context).
    type ChunkResult = (
        usize,
        Vec<Val>,
        Option<PmapHalt>,
        crate::lang::runtime::vm::VmContextChanges,
    );
    let results_mutex: StdArc<Mutex<Vec<ChunkResult>>> =
        StdArc::new(Mutex::new(Vec::with_capacity(thread_count)));
    let error_mutex: StdArc<Mutex<Option<String>>> = StdArc::new(Mutex::new(None));

    let mut join_handles = Vec::new();
    for (chunk_idx, chunk) in items.chunks(chunk_size).enumerate() {
        let chunk_vec = chunk.to_vec();
        let fork = fork.clone();
        let function_clone = function_val_clone.clone();
        let results_clone = results_mutex.clone();
        let error_clone = error_mutex.clone();
        let tokio_handle_clone = tokio_handle.clone();
        let run_slot_clone = run_slot.clone();
        let blocking_pool_clone = blocking_pool.clone();
        let host_context_clone = host_context.clone();
        let resource_registry_clone = resource_registry.clone();
        let tool_registry_clone = tool_registry.clone();
        let skill_registry_clone = skill_registry.clone();
        let test_harness_clone = test_harness.clone();

        let worker_body = move || {
            // Enter Tokio runtime context and inherit CPU/blocking slot scopes
            // so async natives park cleanly on spawned threads.
            let _tokio_guard = tokio_handle_clone.as_ref().map(|h| h.enter());
            let _run_slot_guard = crate::run_slots::enter_run_slot(run_slot_clone);
            let _blocking_pool_guard =
                blocking_pool_clone.map(super::native_io::BlockingPoolScope::enter);
            let _resource_guard =
                crate::lang::hot::resource::ThreadRegistryGuard::install(resource_registry_clone);
            let _tool_scope =
                crate::lang::hot::internal_mcp::ThreadRegistryGuard::install(tool_registry_clone);
            let _skill_scope = crate::lang::hot::internal_skill::ThreadRegistryGuard::install(
                skill_registry_clone,
            );
            let _test_harness =
                crate::lang::hot::test::ThreadHarnessGuard::install_some(test_harness_clone);

            // Create a new VM for this thread with its own private failure
            // state. Halts in this worker do not affect the parent or
            // sibling workers until we surface them in the join phase.
            let mut task_vm = fork.vm();

            let mut chunk_results: Vec<Val> = Vec::with_capacity(chunk_vec.len());
            let mut chunk_halt: Option<PmapHalt> = None;
            for item in chunk_vec.iter() {
                match call_function_with_vm(&mut task_vm, &function_clone, item)
                    .and_then(|val| apply_onerr_disposition(&mut task_vm, val, disposition))
                {
                    Ok(val) => chunk_results.push(val),
                    Err(err) => {
                        if task_vm.has_failed() {
                            let f = task_vm.get_failure().unwrap_or(FailureState {
                                msg: "pmap item halted".to_string(),
                                data: Val::Null,
                                plain_vm_error: false,
                                consumed: false,
                            });
                            task_vm.reset_failure_state();
                            chunk_halt = Some(PmapHalt {
                                msg: f.msg,
                                data: f.data,
                                kind: PmapHaltKind::Fail,
                            });
                            break;
                        } else if task_vm.has_cancelled() {
                            let c = task_vm.get_cancellation().unwrap_or(CancellationState {
                                msg: "pmap item cancelled".to_string(),
                                data: Val::Null,
                            });
                            task_vm.reset_cancellation_state();
                            chunk_halt = Some(PmapHalt {
                                msg: c.msg,
                                data: c.data,
                                kind: PmapHaltKind::Cancel,
                            });
                            break;
                        } else {
                            // Non-halt error (e.g. argument mismatch). Record
                            // once; other workers continue but this will be
                            // surfaced over results in the join phase.
                            let mut error = error_clone.lock();
                            if error.is_none() {
                                *error = Some(format!("pmap function call failed: {}", err));
                            }
                            return;
                        }
                    }
                }
            }

            // The worker set context values, and marked secrets, on its own
            // copy of the context. The parent takes them after the join.
            let context_changes = task_vm.context_changes_since(&host_context_clone);
            let mut results = results_clone.lock();
            results.push((chunk_idx, chunk_results, chunk_halt, context_changes));
        };

        let handle = match crate::lang::runtime::branch_threads::spawn(worker_body) {
            Ok(handle) => handle,
            Err(e) => {
                return HotResult::Err(Val::from(format!(
                    "pmap: failed to spawn worker thread: {}",
                    e
                )));
            }
        };

        #[cfg(test)]
        PMAP_WORKERS_STARTED.with(|started| started.set(started.get() + 1));
        join_handles.push(handle);
    }

    // Wait for all threads to complete (batch completion). Surface worker
    // panics instead of silently dropping chunk results.
    for handle in join_handles {
        if let Err(payload) = handle.join() {
            let panic_msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            let mut error = error_mutex.lock();
            if error.is_none() {
                *error = Some(format!("pmap worker thread panicked: {panic_msg}"));
            }
        }
    }

    // Non-halt errors take precedence over halts and over results.
    if let Some(error_msg) = error_mutex.lock().as_ref() {
        return HotResult::Err(Val::from(error_msg.clone()));
    }

    // Sort chunks by input order, then walk in order to find the
    // lowest-index halt (if any). Propagate that halt on the parent VM.
    let mut all_results = std::mem::take(&mut *results_mutex.lock());
    all_results.sort_by_key(|(idx, _, _, _)| *idx);

    // What a callback set with `::hot::ctx/set` or `set-secret` reaches the
    // caller as it does from `map`: in input order, a later item's value over
    // an earlier one's, and nothing from past the first halt.
    for (_, _values, halt, context_changes) in &mut all_results {
        vm.apply_context_changes(std::mem::take(context_changes));
        if let Some(h) = halt {
            match h.kind {
                PmapHaltKind::Fail => {
                    // A worker's `fail()` is the parent's `fail()`. Marked
                    // plain, a compiled caller took it for a carried VmError
                    // and dropped the failure, so `contain` saw only text.
                    vm.set_failure(h.msg.clone(), h.data.clone());
                }
                PmapHaltKind::Cancel => {
                    vm.set_cancellation(h.msg.clone(), h.data.clone());
                }
            }
            return HotResult::Err(Val::from(h.msg.clone()));
        }
    }

    let flattened: Vec<Val> = all_results
        .into_iter()
        .flat_map(|(_, chunk, _, _)| chunk)
        .collect();
    HotResult::Ok(Val::vec(flattened))
}

/// Parallel map over map (for now, delegate to sequential)
fn pmap_map(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function_val: &Val,
    map_val: &ValIndexMap,
    _thread_count: usize,
    disposition: OnErrDisposition,
) -> HotResult<Val> {
    // Map over maps is more complex, use sequential for now
    let mut results = Vec::new();
    for (key, value) in map_val.iter() {
        match call_function_with_vm_multi_args(vm, function_val, &[key.clone(), value.clone()])
            .and_then(|val| apply_onerr_disposition(vm, val, disposition))
        {
            Ok(val) => results.push(val),
            Err(err) => {
                return HotResult::Err(Val::from(format!("pmap function call failed: {}", err)));
            }
        }
    }
    HotResult::Ok(Val::vec(results))
}

/// Parallel map over string (for now, delegate to sequential)
fn pmap_str(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function_val: &Val,
    s: &str,
    _thread_count: usize,
    disposition: OnErrDisposition,
) -> HotResult<Val> {
    // String mapping is less common, use sequential
    let mut results = Vec::new();
    for ch in s.chars() {
        let ch_val = Val::from(ch.to_string());
        match call_function_with_vm(vm, function_val, &ch_val)
            .and_then(|val| apply_onerr_disposition(vm, val, disposition))
        {
            Ok(val) => results.push(val),
            Err(err) => {
                return HotResult::Err(Val::from(format!("pmap function call failed: {}", err)));
            }
        }
    }
    HotResult::Ok(Val::vec(results))
}

/// Map with index - applies function to each element with its index
pub fn map_indexed(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    let disposition = match parse_onerr_disposition("::hot::coll/map-indexed", args, 2) {
        Ok(disposition) => disposition,
        Err(err) => return HotResult::Err(err),
    };

    // Enforce coll-first ordering: (coll, func)
    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];

    tracing::debug!(
        "VM: map_indexed called with collection: {:?}, function: {:?}",
        collection,
        function_val
    );

    match collection {
        Val::Vec(items) => {
            let mut result = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let index_val = Val::Int(index as i64);
                match call_function_with_vm_multi_args(vm, function_val, &[index_val, item.clone()])
                    .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                {
                    Ok(val) => result.push(val),
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Map-indexed function call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::vec(result))
        }
        Val::Map(map) => {
            let mut result_vec = Vec::new();
            for (index, (key, value)) in map.iter().enumerate() {
                let index_val = Val::Int(index as i64);
                match call_function_with_vm_multi_args(
                    vm,
                    function_val,
                    &[index_val, key.clone(), value.clone()],
                )
                .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                {
                    Ok(val) => {
                        result_vec.push(val);
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Map-indexed function call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::vec(result_vec))
        }
        Val::Str(s) => {
            let mut result = Vec::new();
            for (index, ch) in s.chars().enumerate() {
                let index_val = Val::Int(index as i64);
                let char_val = Val::from(ch.to_string());
                match call_function_with_vm_multi_args(vm, function_val, &[index_val, char_val])
                    .and_then(|val| apply_onerr_disposition(vm, val, disposition))
                {
                    Ok(val) => result.push(val),
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Map-indexed function call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::vec(result))
        }
        _ => HotResult::Err(Val::from("map-indexed requires a collection")),
    }
}

/// Remove elements from a collection based on a predicate
pub fn remove(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/remove expects 2 arguments, got {}",
            args.len()
        )));
    }

    // Enforce coll-first ordering: (coll, predicate)
    let collection = crate::val::as_fields(&args[0]);
    let predicate_val = &args[1];

    tracing::debug!(
        "VM: remove_vm_aware called with predicate: {:?}, collection: {:?}",
        predicate_val,
        collection
    );

    match collection {
        Val::Vec(items) => {
            let mut result = Vec::new();
            for item in items.iter() {
                match call_function_with_vm(vm, predicate_val, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(predicate_result) => {
                        // Remove means keep items where predicate is false
                        if !is_truthy(&predicate_result) {
                            result.push(item.clone());
                        }
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Remove predicate call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::vec(result))
        }
        Val::Map(map) => {
            let mut result_map = ValIndexMap::default();
            for (key, value) in map.iter() {
                match call_function_with_vm_multi_args(
                    vm,
                    predicate_val,
                    &[key.clone(), value.clone()],
                )
                .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(predicate_result) => {
                        // Remove means keep items where predicate is false
                        if !is_truthy(&predicate_result) {
                            result_map.insert(key.clone(), value.clone());
                        }
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Remove predicate call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::map(result_map))
        }
        Val::Str(s) => {
            let mut out = String::new();
            for ch in s.chars() {
                let ch_val = Val::from(ch.to_string());
                match call_function_with_vm(vm, predicate_val, &ch_val)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(predicate_result) => {
                        if !is_truthy(&predicate_result) {
                            out.push(ch);
                        }
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Remove predicate call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::from(out))
        }
        _ => HotResult::Err(Val::from("remove requires a collection")),
    }
}

/// Delete a key from a map or index from a vector
pub fn delete(args: &[Val]) -> HotResult<Val> {
    delete_owned(args.to_vec())
}

/// [`delete`] on arguments it owns: the Vec or Map is written in place when
/// nothing else holds it.
pub fn delete_owned(mut args: Vec<Val>) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/delete expects 2 arguments, got {}",
            args.len()
        )));
    }

    let (Some(key_or_index), Some(collection)) = (args.pop(), args.pop()) else {
        return HotResult::Err(Val::from("::hot::coll/delete expects 2 arguments"));
    };
    // A constructed value is its fields here, and the result is a plain map.
    let collection = crate::val::into_fields(collection);

    match (collection, &key_or_index) {
        (Val::Str(s), Val::Int(target_index)) => {
            let actual_index = if *target_index < 0 {
                s.chars().count() as i64 + *target_index
            } else {
                *target_index
            };
            if actual_index < 0 {
                return HotResult::Ok(Val::Str(s));
            }
            let from_target = skip_chars(&s, actual_index as usize);
            let mut after_target = from_target.chars();
            if after_target.next().is_none() {
                return HotResult::Ok(Val::Str(s));
            }
            let before_target = &s[..s.len() - from_target.len()];
            HotResult::Ok(Val::from([before_target, after_target.as_str()].concat()))
        }
        (Val::Vec(mut items), Val::Int(target_index)) => {
            let len = items.len() as i64;
            let actual_index = if *target_index < 0 {
                len + *target_index
            } else {
                *target_index
            };
            if actual_index >= 0 && actual_index < len {
                crate::val::make_mut(&mut items)
                    .to_mut()
                    .remove(actual_index as usize);
            }
            HotResult::Ok(Val::Vec(items))
        }
        // A Map's keys can be of any type.
        (Val::Map(mut map), _) => {
            if map.contains_key(&key_or_index) {
                crate::val::make_mut(&mut map).shift_remove(&key_or_index);
            }
            HotResult::Ok(Val::Map(map))
        }
        (collection @ (Val::Str(_) | Val::Vec(_)), _) => HotResult::Ok(collection),
        _ => HotResult::Err(Val::from("delete requires a map or vector")),
    }
}

/// Get all elements except the first one (rest)
pub fn rest(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/rest expects 1 argument, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Vec(items) => HotResult::Ok(fast_rest_vec(items)),
        Val::Str(s) => HotResult::Ok(Val::from(skip_chars(s, 1))),
        Val::Null => HotResult::Ok(Val::vec(Vec::new())),
        _ => HotResult::Err(Val::from("rest requires a collection")),
    }
}

/// Get all elements except the last one (butlast)
pub fn butlast(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/butlast expects 1 argument, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Vec(items) => {
            let end = items.len().saturating_sub(1);
            HotResult::Ok(Val::Vec(ValVec::cut(Arc::clone(items), 0..end)))
        }
        Val::Str(s) => {
            let mut chars = s.chars();
            chars.next_back();
            HotResult::Ok(Val::from(chars.as_str()))
        }
        Val::Null => HotResult::Ok(Val::vec(Vec::new())),
        _ => HotResult::Err(Val::from("butlast requires a collection")),
    }
}

/// Check if a collection is empty
pub fn is_empty(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/is-empty expects 1 argument, got {}",
            args.len()
        )));
    }

    match crate::val::as_collection(&args[0]) {
        Some(Val::Vec(vec)) => HotResult::Ok(Val::Bool(vec.is_empty())),
        Some(Val::Map(map)) => HotResult::Ok(Val::Bool(map.is_empty())),
        Some(Val::Str(s)) => HotResult::Ok(Val::Bool(s.is_empty())),
        Some(Val::Null) => HotResult::Ok(Val::Bool(true)),
        _ => HotResult::Err(Val::from("is-empty requires a collection")),
    }
}

/// Partition a collection into two parts based on a predicate
pub fn partition(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/partition expects 2 arguments, got {}",
            args.len()
        )));
    }

    let a0 = crate::val::as_fields(&args[0]);
    let a1 = &args[1];

    tracing::debug!(
        "VM: partition_vm_aware called with args: {:?}, {:?}",
        a0,
        a1
    );

    // Overload 1: numeric size partitioning (chunking) - coll-first only
    if let (Val::Vec(_) | Val::Map(_) | Val::Str(_), Val::Int(n)) = (a0, a1) {
        let collection = a0;
        let chunk_size = match usize::try_from(*n) {
            Ok(size) if size > 0 => size,
            _ => return HotResult::Err(Val::from("partition size must be > 0")),
        };

        match collection {
            Val::Vec(items) => {
                let mut result: Vec<Val> = Vec::new();
                let mut idx = 0usize;
                while idx < items.len() {
                    let end = std::cmp::min(idx + chunk_size, items.len());
                    let chunk = Val::vec(items[idx..end].to_vec());
                    result.push(chunk);
                    idx = end;
                }
                return HotResult::Ok(Val::vec(result));
            }
            Val::Str(s) => {
                let chars: Vec<Val> = s.chars().map(|c| Val::from(c.to_string())).collect();
                let mut result: Vec<Val> = Vec::new();
                let mut idx = 0usize;
                while idx < chars.len() {
                    let end = std::cmp::min(idx + chunk_size, chars.len());
                    let chunk = Val::vec(chars[idx..end].to_vec());
                    result.push(chunk);
                    idx = end;
                }
                return HotResult::Ok(Val::vec(result));
            }
            Val::Map(map) => {
                let mut result: Vec<Val> = Vec::new();
                let mut current = ValIndexMap::default();
                for (i, (k, v)) in map.iter().enumerate() {
                    current.insert(k.clone(), v.clone());
                    if (i + 1) % chunk_size == 0 {
                        result.push(Val::map(std::mem::take(&mut current)));
                    }
                }
                if !current.is_empty() {
                    result.push(Val::map(current));
                }
                return HotResult::Ok(Val::vec(result));
            }
            _ => {
                return HotResult::Err(Val::from("partition requires a collection"));
            }
        }
    }

    // Overload 2: predicate-based boolean partitioning - coll-first only
    let collection = a0;
    let predicate_val = a1;

    match collection {
        Val::Vec(items) => {
            let mut true_items = Vec::new();
            let mut false_items = Vec::new();

            for item in items.iter() {
                match call_function_with_vm(vm, predicate_val, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(predicate_result) => {
                        if is_truthy(&predicate_result) {
                            true_items.push(item.clone());
                        } else {
                            false_items.push(item.clone());
                        }
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Partition predicate call failed: {}",
                            err
                        )));
                    }
                }
            }

            // Return [true_items, false_items]
            HotResult::Ok(Val::vec(vec![Val::vec(true_items), Val::vec(false_items)]))
        }
        Val::Map(map) => {
            let mut true_map = ValIndexMap::default();
            let mut false_map = ValIndexMap::default();

            for (key, value) in map.iter() {
                let pair = Val::vec(vec![key.clone(), value.clone()]);
                match call_function_with_vm(vm, predicate_val, &pair)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(predicate_result) => {
                        if is_truthy(&predicate_result) {
                            true_map.insert(key.clone(), value.clone());
                        } else {
                            false_map.insert(key.clone(), value.clone());
                        }
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Partition predicate call failed: {}",
                            err
                        )));
                    }
                }
            }

            // Return [true_map, false_map]
            HotResult::Ok(Val::vec(vec![Val::map(true_map), Val::map(false_map)]))
        }
        _ => HotResult::Err(Val::from("partition requires a collection")),
    }
}

/// Partition a collection by grouping consecutive elements that return the same value from a function
pub fn partition_by(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/partition-by expects 2 arguments, got {}",
            args.len()
        )));
    }

    // Enforce coll-first ordering: (coll, func)
    let collection = crate::val::as_fields(&args[0]);
    let function_val = &args[1];

    tracing::debug!(
        "VM: partition_by_vm_aware called with function: {:?}, collection: {:?}",
        function_val,
        collection
    );

    match collection {
        Val::Vec(items) => {
            if items.is_empty() {
                return HotResult::Ok(Val::vec(Vec::new()));
            }

            let mut result = Vec::new();
            let mut current_group = Vec::new();
            let mut current_key: Option<Val> = None;

            for item in items.iter() {
                match call_function_with_vm(vm, function_val, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(key) => {
                        if let Some(ref prev_key) = current_key {
                            // Compare keys - if different, start new group
                            if !vals_equal(prev_key, &key) && !current_group.is_empty() {
                                result.push(Val::vec(current_group.clone()));
                                current_group.clear();
                            }
                        }
                        current_group.push(item.clone());
                        current_key = Some(key);
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Partition-by function call failed: {}",
                            err
                        )));
                    }
                }
            }

            // Add the last group
            if !current_group.is_empty() {
                result.push(Val::vec(current_group));
            }

            HotResult::Ok(Val::vec(result))
        }
        _ => HotResult::Err(Val::from("partition-by requires a vector")),
    }
}

// Map-building functions. Each builds its map in one pass; written in Hot as
// `reduce` with `assoc`, each step copied the whole map, so they took time
// quadratic in the number of entries.

/// Call `function` on `arg` as a callback whose Err halts the caller: Ok
/// unwraps, an Err or halt becomes `"{what} failed: ..."`.
fn call_forced(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    function: &PreparedFunction<'_>,
    arg: &Val,
    what: &str,
) -> Result<Val, Val> {
    call_prepared_with_vm(vm, function, arg)
        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
        .map_err(|err| Val::from(format!("{what} failed: {err}")))
}

/// The elements a `coll: Vec` function reads; null reads as no elements.
fn vec_items<'a>(name: &str, coll: &'a Val) -> Result<&'a [Val], Val> {
    match crate::val::as_fields(coll) {
        Val::Vec(items) => Ok(items),
        Val::Null => Ok(&[]),
        _ => Err(Val::from(format!("{name} requires a vector"))),
    }
}

/// The entries an `m: Map` function reads.
fn map_entries<'a>(name: &str, map: &'a Val) -> Result<&'a ValIndexMap, Val> {
    match crate::val::as_fields(map) {
        Val::Map(map) => Ok(map),
        _ => Err(Val::from(format!("{name} requires a map"))),
    }
}

fn into_hot_result(result: Result<ValIndexMap, Val>) -> HotResult<Val> {
    match result {
        Ok(map) => HotResult::Ok(Val::map(map)),
        Err(err) => HotResult::Err(err),
    }
}

/// Group a vector's elements by `func(element)`: each key maps to the
/// elements that produced it, in order. Keys are in first-seen order.
pub fn group_by(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/group-by", args, 2);
    into_hot_result(groups_by(vm, &args[0], &args[1]))
}

fn groups_by(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    coll: &Val,
    func: &Val,
) -> Result<ValIndexMap, Val> {
    let function = prepare_function(func);
    let mut groups: IndexMap<Val, Vec<Val>> = IndexMap::new();
    for item in vec_items("group-by", coll)? {
        let key = call_forced(vm, &function, item, "Group-by function call")?;
        key.check_shape("group-by map key").map_err(Val::from)?;
        groups.entry(key).or_default().push(item.clone());
    }
    Ok(groups
        .into_iter()
        .map(|(key, items)| (key, Val::vec(items)))
        .collect())
}

/// Index a vector's elements by `func(element)`; the last element with a key
/// wins, in the position its key was first seen.
pub fn index_by(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/index-by", args, 2);
    into_hot_result(indexed_by(vm, &args[0], &args[1]))
}

fn indexed_by(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    coll: &Val,
    func: &Val,
) -> Result<ValIndexMap, Val> {
    let function = prepare_function(func);
    let mut index = ValIndexMap::default();
    for item in vec_items("index-by", coll)? {
        let key = call_forced(vm, &function, item, "Index-by function call")?;
        key.check_shape("index-by map key").map_err(Val::from)?;
        index.insert(key, item.clone());
    }
    Ok(index)
}

/// How many times each element occurs in a vector, in first-seen order.
pub fn frequencies(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/frequencies", args, 1);
    into_hot_result(vec_items("frequencies", &args[0]).and_then(|items| {
        let mut counts: IndexMap<Val, i64> = IndexMap::new();
        for item in items {
            item.check_shape("frequencies map key").map_err(Val::from)?;
            *counts.entry(item.clone()).or_default() += 1;
        }
        Ok(counts
            .into_iter()
            .map(|(item, count)| (item, Val::Int(count)))
            .collect())
    }))
}

/// A map with `func(key)` for each key; a later entry wins a key collision.
pub fn map_keys(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/map-keys", args, 2);
    into_hot_result(mapped_entries(vm, args, "map-keys", true))
}

/// A map with `func(value)` for each value.
pub fn map_vals(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::coll/map-vals", args, 2);
    into_hot_result(mapped_entries(vm, args, "map-vals", false))
}

/// The entries of a map with `func` applied to each key or value (`keys`).
fn mapped_entries(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
    name: &str,
    keys: bool,
) -> Result<ValIndexMap, Val> {
    let function = prepare_function(&args[1]);
    let what = format!(
        "{} function call",
        if keys { "Map-keys" } else { "Map-vals" }
    );
    let entries = map_entries(name, &args[0])?;
    let mut out = ValIndexMap::with_capacity_and_hasher(entries.len(), Default::default());
    for (key, value) in entries {
        if keys {
            let mapped = call_forced(vm, &function, key, &what)?;
            mapped.check_shape("map-keys map key").map_err(Val::from)?;
            out.insert(mapped, value.clone());
        } else {
            out.insert(key.clone(), call_forced(vm, &function, value, &what)?);
        }
    }
    Ok(out)
}

/// The entries of a map whose key or value (`by_key`) satisfies `predicate`.
fn filter_entries(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
    name: &str,
    by_key: bool,
) -> Result<ValIndexMap, Val> {
    let predicate = prepare_function(&args[1]);
    let what = format!(
        "{} predicate call",
        if by_key { "Filter-keys" } else { "Filter-vals" }
    );
    let mut out = ValIndexMap::default();
    for (key, value) in map_entries(name, &args[0])? {
        let tested = if by_key { key } else { value };
        if call_forced(vm, &predicate, tested, &what)?.is_truthy() {
            out.insert(key.clone(), value.clone());
        }
    }
    Ok(out)
}

/// The entries of a map whose key satisfies `predicate`.
pub fn filter_keys(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::coll/filter-keys", args, 2);
    into_hot_result(filter_entries(vm, args, "filter-keys", true))
}

/// The entries of a map whose value satisfies `predicate`.
pub fn filter_vals(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::coll/filter-vals", args, 2);
    into_hot_result(filter_entries(vm, args, "filter-vals", false))
}

/// Helper function to compare two Val instances for equality
fn vals_equal(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Int(a), Val::Int(b)) => a == b,
        (Val::Str(a), Val::Str(b)) => a == b,
        (Val::Bool(a), Val::Bool(b)) => a == b,
        (Val::Dec(a), Val::Dec(b)) => a == b,
        (Val::Null, Val::Null) => true,
        (Val::Byte(a), Val::Byte(b)) => a == b,
        (Val::Vec(a), Val::Vec(b)) => a == b,
        (Val::Map(a), Val::Map(b)) => a == b,
        (Val::Bytes(a), Val::Bytes(b)) => a == b,
        _ => false,
    }
}

/// Get distinct (unique) elements from a collection
pub fn distinct(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/distinct expects 1 argument, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Vec(items) => {
            let mut seen = AHashSet::new();
            let mut result = Vec::new();

            // Key by the value itself: two different values never collide
            // into one, however large either is.
            for item in items.iter() {
                if seen.insert(item) {
                    result.push(item.clone());
                }
            }

            HotResult::Ok(Val::vec(result))
        }
        Val::Str(s) => {
            let mut seen = AHashSet::new();
            let mut result = String::new();

            for ch in s.chars() {
                if seen.insert(ch) {
                    result.push(ch);
                }
            }

            HotResult::Ok(Val::from(result))
        }
        _ => HotResult::Err(Val::from("distinct requires a collection")),
    }
}

/// Reverse a collection
pub fn reverse(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/reverse expects 1 argument, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Vec(items) => {
            let mut reversed = items.to_vec();
            reversed.reverse();
            HotResult::Ok(Val::vec(reversed))
        }
        Val::Str(s) => {
            let reversed: String = s.chars().rev().collect();
            HotResult::Ok(Val::from(reversed))
        }
        _ => HotResult::Err(Val::from("reverse requires a collection")),
    }
}

/// Sort a collection
pub fn sort(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/sort expects 1 argument, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Vec(items) => {
            let mut sorted = items.to_vec();
            sorted.sort_by(compare_vals);
            HotResult::Ok(Val::vec(sorted))
        }
        Val::Str(s) => {
            let mut chars: Vec<char> = s.chars().collect();
            chars.sort();
            let sorted: String = chars.into_iter().collect();
            HotResult::Ok(Val::from(sorted))
        }
        _ => HotResult::Err(Val::from("sort requires a collection")),
    }
}

/// The order `sort` and `sort-by` use: `Val`'s own total order, which groups
/// values by type, with numbers together by value. A value of a declared type
/// over a scalar sorts with that scalar, as `lt` reads it, and after a plain
/// one that holds the same, so the order stays total.
fn compare_vals(a: &Val, b: &Val) -> std::cmp::Ordering {
    crate::val::as_scalar(a)
        .cmp(crate::val::as_scalar(b))
        .then_with(|| a.cmp(b))
}

/// Sort a collection by applying a function to each element
pub fn sort_by(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/sort-by expects 2 arguments, got {}",
            args.len()
        )));
    }

    // Enforce coll-first ordering: (coll, key-fn)
    let collection = &args[0];
    let key_fn = &args[1];

    tracing::debug!(
        "VM: sort_by_vm_aware called with key_fn: {:?}, collection: {:?}",
        key_fn,
        collection
    );

    match collection {
        Val::Vec(items) => {
            // Create pairs of (key, original_item) for sorting
            let mut keyed_items = Vec::new();

            for item in items.iter() {
                match call_function_with_vm(vm, key_fn, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(key) => keyed_items.push((key, item.clone())),
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "Sort-by key function call failed: {}",
                            err
                        )));
                    }
                }
            }

            // Sort by the keys
            keyed_items.sort_by(|(key_a, _), (key_b, _)| compare_vals(key_a, key_b));

            // Extract the sorted items
            let sorted_items: Vec<Val> = keyed_items.into_iter().map(|(_, item)| item).collect();

            HotResult::Ok(Val::vec(sorted_items))
        }
        _ => HotResult::Err(Val::from("sort-by requires a vector")),
    }
}

/// Shuffle a collection randomly
pub fn shuffle(args: &[Val]) -> HotResult<Val> {
    use rand::seq::SliceRandom;

    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/shuffle expects 1 argument, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Vec(items) => {
            let mut shuffled = items.to_vec();
            let mut rng = rand::rng();
            shuffled.shuffle(&mut rng);
            HotResult::Ok(Val::vec(shuffled))
        }
        Val::Str(s) => {
            let mut chars: Vec<char> = s.chars().collect();
            let mut rng = rand::rng();
            chars.shuffle(&mut rng);
            let shuffled: String = chars.into_iter().collect();
            HotResult::Ok(Val::from(shuffled))
        }
        _ => HotResult::Err(Val::from("shuffle requires a collection")),
    }
}

/// Interleave multiple collections
pub fn interleave(args: &[Val]) -> HotResult<Val> {
    if args.is_empty() {
        return HotResult::Ok(Val::vec(Vec::new()));
    }

    // Convert all arguments to vectors for processing
    let mut collections: Vec<Vec<Val>> = Vec::new();

    for arg in args {
        match arg {
            Val::Vec(items) => collections.push(items.to_vec()),
            Val::Str(s) => {
                let chars: Vec<Val> = s.chars().map(|c| Val::from(c.to_string())).collect();
                collections.push(chars);
            }
            _ => return HotResult::Err(Val::from("interleave requires collections")),
        }
    }

    let total = collections
        .iter()
        .fold(0usize, |total, items| total.saturating_add(items.len()));
    check_limit!(limits::check_collection_size("interleave", total));
    let mut result = Vec::with_capacity(total);
    let max_len = collections.iter().map(|c| c.len()).max().unwrap_or(0);

    // Interleave by taking one element from each collection in turn
    for i in 0..max_len {
        for collection in &collections {
            if i < collection.len() {
                result.push(collection[i].clone());
            }
        }
    }

    HotResult::Ok(Val::vec(result))
}

/// Insert a separator between elements of a collection
pub fn interpose(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/interpose expects 2 arguments, got {}",
            args.len()
        )));
    }

    // Enforce coll-first ordering: (coll, separator)
    let collection = &args[0];
    let separator = &args[1];

    match collection {
        Val::Vec(items) => {
            if items.is_empty() {
                return HotResult::Ok(Val::vec(Vec::new()));
            }

            check_limit!(limits::check_collection_size(
                "interpose",
                items.len().saturating_mul(2) - 1
            ));
            let mut result = Vec::with_capacity(items.len() * 2 - 1);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    result.push(separator.clone());
                }
                result.push(item.clone());
            }
            HotResult::Ok(Val::vec(result))
        }
        Val::Str(s) => {
            if s.is_empty() {
                return HotResult::Ok(Val::from(""));
            }

            let separator = match text_of(vm, separator) {
                Ok(Val::Str(text)) => text,
                Ok(other) => other.to_string().into(),
                Err(error) => return HotResult::Err(error),
            };
            let gaps = s.chars().count() - 1;
            let bytes = separator.len().saturating_mul(gaps).saturating_add(s.len());
            check_limit!(limits::check_string_bytes("interpose", bytes));

            let mut result = String::with_capacity(bytes);
            for (i, ch) in s.chars().enumerate() {
                if i > 0 {
                    result.push_str(&separator);
                }
                result.push(ch);
            }
            HotResult::Ok(Val::from(result))
        }
        _ => HotResult::Err(Val::from("interpose requires a collection")),
    }
}

/// Flatten nested vectors into one vector, at every depth. Other elements,
/// strings and maps included, are kept whole.
pub fn flatten(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/flatten expects 1 argument, got {}",
            args.len()
        )));
    }

    crate::validate_expansion!("flatten", args);
    match &args[0] {
        Val::Vec(items) => {
            fn flatten_recursive(val: &Val, out: &mut Vec<Val>) {
                match val {
                    Val::Vec(nested) => {
                        for elem in nested.iter() {
                            flatten_recursive(elem, out);
                        }
                    }
                    other => out.push(other.clone()),
                }
            }

            let mut result = Vec::new();
            for item in items.iter() {
                flatten_recursive(item, &mut result);
            }
            HotResult::Ok(Val::vec(result))
        }
        _ => HotResult::Err(Val::from("flatten requires a vector")),
    }
}

/// Create a map from two collections (keys and values)
pub fn zipmap(args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/zipmap expects 2 arguments, got {}",
            args.len()
        )));
    }

    let keys_collection = &args[0];
    let values_collection = &args[1];

    // Convert collections to vectors
    let keys = match keys_collection {
        Val::Vec(items) => items.to_vec(),
        Val::Str(s) => s.chars().map(|c| Val::from(c.to_string())).collect(),
        _ => return HotResult::Err(Val::from("zipmap keys must be a collection")),
    };

    let values = match values_collection {
        Val::Vec(items) => items.to_vec(),
        Val::Str(s) => s.chars().map(|c| Val::from(c.to_string())).collect(),
        _ => return HotResult::Err(Val::from("zipmap values must be a collection")),
    };

    let mut result_map = ValIndexMap::default();

    // Zip keys and values together
    for (key, value) in keys.into_iter().zip(values) {
        crate::validate_expansion!("zipmap map key", std::slice::from_ref(&key));
        result_map.insert(key, value);
    }

    HotResult::Ok(Val::map(result_map))
}

/// Check if all elements in a collection satisfy a predicate
pub fn all(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/all expects 2 arguments, got {}",
            args.len()
        )));
    }

    // Enforce coll-first ordering: (coll, predicate)
    let collection = crate::val::as_fields(&args[0]);
    let predicate_val = &args[1];

    tracing::debug!(
        "VM: all_vm_aware called with predicate: {:?}, collection: {:?}",
        predicate_val,
        collection
    );

    let predicate = prepare_function(predicate_val);
    match collection {
        Val::Vec(items) => {
            for item in items.iter() {
                match call_prepared_with_vm(vm, &predicate, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(predicate_result) => {
                        if !is_truthy(&predicate_result) {
                            return HotResult::Ok(Val::Bool(false));
                        }
                    }
                    Err(err) => {
                        return HotResult::Err(Val::from(format!(
                            "All predicate call failed: {}",
                            err
                        )));
                    }
                }
            }
            HotResult::Ok(Val::Bool(true))
        }
        Val::Map(map) => {
            let failed = for_each_entry(vm, &predicate, map, OnErrDisposition::Force, |_, val| {
                Ok((!is_truthy(&val)).then_some(()))
            });
            match failed {
                Ok(failed) => HotResult::Ok(Val::Bool(failed.is_none())),
                Err(err) => {
                    HotResult::Err(Val::from(format!("All predicate call failed: {}", err)))
                }
            }
        }
        Val::Box(boxed) => {
            if let Some(iter_box) = boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
            {
                loop {
                    let (value, done) = {
                        let mut guard = match iter_box.inner.lock() {
                            Ok(g) => g,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "all: failed to lock iterator: {}",
                                    e
                                )));
                            }
                        };
                        match guard.next() {
                            Ok(r) => r,
                            Err(e) => {
                                return HotResult::Err(Val::from(format!(
                                    "all: iterator error: {}",
                                    e
                                )));
                            }
                        }
                    };

                    if done {
                        break;
                    }

                    let predicate_result = match call_prepared_with_vm(vm, &predicate, &value)
                        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                    {
                        Ok(val) => val,
                        Err(err) => {
                            return HotResult::Err(Val::from(format!(
                                "All predicate call failed: {}",
                                err
                            )));
                        }
                    };

                    if !is_truthy(&predicate_result) {
                        return HotResult::Ok(Val::Bool(false));
                    }
                }

                HotResult::Ok(Val::Bool(true))
            } else {
                HotResult::Err(Val::from("all requires a collection (Vec, Map, or Iter)"))
            }
        }
        _ => HotResult::Err(Val::from("all requires a collection (Vec, Map, or Iter)")),
    }
}

/// Extract a slice from a collection
pub fn slice(args: &[Val]) -> HotResult<Val> {
    if args.len() < 2 || args.len() > 3 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/slice expects 2 or 3 arguments, got {}",
            args.len()
        )));
    }

    let collection = crate::val::as_fields(&args[0]);
    // Positions count from the start only. One before the start is the start.
    let start = match &args[1] {
        Val::Int(n) => (*n).max(0) as usize,
        _ => return HotResult::Err(Val::from("slice start index must be an integer")),
    };

    let end = if args.len() == 3 {
        match &args[2] {
            Val::Int(n) => Some((*n).max(0) as usize),
            _ => return HotResult::Err(Val::from("slice end index must be an integer")),
        }
    } else {
        None
    };

    match collection {
        Val::Vec(items) => {
            let end = end.map_or(items.len(), |end| end.min(items.len()));
            let range = start.min(end)..end;
            HotResult::Ok(Val::Vec(ValVec::cut(Arc::clone(items), range)))
        }
        Val::Str(s) => {
            let from_start = skip_chars(s, start);
            let sliced = match end {
                Some(end) if end <= start => "",
                Some(end) => take_chars(from_start, end - start),
                None => from_start,
            };
            if sliced.len() == s.len() {
                HotResult::Ok(Val::from(s.clone()))
            } else {
                HotResult::Ok(Val::from(sliced))
            }
        }
        Val::Map(map) => {
            let len = map.len();
            let start_idx = start.min(len);
            let end_idx = end.unwrap_or(len).min(len);

            if start_idx <= end_idx {
                let mut result_map = ValIndexMap::default();
                for (i, (k, v)) in map.iter().enumerate() {
                    if i >= start_idx && i < end_idx {
                        result_map.insert(k.clone(), v.clone());
                    }
                }
                HotResult::Ok(Val::map(result_map))
            } else {
                HotResult::Ok(Val::map_empty())
            }
        }
        Val::Bytes(bytes) => {
            let len = bytes.len();
            let start_idx = start.min(len);
            let end_idx = end.unwrap_or(len).min(len);

            if start_idx <= end_idx {
                let sliced = bytes[start_idx..end_idx].to_vec();
                HotResult::Ok(Val::bytes(sliced))
            } else {
                HotResult::Ok(Val::bytes(Vec::new()))
            }
        }
        _ => HotResult::Err(Val::from(
            "slice requires a collection (Vec, Str, Map, or Bytes)".to_string(),
        )),
    }
}

/// Get keys from a map
pub fn keys(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/keys expects 1 argument, got {}",
            args.len()
        )));
    }

    match crate::val::as_fields(&args[0]) {
        Val::Map(map) => {
            let keys: Vec<Val> = map.keys().cloned().collect();
            HotResult::Ok(Val::vec(keys))
        }
        Val::Vec(items) => {
            let idxs: Vec<Val> = (0..items.len()).map(|i| Val::Int(i as i64)).collect();
            HotResult::Ok(Val::vec(idxs))
        }
        Val::Str(s) => {
            let idxs: Vec<Val> = (0..s.chars().count()).map(|i| Val::Int(i as i64)).collect();
            HotResult::Ok(Val::vec(idxs))
        }
        _ => HotResult::Err(Val::from("keys requires a collection")),
    }
}

/// Get values from a map
pub fn values(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/values expects 1 argument, got {}",
            args.len()
        )));
    }

    match crate::val::as_fields(&args[0]) {
        Val::Map(map) => {
            let vals: Vec<Val> = map.values().cloned().collect();
            HotResult::Ok(Val::vec(vals))
        }
        Val::Vec(items) => HotResult::Ok(Val::Vec(items.clone())),
        Val::Str(s) => {
            let chars: Vec<Val> = s.chars().map(|c| Val::from(c.to_string())).collect();
            HotResult::Ok(Val::vec(chars))
        }
        _ => HotResult::Err(Val::from("values requires a collection")),
    }
}

/// Create a range of numbers
pub fn range(args: &[Val]) -> HotResult<Val> {
    let zero = Val::Int(0);
    let one = Val::Int(1);
    let (start, end, step) = match args {
        [end] => (&zero, end, &one),
        [start, end] => (start, end, &one),
        [start, end, step] => (start, end, step),
        _ => {
            return HotResult::Err(Val::from(format!(
                "::hot::coll/range expects 1, 2, or 3 arguments, got {}",
                args.len()
            )));
        }
    };

    if let (Val::Int(start), Val::Int(end), Val::Int(step)) = (start, end, step) {
        if *step == 0 {
            return HotResult::Err(Val::from("range step cannot be zero"));
        }
        // Refused before anything is allocated: range(2^31) would otherwise
        // exhaust memory. A count past what `usize` holds is over any limit.
        let count = limits::range_element_count(*start, *end, *step).unwrap_or(usize::MAX);
        check_limit!(limits::check_collection_size("range", count));
        return match build_int_range(*start, *end, *step) {
            Some(items) => HotResult::Ok(Val::vec(items)),
            None => HotResult::Ok(Val::vec(Vec::new())),
        };
    }

    // With a Dec among them, steps are taken in f64 and kept as Decs.
    let number = |value: &Val, name: &str| match value {
        Val::Int(i) => Ok(*i as f64),
        Val::Dec(d) => Ok(d.to_string().parse::<f64>().unwrap_or(0.0)),
        _ => Err(Val::from(format!("range {name} must be a number"))),
    };
    let (start, end, step) = match (
        number(start, "start"),
        number(end, "end"),
        number(step, "step"),
    ) {
        (Ok(start), Ok(end), Ok(step)) => (start, end, step),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return HotResult::Err(error);
        }
    };
    if step == 0.0 {
        return HotResult::Err(Val::from("range step cannot be zero"));
    }
    // A float to `usize` cast saturates, and takes a negative one to 0.
    let count = ((end - start) / step).ceil() as usize;
    check_limit!(limits::check_collection_size("range", count));
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let current = start + (index as f64 * step);
        if (step > 0.0 && current >= end) || (step < 0.0 && current <= end) {
            break;
        }
        result.push(Val::from(current));
    }
    HotResult::Ok(Val::vec(result))
}

/// Walk one level of a data structure: apply `inner` to each child, rebuild
/// the collection, then apply `outer` to the rebuilt value.
pub fn walk(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 3 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/walk expects 3 arguments, got {}",
            args.len()
        )));
    }

    let inner = &args[0];
    let outer = &args[1];
    let form = &args[2];

    let walked = match crate::val::as_fields(form) {
        Val::Map(map) if crate::val::is_tagged_wrapper(map) => form.clone(),
        Val::Vec(items) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items.iter() {
                match call_function_with_vm(vm, inner, item)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(value) => result.push(value),
                    Err(err) => return HotResult::Err(Val::from(err)),
                }
            }
            Val::vec(result)
        }
        Val::Map(map) => {
            let mut result = ValIndexMap::with_capacity_and_hasher(map.len(), Default::default());
            for (key, value) in map.iter() {
                match call_function_with_vm(vm, inner, value)
                    .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
                {
                    Ok(walked_value) => {
                        result.insert(key.clone(), walked_value);
                    }
                    Err(err) => return HotResult::Err(Val::from(err)),
                }
            }
            crate::val::with_type_of(form, Val::map(result))
        }
        _ => form.clone(),
    };

    match call_function_with_vm(vm, outer, &walked)
        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
    {
        Ok(value) => HotResult::Ok(value),
        Err(err) => HotResult::Err(Val::from(err)),
    }
}

/// Pre-order walk a nested data structure, applying a function to each element
pub fn prewalk(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/prewalk expects 2 arguments, got {}",
            args.len()
        )));
    }

    crate::validate_expansion!("prewalk", &args[1..2]);
    let function_val = &args[0];
    let data = &args[1];

    fn prewalk_recursive(
        vm: &mut crate::lang::runtime::vm::VirtualMachine,
        function_val: &Val,
        data: &Val,
    ) -> HotResult<Val> {
        // Apply function first (pre-order)
        let transformed = match call_function_with_vm(vm, function_val, data)
            .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
        {
            Ok(val) => val,
            Err(err) => return HotResult::Err(Val::from(err)),
        };

        // Then recurse into children. A constructed value is walked through
        // its fields and keeps its type; a wrapper without map fields (unit
        // variant, newtype, Err) is a leaf.
        match crate::val::as_fields(&transformed) {
            Val::Map(map) if crate::val::is_tagged_wrapper(map) => HotResult::Ok(transformed),
            Val::Vec(items) => {
                let mut result = Vec::new();
                for item in items.iter() {
                    match prewalk_recursive(vm, function_val, item) {
                        HotResult::Ok(walked_item) => result.push(walked_item),
                        HotResult::Err(err) => return HotResult::Err(err),
                    }
                }
                HotResult::Ok(Val::vec(result))
            }
            Val::Map(map) => {
                let mut result_map = ValIndexMap::default();
                for (key, value) in map.iter() {
                    match prewalk_recursive(vm, function_val, value) {
                        HotResult::Ok(walked_value) => {
                            result_map.insert(key.clone(), walked_value);
                        }
                        HotResult::Err(err) => return HotResult::Err(err),
                    }
                }
                HotResult::Ok(crate::val::with_type_of(&transformed, Val::map(result_map)))
            }
            _ => HotResult::Ok(transformed),
        }
    }

    prewalk_recursive(vm, function_val, data)
}

/// Post-order walk a nested data structure, applying a function to each element
pub fn postwalk(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/postwalk expects 2 arguments, got {}",
            args.len()
        )));
    }

    crate::validate_expansion!("postwalk", &args[1..2]);
    let function_val = &args[0];
    let data = &args[1];

    fn postwalk_recursive(
        vm: &mut crate::lang::runtime::vm::VirtualMachine,
        function_val: &Val,
        data: &Val,
    ) -> HotResult<Val> {
        // First recurse into children. A constructed value is walked through
        // its fields and keeps its type; a wrapper without map fields is a leaf.
        let walked = match crate::val::as_fields(data) {
            Val::Map(map) if crate::val::is_tagged_wrapper(map) => data.clone(),
            Val::Vec(items) => {
                let mut result = Vec::new();
                for item in items.iter() {
                    match postwalk_recursive(vm, function_val, item) {
                        HotResult::Ok(walked_item) => result.push(walked_item),
                        HotResult::Err(err) => return HotResult::Err(err),
                    }
                }
                Val::vec(result)
            }
            Val::Map(map) => {
                let mut result_map = ValIndexMap::default();
                for (key, value) in map.iter() {
                    match postwalk_recursive(vm, function_val, value) {
                        HotResult::Ok(walked_value) => {
                            result_map.insert(key.clone(), walked_value);
                        }
                        HotResult::Err(err) => return HotResult::Err(err),
                    }
                }
                crate::val::with_type_of(data, Val::map(result_map))
            }
            _ => data.clone(),
        };

        // Then apply function (post-order)
        match call_function_with_vm(vm, function_val, &walked)
            .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
        {
            Ok(val) => HotResult::Ok(val),
            Err(err) => HotResult::Err(Val::from(err)),
        }
    }

    postwalk_recursive(vm, function_val, data)
}

/// Post-order walk replacing values found in a replacement map
/// using `{old-value: new-value}` substitution
pub fn postwalk_replace(
    _vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(format!(
            "::hot::coll/postwalk-replace expects 2 arguments, got {}",
            args.len()
        )));
    }

    crate::validate_expansion!("postwalk-replace", &args[1..2]);
    let replacement_map = match &args[0] {
        Val::Map(m) => m,
        _ => {
            return HotResult::Err(Val::from(
                "::hot::coll/postwalk-replace: first argument must be a map of {old: new} values"
                    .to_string(),
            ));
        }
    };
    let data = &args[1];

    fn postwalk_replace_recursive(replacement_map: &ValIndexMap, data: &Val) -> Val {
        // First recurse into children (post-order). A constructed value is
        // walked through its fields and keeps its type; a wrapper without map
        // fields is a leaf.
        let walked = match crate::val::as_fields(data) {
            Val::Map(map) if crate::val::is_tagged_wrapper(map) => data.clone(),
            Val::Vec(items) => Val::vec(
                items
                    .iter()
                    .map(|item| postwalk_replace_recursive(replacement_map, item))
                    .collect(),
            ),
            Val::Map(map) => {
                let mut result_map = ValIndexMap::default();
                for (key, value) in map.iter() {
                    result_map.insert(
                        postwalk_replace_recursive(replacement_map, key),
                        postwalk_replace_recursive(replacement_map, value),
                    );
                }
                crate::val::with_type_of(data, Val::map(result_map))
            }
            _ => data.clone(),
        };

        // Then replace this element if it matches a key in the map
        match replacement_map.get(&walked) {
            Some(replacement) => replacement.clone(),
            None => walked,
        }
    }

    HotResult::Ok(postwalk_replace_recursive(replacement_map, data))
}

// --- Deep path operations ---

/// What `coll`, a Map or Vec, holds at `key`: `None` when it has no such key,
/// and `Some(null)` when it holds a null there.
fn get_one<'a>(coll: &'a Val, key: &Val) -> Option<&'a Val> {
    match (crate::val::as_fields(coll), key) {
        (Val::Map(map), _) => map.get(key),
        (Val::Vec(items), Val::Int(index)) => items.get(usize::try_from(*index).ok()?),
        _ => None,
    }
}

/// get-in: walk a path of keys through nested Maps/Vecs.
/// 2-arity: get-in(coll, path) — returns null if any key is missing
/// 3-arity: get-in(coll, path, default) — returns default if any key is missing
pub fn get_in(args: &[Val]) -> HotResult<Val> {
    if args.len() < 2 || args.len() > 3 {
        return HotResult::Err(Val::from(
            "get-in expects 2 or 3 arguments (coll, path, [default])".to_string(),
        ));
    }

    let path = match &args[1] {
        Val::Vec(v) => v,
        _ => {
            return HotResult::Err(Val::from("get-in: path must be a Vec".to_string()));
        }
    };

    let found = path
        .iter()
        .try_fold(&args[0], |current, key| get_one(current, key));
    HotResult::Ok(found.or(args.get(2)).cloned().unwrap_or(Val::Null))
}

/// assoc-in: set a value at a nested path, creating intermediate maps as needed.
/// assoc-in(coll, path, value)
pub fn assoc_in(args: &[Val]) -> HotResult<Val> {
    assoc_in_owned(args.to_vec())
}

/// [`assoc_in`] on arguments it owns: each collection on the path is written
/// in place when nothing else holds it.
pub fn assoc_in_owned(mut args: Vec<Val>) -> HotResult<Val> {
    if args.len() != 3 {
        return HotResult::Err(Val::from(
            "assoc-in expects 3 arguments (coll, path, value)".to_string(),
        ));
    }
    let (Some(value), Some(path), Some(coll)) = (args.pop(), args.pop(), args.pop()) else {
        return HotResult::Err(Val::from("assoc-in expects 3 arguments"));
    };
    let Val::Vec(path) = path else {
        return HotResult::Err(Val::from("assoc-in: path must be a Vec".to_string()));
    };
    match write_at(coll, &path, value) {
        Ok(written) => HotResult::Ok(written),
        Err(error) => HotResult::Err(error),
    }
}

/// `root` with `value` at `path`. Takes each child out of the collection that
/// holds it on the way down, which leaves it held only by whatever held it
/// besides, and puts it back on the way up. A loop, since a path is as long
/// as the caller makes it.
fn write_at(root: Val, path: &[Val], value: Val) -> Result<Val, Val> {
    if path.len() > limits::MAX_VALUE_DEPTH {
        return Err(Val::from(format!(
            "assoc-in: a path of {} keys exceeds the maximum nesting depth ({})",
            path.len(),
            limits::MAX_VALUE_DEPTH
        )));
    }
    let mut parents: Vec<(Val, &Val)> = Vec::with_capacity(path.len());
    let mut current = root;
    let mut whole = true;
    for key in path {
        let child = match crate::val::as_fields(&current) {
            Val::Map(_) => {
                crate::val::with_fields_mut(&mut current, |fields| match fields.get_mut(key) {
                    Some(child) => std::mem::replace(child, Val::Null),
                    None => {
                        fields.insert(key.clone(), Val::Null);
                        Val::map(ValIndexMap::default())
                    }
                })
                .unwrap_or(Val::Null)
            }
            Val::Vec(_) => {
                let Val::Int(index) = key else {
                    // Only an Int finds a place in a Vec: it stays as it is.
                    whole = false;
                    break;
                };
                current = crate::val::into_fields(current);
                let Val::Vec(items) = &mut current else {
                    break;
                };
                std::mem::replace(
                    slot(crate::val::make_mut(items).to_mut(), *index)?,
                    Val::Null,
                )
            }
            // Anything else gives way to a map.
            _ => {
                let mut fields = ValIndexMap::default();
                fields.insert(key.clone(), Val::Null);
                current = Val::map(fields);
                Val::map(ValIndexMap::default())
            }
        };
        parents.push((std::mem::replace(&mut current, child), key));
    }
    if whole {
        current = value;
    }
    while let Some((mut parent, key)) = parents.pop() {
        match (&mut parent, key) {
            (Val::Vec(items), Val::Int(index)) => {
                *slot(crate::val::make_mut(items).to_mut(), *index)? = current;
            }
            (parent, _) => {
                crate::val::with_fields_mut(parent, |fields| fields.insert(key.clone(), current));
            }
        }
        current = parent;
    }
    Ok(current)
}

/// The place of `index` in `items`, which grows with nulls to have one.
fn slot(items: &mut Vec<Val>, index: i64) -> Result<&mut Val, Val> {
    if index < 0 {
        return Err(Val::from(format!(
            "assoc-in: vector index cannot be negative, got {index}"
        )));
    }
    let index = usize::try_from(index).unwrap_or(usize::MAX);
    if index >= items.len() {
        // Growing to reach the index is a user-controlled allocation, so it
        // is bounded rather than left to exhaust memory.
        let len = index.saturating_add(1);
        limits::check_collection_size("assoc-in", len)?;
        limits::try_reserve_vec("assoc-in", items, len - items.len())?;
        items.resize(len, Val::Null);
    }
    Ok(&mut items[index])
}

/// update: apply a function to the value at a key of a map.
/// update(map, key, func), run by the VM, which calls the function
pub fn update(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    let updated = vm.update_key(args.to_vec());
    vm.halt_result(updated)
}

/// update-in: apply a function to the value at a nested path.
/// update-in(coll, path, func) — VM-aware because it needs to call the function
pub fn update_in(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    update_in_owned(vm, args.to_vec())
}

/// [`update_in`] on arguments it owns. `func` is given the value taken out of
/// the collection, so that it, and each collection on the path, is written in
/// place when nothing else holds it.
pub(crate) fn update_in_owned(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    mut args: Vec<Val>,
) -> HotResult<Val> {
    if args.len() != 3 {
        return HotResult::Err(Val::from(
            "update-in expects 3 arguments (coll, path, func)".to_string(),
        ));
    }
    let (Some(func), Some(path), Some(coll)) = (args.pop(), args.pop(), args.pop()) else {
        return HotResult::Err(Val::from("update-in expects 3 arguments"));
    };
    let Val::Vec(keys) = &path else {
        return HotResult::Err(Val::from("update-in: path must be a Vec".to_string()));
    };

    if keys.is_empty() {
        return match call_function_with_vm(vm, &func, &coll)
            .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
        {
            Ok(result) => HotResult::Ok(result),
            Err(e) => HotResult::Err(Val::from(e)),
        };
    }

    // The current value at the path, taken out where there is one. A path
    // that can't be written fails after the function has run.
    let found = keys
        .iter()
        .try_fold(&coll, |current, key| get_one(current, key))
        .cloned();
    let (current, rest) = match found {
        Some(current) => (current, assoc_in_owned(vec![coll, path.clone(), Val::Null])),
        None => (Val::Null, HotResult::Ok(coll)),
    };

    // Apply the function to the current value
    let function = prepare_function(&func);
    let new_value = match call_prepared_given(vm, &function, vec![current])
        .and_then(|val| apply_onerr_disposition(vm, val, OnErrDisposition::Force))
    {
        Ok(result) => result,
        Err(e) => return HotResult::Err(Val::from(e)),
    };

    match rest {
        HotResult::Ok(coll) => assoc_in_owned(vec![coll, path, new_value]),
        error => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::val;

    /// Where a collection's storage lives: equal before and after a write
    /// means the write was in place.
    fn storage(value: &Val) -> *const () {
        match crate::val::as_fields(value) {
            Val::Vec(items) => std::sync::Arc::as_ptr(items).cast(),
            Val::Map(entries) => std::sync::Arc::as_ptr(entries).cast(),
            other => panic!("not a collection: {:?}", other),
        }
    }

    fn written(result: HotResult<Val>) -> Val {
        match result {
            HotResult::Ok(value) => value,
            HotResult::Err(error) => panic!("writer failed: {:?}", error),
        }
    }

    #[test]
    fn owning_writers_write_in_place_when_nothing_else_holds_the_collection() {
        let counted = crate::val::write_stats::counts();
        let map = val!({"a": 1});
        let before = storage(&map);
        let map = written(assoc_owned(vec![map, Val::from("b"), Val::Int(2)]));
        assert_eq!(storage(&map), before);
        assert_eq!(map, val!({"a": 1, "b": 2}));
        // The counts the VM's own tests read say the same.
        let (in_place, copied) = crate::val::write_stats::counts();
        assert_eq!((in_place - counted.0, copied - counted.1), (1, 0));

        let map = written(merge_owned(vec![map, val!({"b": 3, "c": 4})]));
        assert_eq!(storage(&map), before);
        assert_eq!(map, val!({"a": 1, "b": 3, "c": 4}));

        let map = written(delete_owned(vec![map, Val::from("a")]));
        assert_eq!(storage(&map), before);
        assert_eq!(map, val!({"b": 3, "c": 4}));

        let items = val!([1, 2]);
        let before = storage(&items);
        let items = written(concat_owned(vec![items, Val::Null, val!([3])]));
        // A Vec that outgrows its buffer moves its elements, not its storage.
        assert_eq!(storage(&items), before);
        assert_eq!(items, val!([1, 2, 3]));

        let items = written(delete_owned(vec![items, Val::Int(0)]));
        assert_eq!(storage(&items), before);
        assert_eq!(items, val!([2, 3]));
    }

    #[test]
    fn owning_writers_copy_a_collection_something_else_holds() {
        let counted = crate::val::write_stats::counts();
        let original = val!({"a": 1, "nested": {"x": 1}});
        let kept = original.clone();
        let changed = written(assoc_owned(vec![original, Val::from("a"), Val::Int(2)]));
        assert_ne!(storage(&changed), storage(&kept));
        // Both of the map's items were copied.
        let (in_place, copied) = crate::val::write_stats::counts();
        assert_eq!((in_place - counted.0, copied - counted.1), (0, 2));
        assert_eq!(kept, val!({"a": 1, "nested": {"x": 1}}));

        // A nested map is shared with `kept` even though the outer map is
        // now `changed`'s alone: a deep merge copies it rather than write it.
        let merged = written(merge_owned(vec![changed, val!({"nested": {"y": 2}})]));
        assert_eq!(merged, val!({"a": 2, "nested": {"x": 1, "y": 2}}));
        assert_eq!(kept, val!({"a": 1, "nested": {"x": 1}}));

        let removed = written(delete_owned(vec![kept.clone(), Val::from("a")]));
        assert_eq!(removed, val!({"nested": {"x": 1}}));
        assert_eq!(kept, val!({"a": 1, "nested": {"x": 1}}));

        let items = val!([1, 2]);
        let kept = items.clone();
        let longer = written(concat_owned(vec![items.clone(), items]));
        assert_eq!(longer, val!([1, 2, 1, 2]));
        assert_eq!(kept, val!([1, 2]));
        let shorter = written(delete_owned(vec![kept.clone(), Val::Int(-1)]));
        assert_eq!(shorter, val!([1]));
        assert_eq!(kept, val!([1, 2]));
    }

    /// `rest`, `butlast` and `slice` of a Vec answer as copies of its items
    /// do.
    #[test]
    fn parts_of_a_vec_are_its_items() {
        for len in [0_usize, 1, 2, 64, 65, 66, 200] {
            let items: Vec<Val> = (0..len as i64).map(Val::Int).collect();
            let vec = Val::vec(items.clone());
            let check = |part: HotResult<Val>, expected: &[Val], label: &str| {
                let Val::Vec(part) = written(part) else {
                    panic!("not a Vec");
                };
                assert_eq!(part.as_slice(), expected, "{label} of {len} items");
            };
            let after_first = &items[len.min(1)..];
            check(rest(std::slice::from_ref(&vec)), after_first, "rest");
            let given = fast_rest_vec_given(vec![Val::vec(items.clone())]);
            check(HotResult::Ok(given), after_first, "rest of a given Vec");
            let before_last = &items[..len.saturating_sub(1)];
            check(butlast(std::slice::from_ref(&vec)), before_last, "butlast");
            for start in [-1_i64, 0, 1, 2, 65, 150, 200, 201] {
                let from = (start.max(0) as usize).min(len);
                let label = format!("slice from {start}");
                check(
                    slice(&[vec.clone(), Val::Int(start)]),
                    &items[from..],
                    &label,
                );
                for end in [-1_i64, 0, 1, 64, 199, 200, 300] {
                    let to = (end.max(0) as usize).min(len).max(from);
                    check(
                        slice(&[vec.clone(), Val::Int(start), Val::Int(end)]),
                        &items[from..to],
                        &format!("{label} to {end}"),
                    );
                }
            }
            assert_eq!(vec, Val::vec(items.clone()));
        }
    }

    #[test]
    fn merge_measures_the_map_merged_in_and_not_the_one_written() {
        let depth = crate::lang::runtime::limits::MAX_VALUE_DEPTH + 10;
        let nested = || {
            (0..depth).fold(val!({}), |inner, _| {
                Val::map(ValIndexMap::from_iter([(Val::from("k"), inner)]))
            })
        };
        // The merge would walk all of the right map.
        match merge_owned(vec![val!({"a": 1}), nested()]) {
            HotResult::Err(error) => assert!(error.to_string().contains("nesting depth")),
            HotResult::Ok(_) => panic!("merged a map nested past the limit"),
        }
        // It reaches the left one at "a" alone.
        let merged = written(merge_owned(vec![nested(), val!({"a": 1})]));
        assert_eq!(
            get(&[merged.clone(), Val::from("a")]),
            HotResult::Ok(Val::Int(1))
        );
        assert!(matches!(
            crate::val::as_fields(&merged),
            Val::Map(entries) if entries.len() == 2
        ));
    }

    #[test]
    fn owning_writers_keep_a_constructed_values_type() {
        let server = val!({
            "$type": "::test/Server",
            "$val": {"host": "a.example", "port": 1}
        });
        let fields = storage(&server);
        let moved = written(assoc_owned(vec![server, Val::from("port"), Val::Int(2)]));
        assert_eq!(storage(&moved), fields, "its fields are written in place");
        assert_eq!(
            moved,
            val!({"$type": "::test/Server", "$val": {"host": "a.example", "port": 2}})
        );

        let kept = moved.clone();
        let merged = written(merge_owned(vec![moved, val!({"port": 3})]));
        assert_eq!(
            merged,
            val!({"$type": "::test/Server", "$val": {"host": "a.example", "port": 3}})
        );
        assert_eq!(
            kept,
            val!({"$type": "::test/Server", "$val": {"host": "a.example", "port": 2}})
        );

        // `delete` reads a constructed value as its fields: a plain map.
        let plain = written(delete_owned(vec![kept.clone(), Val::from("port")]));
        assert_eq!(plain, val!({"host": "a.example"}));
        assert_eq!(
            kept,
            val!({"$type": "::test/Server", "$val": {"host": "a.example", "port": 2}})
        );
    }

    #[test]
    fn owning_writers_agree_with_the_borrowing_forms_on_what_they_refuse() {
        for args in [
            vec![Val::Int(1), Val::from("k"), Val::Int(1)],
            vec![val!({"a": 1}), Val::from("k")],
        ] {
            assert!(matches!(assoc(&args), HotResult::Err(_)));
            assert!(matches!(assoc_owned(args), HotResult::Err(_)));
        }
        assert!(matches!(
            merge_owned(vec![val!({"a": 1}), Val::Int(1)]),
            HotResult::Err(_)
        ));
        assert!(matches!(
            concat_owned(vec![val!([1]), val!({"a": 1})]),
            HotResult::Err(_)
        ));
        assert!(matches!(
            delete_owned(vec![Val::Int(1), Val::Int(0)]),
            HotResult::Err(_)
        ));
    }

    #[test]
    fn test_merge_preserves_left_key_order() {
        let mut a = ValIndexMap::default();
        a.insert(Val::from("a"), Val::Int(1));
        a.insert(Val::from("b"), Val::Int(2));
        let mut b = ValIndexMap::default();
        b.insert(Val::from("b"), Val::Int(3));
        b.insert(Val::from("c"), Val::Int(4));

        let result = merge(&[Val::map(a), Val::map(b)]);
        match result {
            HotResult::Ok(Val::Map(m)) => {
                let keys: Vec<Val> = m.keys().cloned().collect();
                assert_eq!(
                    keys,
                    vec![Val::from("a"), Val::from("b"), Val::from("c")],
                    "left map's key order wins"
                );
                assert_eq!(
                    m.get(&Val::from("b")),
                    Some(&Val::Int(3)),
                    "right value wins"
                );
            }
            other => panic!("Expected map, got {:?}", other),
        }
    }

    #[test]
    fn test_get_map_found() {
        let mut map = ValIndexMap::default();
        map.insert(Val::from("a"), Val::Int(1));
        map.insert(Val::from("b"), Val::Int(2));

        // 2-arity: get(map, key) - found
        let result = get(&[Val::map(map.clone()), Val::from("a")]);
        assert_eq!(result, HotResult::Ok(Val::Int(1)));
    }

    #[test]
    fn test_get_map_not_found() {
        let mut map = ValIndexMap::default();
        map.insert(Val::from("a"), Val::Int(1));

        // 2-arity: get(map, key) - not found, returns null
        let result = get(&[Val::map(map.clone()), Val::from("missing")]);
        assert_eq!(result, HotResult::Ok(Val::Null));
    }

    #[test]
    fn test_get_map_with_default() {
        let mut map = ValIndexMap::default();
        map.insert(Val::from("a"), Val::Int(1));

        // 3-arity: get(map, key, default) - not found, returns default
        let result = get(&[Val::map(map), Val::from("missing"), Val::from("default")]);
        assert_eq!(result, HotResult::Ok(Val::from("default")));
    }

    #[test]
    fn test_get_vec_found() {
        let vec = vec![Val::Int(10), Val::Int(20), Val::Int(30)];

        let result = get(&[Val::vec(vec.clone()), Val::Int(1)]);
        assert_eq!(result, HotResult::Ok(Val::Int(20)));
    }

    #[test]
    fn test_get_vec_out_of_bounds() {
        let vec = vec![Val::Int(10), Val::Int(20)];

        // Out of bounds returns null
        let result = get(&[Val::vec(vec.clone()), Val::Int(10)]);
        assert_eq!(result, HotResult::Ok(Val::Null));
    }

    #[test]
    fn test_get_vec_with_default() {
        let vec = vec![Val::Int(10), Val::Int(20)];

        // Out of bounds returns default
        let result = get(&[Val::vec(vec), Val::Int(10), Val::Int(-1)]);
        assert_eq!(result, HotResult::Ok(Val::Int(-1)));
    }

    #[test]
    fn test_get_vec_negative_index() {
        let vec = vec![Val::Int(10), Val::Int(20)];

        // Negative index returns null (or default)
        let result = get(&[Val::vec(vec), Val::Int(-1)]);
        assert_eq!(result, HotResult::Ok(Val::Null));
    }

    #[test]
    fn test_get_str_found() {
        // Get character at index
        let result = get(&[Val::from("hello"), Val::Int(0)]);
        assert_eq!(result, HotResult::Ok(Val::from("h")));

        let result = get(&[Val::from("hello"), Val::Int(4)]);
        assert_eq!(result, HotResult::Ok(Val::from("o")));
    }

    #[test]
    fn test_get_str_out_of_bounds() {
        let result = get(&[Val::from("hello"), Val::Int(100)]);
        assert_eq!(result, HotResult::Ok(Val::Null));
    }

    #[test]
    fn test_get_bytes_found() {
        let bytes = vec![65u8, 66, 67]; // ABC

        let result = get(&[Val::bytes(bytes.clone()), Val::Int(0)]);
        assert_eq!(result, HotResult::Ok(Val::Int(65)));

        let result = get(&[Val::bytes(bytes), Val::Int(2)]);
        assert_eq!(result, HotResult::Ok(Val::Int(67)));
    }

    #[test]
    fn test_get_bytes_out_of_bounds() {
        let bytes = vec![65u8, 66, 67];

        let result = get(&[Val::bytes(bytes), Val::Int(10)]);
        assert_eq!(result, HotResult::Ok(Val::Null));
    }

    #[test]
    fn test_get_bytes_with_default() {
        let bytes = vec![65u8, 66, 67];

        let result = get(&[Val::bytes(bytes), Val::Int(10), Val::Int(-1)]);
        assert_eq!(result, HotResult::Ok(Val::Int(-1)));
    }

    #[test]
    fn test_get_wrong_arity() {
        // Too few args
        let result = get(&[Val::vec(vec![Val::Int(1)])]);
        assert!(matches!(result, HotResult::Err(_)));

        // Too many args
        let result = get(&[
            Val::vec(vec![Val::Int(1)]),
            Val::Int(0),
            Val::Int(0),
            Val::Int(0),
        ]);
        assert!(matches!(result, HotResult::Err(_)));
    }

    #[test]
    fn test_get_vec_wrong_index_type() {
        let vec = vec![Val::Int(10), Val::Int(20)];

        // String index on Vec should error
        let result = get(&[Val::vec(vec), Val::from("a")]);
        assert!(matches!(result, HotResult::Err(_)));
    }

    // --- get_in tests ---

    #[test]
    fn test_get_in_nested_map() {
        let inner = crate::val::val_index_map! {
            Val::from("c") => Val::Int(42),
        };
        let mid = crate::val::val_index_map! {
            Val::from("b") => Val::map(inner),
        };
        let outer = crate::val::val_index_map! {
            Val::from("a") => Val::map(mid),
        };
        let path = vec![Val::from("a"), Val::from("b"), Val::from("c")];
        let result = get_in(&[Val::map(outer), Val::vec(path)]);
        assert_eq!(result, HotResult::Ok(Val::Int(42)));
    }

    #[test]
    fn test_get_in_mixed_map_vec() {
        let user = crate::val::val_index_map! {
            Val::from("name") => Val::from("Alice"),
        };
        let users_vec = vec![Val::map(user)];
        let outer = crate::val::val_index_map! {
            Val::from("users") => Val::vec(users_vec),
        };
        let path = vec![Val::from("users"), Val::Int(0), Val::from("name")];
        let result = get_in(&[Val::map(outer), Val::vec(path)]);
        assert_eq!(result, HotResult::Ok(Val::from("Alice")));
    }

    #[test]
    fn test_get_in_missing_key() {
        let m = crate::val::val_index_map! { Val::from("a") => Val::Int(1) };
        let path = vec![Val::from("b"), Val::from("c")];
        let result = get_in(&[Val::map(m), Val::vec(path)]);
        assert_eq!(result, HotResult::Ok(Val::Null));
    }

    #[test]
    fn test_get_in_with_default() {
        let m = crate::val::val_index_map! { Val::from("a") => Val::Int(1) };
        let path = vec![Val::from("b")];
        let result = get_in(&[Val::map(m), Val::vec(path), Val::from("fallback")]);
        assert_eq!(result, HotResult::Ok(Val::from("fallback")));
    }

    #[test]
    fn test_get_in_empty_path() {
        let m = crate::val::val_index_map! { Val::from("a") => Val::Int(1) };
        let result = get_in(&[Val::map(m.clone()), Val::vec(vec![])]);
        assert_eq!(result, HotResult::Ok(Val::map(m)));
    }

    // --- assoc_in tests ---

    #[test]
    fn test_assoc_in_nested() {
        let inner = crate::val::val_index_map! { Val::from("b") => Val::Int(1) };
        let outer = crate::val::val_index_map! { Val::from("a") => Val::map(inner) };
        let path = vec![Val::from("a"), Val::from("b")];
        let result = assoc_in(&[Val::map(outer), Val::vec(path), Val::Int(99)]);
        if let HotResult::Ok(Val::Map(m)) = &result
            && let Some(Val::Map(inner)) = m.get(&Val::from("a"))
        {
            assert_eq!(inner.get(&Val::from("b")), Some(&Val::Int(99)));
            return;
        }
        panic!("assoc_in nested failed: {:?}", result);
    }

    #[test]
    fn test_assoc_in_creates_intermediates() {
        let m = crate::val::val_index_map! {};
        let path = vec![Val::from("a"), Val::from("b")];
        let result = assoc_in(&[Val::map(m), Val::vec(path), Val::Int(1)]);
        if let HotResult::Ok(Val::Map(outer)) = &result
            && let Some(Val::Map(inner)) = outer.get(&Val::from("a"))
        {
            assert_eq!(inner.get(&Val::from("b")), Some(&Val::Int(1)));
            return;
        }
        panic!("assoc_in create intermediates failed: {:?}", result);
    }

    #[test]
    fn test_assoc_in_preserves_siblings() {
        let inner = crate::val::val_index_map! {
            Val::from("b") => Val::Int(1),
            Val::from("c") => Val::Int(2),
        };
        let outer = crate::val::val_index_map! { Val::from("a") => Val::map(inner) };
        let path = vec![Val::from("a"), Val::from("b")];
        let result = assoc_in(&[Val::map(outer), Val::vec(path), Val::Int(99)]);
        if let HotResult::Ok(Val::Map(outer)) = &result
            && let Some(Val::Map(inner)) = outer.get(&Val::from("a"))
        {
            assert_eq!(inner.get(&Val::from("b")), Some(&Val::Int(99)));
            assert_eq!(inner.get(&Val::from("c")), Some(&Val::Int(2)));
            return;
        }
        panic!("assoc_in preserve siblings failed: {:?}", result);
    }

    // Ints and Decs sort by value together; they used to sort by type, as
    // their debug strings (`Dec(..)` before `Int(..)`).
    #[test]
    fn sort_orders_mixed_int_and_dec_by_value() {
        let dec = |s: &str| Val::Dec(s.parse().unwrap());
        let input = Val::vec(vec![dec("82.32"), Val::Int(65), dec("70.5"), Val::Int(100)]);
        let HotResult::Ok(sorted) = sort(&[input]) else {
            panic!("sort failed");
        };
        assert_eq!(
            sorted,
            Val::vec(vec![Val::Int(65), dec("70.5"), dec("82.32"), Val::Int(100)])
        );

        // Equal values keep a fixed order, and a mixed list is totally
        // ordered: numbers stay together, by value, among other types.
        let input = Val::vec(vec![
            Val::from("b"),
            dec("2.0"),
            Val::Null,
            Val::Int(2),
            Val::Int(-3),
            Val::from("a"),
            dec("-3.5"),
        ]);
        let HotResult::Ok(sorted) = sort(&[input]) else {
            panic!("sort failed");
        };
        assert_eq!(
            sorted,
            Val::vec(vec![
                Val::Null,
                dec("-3.5"),
                Val::Int(-3),
                Val::Int(2),
                dec("2.0"),
                Val::from("a"),
                Val::from("b"),
            ])
        );
    }

    /// What `slice` gave when it collected the string's characters.
    fn slice_by_collecting(s: &str, start: i64, end: Option<i64>) -> String {
        let chars: Vec<char> = s.chars().collect();
        let len = chars.len();
        let start_idx = (start.max(0) as usize).min(len);
        let end_idx = end.map_or(len, |end| (end.max(0) as usize).min(len));
        if start_idx <= end_idx {
            chars[start_idx..end_idx].iter().collect()
        } else {
            String::new()
        }
    }

    /// The functions that read a string by character position no longer collect
    /// its characters. Each must still give what collecting gave, at every
    /// position around both ends, on text whose characters vary in width and
    /// on strings long enough to take the standard library's chunked skip.
    #[test]
    fn str_position_functions_match_collecting_the_characters() {
        let long_ascii = "0123456789".repeat(12);
        let long_mixed = "aé日🙂".repeat(30);
        let samples = [
            "",
            "a",
            "é",
            "🙂",
            "héllo",
            "日本語テキスト",
            "🙂a🙂",
            "e\u{301}x",
            long_ascii.as_str(),
            long_mixed.as_str(),
        ];
        let ok = |result: HotResult<Val>, call: String| match result {
            HotResult::Ok(value) => value,
            HotResult::Err(error) => panic!("{call}: {error:?}"),
        };
        for s in samples {
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            let mut indexes: Vec<i64> = (-len - 2..=len + 2).collect();
            indexes.extend([i64::MIN, i64::MAX]);
            for &start in &indexes {
                let call = format!("slice({s:?}, {start})");
                assert_eq!(
                    ok(slice(&[Val::from(s), Val::Int(start)]), call.clone()),
                    Val::from(slice_by_collecting(s, start, None)),
                    "{call}"
                );
                for &end in &indexes {
                    let call = format!("slice({s:?}, {start}, {end})");
                    assert_eq!(
                        ok(
                            slice(&[Val::from(s), Val::Int(start), Val::Int(end)]),
                            call.clone()
                        ),
                        Val::from(slice_by_collecting(s, start, Some(end))),
                        "{call}"
                    );
                }

                let call = format!("nth({s:?}, {start})");
                let by_collecting = chars
                    .get(start as usize)
                    .map_or(Val::Null, |c| Val::from(c.to_string()));
                assert_eq!(
                    ok(nth(&[Val::from(s), Val::Int(start)]), call.clone()),
                    by_collecting,
                    "{call}"
                );

                let call = format!("delete({s:?}, {start})");
                let target = if start < 0 {
                    len.saturating_add(start)
                } else {
                    start
                };
                let by_collecting: String = chars
                    .iter()
                    .enumerate()
                    .filter(|(position, _)| *position as i64 != target)
                    .map(|(_, c)| c)
                    .collect();
                assert_eq!(
                    ok(delete(&[Val::from(s), Val::Int(start)]), call.clone()),
                    Val::from(by_collecting),
                    "{call}"
                );
            }

            let call = format!("rest({s:?})");
            assert_eq!(
                ok(rest(&[Val::from(s)]), call.clone()),
                Val::from(chars.iter().skip(1).collect::<String>()),
                "{call}"
            );
            let call = format!("butlast({s:?})");
            let kept = chars.len().saturating_sub(1);
            assert_eq!(
                ok(butlast(&[Val::from(s)]), call.clone()),
                Val::from(chars[..kept].iter().collect::<String>()),
                "{call}"
            );
        }
    }
}
