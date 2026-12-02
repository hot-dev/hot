// Type constructor functions for Hot library
// These functions implement core type constructors and type conversion

use crate::val::Val;
use crate::val::ValIndexMap;
use crate::{validate_args, validate_args_at_least};
use fastnum::D256;

/// Hot Result type for Rust library functions
/// This enum is used by all hotlib functions to return success or failure.
#[derive(Debug, Clone, PartialEq)]
pub enum HotResult<T> {
    Ok(T),
    Err(T),
}

impl<T> HotResult<T> {
    pub fn ok(self) -> Option<T> {
        match self {
            HotResult::Ok(val) => Some(val),
            HotResult::Err(_) => None,
        }
    }

    pub fn err(self) -> Option<T> {
        match self {
            HotResult::Ok(_) => None,
            HotResult::Err(val) => Some(val),
        }
    }
}

/// What `Str` checks before converting `arg`. A Str is returned as it is and
/// Bytes become text of about their length; only a collection is formatted.
fn check_str_arg(arg: &Val) -> Result<(), String> {
    match arg {
        Val::Str(_) => Ok(()),
        Val::Bytes(bytes) => crate::lang::runtime::limits::check_string_bytes("Str", bytes.len())
            .map_err(|e| match e {
                Val::Str(text) => text.to_string(),
                other => other.to_string(),
            }),
        _ => arg.check_text_shape("Str"),
    }
}

/// Core Str type constructor
pub(crate) fn str_internal(args: &[Val]) -> HotResult<Val> {
    for arg in args {
        if let Err(error) = check_str_arg(arg) {
            return HotResult::Err(Val::from(error));
        }
    }
    if args.is_empty() {
        return HotResult::Ok(Val::from(""));
    }

    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "Str constructor expects 0 or 1 arguments, got {}",
            args.len()
        )));
    }

    match &args[0] {
        Val::Str(s) => HotResult::Ok(Val::from(s.clone())),
        Val::Int(i) => HotResult::Ok(Val::from(i.to_string())),
        Val::Dec(d) => HotResult::Ok(Val::from(d.to_string())),
        Val::Bool(b) => HotResult::Ok(Val::from(b.to_string())),
        Val::Null => HotResult::Ok(Val::from("")),
        Val::Map(m) => {
            // Delegate Hot time typed objects to ::hot::time/to-string for ISO formatting
            if crate::val::tagged_type_name(m).is_some_and(|name| name.starts_with("::hot::time/"))
            {
                return crate::lang::hot::time::to_string(std::slice::from_ref(&args[0]));
            }
            HotResult::Ok(Val::from(format_map_for_string(m)))
        }
        Val::Vec(v) => HotResult::Ok(Val::from(format_vec_for_string(v))),
        Val::Bytes(bytes) => {
            // Convert bytes to UTF-8 string (lossy - replaces invalid UTF-8 with replacement char)
            match String::from_utf8(bytes.to_vec()) {
                Ok(s) => HotResult::Ok(Val::from(s)),
                Err(_) => {
                    // Fall back to lossy conversion if not valid UTF-8
                    HotResult::Ok(Val::from(String::from_utf8_lossy(bytes).to_string()))
                }
            }
        }
        Val::Box(b) => {
            // Try to downcast to FunctionRef for clean string conversion
            if let Some(func_ref) = b
                .as_any()
                .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
            {
                HotResult::Ok(Val::from(func_ref.name.clone()))
            } else {
                // Fallback to debug representation for other Box types
                HotResult::Ok(Val::from(format!("{:?}", args[0])))
            }
        }
        _ => HotResult::Ok(Val::from(format!("{:?}", args[0]))),
    }
}

thread_local! {
    static STR_DISPATCH_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

const MAX_STR_DISPATCH_DEPTH: u32 = 16;

/// VM-aware Str constructor with implements-dispatch
pub fn str_constructor(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    for arg in args {
        if let Err(error) = check_str_arg(arg) {
            return HotResult::Err(Val::from(error));
        }
    }
    if args.is_empty() {
        return HotResult::Ok(Val::from(""));
    }
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "Str constructor expects 0 or 1 arguments, got {}",
            args.len()
        )));
    }

    // If arg is a typed object, try user-defined implementation: SourceType -> Str
    if let Val::Map(map) = &args[0] {
        tracing::debug!("str_constructor_vm: Processing map argument: {:?}", map);
        // If this is a typed Fn value, unwrap to its $val string before proceeding
        if crate::val::tagged_type_name(map) == Some("::hot::type/Fn")
            && let Some(inner) = map.get(&Val::from("$val"))
        {
            // Stringify function refs by their $val (e.g., "::ns/fn")
            if let Val::Str(s) = inner {
                return HotResult::Ok(Val::from(s.clone()));
            }
        }
        if let Some(type_name_full) = crate::val::tagged_type_name(map) {
            let source_short = type_name_full
                .rsplit('/')
                .next()
                .unwrap_or(type_name_full)
                .to_string();
            let key = (source_short.clone(), "::hot::type/Str".to_string());
            let key_full = (type_name_full.to_owned(), "::hot::type/Str".to_string());

            tracing::debug!(
                "Type dispatch: Looking for implementation for type '{}' (short: '{}') -> Str",
                type_name_full,
                source_short
            );
            tracing::debug!("Type dispatch: Trying keys: {:?} and {:?}", key, key_full);
            tracing::debug!(
                "Type dispatch: Available implementations: {:?}",
                vm.get_type_implementations()
            );

            // Use scope-aware type implementation resolution
            if let Some(impl_fn_name) = vm
                .resolve_type_implementation(type_name_full, "::hot::type/Str")
                .or_else(|| vm.resolve_type_implementation(&source_short, "::hot::type/Str"))
            {
                // Check type-dispatch recursion depth before calling the
                // implementation. This catches buggy T -> Str implementations
                // that call Str() on the same type, preventing unbounded Rust
                // stack growth that would crash the worker process.
                let depth = STR_DISPATCH_DEPTH.get();
                if depth >= MAX_STR_DISPATCH_DEPTH {
                    return HotResult::Err(Val::from(format!(
                        "Str type dispatch recursion limit reached (depth {}) for type '{}'",
                        depth, type_name_full
                    )));
                }

                tracing::debug!(
                    "Type dispatch: Found implementation function '{}'",
                    impl_fn_name
                );

                // For objects with $val field, extract the inner data for the implementation
                let dispatch_arg = if let Some(inner_val) = map.get(&Val::from("$val")) {
                    tracing::debug!(
                        "Type dispatch: Extracting $val for implementation: {:?}",
                        inner_val
                    );
                    // Create a new typed object with the inner data and the type
                    if let Val::Map(inner_map) = inner_val {
                        let mut typed_inner = inner_map.clone();
                        std::sync::Arc::make_mut(&mut typed_inner)
                            .insert(Val::from("$type"), Val::from(type_name_full.to_owned()));
                        Val::Map(typed_inner)
                    } else {
                        // For non-map $val, create a simple typed wrapper
                        let mut typed_wrapper = ValIndexMap::default();
                        typed_wrapper
                            .insert(Val::from("$type"), Val::from(type_name_full.to_owned()));
                        typed_wrapper.insert(Val::from("$val"), inner_val.clone());
                        Val::map(typed_wrapper)
                    }
                } else {
                    // No $val field, use the object as-is
                    args[0].clone()
                };
                // Try calling by qualified name first (current namespace), then type's namespace, then unqualified
                let qualified = if impl_fn_name.starts_with("::") {
                    // The registry stores namespace-qualified impl names; use
                    // them directly. Bare names (older caches, function-local
                    // arrows) fall back to the historical prefix chain.
                    impl_fn_name.clone()
                } else {
                    format!("{}/{}", vm.get_current_namespace(), impl_fn_name)
                };

                // Extract the type's namespace from the full type name
                let type_namespace = if let Some(slash_pos) = type_name_full.rfind('/') {
                    &type_name_full[..slash_pos]
                } else {
                    type_name_full
                };
                let type_qualified = if impl_fn_name.starts_with("::") {
                    impl_fn_name.clone()
                } else {
                    format!("{}/{}", type_namespace, impl_fn_name)
                };

                // Each distinct name is tried once. A qualified implementation
                // name makes all three the same: retrying it would run a
                // failing conversion, side effects included, three times.
                let mut candidates: Vec<&str> = vec![&qualified];
                for name in [type_qualified.as_str(), impl_fn_name.as_str()] {
                    if !candidates.contains(&name) {
                        candidates.push(name);
                    }
                }
                STR_DISPATCH_DEPTH.set(depth + 1);
                let mut call_res = vm.execute_function_call_by_name(
                    candidates[0],
                    std::slice::from_ref(&dispatch_arg),
                );
                for name in &candidates[1..] {
                    if call_res.is_ok() {
                        break;
                    }
                    call_res =
                        vm.execute_function_call_by_name(name, std::slice::from_ref(&dispatch_arg));
                }
                STR_DISPATCH_DEPTH.set(depth);

                match call_res {
                    Ok(val) => {
                        // Guard: if the implementation returned the same typed value,
                        // fall through to str_internal to avoid infinite recursion
                        if let Val::Map(result_map) = &val
                            && crate::val::tagged_type_name(result_map) == Some(type_name_full)
                        {
                            return str_internal(args);
                        }
                        return HotResult::Ok(val);
                    }
                    Err(e) => return HotResult::Err(Val::from(e.to_string())),
                }
            }
        }
    }

    // Fallback to regular constructor behavior (string conversion)
    str_internal(args)
}

/// Core Int type constructor
fn int_internal(args: &[Val]) -> HotResult<Val> {
    validate_args!("Int constructor", args, 1);

    match &args[0] {
        Val::Int(i) => HotResult::Ok(Val::Int(*i)),
        Val::Dec(d) => {
            // Truncate toward zero (drop the fractional part), the
            // conventional int-cast semantics: Int(3.7) = 3, Int(-2.9) = -2.
            // Use round(x) for nearest-integer conversion instead.
            let truncated = if d.is_sign_negative() {
                d.ceil()
            } else {
                d.floor()
            };
            HotResult::Ok(
                truncated
                    .to_i64()
                    .ok()
                    .map_or_else(crate::lang::hot::math::int_overflow, Val::Int),
            )
        }
        Val::Str(s) => match s.parse::<i64>() {
            Ok(i) => HotResult::Ok(Val::Int(i)),
            Err(_) => HotResult::Err(Val::from(format!("Cannot convert '{}' to Int", s))),
        },
        Val::Bool(b) => HotResult::Ok(Val::Int(if *b { 1 } else { 0 })),
        Val::Map(m) => {
            // Check if this is a typed object that implements Int
            if crate::val::tagged_type_name(m).is_some() {
                // Look for $val field or type implementation
                if let Some(val_field) = m.get(&Val::from("$val")) {
                    return int_internal(std::slice::from_ref(val_field));
                }
            }
            HotResult::Err(Val::from("Cannot convert Map to Int"))
        }
        _ => HotResult::Err(Val::from(format!("Cannot convert {:?} to Int", args[0]))),
    }
}

/// VM-aware Int constructor with implements-dispatch
pub fn int_constructor(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "Int constructor expects 1 argument, got {}",
            args.len()
        )));
    }
    if let Val::Map(map) = &args[0]
        && let Some(type_name_full) = crate::val::tagged_type_name(map)
    {
        let source_short = type_name_full
            .rsplit('/')
            .next()
            .unwrap_or(type_name_full)
            .to_string();

        // Use scope-aware type implementation resolution
        if let Some(impl_fn_name) = vm
            .resolve_type_implementation(type_name_full, "::hot::type/Int")
            .or_else(|| vm.resolve_type_implementation(&source_short, "::hot::type/Int"))
        {
            let qualified = if impl_fn_name.starts_with("::") {
                // The registry stores namespace-qualified impl names; use
                // them directly. Bare names (older caches, function-local
                // arrows) fall back to the historical prefix chain.
                impl_fn_name.clone()
            } else {
                format!("{}/{}", vm.get_current_namespace(), impl_fn_name)
            };
            // The bare name is a second way to find the conversion, not a
            // second attempt at it: when the two names are the same, a
            // failing conversion would run twice, side effects included.
            let mut call_res =
                vm.execute_function_call_by_name(&qualified, std::slice::from_ref(&args[0]));
            if call_res.is_err() && qualified != impl_fn_name {
                call_res =
                    vm.execute_function_call_by_name(&impl_fn_name, std::slice::from_ref(&args[0]));
            }
            match call_res {
                Ok(val) => return HotResult::Ok(val),
                Err(e) => return HotResult::Err(Val::from(e.to_string())),
            }
        }
    }
    int_internal(args)
}

/// Core Dec type constructor
fn dec_internal(args: &[Val]) -> HotResult<Val> {
    validate_args!("Dec constructor", args, 1);

    match &args[0] {
        Val::Dec(d) => HotResult::Ok(Val::Dec(*d)),
        Val::Int(i) => HotResult::Ok(Val::Dec(D256::from(*i))),
        Val::Str(s) => match s.parse::<D256>() {
            // "NaN" and "Infinity" parse, but no Dec holds them.
            Ok(d) if d.is_finite() => HotResult::Ok(Val::Dec(d)),
            _ => HotResult::Err(Val::from(format!("Cannot convert '{}' to Dec", s))),
        },
        Val::Bool(b) => HotResult::Ok(Val::Dec(D256::from(if *b { 1 } else { 0 }))),
        Val::Map(m) => {
            // Check if this is a typed object that implements Dec
            if crate::val::tagged_type_name(m).is_some() {
                // Look for $val field or type implementation
                if let Some(val_field) = m.get(&Val::from("$val")) {
                    return dec_internal(std::slice::from_ref(val_field));
                }
            }
            HotResult::Err(Val::from("Cannot convert Map to Dec"))
        }
        _ => HotResult::Err(Val::from(format!("Cannot convert {:?} to Dec", args[0]))),
    }
}

/// VM-aware Dec constructor with implements-dispatch
pub fn dec_constructor(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "Dec constructor expects 1 argument, got {}",
            args.len()
        )));
    }
    if let Val::Map(map) = &args[0]
        && let Some(type_name_full) = crate::val::tagged_type_name(map)
    {
        let source_short = type_name_full
            .rsplit('/')
            .next()
            .unwrap_or(type_name_full)
            .to_string();

        // Use scope-aware type implementation resolution (same as str_constructor)
        if let Some(impl_fn_name) = vm
            .resolve_type_implementation(type_name_full, "::hot::type/Dec")
            .or_else(|| vm.resolve_type_implementation(&source_short, "::hot::type/Dec"))
        {
            let qualified = if impl_fn_name.starts_with("::") {
                // The registry stores namespace-qualified impl names; use
                // them directly. Bare names (older caches, function-local
                // arrows) fall back to the historical prefix chain.
                impl_fn_name.clone()
            } else {
                format!("{}/{}", vm.get_current_namespace(), impl_fn_name)
            };
            // The bare name is a second way to find the conversion, not a
            // second attempt at it: when the two names are the same, a
            // failing conversion would run twice, side effects included.
            let mut call_res =
                vm.execute_function_call_by_name(&qualified, std::slice::from_ref(&args[0]));
            if call_res.is_err() && qualified != impl_fn_name {
                call_res =
                    vm.execute_function_call_by_name(&impl_fn_name, std::slice::from_ref(&args[0]));
            }
            match call_res {
                Ok(val) => return HotResult::Ok(val),
                Err(e) => return HotResult::Err(Val::from(e.to_string())),
            }
        }
    }
    dec_internal(args)
}

/// Core Bool type constructor
fn bool_internal(args: &[Val]) -> HotResult<Val> {
    validate_args!("Bool constructor", args, 1);

    match &args[0] {
        Val::Bool(b) => HotResult::Ok(Val::Bool(*b)),
        Val::Int(i) => HotResult::Ok(Val::Bool(*i != 0)),
        Val::Dec(d) => HotResult::Ok(Val::Bool(!d.is_zero())),
        Val::Str(s) => match s.to_lowercase().as_str() {
            "true" | "yes" | "1" => HotResult::Ok(Val::Bool(true)),
            "false" | "no" | "0" => HotResult::Ok(Val::Bool(false)),
            _ => HotResult::Err(Val::from(format!("Cannot convert '{}' to Bool", s))),
        },
        Val::Null => HotResult::Ok(Val::Bool(false)),
        _ => HotResult::Err(Val::from(format!("Cannot convert {:?} to Bool", args[0]))),
    }
}

/// VM-aware Bool constructor with implements-dispatch
pub fn bool_constructor(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "Bool constructor expects 1 argument, got {}",
            args.len()
        )));
    }
    if let Val::Map(map) = &args[0]
        && let Some(type_name_full) = crate::val::tagged_type_name(map)
    {
        let source_short = type_name_full
            .rsplit('/')
            .next()
            .unwrap_or(type_name_full)
            .to_string();

        // Use scope-aware type implementation resolution
        if let Some(impl_fn_name) = vm
            .resolve_type_implementation(type_name_full, "::hot::type/Bool")
            .or_else(|| vm.resolve_type_implementation(&source_short, "::hot::type/Bool"))
        {
            let qualified = if impl_fn_name.starts_with("::") {
                // The registry stores namespace-qualified impl names; use
                // them directly. Bare names (older caches, function-local
                // arrows) fall back to the historical prefix chain.
                impl_fn_name.clone()
            } else {
                format!("{}/{}", vm.get_current_namespace(), impl_fn_name)
            };
            // The bare name is a second way to find the conversion, not a
            // second attempt at it: when the two names are the same, a
            // failing conversion would run twice, side effects included.
            let mut call_res =
                vm.execute_function_call_by_name(&qualified, std::slice::from_ref(&args[0]));
            if call_res.is_err() && qualified != impl_fn_name {
                call_res =
                    vm.execute_function_call_by_name(&impl_fn_name, std::slice::from_ref(&args[0]));
            }
            match call_res {
                Ok(val) => return HotResult::Ok(val),
                Err(e) => return HotResult::Err(Val::from(e.to_string())),
            }
        }
    }
    bool_internal(args)
}

/// Core Byte type constructor
pub fn byte_constructor(args: &[Val]) -> HotResult<Val> {
    validate_args!("Byte constructor", args, 1);

    match &args[0] {
        Val::Byte(b) => HotResult::Ok(Val::Byte(*b)),
        Val::Int(i) => {
            if *i >= 0 && *i <= 255 {
                HotResult::Ok(Val::Byte(*i as u8))
            } else {
                HotResult::Err(Val::from(format!("Int {} is out of byte range (0-255)", i)))
            }
        }
        Val::Str(s) => match s.parse::<u8>() {
            Ok(b) => HotResult::Ok(Val::Byte(b)),
            Err(_) => HotResult::Err(Val::from(format!("Cannot convert '{}' to Byte", s))),
        },
        _ => HotResult::Err(Val::from(format!("Cannot convert {:?} to Byte", args[0]))),
    }
}

/// Core Bytes type constructor
pub fn bytes_constructor(args: &[Val]) -> HotResult<Val> {
    validate_args!("Bytes constructor", args, 1);

    match &args[0] {
        Val::Bytes(b) => HotResult::Ok(Val::Bytes(b.clone())),
        Val::Vec(v) => {
            // Convert Vec of Ints to Bytes
            let mut bytes = Vec::new();
            for val in v.iter() {
                match val {
                    Val::Int(i) => {
                        if *i >= 0 && *i <= 255 {
                            bytes.push(*i as u8);
                        } else {
                            return HotResult::Err(Val::from(format!(
                                "Int {} is out of byte range (0-255)",
                                i
                            )));
                        }
                    }
                    _ => {
                        return HotResult::Err(Val::from(format!(
                            "Cannot convert {:?} to byte",
                            val
                        )));
                    }
                }
            }
            HotResult::Ok(Val::bytes(bytes))
        }
        Val::Str(s) => {
            // Convert string to UTF-8 bytes
            HotResult::Ok(Val::bytes(s.as_bytes().to_vec()))
        }
        _ => HotResult::Err(Val::from(format!("Cannot convert {:?} to Bytes", args[0]))),
    }
}

/// Generic user-defined type constructor
/// Creates a typed object with $type and $val metadata
/// Following Hot's pattern: {"$type": "TypeName", "$val": {actual_data}}
pub fn user_type_constructor(type_name: &str, args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from(format!(
            "{} constructor expects 1 argument, got {}",
            type_name,
            args.len()
        )));
    }

    // Always create the Hot type pattern: {"$type": "TypeName", "$val": data}
    let mut result_map = ValIndexMap::default();
    result_map.insert(Val::from("$type"), Val::from(type_name.to_string()));
    result_map.insert(Val::from("$val"), args[0].clone());

    HotResult::Ok(Val::map(result_map))
}

/// The text of a map: `{a: 1}`, or for a typed value `::ns/Type({…})`, or
/// the name a `Fn` or `Namespace` value holds.
fn format_map_for_string(map: &ValIndexMap) -> String {
    let Some(type_name) = crate::val::tagged_type_name(map) else {
        return format_map_contents(map);
    };
    if (type_name == "::hot::type/Fn" || type_name == "::hot::type/Namespace")
        && let Some(Val::Str(val)) = map.get(&Val::from("$val"))
    {
        return (**val).to_owned();
    }
    if type_name.starts_with("::hot::time/") {
        let value = Val::map(map.clone());
        if let HotResult::Ok(Val::Str(text)) =
            crate::lang::hot::time::to_string(std::slice::from_ref(&value))
        {
            return (*text).to_owned();
        }
    }
    // The fields live under `$val`; the wrapper's own keys are metadata.
    let contents = match map.get(&Val::from("$val")) {
        Some(val) => format_val_for_string(val),
        None => format_map_contents(map),
    };
    format!("{}({})", type_name, contents)
}

/// The text of a vector: `[1, "a", [2]]`.
fn format_vec_for_string(items: &[Val]) -> String {
    let items: Vec<String> = items.iter().map(format_val_for_string).collect();
    format!("[{}]", items.join(", "))
}

/// Helper function to format map contents for string representation
fn format_map_contents(map: &ValIndexMap) -> String {
    let items: Vec<String> = map
        .iter()
        .filter(|(key, _)| !matches!(key, Val::Str(s) if s.starts_with('$'))) // Skip metadata
        .map(|(key, value)| {
            format!(
                "{}: {}",
                format_key_for_string(key),
                format_val_for_string(value)
            )
        })
        .collect();
    format!("{{{}}}", items.join(", "))
}

/// Helper function to format a map key for string representation (unquoted)
fn format_key_for_string(val: &Val) -> String {
    match val {
        Val::Str(s) => (**s).to_owned(), // Unquoted keys
        _ => format_val_for_string(val),
    }
}

/// Helper function to format a Val for string representation.
///
/// This is the `Str(...)` value-coercion path (used for Vec elements and Map
/// values), NOT the Hot code representation. Null renders as an empty string
/// here to match `Str(null)`; the round-trip-safe pretty-printer in `val.rs`
/// still renders `null` as `null`.
fn format_val_for_string(val: &Val) -> String {
    match val {
        Val::Str(s) => format!("\"{}\"", s),
        Val::Int(i) => i.to_string(),
        Val::Dec(d) => d.to_string(),
        Val::Bool(b) => b.to_string(),
        Val::Null => String::new(),
        // Nested containers read as they do on their own.
        Val::Vec(items) => format_vec_for_string(items),
        Val::Map(map) => format_map_for_string(map),
        // `Byte(7)`, `Bytes([1, 2])`, a function by its name.
        Val::Byte(_) | Val::Bytes(_) | Val::Box(_) => val.to_string(),
    }
}

/// Type checking functions
pub fn is_str(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-str expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Str(_))))
}

pub fn is_int(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-int expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Int(_))))
}

pub fn is_dec(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-dec expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Dec(_))))
}

pub fn is_bool(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-bool expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Bool(_))))
}

pub fn is_byte(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-byte expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Byte(_))))
}

pub fn is_bytes(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-bytes expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Bytes(_))))
}

pub fn is_vec(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-vec expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Vec(_))))
}

pub fn is_map(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-map expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Map(_))))
}

pub fn is_null(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("is-null expects 1 argument"));
    }
    HotResult::Ok(Val::Bool(matches!(args[0], Val::Null)))
}

/// Core Null constructor
pub fn null_constructor(args: &[Val]) -> HotResult<Val> {
    if !args.is_empty() {
        return HotResult::Err(Val::from(format!(
            "Null constructor expects 0 arguments, got {}",
            args.len()
        )));
    }
    HotResult::Ok(Val::Null)
}

/// Core Vec constructor.
/// Single argument = coercion: Str splits into
/// characters, Map becomes [key, value] pairs, Bytes become ints, Vec stays
/// itself. Multiple arguments collect into a vector.
pub fn vec_constructor(args: &[Val]) -> HotResult<Val> {
    if args.len() == 1 {
        let coerced = match &args[0] {
            Val::Vec(v) => v.to_vec(),
            Val::Str(s) => s.chars().map(|c| Val::from(c.to_string())).collect(),
            Val::Map(m) => m
                .iter()
                .map(|(k, v)| Val::vec(vec![k.clone(), v.clone()]))
                .collect(),
            Val::Bytes(b) => b.iter().map(|byte| Val::Int(*byte as i64)).collect(),
            other => vec![other.clone()],
        };
        return HotResult::Ok(Val::vec(coerced));
    }
    HotResult::Ok(Val::vec(args.to_vec()))
}

/// Core Map constructor.
/// Single argument = coercion: a Vec of
/// [key, value] pairs and/or single-entry maps builds a map; a Map stays
/// itself. Multiple arguments are flat key-value pairs.
pub fn map_constructor(args: &[Val]) -> HotResult<Val> {
    if args.len() == 1 {
        match &args[0] {
            Val::Map(m) => return HotResult::Ok(Val::Map(m.clone())),
            Val::Vec(entries) => {
                let mut map = ValIndexMap::default();
                for entry in entries.iter() {
                    match entry {
                        Val::Vec(pair) if pair.len() == 2 => {
                            map.insert(pair[0].clone(), pair[1].clone());
                        }
                        Val::Map(entry_map) => {
                            for (k, v) in entry_map.iter() {
                                map.insert(k.clone(), v.clone());
                            }
                        }
                        other => {
                            return HotResult::Err(Val::from(format!(
                                "Map constructor: entries must be [key, value] pairs or maps, got {:?}",
                                other
                            )));
                        }
                    }
                }
                return HotResult::Ok(Val::map(map));
            }
            _ => {
                return HotResult::Err(Val::from(
                    "Map constructor with one argument expects a Map or a Vec of [key, value] pairs / entry maps"
                        .to_string(),
                ));
            }
        }
    }

    // Multiple arguments: flat key-value pairs
    if !args.len().is_multiple_of(2) {
        return HotResult::Err(Val::from(
            "Map constructor expects an even number of arguments (key-value pairs)".to_string(),
        ));
    }

    let mut map = ValIndexMap::default();
    for chunk in args.chunks(2) {
        map.insert(chunk[0].clone(), chunk[1].clone());
    }

    HotResult::Ok(Val::map(map))
}

/// Core Namespace constructor
pub fn namespace_constructor(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::type/Namespace", args, 1);

    match &args[0] {
        Val::Str(ns_path) => {
            // Return a real Hot typed object: {"$type": "::hot::type/Namespace", "$val": ns_path}
            user_type_constructor(
                "::hot::type/Namespace",
                std::slice::from_ref(&Val::from(ns_path.clone())),
            )
        }
        Val::Map(m) => {
            // If already a typed Namespace, return as-is
            if crate::val::tagged_type_name(m) == Some("::hot::type/Namespace") {
                return HotResult::Ok(Val::Map(m.clone()));
            }
            HotResult::Err(Val::from(
                "Namespace constructor expects a string path".to_string(),
            ))
        }
        _ => HotResult::Err(Val::from(
            "Namespace constructor expects a string path".to_string(),
        )),
    }
}

/// Core Var constructor
pub fn var_constructor(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::type/Var", args, 1);

    // For now, just return the value as-is. A dedicated variable reference
    // type can be introduced when the runtime needs one.
    HotResult::Ok(args[0].clone())
}

/// Core Fn constructor
pub fn fn_constructor(args: &[Val]) -> HotResult<Val> {
    // Construct a real Hot typed Fn object
    if args.is_empty() {
        return HotResult::Err(Val::from(
            "Fn constructor expects at least 1 argument".to_string(),
        ));
    }
    let value = &args[0];
    let inner_val = match value {
        // Function by fully-qualified name
        Val::Str(s) => Val::from(s.clone()),
        // Boxed values: keep LambdaInfo or FunctionRef boxed; fallback to string for others
        Val::Box(b) => {
            if b.as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
                || b.as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                    .is_some()
            {
                Val::Box(b.clone_box())
            } else {
                Val::from(b.to_string())
            }
        }
        // Already a typed Fn – pass through
        Val::Map(m) => {
            if crate::val::tagged_type_name(m) == Some("::hot::type/Fn") {
                return HotResult::Ok(Val::Map(m.clone()));
            }
            return HotResult::Err(Val::from("Fn constructor expects Str | Fn"));
        }
        _ => return HotResult::Err(Val::from("Fn constructor expects Str | Fn")),
    };

    user_type_constructor("::hot::type/Fn", std::slice::from_ref(&inner_val))
}

/// Core Any constructor
pub fn any_constructor(args: &[Val]) -> HotResult<Val> {
    // Any constructor can accept any value
    if args.is_empty() {
        return HotResult::Ok(Val::Null);
    }
    HotResult::Ok(args[0].clone())
}

/// Type checking function
/// Extract type name from type reference (for is-type function)
pub fn extract_type_name(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(Val::from("extract-type-name expects 1 argument"));
    }

    let type_ref = &args[0];

    match type_ref {
        // Already a string type name
        Val::Str(s) => HotResult::Ok(Val::from(s.clone())),

        // Function reference box (e.g., &Str -> "Str")
        Val::Box(boxed) => {
            let box_str = boxed.to_string();
            tracing::debug!("extract-type-name: Box string = '{}'", box_str);

            // The box_str is already the function name like "::hot::type/Str"
            // Extract type name from "::hot::type/Str" -> "Str"
            if let Some(type_name) = box_str.split('/').next_back() {
                tracing::debug!("extract-type-name: Final type_name = '{}'", type_name);
                return HotResult::Ok(Val::from(type_name.to_string()));
            }

            // Fallback
            tracing::debug!("extract-type-name: Falling back to Unknown");
            HotResult::Ok(Val::from("Unknown"))
        }

        // Function reference object (e.g., &Str -> "Str") - for map-based references
        Val::Map(m) => {
            if let Some(Val::Map(box_map)) = m.get(&Val::from("$box"))
                && let Some(Val::Str(fnref)) = box_map.get(&Val::from("$fnref"))
            {
                // Extract type name from "::hot::type/Str" -> "Str"
                if let Some(type_name) = fnref.split('/').next_back() {
                    return HotResult::Ok(Val::from(type_name.to_string()));
                }
            }
            // Fallback for other map structures
            HotResult::Ok(Val::from("Unknown"))
        }

        // Fallback: convert to string
        _ => HotResult::Ok(Val::from(format!("{:?}", type_ref))),
    }
}

/// Get the canonical type path for a value
/// Maps primitive Val types to their ::hot::type paths
fn get_value_type_path(value: &Val) -> Option<String> {
    match value {
        Val::Str(_) => Some("::hot::type/Str".to_string()),
        Val::Int(_) => Some("::hot::type/Int".to_string()),
        Val::Dec(_) => Some("::hot::type/Dec".to_string()),
        Val::Bool(_) => Some("::hot::type/Bool".to_string()),
        Val::Null => Some("::hot::type/Null".to_string()),
        Val::Vec(_) => Some("::hot::type/Vec".to_string()),
        Val::Byte(_) => Some("::hot::type/Byte".to_string()),
        Val::Bytes(_) => Some("::hot::type/Bytes".to_string()),
        Val::Map(map) => {
            if let Some(type_str) = crate::val::tagged_type_name(map) {
                Some(type_str.to_owned())
            } else {
                // Plain map
                Some("::hot::type/Map".to_string())
            }
        }
        Val::Box(boxed) => {
            // Check for function ref, namespace ref, lambda, etc.
            if boxed
                .as_any()
                .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                .is_some()
            {
                Some("::hot::type/Fn".to_string())
            } else if boxed
                .as_any()
                .downcast_ref::<crate::lang::refs::NamespaceRef>()
                .is_some()
            {
                Some("::hot::type/Namespace".to_string())
            } else if boxed
                .as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
            {
                Some("::hot::type/Fn".to_string())
            } else if boxed
                .as_any()
                .downcast_ref::<crate::lang::hot::iter::IteratorBox>()
                .is_some()
            {
                Some("::hot::iter/Iter".to_string())
            } else {
                None
            }
        }
    }
}

/// Check if a value is of a given type.
/// Handles primitives, custom types, enum variants, and type-level matching.
///
/// The hot-std wrapper declares the first argument `Result`, so a
/// Result.Err reaches it intact.
pub fn is_type(vm: &mut crate::lang::runtime::vm::VirtualMachine, args: &[Val]) -> HotResult<Val> {
    tracing::debug!("is_type called with {} args: {:?}", args.len(), args);
    validate_args!("::hot::type/is-type", args, 2);

    // The argument's value. A halt while computing it propagates: an
    // inspector looks at a value and catches nothing.
    let value = match inspected_value(vm, &args[0]) {
        Ok(value) => value,
        Err(halt) => return halt,
    };

    let type_ref = &args[1]; // Second arg: type reference

    // Extract type path from type_ref - keep full qualified path for proper comparison
    let type_path = match type_ref {
        // Direct string - normalize to full path if it's a short name
        Val::Str(s) => {
            if s.contains('/') || s.starts_with("::") {
                (**s).to_owned()
            } else {
                // Short name like "Str" -> assume it's in ::hot::type
                format!("::hot::type/{}", s)
            }
        }

        // Function reference box - get the full qualified name
        Val::Box(boxed) => {
            let box_str = boxed.to_string();
            if box_str.contains('/') || box_str.starts_with("::") {
                box_str
            } else {
                format!("::hot::type/{}", box_str)
            }
        }

        // Map-based type references or type descriptors
        Val::Map(map) => {
            if let Some(Val::Str(type_str)) = map.get(&Val::from("$type"))
                && &**type_str == "::hot::type/FunctionAlias"
                && let Some(Val::Str(target)) = map.get(&Val::from("$target"))
            {
                // A var import of a type, as `PlainDate ::hot::time/PlainDate`
                (**target).to_owned()
            } else if let Some(Val::Str(type_str)) = map.get(&Val::from("$type")) {
                (**type_str).to_owned()
            } else if let Some(Val::Str(fnref)) = map.get(&Val::from("$fnref")) {
                (**fnref).to_owned()
            } else {
                return HotResult::Err(Val::from("Invalid type reference map"));
            }
        }

        _ => {
            return HotResult::Err(Val::from(
                "Type reference must be a string, box, or map".to_string(),
            ));
        }
    };

    // Get the canonical type path for the value
    let value_type_path = get_value_type_path(&value);

    // Special case: Any type always matches
    if type_path == "::hot::type/Any" {
        return HotResult::Ok(Val::Bool(true));
    }

    // A type with `where` constraints: check the value against them. A
    // refinement's values are plain base values, so the tag can't decide.
    match vm.satisfies_constrained_type(&value, &type_path) {
        Ok(Some(satisfied)) => return HotResult::Ok(Val::Bool(satisfied)),
        Ok(None) => {}
        Err(e) => return HotResult::Err(Val::from(e.to_string())),
    }

    // A record is a Map, and a variant or newtype isn't, though each is
    // represented as one.
    if type_path == "::hot::type/Map" {
        return HotResult::Ok(Val::Bool(vm.is_structural_map(&value)));
    }

    // Compare paths - support both exact and type-level matching
    let matches = match value_type_path {
        Some(vtp) => {
            if type_path == vtp {
                // Exact match (e.g., Result.Ok matches Result.Ok)
                true
            } else if vtp.starts_with(&format!("{}.", type_path)) {
                // Type-level match: type_path is "Result", vtp is "Result.Ok"
                // This allows is-type(result_ok_value, Result) to return true
                true
            } else {
                false
            }
        }
        None => false,
    };

    HotResult::Ok(Val::Bool(matches))
}

/// Typed map constructor
pub fn typed_map(args: &[Val]) -> HotResult<Val> {
    validate_args_at_least!("::hot::type/typed-map", args, 1);

    let type_name = match &args[0] {
        Val::Str(s) => (**s).to_owned(),
        _ => return HotResult::Err(Val::from("typed-map expects a string type name")),
    };

    let mut content = ValIndexMap::default();
    if args.len() > 1 {
        if !(args.len() - 1).is_multiple_of(2) {
            return HotResult::Err(Val::from(
                "typed-map expects pairs of key-value arguments after type name".to_string(),
            ));
        }

        for chunk in args[1..].chunks(2) {
            content.insert(chunk[0].clone(), chunk[1].clone());
        }
    }

    HotResult::Ok(Val::typed_map(&type_name, content))
}

/// Untype function - removes type information from typed objects recursively
pub fn untype(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::type/untype", args, 1);
    crate::validate_expansion!("untype", args);

    let form = &args[0];
    untype_recursive(form)
}

/// The variant a tagged value is, from its `::ns/Enum.Variant` tag. A `Result`
/// has none here: it holds a value rather than being data of its own.
fn untyped_variant_name(map: &ValIndexMap) -> Option<&str> {
    if !crate::val::is_tagged_wrapper(map) {
        return None;
    }
    let type_name = crate::val::tagged_type_name(map)?;
    if type_name.starts_with("::hot::type/Result.") {
        return None;
    }
    let (_, variant) = type_name.rsplit('/').next()?.rsplit_once('.')?;
    Some(variant)
}

/// Recursively remove type metadata from a structure.
///
/// Strips `$type`/`$val` wrapping at every level:
/// - `{$type: "Foo", $val: inner}` → recurse into `inner`
/// - `{$type: "Enum.Unit"}` → `"Unit"`, the variant's name
/// - `{$type: "Enum.Variant", $val: inner}` → `{Variant: inner}`, recursed
/// - `{$type: "Foo", field: …}` → new map without `$`-prefixed keys, values recursed
/// - Regular maps/vecs → recurse into values/elements
/// - Scalars → returned as-is
pub fn untype_recursive(form: &Val) -> HotResult<Val> {
    match form {
        Val::Map(map) => {
            if crate::val::tagged_type_name(map).is_some() {
                let variant = untyped_variant_name(map);
                if let Some(val_content) = map.get(&Val::from("$val")) {
                    let payload = match untype_recursive(val_content) {
                        HotResult::Ok(payload) => payload,
                        HotResult::Err(err) => return HotResult::Err(err),
                    };
                    return HotResult::Ok(match variant {
                        Some(variant) => Val::map_from_iter([(Val::from(variant), payload)]),
                        None => payload,
                    });
                }
                if let Some(variant) = variant {
                    return HotResult::Ok(Val::from(variant));
                }

                // Otherwise, construct a new map excluding metadata keys (those starting with '$')
                let mut new_map = ValIndexMap::default();
                for (key, value) in map.iter() {
                    if let Val::Str(key_str) = key
                        && key_str.starts_with('$')
                    {
                        continue;
                    }
                    let untyped_value = match untype_recursive(value) {
                        HotResult::Ok(val) => val,
                        HotResult::Err(err) => return HotResult::Err(err),
                    };
                    new_map.insert(key.clone(), untyped_value);
                }
                HotResult::Ok(Val::map(new_map))
            } else {
                // Regular map: recursively untype values (keys remain as-is)
                let mut new_map = ValIndexMap::default();
                for (key, value) in map.iter() {
                    let untyped_value = match untype_recursive(value) {
                        HotResult::Ok(val) => val,
                        HotResult::Err(err) => return HotResult::Err(err),
                    };
                    new_map.insert(key.clone(), untyped_value);
                }
                HotResult::Ok(Val::map(new_map))
            }
        }
        Val::Vec(vec) => {
            // Recursively untype all vector elements
            let mut new_vec = Vec::new();
            for item in vec.iter() {
                match untype_recursive(item) {
                    HotResult::Ok(untyped_item) => new_vec.push(untyped_item),
                    HotResult::Err(err) => return HotResult::Err(err),
                }
            }
            HotResult::Ok(Val::vec(new_vec))
        }
        _ => HotResult::Ok(form.clone()),
    }
}

// Result type functions (moved from result.rs since they map to ::hot::type/*)

/// Check if a result is Ok
pub fn result_is_ok(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::type/is-ok", args, 1);

    // The argument's value. A halt while computing it propagates: an
    // inspector looks at a value and catches nothing.
    let evaluated_val = match inspected_value(vm, &args[0]) {
        Ok(value) => value,
        Err(halt) => return halt,
    };

    // Now check if the evaluated result is Ok
    // Handle Raw wrapped values first - may be nested
    let mut actual_val = &evaluated_val;
    while actual_val.is_type("Raw") {
        match actual_val {
            Val::Map(map) => {
                if let Some(inner_val) = map.get(&Val::from("$val")) {
                    actual_val = inner_val;
                } else {
                    break;
                }
            }
            _ => {
                break;
            }
        }
    }

    match actual_val {
        // Check for Result variant format: {$type: "::hot::type/Result.Ok"|"::hot::type/Result.Err", $val: ...}
        Val::Map(_) => {
            if actual_val.is_ok() {
                return HotResult::Ok(Val::Bool(true));
            }
            if actual_val.is_err() {
                return HotResult::Ok(Val::Bool(false));
            }
            // Non-Result maps are considered "ok" (successful values)
            HotResult::Ok(Val::Bool(true))
        }

        // All non-Result values are considered "ok" (successful values)
        _ => HotResult::Ok(Val::Bool(true)),
    }
}

/// Check if a result is Err
pub fn result_is_err(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::type/is-err", args, 1);

    // The argument's value. A halt while computing it propagates: an
    // inspector looks at a value and catches nothing.
    let evaluated_val = match inspected_value(vm, &args[0]) {
        Ok(value) => value,
        Err(halt) => return halt,
    };

    // Now check if the evaluated result is Err
    // Handle Raw wrapped values first - may be nested
    let mut actual_val = &evaluated_val;
    while actual_val.is_type("Raw") {
        match actual_val {
            Val::Map(map) => {
                if let Some(inner_val) = map.get(&Val::from("$val")) {
                    actual_val = inner_val;
                } else {
                    break;
                }
            }
            _ => {
                break;
            }
        }
    }
    match actual_val {
        // Check for Result variant format: {$type: "::hot::type/Result.Ok"|"::hot::type/Result.Err", $val: ...}
        Val::Map(_) => {
            if actual_val.is_err() {
                return HotResult::Ok(Val::Bool(true));
            }
            if actual_val.is_ok() {
                return HotResult::Ok(Val::Bool(false));
            }
            // Non-Result maps are not errors
            HotResult::Ok(Val::Bool(false))
        }

        // All non-Result values are not errors
        _ => HotResult::Ok(Val::Bool(false)),
    }
}

/// Create an Ok result
pub fn result_ok(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::type/ok", args, 1);
    HotResult::Ok(Val::ok(args[0].clone()))
}

/// Create an Err result
pub fn result_err(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::type/err", args, 1);
    HotResult::Ok(Val::err(args[0].clone()))
}

/// The value an inspector looks at: its argument, forced if it arrives as a
/// lazy thunk (`VirtualMachine::force_lazy`). A halt while computing it
/// isn't caught here: it is returned to propagate at the native's boundary.
fn inspected_value(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    arg: &Val,
) -> Result<Val, HotResult<Val>> {
    vm.force_lazy(arg).map_err(|err| {
        vm.record_halt(&err);
        HotResult::Err(Val::from(
            crate::lang::runtime::vm::VirtualMachine::halt_message(&err),
        ))
    })
}

/// Classify an evaluated value: Some(true) = Result.Ok, Some(false) = Result.Err,
/// None = not a Result. Also returns the payload for Result values.
fn classify_result(val: &Val) -> (Option<bool>, Option<Val>) {
    // Unwrap nested Raw wrappers first
    let mut actual = val;
    while actual.is_type("Raw") {
        match actual {
            Val::Map(map) => match map.get(&Val::from("$val")) {
                Some(inner) => actual = inner,
                None => break,
            },
            _ => break,
        }
    }

    if let Val::Map(map) = actual {
        let payload = map.get(&Val::from("$val")).cloned();
        if actual.is_ok() {
            return (Some(true), payload);
        }
        if actual.is_err() {
            return (Some(false), payload);
        }
    }
    (None, None)
}

/// is-result: true only for Result.Ok / Result.Err values
pub fn result_is_result(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::type/is-result", args, 1);
    let val = match inspected_value(vm, &args[0]) {
        Ok(v) => v,
        Err(halt) => return halt,
    };
    let (kind, _) = classify_result(&val);
    HotResult::Ok(Val::Bool(kind.is_some()))
}

/// ok-value: the payload of a Result.Ok, the value itself for non-Results
/// (mirroring is-ok's "plain values are ok" semantics), or null for Result.Err
pub fn result_ok_value(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::type/ok-value", args, 1);
    let val = match inspected_value(vm, &args[0]) {
        Ok(v) => v,
        Err(halt) => return halt,
    };
    match classify_result(&val) {
        (Some(true), payload) => HotResult::Ok(payload.unwrap_or(Val::Null)),
        (Some(false), _) => HotResult::Ok(Val::Null),
        (None, _) => HotResult::Ok(val),
    }
}

/// err-value: the payload of a Result.Err, or null for anything else
pub fn result_err_value(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    validate_args!("::hot::type/err-value", args, 1);
    let val = match inspected_value(vm, &args[0]) {
        Ok(v) => v,
        Err(halt) => return halt,
    };
    match classify_result(&val) {
        (Some(false), payload) => HotResult::Ok(payload.unwrap_or(Val::Null)),
        _ => HotResult::Ok(Val::Null),
    }
}

/// if-ok: if Result is Ok, apply fn or use value; if Err, pass through
/// if-ok(result, fn-or-value) — VM-aware for fn dispatch
pub fn result_if_ok(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(
            "if-ok expects 2 arguments (result, fn-or-value)".to_string(),
        ));
    }

    // The argument's value. A halt while computing it propagates: an
    // inspector looks at a value and catches nothing.
    let evaluated_val = match inspected_value(vm, &args[0]) {
        Ok(value) => value,
        Err(halt) => return halt,
    };

    // Unwrap Raw wrappers
    let mut actual_val = &evaluated_val;
    while actual_val.is_type("Raw") {
        match actual_val {
            Val::Map(map) => {
                if let Some(inner_val) = map.get(&Val::from("$val")) {
                    actual_val = inner_val;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    // Check if Ok or Err
    let (is_ok, payload) = match actual_val {
        Val::Map(map) => {
            if actual_val.is_ok() {
                let val = map.get(&Val::from("$val")).cloned().unwrap_or(Val::Null);
                (true, val)
            } else if actual_val.is_err() {
                (false, actual_val.clone())
            } else {
                (true, actual_val.clone())
            }
        }
        _ => (true, actual_val.clone()),
    };

    if !is_ok {
        return HotResult::Ok(payload);
    }

    // Ok: apply fn or use value (lambdas, FunctionRef, typed Fn/FunctionAlias maps are callable)
    let handler = &args[1];
    if is_callable(handler) {
        match crate::lang::hot::coll::call_function_with_vm(vm, handler, &payload) {
            Ok(result) => HotResult::Ok(result),
            Err(e) => HotResult::Err(Val::from(e)),
        }
    } else {
        HotResult::Ok(handler.clone())
    }
}

/// if-err: if Result is Err, apply fn or use value; if Ok, pass through
/// if-err(result, fn-or-value) — VM-aware for fn dispatch
pub fn result_if_err(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(Val::from(
            "if-err expects 2 arguments (result, fn-or-value)".to_string(),
        ));
    }

    // The argument's value. A halt while computing it propagates: an
    // inspector looks at a value and catches nothing.
    let evaluated_val = match inspected_value(vm, &args[0]) {
        Ok(value) => value,
        Err(halt) => return halt,
    };

    // Unwrap Raw wrappers
    let mut actual_val = &evaluated_val;
    while actual_val.is_type("Raw") {
        match actual_val {
            Val::Map(map) => {
                if let Some(inner_val) = map.get(&Val::from("$val")) {
                    actual_val = inner_val;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    // Check if Ok or Err
    match actual_val {
        Val::Map(map) => {
            if actual_val.is_ok() {
                return HotResult::Ok(actual_val.clone());
            }
            if actual_val.is_err() {
                let err_payload = map.get(&Val::from("$val")).cloned().unwrap_or(Val::Null);
                return handle_err_branch(vm, &args[1], &err_payload);
            }
            HotResult::Ok(actual_val.clone())
        }
        _ => HotResult::Ok(actual_val.clone()),
    }
}

/// Check if a Val is callable (lambda, FunctionRef, typed Fn, or FunctionAlias)
fn is_callable(val: &Val) -> bool {
    match val {
        Val::Box(b) => {
            b.as_any()
                .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                .is_some()
                || b.as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                    .is_some()
        }
        Val::Map(m) => {
            crate::val::tagged_type_name(m) == Some("::hot::type/Fn")
                || matches!(
                    m.get(&Val::from("$type")),
                    Some(Val::Str(type_str)) if &**type_str == "::hot::type/FunctionAlias"
                )
        }
        _ => false,
    }
}

/// Helper: handle the Err branch for if-err
fn handle_err_branch(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    handler: &Val,
    err_payload: &Val,
) -> HotResult<Val> {
    if is_callable(handler) {
        match crate::lang::hot::coll::call_function_with_vm(vm, handler, err_payload) {
            Ok(result) => HotResult::Ok(result),
            Err(e) => HotResult::Err(Val::from(e)),
        }
    } else {
        HotResult::Ok(handler.clone())
    }
}

#[cfg(test)]
mod tests {
    // Include Result unwrapping tests
    include!("result_unwrap_test.rs");
}

#[cfg(test)]
mod constructor_tests {
    use super::*;

    fn dec(s: &str) -> Val {
        Val::Dec(s.parse::<D256>().unwrap())
    }

    #[test]
    fn test_int_truncates_toward_zero() {
        assert_eq!(int_internal(&[dec("3.7")]), HotResult::Ok(Val::Int(3)));
        assert_eq!(int_internal(&[dec("3.2")]), HotResult::Ok(Val::Int(3)));
        assert_eq!(int_internal(&[dec("-2.9")]), HotResult::Ok(Val::Int(-2)));
        assert_eq!(int_internal(&[dec("-2.2")]), HotResult::Ok(Val::Int(-2)));
        assert_eq!(int_internal(&[dec("5")]), HotResult::Ok(Val::Int(5)));
        assert_eq!(int_internal(&[dec("-0.9")]), HotResult::Ok(Val::Int(0)));
    }

    #[test]
    fn test_vec_single_arg_coercion() {
        // Str splits into characters
        assert_eq!(
            vec_constructor(&[Val::from("abc")]),
            HotResult::Ok(Val::vec(vec![
                Val::from("a"),
                Val::from("b"),
                Val::from("c")
            ]))
        );
        // Vec stays itself (no wrapping)
        assert_eq!(
            vec_constructor(&[Val::vec(vec![Val::Int(1), Val::Int(2)])]),
            HotResult::Ok(Val::vec(vec![Val::Int(1), Val::Int(2)]))
        );
        // Map becomes [key, value] pairs
        let mut m = ValIndexMap::default();
        m.insert(Val::from("a"), Val::Int(1));
        assert_eq!(
            vec_constructor(&[Val::map(m)]),
            HotResult::Ok(Val::vec(vec![Val::vec(vec![Val::from("a"), Val::Int(1)])]))
        );
        // Bytes become ints
        assert_eq!(
            vec_constructor(&[Val::bytes(vec![7, 8])]),
            HotResult::Ok(Val::vec(vec![Val::Int(7), Val::Int(8)]))
        );
        // Scalars wrap
        assert_eq!(
            vec_constructor(&[Val::Int(5)]),
            HotResult::Ok(Val::vec(vec![Val::Int(5)]))
        );
    }

    #[test]
    fn test_vec_multi_arg_collects() {
        assert_eq!(
            vec_constructor(&[Val::Int(1), Val::Int(2), Val::Int(3)]),
            HotResult::Ok(Val::vec(vec![Val::Int(1), Val::Int(2), Val::Int(3)]))
        );
        assert_eq!(
            vec_constructor(&[Val::from("a"), Val::from("b")]),
            HotResult::Ok(Val::vec(vec![Val::from("a"), Val::from("b")]))
        );
    }

    #[test]
    fn test_map_from_pairs_and_entry_maps() {
        // Vec of [key, value] pairs
        let pairs = Val::vec(vec![
            Val::vec(vec![Val::from("a"), Val::Int(1)]),
            Val::vec(vec![Val::from("b"), Val::Int(2)]),
        ]);
        let result = map_constructor(&[pairs]);
        match result {
            HotResult::Ok(Val::Map(m)) => {
                assert_eq!(m.get(&Val::from("a")), Some(&Val::Int(1)));
                assert_eq!(m.get(&Val::from("b")), Some(&Val::Int(2)));
            }
            other => panic!("Expected map, got {:?}", other),
        }

        // Vec of single-entry maps
        let mut e1 = ValIndexMap::default();
        e1.insert(Val::from("x"), Val::Int(10));
        let mut e2 = ValIndexMap::default();
        e2.insert(Val::from("y"), Val::Int(20));
        let entries = Val::vec(vec![Val::map(e1), Val::map(e2)]);
        let result = map_constructor(&[entries]);
        match result {
            HotResult::Ok(Val::Map(m)) => {
                assert_eq!(m.get(&Val::from("x")), Some(&Val::Int(10)));
                assert_eq!(m.get(&Val::from("y")), Some(&Val::Int(20)));
            }
            other => panic!("Expected map, got {:?}", other),
        }

        // Invalid entry errors
        let bad = Val::vec(vec![Val::Int(1)]);
        assert!(matches!(map_constructor(&[bad]), HotResult::Err(_)));

        // Map identity coercion
        let mut m = ValIndexMap::default();
        m.insert(Val::from("k"), Val::Int(9));
        let result = map_constructor(&[Val::map(m)]);
        match result {
            HotResult::Ok(Val::Map(out)) => {
                assert_eq!(out.get(&Val::from("k")), Some(&Val::Int(9)));
            }
            other => panic!("Expected map, got {:?}", other),
        }
    }

    #[test]
    fn test_map_flat_pairs() {
        let result = map_constructor(&[Val::from("a"), Val::Int(1), Val::from("b"), Val::Int(2)]);
        match result {
            HotResult::Ok(Val::Map(m)) => {
                assert_eq!(m.get(&Val::from("a")), Some(&Val::Int(1)));
                assert_eq!(m.get(&Val::from("b")), Some(&Val::Int(2)));
            }
            other => panic!("Expected map, got {:?}", other),
        }
        // Odd multi-arg count still errors
        assert!(matches!(
            map_constructor(&[Val::from("a"), Val::Int(1), Val::from("b")]),
            HotResult::Err(_)
        ));
    }

    // Containers inside containers read the way they do on their own, not
    // as Rust's Debug form (`Vec([Int(1)])`, `{Int(6): 2}`).
    #[test]
    fn test_str_formats_nested_containers() {
        let text = |value: Val| match str_internal(&[value]) {
            HotResult::Ok(Val::Str(s)) => (*s).to_owned(),
            other => panic!("Expected a Str, got {:?}", other),
        };
        let map = |entries: Vec<(Val, Val)>| Val::map_from_iter(entries);

        assert_eq!(
            text(map(vec![(Val::from("k"), Val::vec(vec![Val::Int(1)]))])),
            "{k: [1]}"
        );
        assert_eq!(text(map(vec![(Val::Int(6), Val::Int(2))])), "{6: 2}");
        assert_eq!(
            text(Val::vec(vec![
                map(vec![
                    (Val::from("a"), Val::Int(10)),
                    (Val::from("b"), Val::Null)
                ]),
                Val::vec(vec![Val::from("x"), Val::Bool(true)]),
            ])),
            r#"[{a: 10, b: }, ["x", true]]"#
        );
        assert_eq!(
            text(Val::vec(vec![map(vec![
                (Val::from("$type"), Val::from("::hot::type/Fn")),
                (Val::from("$val"), Val::from("::app/handler"))
            ])])),
            "[::app/handler]"
        );
        assert_eq!(
            text(Val::vec(vec![Val::Byte(7), Val::bytes(vec![1, 2])])),
            "[Byte(7), Bytes([1, 2])]"
        );
    }

    // A typed value shows its fields, which live under `$val`.
    #[test]
    fn test_str_formats_typed_value_contents() {
        let text = |value: Val| match str_internal(&[value]) {
            HotResult::Ok(Val::Str(s)) => (*s).to_owned(),
            other => panic!("Expected a Str, got {:?}", other),
        };
        let typed = |name: &str, val: Val| {
            Val::map_from_iter(vec![
                (Val::from("$type"), Val::from(name)),
                (Val::from("$val"), val),
            ])
        };
        let fields = Val::map_from_iter(vec![
            (Val::from("status"), Val::Int(404)),
            (Val::from("body"), Val::from("nope")),
        ]);
        assert_eq!(
            text(typed("::app/HttpError", fields.clone())),
            r#"::app/HttpError({status: 404, body: "nope"})"#
        );
        assert_eq!(
            text(Val::vec(vec![typed(
                "::app/Wrapper",
                typed("::app/Inner", fields)
            )])),
            r#"[::app/Wrapper(::app/Inner({status: 404, body: "nope"}))]"#
        );
        assert_eq!(
            text(typed("::app/Email", Val::from("a@b.c"))),
            r#"::app/Email("a@b.c")"#
        );
    }
}
