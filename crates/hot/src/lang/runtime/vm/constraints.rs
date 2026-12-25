//! Runtime checks for `where` constraints: the `CheckConstraint`
//! instruction, and running predicates under a budget and a purity guard.
//!
//! The compiler describes each boundary with a spec map; see
//! `compiler::constraint_specs` for its format. A failed check produces a
//! `Result.Err` holding a `::hot::type/ConstraintError` value. The rejected
//! value itself never appears in the error.

use super::{VirtualMachine, VmError, VmResult};
use crate::lang::bytecode::{ConstantId, TagClass, TypeKind, param_mask};
use crate::val::Val;
use crate::val::ValIndexMap;
use ahash::{AHashMap, AHashSet};
use fastnum::D256;

/// Instructions one predicate evaluation may run.
pub(crate) const PREDICATE_FUEL: u64 = 1_000_000;
/// Nested calls one predicate evaluation may make.
pub(crate) const PREDICATE_DEPTH: usize = 256;

/// Present on the VM while a `where` predicate runs: natives must be pure,
/// and instructions and calls draw on a budget. Predicates that check other
/// constraints share the outermost guard.
pub(crate) struct ConstraintGuard {
    fuel: u64,
    depth_base: usize,
    stopped: Option<GuardStop>,
}

#[derive(Clone)]
enum GuardStop {
    Fuel,
    Depth,
    Native(String),
}

/// How the checked path of a `CheckParam` ended.
pub(crate) enum ParamCheck {
    Passed,
    Converted(Val),
    Failed(Val),
}

/// How a predicate evaluation ended.
enum PredicateOutcome {
    Pass,
    Fail,
    NotBool(String),
    Err(Val),
    Halted(String),
    Native(String),
    Budget(&'static str, i64),
}

/// What failed, with enough context to describe it.
struct Failure {
    kind: FailureKind,
    /// The named refinement or type that failed; empty for an inline one.
    constraint: String,
    /// Predicate source, or a description of the expected values.
    predicate: String,
    location: Val,
    path: Vec<Val>,
    value_type: String,
}

enum FailureKind {
    Violation,
    BaseMismatch {
        expected: String,
    },
    Ambiguous {
        expected: String,
        among: &'static str,
    },
    NotOneOf,
    /// A record's data has none of these required fields.
    Missing {
        fields: Vec<String>,
    },
    /// A constructor inside this one refused with an Err of its own, which
    /// isn't a `ConstraintError` this one can repeat.
    Refused {
        cause: Val,
    },
    Evaluation {
        cause: Val,
    },
    Budget {
        budget: &'static str,
        limit: i64,
    },
    /// The value is nested deeper than a check can follow on the stack.
    TooDeep,
}

/// The boundary a check runs at, from its spec.
struct Boundary {
    kind: String,
    function: Option<String>,
    parameter: Option<String>,
    binding: Option<String>,
    declared_type: Option<String>,
}

/// Cached constraint specs of named types, keyed by qualified type name.
#[derive(Default)]
pub(crate) struct ConstraintSpecCache {
    /// Identity of the program the cache was built from: its table address
    /// and length.
    key: (usize, usize),
    specs: AHashMap<String, Val>,
    /// The types defined in terms of themselves (`A type B | "x"`, `B type
    /// A`), each with its cycle. Checking one would never reach a value.
    cycles: AHashMap<String, Vec<String>>,
}

/// What the runtime checks read of a type name a value is tagged with (see
/// `VirtualMachine::read_tag`).
#[derive(Clone)]
pub(crate) struct TagInfo {
    /// How a check reads a value with the tag.
    pub(crate) class: TagClass,
    /// The plain field checks (`$checks`) of the record the tag names, or
    /// of the record its variant holds.
    pub(crate) field_checks: Option<Val>,
    /// Whether the type has a constraint spec, which an update checks.
    pub(crate) has_spec: bool,
    /// Whether the name declares a type whose values carry its tag: a
    /// record, an enum or variant, or a newtype with no refinement. An
    /// untagged value is of no such type (see `value_is_of_type`).
    pub(crate) nominal: bool,
}

/// The few tags a program's values carry, each read once: every update,
/// parameter and `Map` check of a typed value asks about its tag, and the
/// type tables are keyed by name.
#[derive(Default)]
pub(crate) struct TagCache {
    /// The program the entries were read from, held so its address can't
    /// be reused by another.
    program: Option<std::sync::Arc<crate::lang::bytecode::BytecodeProgram>>,
    entries: Vec<(std::sync::Arc<str>, TagInfo)>,
    next: usize,
}

const TAG_CACHE_SIZE: usize = 16;

impl ConstraintSpecCache {
    fn new(key: (usize, usize), specs: AHashMap<String, Val>) -> Self {
        let mut cycles = AHashMap::new();
        for name in specs.keys() {
            let mut path = vec![name.clone()];
            let mut seen = AHashSet::new();
            if let Some(spec) = specs.get(name)
                && reaches_type(&specs, spec, name, &mut path, &mut seen)
            {
                cycles.insert(name.clone(), path);
            }
        }
        Self { key, specs, cycles }
    }
}

/// Whether checking a value against `node` checks that same value against
/// the named type `target` again, before reaching into any part of it. On
/// `true`, `path` holds the types in between, ending with `target`. Vec
/// elements, map values and struct fields are parts, so a recursive record
/// such as `Node type { next: Node? }` is not a cycle.
fn reaches_type(
    specs: &AHashMap<String, Val>,
    node: &Val,
    target: &str,
    path: &mut Vec<String>,
    seen: &mut AHashSet<String>,
) -> bool {
    let child = |key: &str| get(node, key).filter(|v| !matches!(v, Val::Null));
    match get_str(node, "kind").unwrap_or("any") {
        "named" => {
            let name = get_str(node, "type").unwrap_or_default();
            if name == target {
                path.push(name.to_string());
                return true;
            }
            let Some(spec) = specs.get(name) else {
                return false;
            };
            if !seen.insert(name.to_string()) {
                return false;
            }
            path.push(name.to_string());
            if reaches_type(specs, spec, target, path, seen) {
                return true;
            }
            path.pop();
            false
        }
        "union" => match get(node, "members") {
            Some(Val::Vec(members)) => members
                .iter()
                .any(|member| reaches_type(specs, member, target, path, seen)),
            _ => false,
        },
        "optional" => {
            child("inner").is_some_and(|inner| reaches_type(specs, inner, target, path, seen))
        }
        "refine" => child("base").is_some_and(|base| reaches_type(specs, base, target, path, seen)),
        "struct" | "enum" => child("invariant")
            .is_some_and(|invariant| reaches_type(specs, invariant, target, path, seen)),
        "variant" => {
            child("enum").is_some_and(|spec| reaches_type(specs, spec, target, path, seen))
        }
        _ => false,
    }
}

fn get<'a>(map: &'a Val, key: &str) -> Option<&'a Val> {
    match map {
        Val::Map(entries) => crate::val::str_entry(entries, key),
        _ => None,
    }
}

fn get_str<'a>(map: &'a Val, key: &str) -> Option<&'a str> {
    match get(map, key) {
        Some(Val::Str(s)) => Some(s.as_ref()),
        _ => None,
    }
}

/// Whether a spec node takes a value tagged with a type over its kind.
fn is_tagged_node(node: &Val) -> bool {
    matches!(get(node, "tagged"), Some(Val::Bool(true)))
}

/// Whether a field's value needs no checked path: it is of `kinds`, and each
/// item and key is of `item_kinds` and `key_kinds` when those aren't 0. A
/// tagged value, an Err included, always takes the checked path.
/// Whether `value` passes a field or base check (see `check_constructed`)
/// as it is.
fn passes_check_as_is(value: &Val, check: &Val) -> bool {
    match check {
        Val::Vec(check) => match check.as_slice() {
            [
                Val::Int(kinds),
                Val::Int(item_kinds),
                Val::Int(key_kinds),
                _,
            ] => passes_as_is(value, *kinds as u32, *item_kinds as u32, *key_kinds as u32),
            _ => false,
        },
        _ => false,
    }
}

fn passes_as_is(value: &Val, kinds: u32, item_kinds: u32, key_kinds: u32) -> bool {
    let plain = |value: &Val, kinds: u32| param_mask::accepts(value, kinds) && !value.is_err();
    let is_of = |value: &Val, kinds: u32| kinds == 0 || plain(value, kinds);
    if !plain(value, kinds) {
        return false;
    }
    match value {
        _ if item_kinds == 0 && key_kinds == 0 => true,
        Val::Vec(items) => items.iter().all(|item| is_of(item, item_kinds)),
        Val::Map(entries) => entries
            .iter()
            .all(|(key, item)| is_of(key, key_kinds) && is_of(item, item_kinds)),
        _ => false,
    }
}

pub(super) fn short_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// What an Err's payload says: its `message`, as `err-message` reads it, or
/// the payload itself.
fn error_text(payload: &Val) -> String {
    let fields = crate::val::as_fields(payload);
    let said = get_str(fields, "message").or_else(|| get_str(fields, "msg"));
    match (said, payload) {
        (Some(text), _) => text.to_string(),
        (None, Val::Str(text)) => text.to_string(),
        (None, other) => other.to_string(),
    }
}

/// `items[1].price` for a path of `["items", 1, "price"]`.
fn path_text(path: &[Val]) -> String {
    let mut text = String::new();
    for step in path {
        match step {
            Val::Int(i) => text.push_str(&format!("[{i}]")),
            Val::Str(s) => {
                if !text.is_empty() {
                    text.push('.');
                }
                text.push_str(s);
            }
            other => text.push_str(&format!("[{other}]")),
        }
    }
    text
}

fn literal_text(values: &[Val]) -> String {
    values
        .iter()
        .map(|v| match v {
            Val::Str(s) => format!("\"{s}\""),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

impl ConstraintGuard {
    fn new(depth_base: usize) -> Self {
        Self {
            fuel: PREDICATE_FUEL,
            depth_base,
            stopped: None,
        }
    }
}

impl Boundary {
    fn constructor(declared_type: &str) -> Self {
        Self::of_type("constructor", declared_type)
    }

    fn of_type(kind: &str, declared_type: &str) -> Self {
        Self {
            kind: kind.to_string(),
            function: None,
            parameter: None,
            binding: None,
            declared_type: Some(declared_type.to_string()),
        }
    }

    fn from_spec(spec: &Val) -> Self {
        let field = |key: &str| get_str(spec, key).map(str::to_string);
        Self {
            kind: field("boundary").unwrap_or_else(|| "value".to_string()),
            function: field("function"),
            parameter: field("parameter"),
            binding: field("binding"),
            declared_type: field("declared-type"),
        }
    }

    /// What was checked, as the start of a message.
    fn subject(&self) -> String {
        let function = self.function.as_deref().unwrap_or("a function");
        match self.kind.as_str() {
            "parameter" => format!(
                "parameter `{}` of `{}`",
                self.parameter.as_deref().unwrap_or("?"),
                function
            ),
            "arguments" => format!("arguments of `{function}`"),
            "return" => format!("return value of `{function}`"),
            "binding" => format!("`{}`", self.binding.as_deref().unwrap_or("binding")),
            "constructor" => format!(
                "constructor of `{}`",
                short_name(self.declared_type.as_deref().unwrap_or("a type"))
            ),
            "update" => format!(
                "update of `{}`",
                short_name(self.declared_type.as_deref().unwrap_or("a value"))
            ),
            _ => "value".to_string(),
        }
    }
}

impl VirtualMachine {
    /// How a check reads a value tagged `name` (`BytecodeProgram::tag_class`),
    /// cached.
    pub(crate) fn tag_class(&self, name: &str) -> TagClass {
        self.read_tag(name, |info| info.class)
    }

    /// `read` of what the checks read of the tag `name`, from the cache, or
    /// read from the program's tables once and cached.
    fn read_tag<R>(&self, name: &str, read: impl Fn(&TagInfo) -> R) -> R {
        {
            let cache = self.tag_cache.borrow();
            if cache
                .program
                .as_ref()
                .is_some_and(|program| std::sync::Arc::ptr_eq(program, &self.program))
                && let Some((_, info)) = cache.entries.iter().find(|(cached, _)| {
                    std::ptr::eq(cached.as_ptr(), name.as_ptr()) && cached.len() == name.len()
                        || **cached == *name
                })
            {
                return read(info);
            }
        }
        let has_spec = self
            .program
            .constraint_types
            .iter()
            .any(|(type_name, constant)| {
                type_name == name
                    && matches!(
                        self.program.constants.get(*constant as usize),
                        Some(crate::lang::bytecode::Constant::Val(_))
                    )
            });
        let nominal = self
            .program
            .type_meta
            .get(name)
            .is_some_and(|meta| match &meta.kind {
                TypeKind::Struct { .. } | TypeKind::Enum { .. } | TypeKind::Variant { .. } => true,
                TypeKind::Newtype { .. } => !meta.refined,
                _ => false,
            });
        let info = TagInfo {
            class: self.program.tag_class(name),
            field_checks: self.record_field_checks(name),
            has_spec,
            nominal,
        };
        let mut cache = self.tag_cache.borrow_mut();
        if !cache
            .program
            .as_ref()
            .is_some_and(|program| std::sync::Arc::ptr_eq(program, &self.program))
        {
            *cache = TagCache {
                program: Some(self.program.clone()),
                ..TagCache::default()
            };
        }
        let entry = (std::sync::Arc::from(name), info.clone());
        if cache.entries.len() < TAG_CACHE_SIZE {
            cache.entries.push(entry);
        } else {
            let slot = cache.next;
            cache.entries[slot] = entry;
            cache.next = (slot + 1) % TAG_CACHE_SIZE;
        }
        read(&info)
    }

    /// Charge one instruction to the running predicate's budget.
    #[inline]
    pub(crate) fn charge_constraint_fuel(&mut self) -> VmResult<()> {
        if let Some(guard) = self.constraint.as_mut() {
            if guard.fuel == 0 {
                guard.stopped.get_or_insert(GuardStop::Fuel);
                return Err(VmError::runtime(
                    "A `where` predicate ran out of its instruction budget".to_string(),
                ));
            }
            guard.fuel -= 1;
        }
        Ok(())
    }

    /// Reject a call deeper than the running predicate's depth budget.
    pub(crate) fn check_constraint_depth(&mut self) -> VmResult<()> {
        let depth = self.user_function_depth;
        if let Some(guard) = self.constraint.as_mut()
            && depth > guard.depth_base + PREDICATE_DEPTH
        {
            guard.stopped.get_or_insert(GuardStop::Depth);
            return Err(VmError::runtime(
                "A `where` predicate ran out of its call-depth budget".to_string(),
            ));
        }
        Ok(())
    }

    /// Reject a native that a predicate may not call.
    pub(crate) fn check_constraint_native(&mut self, name: &str) -> VmResult<()> {
        if let Some(guard) = self.constraint.as_mut()
            && !crate::lang::hot::libmap::is_pure_native(name)
        {
            guard
                .stopped
                .get_or_insert_with(|| GuardStop::Native(name.to_string()));
            return Err(VmError::runtime(format!(
                "`{name}` isn't allowed in a `where` predicate"
            )));
        }
        Ok(())
    }

    /// True while a `where` predicate runs. The JIT and parallel execution
    /// stay off then, so every instruction and native call is checked.
    #[inline]
    pub(crate) fn in_constraint_predicate(&self) -> bool {
        self.constraint.is_some()
    }

    /// Execute `CheckConstraint`: check `value` against the boundary `spec`.
    /// Returns the checked value or a `Result.Err` holding a
    /// `ConstraintError`, or a `Bool` when `test` is set. An `Err` passes
    /// through unchanged: the predicate never sees it.
    pub(crate) fn execute_check_constraint(
        &mut self,
        value: Val,
        spec: &Val,
        test: bool,
    ) -> VmResult<Val> {
        if value.is_err() {
            return Ok(if test { Val::Bool(false) } else { value });
        }
        // A parameter whose argument the call site proved: each proof is
        // used once, by the prologue of the call it was made for.
        if let Some(Val::Vec(proof)) = get(spec, "proof")
            && let [Val::Int(function), Val::Int(index)] = proof.as_slice()
            && let Some((id, mask)) = &mut self.entry_proven
            && i64::from(*id) == *function
            && (0..64).contains(index)
            && *mask & (1 << index) != 0
        {
            *mask &= !(1 << index);
            return Ok(value);
        }
        let boundary = Boundary::from_spec(spec);
        let type_spec = get(spec, "type").cloned().unwrap_or(Val::Null);
        // A variant built inside a `where` predicate (`not(eq(s, Shape.Pt))`
        // in Shape's own `where`) skips its enum's `where`, which would run
        // the predicate again without end. It only serves the predicate.
        if self.in_constraint_predicate()
            && boundary.kind == "constructor"
            && get_str(&type_spec, "kind") == Some("named")
            && get_str(&type_spec, "type")
                .and_then(|name| self.named_constraint_spec(name))
                .is_some_and(|spec| get_str(&spec, "kind") == Some("enum"))
        {
            return Ok(if test { Val::Bool(true) } else { value });
        }
        let mut path = Vec::new();
        // A function or a binding declared with a type may give an Ok of it,
        // which reads as what it holds. The type may also name `Result`, so
        // the Ok itself is tried first.
        if !test && value.is_ok() && matches!(boundary.kind.as_str(), "return" | "binding") {
            if let Ok(checked) = self.check_value_as(value.clone(), &type_spec, &mut path, false)? {
                return Ok(checked);
            }
            path.clear();
            let held = value.unwrap_ok().cloned().unwrap_or(Val::Null);
            return Ok(
                match self.check_value_as(held, &type_spec, &mut path, false)? {
                    Ok(checked) => with_payload(&value, checked),
                    Err(failure) => self.constraint_error(&failure, &boundary),
                },
            );
        }
        Ok(
            match self.check_value_as(value, &type_spec, &mut path, test)? {
                Ok(checked) => {
                    if test {
                        Val::Bool(true)
                    } else {
                        checked
                    }
                }
                Err(failure) => {
                    if test {
                        Val::Bool(false)
                    } else {
                        self.constraint_error(&failure, &boundary)
                    }
                }
            },
        )
    }

    /// Execute `CheckParam` on a parameter in the current frame. Returns the
    /// `Err` of a failed check, for the caller to return from the function.
    pub(crate) fn execute_check_param(
        &mut self,
        var_name: ConstantId,
        spec: ConstantId,
        mask: u32,
        each: bool,
    ) -> VmResult<Option<Val>> {
        let name = self.get_constant_string(var_name)?;
        let passes = self
            .scope_stack
            .last()
            .and_then(|scope| scope.variables.get(name.as_ref()))
            .is_some_and(|value| param_mask::passes(value, mask, each));
        if passes {
            return Ok(None);
        }
        let value = self.lookup_variable(&name)?;
        let spec = self.get_constant(spec)?;
        match self.check_param_value(value, &spec, mask)? {
            ParamCheck::Passed => Ok(None),
            ParamCheck::Converted(value) => {
                self.store_variable(&name, value)?;
                Ok(None)
            }
            ParamCheck::Failed(error) => Ok(Some(error)),
        }
    }

    /// The checked path of `CheckParam`, for a value outside its mask. A value
    /// of a type over an accepted kind (`Port(80)` at `x: Int`, which `hot
    /// check` accepts) gives the body the value it holds: the parameter is of
    /// the built-in type (see `read_through`). An enum variant or a record is
    /// no value of a built-in type but `Map`, which takes records (see
    /// `is_structural_map`).
    pub(crate) fn check_param_value(
        &mut self,
        value: Val,
        spec: &Val,
        mask: u32,
    ) -> VmResult<ParamCheck> {
        // The common case, a record at a `Map` parameter, read from its tag
        // alone (see `is_structural_map`).
        if mask & param_mask::MAP != 0
            && let Val::Map(map) = &value
            && let Some(name) = crate::val::tagged_type_name(map)
            && self.tag_class(name) == TagClass::Record
        {
            return Ok(ParamCheck::Passed);
        }
        if let Some(inner) = self.newtype_value(&value)
            && param_mask::accepts(inner, mask)
        {
            return Ok(ParamCheck::Converted(inner.clone()));
        }
        // A tag no type here declares is read by its shape, and kept.
        if (self.has_unknown_tag(&value)
            && self
                .newtype_inner(&value)
                .is_some_and(|inner| param_mask::accepts(inner, mask)))
            || (mask & param_mask::MAP != 0
                && self.newtype_value(&value).is_none()
                && self.is_structural_map(&value))
        {
            return Ok(ParamCheck::Passed);
        }
        let checked = self.execute_check_constraint(value, spec, false)?;
        Ok(if checked.is_err() {
            ParamCheck::Failed(checked)
        } else {
            ParamCheck::Converted(checked)
        })
    }

    /// The one rule for what a `Map` is, at parameters, fields, dispatch,
    /// `is-map` and `Map` arms: an untagged Map, or a record. A value tagged
    /// with a type over `Map` (or `Any`) passes when it holds a Map, as does
    /// one whose tag no type here declares, unless that tag names a variant.
    /// An enum variant, an `Err`, a newtype over anything else and a function
    /// alias are no Maps, though each is represented as one.
    ///
    /// Only Hot's tagged wrapper (see `val::is_tagged_wrapper`) is read as
    /// a tag: a map of data that happens to hold a `$type` key, such as
    /// parsed JSON, is a plain Map.
    pub(crate) fn is_structural_map(&self, value: &Val) -> bool {
        let Val::Map(map) = value else {
            return false;
        };
        let Some(name) = crate::val::tagged_type_name(map) else {
            return true;
        };
        // A record is a Map however it is written; the class is read first
        // so a record needs no look at the wrapper's keys.
        let class = self.tag_class(name);
        if class == TagClass::Record {
            return true;
        }
        if !crate::val::is_tagged_wrapper(map) {
            return name != "::hot::type/FunctionAlias";
        }
        match class {
            // A type over `Map` or `Any` is a Map when what it holds is
            // one: `Box(E.U)` and `Box(Meters(5))` aren't.
            TagClass::Newtype | TagClass::Unknown => match crate::val::str_entry(map, "$val") {
                Some(held @ Val::Map(_)) => self.is_structural_map(held),
                _ => false,
            },
            TagClass::Record | TagClass::Variant | TagClass::Other => false,
        }
    }

    /// The name a value is tagged with, when it is a Hot typed value (see
    /// `val::hot_tag`: a wrapper, or a native record's fields beside its
    /// qualified tag) rather than data that holds a `$type` key. Updates read
    /// tags by the same rule as dispatch, so a native `Uri` keeps its field
    /// checks while parsed JSON such as `{"$type": "customer"}` has none.
    fn wrapper_type_name(value: &Val) -> Option<&str> {
        match value {
            Val::Map(map) => crate::val::hot_tag(map),
            _ => None,
        }
    }

    /// What a value of a type over a built-in one holds, for a check of that
    /// built-in type: `Port(80)` passes at `x: Int` with its tag. A record, an
    /// enum variant (`E.A(5)`), an `Err` and a function alias hold none. A tag
    /// no type here declares is read by its shape, unless it names a variant.
    pub(crate) fn newtype_inner<'a>(&self, value: &'a Val) -> Option<&'a Val> {
        let Val::Map(map) = value else {
            return None;
        };
        let name = crate::val::tagged_type_name(map)?;
        match self.tag_class(name) {
            TagClass::Newtype | TagClass::Unknown if crate::val::is_tagged_wrapper(map) => {
                crate::val::str_entry(map, "$val")
            }
            _ => None,
        }
    }

    /// What a value of a type declared over a built-in one holds; `None`
    /// for any other value, a tag no type here declares included.
    pub(crate) fn newtype_value<'a>(&self, value: &'a Val) -> Option<&'a Val> {
        let Val::Map(map) = value else {
            return None;
        };
        let name = crate::val::tagged_type_name(map)?;
        match self.tag_class(name) {
            TagClass::Newtype if crate::val::is_tagged_wrapper(map) => {
                crate::val::str_entry(map, "$val")
            }
            _ => None,
        }
    }

    /// The value a check of a built-in type reads: what a newtype holds, so
    /// `Meters(5)` is the `Int` 5 at `x: Int`, in a refinement of `Int` and
    /// in a `Vec<Int>`, through any number of such types (`Box(Meters(5))`
    /// from `Box type Any`). A test (`is-type`, a `match` arm) reads the
    /// value as it is.
    fn read_through(&self, value: &Val) -> Option<Val> {
        if self.exact_check {
            return None;
        }
        let mut held = self.newtype_value(value)?;
        while let Some(inner) = self.newtype_value(held) {
            held = inner;
        }
        Some(held.clone())
    }

    /// Whether `value` is tagged with a type no declaration here names.
    fn has_unknown_tag(&self, value: &Val) -> bool {
        matches!(value, Val::Map(map) if crate::val::tagged_type_name(map).is_some_and(|name| {
            self.tag_class(name) == TagClass::Unknown && crate::val::is_tagged_wrapper(map)
        }))
    }

    /// Whether `value` is a function: a function or lambda value, a function
    /// alias, or a Str that names a function, which a call resolves as it does
    /// a name.
    fn is_function_value(&mut self, value: &Val) -> bool {
        match value {
            Val::Box(_) => self.get_value_type_path(value) == "::hot::type/Fn",
            Val::Str(name) => self.resolve_function_name(name).is_some(),
            Val::Map(map) => {
                crate::val::tagged_type_name(map) == Some("::hot::type/FunctionAlias")
                    && match crate::val::str_entry(map, "$target") {
                        Some(Val::Str(target)) => self.resolve_function_name(target).is_some(),
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    /// Whether `value` is of the type at `expected`, for `is-type` and a
    /// `match` arm naming a type: the same type, or a variant of the enum
    /// named. `Map` takes what `is_structural_map` does.
    pub(crate) fn value_matches_type_path(&self, value: &Val, expected: &str) -> bool {
        if matches!(expected, "::hot::type/Map" | "Map") {
            return self.is_structural_map(value);
        }
        let actual = self.get_value_type_path(value);
        actual == expected
            || actual
                .strip_prefix(expected)
                .is_some_and(|rest| rest.starts_with('.'))
    }

    /// Whether `value` is of the declared type `expected` (a qualified name,
    /// a built-in one, or an annotation such as `A | B` or `T?`), for
    /// `is-type`, a `match` arm naming a type and a `nominal` spec node. A
    /// value is of its own type, and of an enum it is a variant of. Unions
    /// are structural: `U type A | B` holds every `A` and every `B`, and an
    /// alias holds what its target does. A refinement or literal union holds
    /// the values that satisfy it, as they are: `5.0` is no `Pos` over
    /// `Int`. A function value is a `Fn`, a var-imported one included.
    pub(crate) fn value_is_of_type(&mut self, value: &Val, expected: &str) -> VmResult<bool> {
        self.value_is_of_type_at(value, expected, 0)
    }

    fn value_is_of_type_at(&mut self, value: &Val, expected: &str, depth: usize) -> VmResult<bool> {
        // Only a union naming itself (which `hot check` rejects) nests this deep.
        const MAX_DEPTH: usize = 32;
        if depth > MAX_DEPTH {
            return Ok(false);
        }
        let expected = expected.trim();
        // A qualified name with no `?`, `|` or `<`: no union, literal or
        // generic to take apart, so the type is read as it is named.
        if expected.starts_with("::") && !expected.contains(['?', '|', '<']) {
            return self.value_is_of_named_type(value, expected, depth);
        }
        if let Some(inner) = expected.strip_suffix('?') {
            return Ok(
                matches!(value, Val::Null) || self.value_is_of_type_at(value, inner, depth + 1)?
            );
        }
        let members = super::split_top_level(expected, '|');
        if members.len() > 1 {
            for member in members {
                if self.value_is_of_type_at(value, member, depth + 1)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        if let Some(literal) = literal_annotation(expected) {
            return Ok(value == &literal);
        }
        let written = expected.split('<').next().unwrap_or(expected).trim();
        let path: std::borrow::Cow<str> = match written {
            "Str" | "Int" | "Dec" | "Bool" | "Null" | "Vec" | "Map" | "Bytes" | "Byte" | "Fn"
            | "Any" | "Namespace" | "Var" => format!("::hot::type/{written}").into(),
            _ => written.into(),
        };
        self.value_is_of_named_type(value, path.as_ref(), depth)
    }

    /// [`Self::value_is_of_type_at`] for the qualified name `path` of one type.
    fn value_is_of_named_type(&mut self, value: &Val, path: &str, depth: usize) -> VmResult<bool> {
        match path {
            "::hot::type/Any" => return Ok(true),
            "::hot::type/Fn" => {
                return Ok(self.value_matches_type_path(value, path) || is_function_alias(value));
            }
            _ => {}
        }
        // The common answers, read without building a check: a value
        // tagged with the type itself, which its constructor checked, and
        // an untagged value, which is no record, variant or plain newtype.
        // A refined newtype's constructor gives no tag, so a value tagged
        // with one was made some other way (`{"$type": ..., "$val": -5}`
        // from JSON) and takes the check.
        if Self::wrapper_type_name(value) == Some(path)
            && self.read_tag(path, |info| info.nominal || !info.has_spec)
        {
            return Ok(true);
        }
        if !matches!(value, Val::Map(_) | Val::Box(_))
            && self.read_tag(path, |info| info.nominal && !info.has_spec)
        {
            return Ok(false);
        }
        if let Some(satisfied) = self.satisfies_constrained_type(value, path)? {
            return Ok(satisfied);
        }
        let kind = match self.program.type_meta.get(path).map(|meta| &meta.kind) {
            Some(kind @ (TypeKind::Union { .. } | TypeKind::Alias { .. })) => Some(kind.clone()),
            _ => None,
        };
        match kind {
            Some(TypeKind::Union { members }) => {
                for member in &members {
                    if self.value_is_of_type_at(value, member, depth + 1)? {
                        return Ok(true);
                    }
                }
                // What a union's constructor tagged with its own name.
                Ok(self.value_matches_type_path(value, path))
            }
            Some(TypeKind::Alias { target }) => Ok(self.value_matches_type_path(value, path)
                || self.value_is_of_type_at(value, &target, depth + 1)?),
            _ => Ok(self.value_matches_type_path(value, path) || self.tag_aliases(value, path)),
        }
    }

    /// Whether `value` is tagged with an alias of `expected`, or `expected`
    /// with an alias of its tag: both name one type.
    fn tag_aliases(&self, value: &Val, expected: &str) -> bool {
        let Val::Map(map) = value else {
            return false;
        };
        let Some(tag) = crate::val::hot_tag(map) else {
            return false;
        };
        let canonical = |name: &str| -> String {
            let mut name = name.to_string();
            for _ in 0..32 {
                match self.program.type_meta.get(&name).map(|meta| &meta.kind) {
                    Some(TypeKind::Alias { target })
                        if self.program.type_meta.contains_key(target) =>
                    {
                        name = target.clone();
                    }
                    _ => break,
                }
            }
            name
        };
        let (tag, expected) = (canonical(tag), canonical(expected));
        tag == expected
            || tag
                .strip_prefix(expected.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    }

    /// Check a value given for a record field against its entry in the
    /// record's `$checks` (see `compiler::constraint_specs::field_check`).
    /// The result is the value to store, exactly converted where it had to
    /// be, or the `ConstraintError` to return from the constructor.
    pub(crate) fn check_field(
        &mut self,
        value: &Val,
        check: &Val,
        field: &Val,
        record: &str,
    ) -> VmResult<Result<Val, Val>> {
        // The usual value passes as it is: no path or boundary is built.
        if self.passes_field_check(value, check) {
            return Ok(Ok(value.clone()));
        }
        self.check_constructed(
            value,
            check,
            vec![field.clone()],
            &Boundary::constructor(record),
        )
    }

    /// Whether a value passes a field's entry in a record's `$checks`, or a
    /// type's `$base`, as it is. One that reads the value's items is
    /// remembered with it.
    pub(super) fn passes_field_check(&mut self, value: &Val, check: &Val) -> bool {
        let reads_items = matches!(check, Val::Vec(check)
            if !matches!(check.as_slice(), [_, Val::Int(0), Val::Int(0), _]));
        if reads_items {
            return self.built_cache.holds(value, check, passes_check_as_is);
        }
        passes_check_as_is(value, check)
    }

    /// Check what a type over a built-in one is given against its `$base`, an
    /// entry of the same shape as a field's.
    pub(crate) fn check_declared_base(
        &mut self,
        value: &Val,
        check: &Val,
        type_name: &str,
    ) -> VmResult<Result<Val, Val>> {
        if self.passes_field_check(value, check) {
            return Ok(Ok(value.clone()));
        }
        self.check_constructed(value, check, Vec::new(), &Boundary::constructor(type_name))
    }

    fn check_constructed(
        &mut self,
        value: &Val,
        check: &Val,
        mut path: Vec<Val>,
        boundary: &Boundary,
    ) -> VmResult<Result<Val, Val>> {
        let Val::Vec(check) = check else {
            return Ok(Ok(value.clone()));
        };
        let [
            Val::Int(kinds),
            Val::Int(item_kinds),
            Val::Int(key_kinds),
            spec,
        ] = check.as_slice()
        else {
            return Ok(Ok(value.clone()));
        };
        if passes_as_is(value, *kinds as u32, *item_kinds as u32, *key_kinds as u32) {
            return Ok(Ok(value.clone()));
        }
        Ok(self
            .check_value_as(value.clone(), spec, &mut path, false)?
            .map_err(|failure| self.constraint_error(&failure, boundary)))
    }

    /// `check_value` as a test (`exact`) or a conversion.
    fn check_value_as(
        &mut self,
        value: Val,
        node: &Val,
        path: &mut Vec<Val>,
        exact: bool,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        let outer = std::mem::replace(&mut self.exact_check, exact);
        let result = self.check_value(value, node, path);
        self.exact_check = outer;
        result
    }

    /// The plain field checks (`$checks`) of a record type, or of the
    /// record a variant holds (`Ev.B(Box)`), so an update of the variant's
    /// fields checks them as an update of the record does.
    fn record_field_checks(&self, type_name: &str) -> Option<Val> {
        use crate::lang::bytecode::TypeKind;
        let held;
        let record = match self.program.resolved_type_kind(type_name)? {
            TypeKind::Variant { .. } => {
                held = self.program.variant_struct_payload(type_name)?;
                held.as_str()
            }
            _ => type_name,
        };
        let TypeKind::Struct { info: Some(info) } = self.program.resolved_type_kind(record)? else {
            return None;
        };
        match self.program.constants.get(*info as usize) {
            Some(crate::lang::bytecode::Constant::Val(info)) => get(info, "$checks").cloned(),
            _ => None,
        }
    }

    /// Whether a field's value fits its `$checks` entry as it is: a plain
    /// value of the kinds it takes, or a value tagged with the very type
    /// the field declares, which its constructor checked.
    fn field_fits_as_is(value: &Val, check: &Val) -> bool {
        let Val::Vec(check) = check else {
            return true;
        };
        let [
            Val::Int(kinds),
            Val::Int(item_kinds),
            Val::Int(key_kinds),
            spec,
        ] = check.as_slice()
        else {
            return true;
        };
        if passes_as_is(value, *kinds as u32, *item_kinds as u32, *key_kinds as u32) {
            return true;
        }
        get_str(spec, "kind") == Some("nominal")
            && Self::wrapper_type_name(value).is_some_and(|tag| get_str(spec, "type") == Some(tag))
    }

    /// Check the fields an update wrote (`keys`) of a record against their
    /// declared types, as its constructor does. The result is the record
    /// with the values exactly converted where they had to be, or the
    /// `ConstraintError`. Other fields aren't checked again.
    fn check_updated_fields(&mut self, value: Val, keys: &[Val]) -> VmResult<Val> {
        if keys.is_empty() {
            return Ok(value);
        }
        self.check_written_fields(value, keys.iter())
    }

    /// [`Self::check_updated_fields`] for the keys an iterator gives.
    fn check_written_fields<'k>(
        &mut self,
        value: Val,
        keys: impl Iterator<Item = &'k Val>,
    ) -> VmResult<Val> {
        let checks = match Self::wrapper_type_name(&value) {
            Some(type_name) => self.read_tag(type_name, |info| info.field_checks.clone()),
            None => None,
        };
        let Some(Val::Map(checks)) = checks else {
            return Ok(value);
        };
        let mut current = value;
        for key in keys {
            let Some(check) = crate::val::map_entry(&checks, key) else {
                continue;
            };
            let Some(field_value) = (match crate::val::as_fields(&current) {
                Val::Map(fields) => crate::val::map_entry(fields, key),
                _ => None,
            }) else {
                continue;
            };
            // Most writes fit as they are: the check, its path and its
            // boundary are built only for one that doesn't.
            if Self::field_fits_as_is(field_value, check) {
                continue;
            }
            let field_value = field_value.clone();
            let type_name = Self::wrapper_type_name(&current).unwrap_or_default();
            let boundary = Boundary::of_type("update", type_name);
            match self.check_constructed(&field_value, check, vec![key.clone()], &boundary)? {
                Ok(checked) => {
                    if checked != field_value {
                        current = with_field(&current, key.clone(), checked);
                    }
                }
                Err(error) => return Ok(error),
            }
        }
        Ok(current)
    }

    /// Check a typed value an update wrote `keys` of: those fields against
    /// their declared types, then the whole value against its type's `where`
    /// constraints.
    pub(crate) fn check_updated_record(&mut self, value: Val, keys: &[Val]) -> VmResult<Val> {
        let value = self.check_updated_fields(value, keys)?;
        if value.is_err() {
            return Ok(value);
        }
        self.check_typed_value(value, "update")
    }

    /// The `ConstraintError` of `value`, which isn't a `type_name` and can't
    /// become one.
    pub(crate) fn constructor_mismatch(&self, type_name: &str, value: &Val) -> Val {
        let failure = self.base_mismatch(short_name(type_name), value, &[]);
        self.constraint_error(&failure, &Boundary::constructor(type_name))
    }

    /// The `ConstraintError` of `value`, which fits more than one variant of
    /// `type_name` and so can't become any of them.
    pub(crate) fn constructor_ambiguity(&self, type_name: &str, value: &Val) -> Val {
        self.ambiguity(type_name, value, "variant")
    }

    /// The `ConstraintError` of `value`, which fits more than one member of
    /// `union` and so can't become any of them.
    pub(crate) fn union_ambiguity(&self, union: &str, value: &Val) -> Val {
        self.ambiguity(union, value, "member")
    }

    fn ambiguity(&self, type_name: &str, value: &Val, among: &'static str) -> Val {
        let failure = self.failure(
            FailureKind::Ambiguous {
                expected: short_name(type_name).to_string(),
                among,
            },
            value,
            &[],
        );
        self.constraint_error(&failure, &Boundary::constructor(type_name))
    }

    /// The `ConstraintError` of `value`, record data that doesn't have the
    /// required `fields` of `type_name`.
    pub(crate) fn constructor_missing(
        &self,
        type_name: &str,
        value: &Val,
        fields: Vec<String>,
    ) -> Val {
        let failure = self.failure(FailureKind::Missing { fields }, value, &[]);
        self.constraint_error(&failure, &Boundary::constructor(type_name))
    }

    /// The `ConstraintError` of `type_name`, for `value` at `step` inside it,
    /// which a hand-written constructor refused with `error`. A hand-written
    /// constructor's Err is its author's to shape, so it stays whole as the
    /// `cause`, and the path says where in `type_name` it came from.
    pub(crate) fn constructor_refusal(
        &self,
        type_name: &str,
        error: &Val,
        value: &Val,
        step: Val,
    ) -> Val {
        let cause = error.unwrap_err().cloned().unwrap_or(Val::Null);
        let failure = self.failure(FailureKind::Refused { cause }, value, &[step]);
        self.constraint_error(&failure, &Boundary::constructor(type_name))
    }

    /// A constructor's `ConstraintError` for a value inside a larger one, as
    /// the larger one reports it: `step` leads its path, and with `record` it
    /// is that record's constructor which refused. `None` for any other Err.
    pub(crate) fn constraint_error_within(
        error: &Val,
        step: Val,
        record: Option<&str>,
    ) -> Option<Val> {
        Self::reframe_constraint_error(error, Some(step), record)
    }

    /// A constructor's `ConstraintError` for what `record` holds, as `record`
    /// reports it. `None` for any other Err.
    pub(crate) fn constraint_error_of(error: &Val, record: &str) -> Option<Val> {
        Self::reframe_constraint_error(error, None, Some(record))
    }

    fn reframe_constraint_error(
        error: &Val,
        step: Option<Val>,
        record: Option<&str>,
    ) -> Option<Val> {
        let cause = error.unwrap_err()?;
        let Val::Map(tagged) = cause else {
            return None;
        };
        let type_name = crate::val::tagged_type_name(tagged)?;
        if !type_name.starts_with("::hot::type/ConstraintError.") {
            return None;
        }
        let payload = crate::val::str_entry(tagged, "$val")?;
        if get_str(payload, "boundary") != Some("constructor") {
            return None;
        }
        let Some(Val::Vec(inner_path)) = get(payload, "path") else {
            return None;
        };
        let inner_record = get_str(payload, "declared-type")?;
        let record = record.unwrap_or(inner_record);
        let opening = |record: &str, path: &[Val]| {
            let subject = Boundary::constructor(record).subject();
            if path.is_empty() {
                subject
            } else {
                format!("{subject} at `{}`", path_text(path))
            }
        };
        let mut path = Vec::with_capacity(inner_path.len() + 1);
        path.extend(step);
        path.extend(inner_path.iter().cloned());
        // The inner message opens with its own type: as declared, or, for a
        // record declared in a body, as written.
        let inner_message = get_str(payload, "message")?;
        let rest = inner_message
            .strip_prefix(&opening(inner_record, inner_path))
            .or_else(|| {
                let written = crate::lang::compiler::local_names::strip_local_owner(inner_record);
                inner_message.strip_prefix(&opening(&written, inner_path))
            })?;
        // The inner constructor left out its own name, which the outer
        // record's message needs: "failed `Crowd` (gt(length(%), 0))".
        let predicate = get_str(payload, "predicate").unwrap_or_default();
        let unnamed = format!(" failed `{predicate}`");
        let rest = match get_str(payload, "constraint") {
            Some(constraint)
                if record != inner_record && constraint == inner_record && rest == unnamed =>
            {
                format!(" failed `{}` ({predicate})", short_name(constraint))
            }
            _ => rest.to_string(),
        };
        // The message names a record declared in a body as it is written.
        let written = crate::lang::compiler::local_names::strip_local_owner(record);
        let message = format!("{}{rest}", opening(&written, &path));

        let Val::Map(payload) = payload else {
            return None;
        };
        let mut payload = payload.as_ref().clone();
        payload.insert(Val::from("message"), Val::from(message));
        payload.insert(Val::from("path"), Val::vec(path));
        payload.insert(Val::from("declared-type"), Val::from(record));
        Some(Val::err(Val::map_from_iter([
            (Val::from("$type"), Val::from(type_name)),
            (Val::from("$val"), Val::map(payload.into_inner())),
        ])))
    }

    /// The spec cache, rebuilt when the program's table has changed.
    fn constraint_specs(&mut self) -> &ConstraintSpecCache {
        let table = &self.program.constraint_types;
        let key = (table.as_ptr() as usize, table.len());
        if self.constraint_spec_cache.key != key {
            self.constraint_spec_cache = self.dispatch_tables.constraint_specs.read().clone();
        }
        if self.constraint_spec_cache.key != key {
            let mut specs = AHashMap::new();
            for (type_name, constant) in table {
                if let Some(crate::lang::bytecode::Constant::Val(spec)) =
                    self.program.constants.get(*constant as usize)
                {
                    specs.insert(type_name.clone(), spec.clone());
                }
            }
            self.constraint_spec_cache = std::sync::Arc::new(ConstraintSpecCache::new(key, specs));
            *self.dispatch_tables.constraint_specs.write() =
                std::sync::Arc::clone(&self.constraint_spec_cache);
        }
        &self.constraint_spec_cache
    }

    /// The spec of a constrained named type.
    fn named_constraint_spec(&mut self, name: &str) -> Option<Val> {
        self.constraint_specs().specs.get(name).cloned()
    }

    /// Whether a declared type is tested against a value rather than read
    /// from its tag: a refinement, a literal union, or an alias composed of
    /// them.
    pub(crate) fn is_tested_type(&mut self, qualified: &str) -> bool {
        self.spec_through_aliases(qualified).is_some_and(|spec| {
            !matches!(get_str(&spec, "kind"), Some("struct" | "enum" | "variant"))
        })
    }

    /// The spec of a constrained named type, through the aliases that only
    /// name another one (`RecAlias type Rec`), so an alias of a record or
    /// enum is read by its tag as the type it names is.
    fn spec_through_aliases(&mut self, qualified: &str) -> Option<Val> {
        let mut spec = self.named_constraint_spec(qualified)?;
        for _ in 0..32 {
            if get_str(&spec, "kind") != Some("named") {
                break;
            }
            let Some(next) = get_str(&spec, "type")
                .map(str::to_string)
                .and_then(|name| self.named_constraint_spec(&name))
            else {
                break;
            };
            spec = next;
        }
        Some(spec)
    }

    /// Whether `value`, as a call passes it to a parameter, satisfies the
    /// tested type `qualified` (see `is_tested_type`), with the conversions a
    /// parameter makes. An Ok is read by its value; an Err satisfies none.
    pub(crate) fn passes_constrained_type(
        &mut self,
        value: &Val,
        qualified: &str,
    ) -> VmResult<bool> {
        let value = match value {
            Val::Map(map) if crate::val::is_result_wrapper(map, "::hot::type/Result.Ok") => {
                crate::val::str_entry(map, "$val")
                    .cloned()
                    .unwrap_or(Val::Null)
            }
            other => other.clone(),
        };
        if value.is_err() {
            return Ok(false);
        }
        let node = Val::map_from_iter([
            (Val::from("kind"), Val::from("named")),
            (Val::from("type"), Val::from(qualified)),
        ]);
        Ok(self
            .check_value_as(value, &node, &mut Vec::new(), false)?
            .is_ok())
    }

    /// Check the result of a native that updates a typed value (`assoc`,
    /// `merge`, ...) against the constraints of its type.
    pub(crate) fn check_updated_value(
        &mut self,
        native: &str,
        args: &[Val],
        value: Val,
    ) -> VmResult<Val> {
        // Every native returns through here; only the collection updates
        // below check anything.
        if !native.starts_with("::hot::coll/") {
            return Ok(value);
        }
        match native {
            "::hot::coll/assoc" | "::hot::coll/assoc-some" | "::hot::coll/update" => {
                let typed_target = args
                    .first()
                    .is_some_and(|target| Self::wrapper_type_name(target).is_some());
                let keys = match args.get(1) {
                    Some(key) if typed_target => std::slice::from_ref(key),
                    _ => &[],
                };
                self.check_updated_record(value, keys)
            }
            "::hot::coll/merge" => self.check_merge(value, args.get(1..).unwrap_or_default()),
            _ => self.check_update(native, args, &[], value),
        }
    }

    /// Check what a merge of `patches` gave: the typed values under the
    /// keys they wrote, innermost first (see `check_merged_within`), then
    /// the outermost one's written fields and `where`. A merge can change
    /// typed values anywhere under the keys it writes, not only the
    /// outermost one; those inside are checked first, so the outer `where`
    /// sees what they became.
    pub(crate) fn check_merge(&mut self, value: Val, patches: &[Val]) -> VmResult<Val> {
        if self.program.constraint_types.is_empty() && self.program.type_meta.is_empty() {
            return Ok(value);
        }
        let mut merged = value;
        for patch in patches {
            merged = self.check_merged_within(merged, patch)?;
            if merged.is_err() {
                return Ok(merged);
            }
        }
        if Self::wrapper_type_name(&merged).is_none() {
            return Ok(merged);
        }
        let keys = patches
            .iter()
            .filter_map(|patch| match crate::val::as_fields(patch) {
                Val::Map(fields) => Some(fields.keys()),
                _ => None,
            })
            .flatten();
        let merged = self.check_written_fields(merged, keys)?;
        if merged.is_err() {
            return Ok(merged);
        }
        self.check_typed_value(merged, "update")
    }

    /// [`Self::check_updated_value`] with the written keys known.
    pub(crate) fn check_update(
        &mut self,
        native: &str,
        args: &[Val],
        keys: &[Val],
        value: Val,
    ) -> VmResult<Val> {
        match native {
            "::hot::coll/assoc" | "::hot::coll/assoc-some" | "::hot::coll/update" => {
                self.check_updated_record(value, keys)
            }
            // A merge can change typed values anywhere under the keys it
            // writes, not only the outermost one. Those inside are checked
            // first, so the outer `where` sees what they became.
            "::hot::coll/merge" => self.check_merge(value, args.get(1..).unwrap_or_default()),
            // A deep update can change a typed value at any level of its
            // path, not only the outermost one.
            "::hot::coll/assoc-in" | "::hot::coll/update-in" => match args.get(1) {
                Some(Val::Vec(path)) => self.check_typed_values_on_path(value, path, "update"),
                _ => self.check_typed_value(value, "update"),
            },
            // A walk can change a typed value anywhere in the result.
            "::hot::coll/walk"
            | "::hot::coll/prewalk"
            | "::hot::coll/postwalk"
            | "::hot::coll/postwalk-replace" => self.check_typed_values_within(value, "update"),
            _ => Ok(value),
        }
    }

    /// Check the typed values under `merged` that a deep merge of `patch`
    /// merged into, following `patch`'s Map entries down (the cost is that
    /// of the patch, not of the whole value): each one's written fields
    /// against their declared types, then its `where`. An entry the patch
    /// replaced is its parent's field, which the parent checks. The result
    /// is `merged` with the values converted where they had to be, or the
    /// first `ConstraintError`.
    fn check_merged_within(&mut self, merged: Val, patch: &Val) -> VmResult<Val> {
        let Val::Map(entries) = crate::val::as_fields(patch) else {
            return Ok(merged);
        };
        let mut current = merged;
        for (key, patch_value) in entries.iter() {
            if !matches!(patch_value, Val::Map(_)) {
                continue;
            }
            let Some(written) = path_step(&current, key) else {
                continue;
            };
            // An Err held as a value is no failed check, and has no fields.
            if written.is_err() {
                continue;
            }
            let mut checked = self.check_merged_within(written.clone(), patch_value)?;
            if checked.is_err() {
                return Ok(checked);
            }
            if Self::wrapper_type_name(&checked).is_some() {
                if let Val::Map(fields) = crate::val::as_fields(patch_value) {
                    checked = self.check_written_fields(checked, fields.keys())?;
                    if checked.is_err() {
                        return Ok(checked);
                    }
                }
                checked = self.check_typed_value(checked, "update")?;
                if checked.is_err() {
                    return Ok(checked);
                }
            }
            if !unchanged(&checked, &written) {
                current = with_step(&current, key, checked);
            }
        }
        Ok(current)
    }

    /// Check the typed values a deep update passed through, innermost
    /// first: each one's field the path wrote next against its declared
    /// type, then its `where`. The result is `value` with the values
    /// converted where they had to be (`5.0` at an `Int` field is `5`), or
    /// the first `ConstraintError`.
    fn check_typed_values_on_path(
        &mut self,
        value: Val,
        path: &[Val],
        boundary: &str,
    ) -> VmResult<Val> {
        if self.program.constraint_types.is_empty() && self.program.type_meta.is_empty() {
            return Ok(value);
        }
        self.check_on_path(value, path, boundary)
    }

    fn check_on_path(&mut self, value: Val, path: &[Val], boundary: &str) -> VmResult<Val> {
        let mut current = value;
        if let Some((key, rest)) = path.split_first()
            && let Some(next) = path_step(&current, key)
            && !next.is_err()
        {
            let checked = self.check_on_path(next.clone(), rest, boundary)?;
            if checked.is_err() {
                return Ok(checked);
            }
            if !unchanged(&checked, &next) {
                current = with_step(&current, key, checked);
            }
        }
        if Self::wrapper_type_name(&current).is_some() {
            // The field the path writes next is checked against its
            // declared type.
            let written = &path[..path.len().min(1)];
            current = self.check_updated_fields(current, written)?;
            if current.is_err() {
                return Ok(current);
            }
            current = self.check_typed_value(current, boundary)?;
        }
        Ok(current)
    }

    /// Check every typed value inside `value`, innermost first: its fields
    /// against their declared types, then its `where`, as an update that
    /// may have written any of them. The result is `value` with the values
    /// converted where they had to be, or the first `ConstraintError`.
    fn check_typed_values_within(&mut self, value: Val, boundary: &str) -> VmResult<Val> {
        if self.program.constraint_types.is_empty() && self.program.type_meta.is_empty()
            || !holds_tagged_value(&value, 0)
        {
            return Ok(value);
        }
        self.check_within(value, boundary)
    }

    fn check_within(&mut self, value: Val, boundary: &str) -> VmResult<Val> {
        // A value nested deeper than the stack allows is left as it is.
        if crate::lang::runtime::limits::vm_stack_exhausted() || value.is_err() {
            return Ok(value);
        }
        let mut current = value;
        // What the walk reads, held apart from `current`, which takes what
        // the checks converted.
        let snapshot = current.clone();
        let wrapper_payload = match &snapshot {
            Val::Map(map) if crate::val::is_tagged_wrapper(map) => {
                Some(crate::val::str_entry(map, "$val").unwrap_or(&Val::Null))
            }
            _ => None,
        };
        // An Err held as a value is no failed check: it stays as it is.
        let holds_values =
            |child: &Val| matches!(child, Val::Map(_) | Val::Vec(_)) && !child.is_err();
        if wrapper_payload.is_some_and(Val::is_err) {
            // Nothing in it to check.
        } else if let Some(held) = wrapper_payload
            && Self::wrapper_type_name(held).is_some()
        {
            // A tagged wrapper directly holding another typed value (such as a
            // newtype over `Any` or an enum variant wrapping a record): check
            // the inner typed value as a whole instead of iterating its raw
            // wrapper keys.
            let checked = self.check_within(held.clone(), boundary)?;
            if checked.is_err() {
                return Ok(checked);
            }
            if !unchanged(&checked, held) {
                current = with_payload(&current, checked);
            }
        } else {
            let held = wrapper_payload.unwrap_or(&snapshot);
            match held {
                Val::Map(entries) => {
                    for (key, child) in entries.iter() {
                        if !holds_values(child) {
                            continue;
                        }
                        let checked = self.check_within(child.clone(), boundary)?;
                        if checked.is_err() {
                            return Ok(checked);
                        }
                        if !unchanged(&checked, child) {
                            current = with_step(&current, key, checked);
                        }
                    }
                }
                Val::Vec(items) => {
                    for (index, child) in items.iter().enumerate() {
                        if !holds_values(child) {
                            continue;
                        }
                        let checked = self.check_within(child.clone(), boundary)?;
                        if checked.is_err() {
                            return Ok(checked);
                        }
                        if !unchanged(&checked, child) {
                            current = with_step(&current, &Val::Int(index as i64), checked);
                        }
                    }
                }
                _ => {}
            }
        }
        if Self::wrapper_type_name(&current).is_some() {
            let keys: Vec<Val> = match &current {
                Val::Map(map) if crate::val::is_tagged_wrapper(map) => {
                    match crate::val::str_entry(map, "$val") {
                        Some(payload @ Val::Map(fields))
                            if Self::wrapper_type_name(payload).is_none() =>
                        {
                            fields.keys().cloned().collect()
                        }
                        _ => Vec::new(),
                    }
                }
                Val::Map(map) => map
                    .keys()
                    .filter(|key| !matches!(key, Val::Str(s) if &**s == "$type"))
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            };
            current = self.check_updated_fields(current, &keys)?;
            if current.is_err() {
                return Ok(current);
            }
            current = self.check_typed_value(current, boundary)?;
        }
        Ok(current)
    }

    /// Check a variant built without its constructor (a unit variant read
    /// as `Shape.Pt`) against its enum's `where`, as the constructor does.
    pub(crate) fn check_built_variant(&mut self, enum_name: &str, value: Val) -> VmResult<Val> {
        let refined = self.named_constraint_spec(enum_name).is_some_and(|spec| {
            get_str(&spec, "kind") == Some("enum")
                && get(&spec, "invariant").is_some_and(|i| !matches!(i, Val::Null))
        });
        if !refined {
            return Ok(value);
        }
        let spec = Val::map_from_iter([
            (
                Val::from("type"),
                Val::map_from_iter([
                    (Val::from("kind"), Val::from("named")),
                    (Val::from("type"), Val::from(enum_name)),
                ]),
            ),
            (Val::from("boundary"), Val::from("constructor")),
            (Val::from("declared-type"), Val::from(enum_name)),
        ]);
        self.execute_check_constraint(value, &spec, false)
    }

    /// Check a typed value against its type's constraints, at a boundary
    /// such as `update`. Values of unconstrained types pass unchanged.
    pub(crate) fn check_typed_value(&mut self, value: Val, boundary: &str) -> VmResult<Val> {
        // A plain JSON map with a `$type` key is no typed value.
        let Some(type_name) = Self::wrapper_type_name(&value) else {
            return Ok(value);
        };
        if !self.read_tag(type_name, |info| info.has_spec) {
            return Ok(value);
        }
        let type_name = type_name.to_string();
        let spec = Val::map_from_iter([
            (
                Val::from("type"),
                Val::map_from_iter([
                    (Val::from("kind"), Val::from("named")),
                    (Val::from("type"), Val::from(type_name.as_str())),
                ]),
            ),
            (Val::from("boundary"), Val::from(boundary)),
            (Val::from("declared-type"), Val::from(type_name.as_str())),
        ]);
        self.execute_check_constraint(value, &spec, false)
    }

    /// Whether `value` satisfies a constrained named type, for `is-type`
    /// and `match` arms. `None` when the type has no constraints, so the
    /// ordinary nominal check applies.
    pub(crate) fn satisfies_constrained_type(
        &mut self,
        value: &Val,
        qualified: &str,
    ) -> VmResult<Option<bool>> {
        // Structs and enums keep their nominal tags, which construction and
        // updates already checked; only refinements need the predicate.
        match self.spec_through_aliases(qualified) {
            None => return Ok(None),
            Some(spec) if matches!(get_str(&spec, "kind"), Some("struct" | "enum" | "variant")) => {
                return Ok(None);
            }
            Some(_) => {}
        }
        let spec = Val::map_from_iter([
            (
                Val::from("type"),
                Val::map_from_iter([
                    (Val::from("kind"), Val::from("named")),
                    (Val::from("type"), Val::from(qualified)),
                ]),
            ),
            (Val::from("boundary"), Val::from("is-type")),
        ]);
        match self.execute_check_constraint(value.clone(), &spec, true)? {
            Val::Bool(satisfied) => Ok(Some(satisfied)),
            _ => Ok(Some(false)),
        }
    }

    fn type_name_of(&self, value: &Val) -> String {
        self.get_val_type_name(value)
    }

    fn failure(&self, kind: FailureKind, value: &Val, path: &[Val]) -> Box<Failure> {
        Box::new(Failure {
            kind,
            constraint: String::new(),
            predicate: String::new(),
            location: Val::Null,
            path: path.to_vec(),
            value_type: self.type_name_of(value),
        })
    }

    /// Check `value` against a spec node. The outer `VmResult` carries VM
    /// errors; the inner result is the checked value or what failed.
    fn check_value(
        &mut self,
        value: Val,
        node: &Val,
        path: &mut Vec<Val>,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        // A recursive type (`Tree type "leaf" | Vec<Tree>`) follows the value
        // as deep as it goes: a value nested deeper than the stack allows
        // fails its check rather than overflowing the stack.
        if crate::lang::runtime::limits::vm_stack_exhausted() {
            return Ok(Err(self.failure(FailureKind::TooDeep, &value, path)));
        }
        match get_str(node, "kind").unwrap_or("any") {
            "base" => {
                let expected = get_str(node, "type").unwrap_or("Any");
                // An Err is no field's value, though it is a `Map`.
                if value.is_err() && is_tagged_node(node) {
                    return Ok(Err(self.base_mismatch(expected, &value, path)));
                }
                let held = self.read_through(&value);
                if expected == "Fn" {
                    let held = match (&held, self.newtype_inner(&value)) {
                        (Some(held), _) => held.clone(),
                        (None, Some(inner)) if is_tagged_node(node) => inner.clone(),
                        _ => value.clone(),
                    };
                    return Ok(if self.is_function_value(&held) {
                        Ok(held)
                    } else {
                        Err(self.base_mismatch("Fn", &value, path))
                    });
                }
                if let Some(held) = held {
                    return Ok(self
                        .check_base(held, expected, path)
                        .map_err(|_| self.base_mismatch(expected, &value, path)));
                }
                if self.has_unknown_tag(&value) && is_tagged_node(node) {
                    return Ok(self.check_tagged_base(value, expected, path));
                }
                Ok(self.check_base(value, expected, path))
            }
            "literal" => {
                let values = match get(node, "values") {
                    Some(Val::Vec(values)) => values.to_vec(),
                    _ => Vec::new(),
                };
                let held = self.read_through(&value);
                let candidate = held.as_ref().unwrap_or(&value);
                if values.iter().any(|v| v == candidate) {
                    return Ok(Ok(held.unwrap_or(value)));
                }
                let mut failure = self.failure(FailureKind::NotOneOf, &value, path);
                failure.constraint = get_str(node, "type").unwrap_or_default().to_string();
                failure.predicate = literal_text(&values);
                Ok(Err(failure))
            }
            "optional" => {
                if matches!(value, Val::Null) {
                    return Ok(Ok(value));
                }
                let inner = get(node, "inner").cloned().unwrap_or(Val::Null);
                self.check_value(value, &inner, path)
            }
            "union" => {
                let members = match get(node, "members") {
                    Some(Val::Vec(members)) => members.to_vec(),
                    _ => Vec::new(),
                };
                let mut failures = Vec::new();
                for member in &members {
                    match self.check_value(value.clone(), member, path)? {
                        Ok(checked) => return Ok(Ok(checked)),
                        Err(failure) => failures.push(failure),
                    }
                }
                // A value too deep to check fails as such, whichever
                // member reached the limit.
                if let Some(index) = failures
                    .iter()
                    .position(|f| matches!(f.kind, FailureKind::TooDeep))
                {
                    return Ok(Err(failures.swap_remove(index)));
                }
                // No member's base type matched: say what all of them accept.
                // A mismatch further in means the member's own base did.
                let expected: Vec<&str> = failures
                    .iter()
                    .filter_map(|f| match &f.kind {
                        FailureKind::BaseMismatch { expected } if f.path.len() == path.len() => {
                            Some(expected.as_str())
                        }
                        _ => None,
                    })
                    .collect();
                if expected.len() > 1 && expected.len() == failures.len() {
                    let expected = expected.join(" | ");
                    return Ok(Err(self.base_mismatch(&expected, &value, path)));
                }
                // Prefer the member whose base type matched: its predicate
                // says more than "expected another type".
                let index = failures
                    .iter()
                    .position(|f| {
                        !matches!(f.kind, FailureKind::BaseMismatch { .. })
                            || f.path.len() > path.len()
                    })
                    .unwrap_or(0);
                match failures.into_iter().nth(index) {
                    Some(failure) => Ok(Err(failure)),
                    None => Ok(Ok(value)),
                }
            }
            "vec" => {
                // A newtype over a Vec is the Vec it holds.
                if let Some(held @ Val::Vec(_)) = self.read_through(&value) {
                    return self.check_value(held, node, path);
                }
                // A tag no type here declares is read by its shape, and kept.
                if self.has_unknown_tag(&value)
                    && is_tagged_node(node)
                    && let Some(inner @ Val::Vec(_)) = self.newtype_inner(&value)
                {
                    let inner = inner.clone();
                    return Ok(self
                        .check_value(inner, node, path)?
                        .map(|checked| with_payload(&value, checked)));
                }
                let Val::Vec(items) = value else {
                    return Ok(Err(self.base_mismatch("Vec", &value, path)));
                };
                let elem = get(node, "elem").cloned().unwrap_or(Val::Null);
                let mut checked_items = Vec::with_capacity(items.len());
                for (index, item) in std::sync::Arc::unwrap_or_clone(items)
                    .into_iter()
                    .enumerate()
                {
                    path.push(Val::Int(index as i64));
                    let result = self.check_value(item, &elem, path)?;
                    path.pop();
                    match result {
                        Ok(checked) => checked_items.push(checked),
                        Err(failure) => return Ok(Err(failure)),
                    }
                }
                Ok(Ok(Val::vec(checked_items)))
            }
            "map" => {
                // A newtype over a Map is the Map it holds. A record's fields
                // are checked as any Map's entries are, and it keeps its tag.
                if let Some(held @ Val::Map(_)) = self.read_through(&value) {
                    return self.check_value(held, node, path);
                }
                let mut flat_tag = false;
                if Self::wrapper_type_name(&value).is_some() {
                    if !self.is_structural_map(&value) || self.newtype_value(&value).is_some() {
                        return Ok(Err(self.base_mismatch("Map", &value, path)));
                    }
                    // A record, or a Map under a tag no type here declares:
                    // its entries are checked, and it keeps its tag.
                    if let Val::Map(map) = &value
                        && crate::val::is_tagged_wrapper(map)
                    {
                        if let Some(inner @ Val::Map(_)) =
                            crate::val::str_entry(map, "$val").cloned()
                        {
                            return Ok(self
                                .check_value(inner, node, path)?
                                .map(|checked| with_payload(&value, checked)));
                        }
                        return Ok(Err(self.base_mismatch("Map", &value, path)));
                    }
                    // A flat native record (`{"$type": "::hot::time/Instant", ...}`):
                    // check its fields while preserving `$type`.
                    flat_tag = true;
                }
                let Val::Map(entries) = value else {
                    return Ok(Err(self.base_mismatch("Map", &value, path)));
                };
                let elem = get(node, "elem").cloned().unwrap_or(Val::Null);
                let key_spec = get(node, "key").cloned();
                let mut checked_entries =
                    ValIndexMap::with_capacity_and_hasher(entries.len(), Default::default());
                for (key, item) in std::sync::Arc::unwrap_or_clone(entries).into_iter() {
                    if flat_tag && matches!(&key, Val::Str(s) if &**s == "$type") {
                        checked_entries.insert(key, item);
                        continue;
                    }
                    path.push(key.clone());
                    let failure =
                        match self.check_map_entry(key, item, key_spec.as_ref(), &elem, path)? {
                            Ok((key, item)) => match checked_entries.entry(key) {
                                indexmap::map::Entry::Vacant(slot) => {
                                    slot.insert(item);
                                    None
                                }
                                indexmap::map::Entry::Occupied(slot) => Some(self.base_mismatch(
                                    "distinct map keys after conversion",
                                    slot.key(),
                                    path,
                                )),
                            },
                            Err(failure) => Some(failure),
                        };
                    path.pop();
                    if let Some(failure) = failure {
                        return Ok(Err(failure));
                    }
                }
                Ok(Ok(Val::map(checked_entries)))
            }
            "struct" => self.check_struct(value, node, path),
            "variant" => self.check_variant(value, node, path, true),
            "enum" => {
                // A value of another type is none of this enum's. One an
                // open enum takes as it is (a plain Map) keeps its `where`.
                if let Some(enum_name) = get_str(node, "type").map(str::to_string)
                    && !self.value_is_of_type(&value, &enum_name)?
                {
                    return match (
                        self.check_nominal(value, node, path)?,
                        get(node, "invariant"),
                    ) {
                        (Ok(value), Some(invariant)) if !matches!(invariant, Val::Null) => {
                            let invariant = invariant.clone();
                            self.check_value(value, &invariant, path)
                        }
                        (checked, _) => Ok(checked),
                    };
                }
                // A variant with a constrained payload checks it first.
                let variant_spec = match &value {
                    Val::Map(entries) => crate::val::hot_tag(entries)
                        .and_then(|name| self.named_constraint_spec(name))
                        .filter(|spec| get_str(spec, "kind") == Some("variant")),
                    _ => None,
                };
                let value = match variant_spec {
                    Some(spec) => match self.check_variant(value, &spec, path, false)? {
                        Ok(checked) => checked,
                        Err(failure) => return Ok(Err(failure)),
                    },
                    None => value,
                };
                match get(node, "invariant") {
                    Some(invariant) if !matches!(invariant, Val::Null) => {
                        let invariant = invariant.clone();
                        self.check_value(value, &invariant, path)
                    }
                    _ => Ok(Ok(value)),
                }
            }
            "named" => {
                let name = get_str(node, "type").unwrap_or_default().to_string();
                // `hot check` rejects these; a check that ran one would
                // recurse until the stack overflowed.
                if let Some(cycle) = self.constraint_specs().cycles.get(&name) {
                    let cycle: Vec<&str> = cycle.iter().map(|name| short_name(name)).collect();
                    return Err(VmError::runtime(format!(
                        "Type `{}` is defined in terms of itself ({}), so no value can be checked against it",
                        short_name(&name),
                        cycle.join(" -> ")
                    )));
                }
                match self.named_constraint_spec(&name) {
                    Some(spec) => self.check_value(value, &spec, path),
                    None => Ok(Ok(value)),
                }
            }
            "refine" => self.check_refinement(value, node, path),
            "nominal" => self.check_nominal(value, node, path),
            _ => Ok(Ok(value)),
        }
    }

    /// A declared type named in a spec: a value of it (see
    /// `value_is_of_type`). Outside a test, a variant that holds the record
    /// reads as it; a plain Map is taken for a record or an open enum, as
    /// gradual typing reads it; and `base` (a refinement over a newtype,
    /// whose values may be plain) takes an untagged value of the newtype's
    /// base.
    fn check_nominal(
        &mut self,
        value: Val,
        node: &Val,
        path: &mut Vec<Val>,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        let name = get_str(node, "type").unwrap_or_default().to_string();
        if self.value_is_of_type(&value, &name)? {
            return Ok(Ok(value));
        }
        if !self.exact_check
            && Self::wrapper_type_name(&value)
                .is_some_and(|tag| self.program.variant_holds_struct(tag, &name))
        {
            return Ok(Ok(value));
        }
        let untagged = match &value {
            Val::Map(map) => crate::val::hot_tag(map).is_none(),
            _ => true,
        };
        if untagged && !self.exact_check && matches!(value, Val::Map(_)) {
            let open = self
                .program
                .type_meta
                .get(&name)
                .is_some_and(|meta| meta.open);
            if matches!(
                self.program.resolved_type_kind(&name),
                Some(TypeKind::Struct { .. })
            ) || (open
                && matches!(
                    self.program.resolved_type_kind(&name),
                    Some(TypeKind::Enum { .. })
                ))
            {
                return Ok(Ok(value));
            }
        }
        if untagged && let Some(base) = get(node, "base").filter(|b| !matches!(b, Val::Null)) {
            let base = base.clone();
            return self.check_value(value, &base, path);
        }
        Ok(Err(self.base_mismatch(short_name(&name), &value, path)))
    }

    /// Check one entry of a map, whose key the caller has put on `path`.
    fn check_map_entry(
        &mut self,
        key: Val,
        item: Val,
        key_spec: Option<&Val>,
        elem: &Val,
        path: &mut Vec<Val>,
    ) -> VmResult<Result<(Val, Val), Box<Failure>>> {
        let key = match key_spec {
            Some(spec) => match self.check_map_key(key, spec, path)? {
                Ok(key) => key,
                Err(failure) => return Ok(Err(failure)),
            },
            None => key,
        };
        Ok(self.check_value(item, elem, path)?.map(|item| (key, item)))
    }

    /// Check a map key. JSON object keys are all strings, so a key that spells
    /// a JSON number also passes as that number: `"1"` at `Map<Int, V>`.
    fn check_map_key(
        &mut self,
        key: Val,
        spec: &Val,
        path: &mut Vec<Val>,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        let result = self.check_value(key.clone(), spec, path)?;
        if result.is_err()
            && let Val::Str(text) = &key
            && let Some(number) = crate::val::json_number_key(text)
        {
            return Ok(self.check_value(number, spec, path)?.or(result));
        }
        Ok(result)
    }

    fn base_mismatch(&self, expected: &str, value: &Val, path: &[Val]) -> Box<Failure> {
        self.failure(
            FailureKind::BaseMismatch {
                expected: expected.to_string(),
            },
            value,
            path,
        )
    }

    /// A strict base-type check. The only conversions are exact numeric
    /// ones: an `Int` becomes a `Dec`, and an integral `Dec` an `Int`.
    fn check_base(&self, value: Val, expected: &str, path: &[Val]) -> Result<Val, Box<Failure>> {
        let matches = match (expected, &value) {
            ("Any", _) => true,
            ("Int", Val::Int(_))
            | ("Dec", Val::Dec(_))
            | ("Str", Val::Str(_))
            | ("Bool", Val::Bool(_))
            | ("Null", Val::Null)
            | ("Vec", Val::Vec(_))
            | ("Bytes", Val::Bytes(_))
            | ("Byte", Val::Byte(_)) => true,
            ("Map", Val::Map(_)) => self.is_structural_map(&value),
            ("Int", Val::Dec(d)) if !self.exact_check => {
                if d.floor() == *d
                    && let Ok(n) = d.to_i64()
                {
                    return Ok(Val::Int(n));
                }
                false
            }
            ("Dec", Val::Int(n)) if !self.exact_check => return Ok(Val::Dec(D256::from(*n))),
            _ => false,
        };
        if matches {
            Ok(value)
        } else {
            Err(self.base_mismatch(expected, &value, path))
        }
    }

    /// `check_base` for a field or payload given a value whose tag no type
    /// here declares: it is read by its shape, and keeps its tag. An Err is
    /// no field's value, though it is a `Map`.
    fn check_tagged_base(
        &self,
        value: Val,
        expected: &str,
        path: &[Val],
    ) -> Result<Val, Box<Failure>> {
        if value.is_err() {
            return Err(self.base_mismatch(expected, &value, path));
        }
        if self
            .newtype_inner(&value)
            .is_some_and(|inner| self.check_base(inner.clone(), expected, path).is_ok())
        {
            return Ok(value);
        }
        self.check_base(value, expected, path)
    }

    fn check_struct(
        &mut self,
        value: Val,
        node: &Val,
        path: &mut Vec<Val>,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        let type_name = get_str(node, "type").unwrap_or("Map").to_string();
        if !matches!(value, Val::Map(_)) {
            return Ok(Err(self.base_mismatch(
                short_name(&type_name),
                &value,
                path,
            )));
        }
        // A record of another type, a variant or a newtype is no record
        // of this one; record data a parameter builds one from is, and so
        // is a variant that holds this record, which reads as it and keeps
        // its tag. A test (`is-type`) wants the record itself.
        let fits = match Self::wrapper_type_name(&value) {
            Some(tag) => {
                (!self.exact_check && self.program.variant_holds_struct(tag, &type_name))
                    || self.value_is_of_type(&value, &type_name)?
            }
            None => !self.exact_check,
        };
        if !fits {
            return Ok(Err(self.base_mismatch(
                short_name(&type_name),
                &value,
                path,
            )));
        }
        let mut current = value;
        if let Some(Val::Map(field_specs)) = get(node, "fields").cloned() {
            for (field, field_spec) in field_specs.iter() {
                let field_value = match crate::val::as_fields(&current) {
                    Val::Map(fields) => fields.get(field).cloned().unwrap_or(Val::Null),
                    _ => Val::Null,
                };
                path.push(field.clone());
                let mut result = self.check_value(field_value.clone(), field_spec, path)?;
                // A field that doesn't hold a Result takes an Ok by its value,
                // as a parameter does.
                if result.is_err() && field_value.is_ok() {
                    let held = self.unwrap_result_if_ok(&field_value)?;
                    result = self.check_value(held, field_spec, path)?;
                }
                path.pop();
                match result {
                    Ok(checked) => {
                        if checked != field_value {
                            current = with_field(&current, field.clone(), checked);
                        }
                    }
                    Err(failure) => return Ok(Err(failure)),
                }
            }
        }
        match get(node, "invariant") {
            Some(invariant) if !matches!(invariant, Val::Null) => {
                let invariant = invariant.clone();
                self.check_value(current, &invariant, path)
            }
            _ => Ok(Ok(current)),
        }
    }

    /// Check an enum variant: its payload against the payload's spec, then,
    /// when `with_enum`, the whole value against its enum's.
    fn check_variant(
        &mut self,
        value: Val,
        node: &Val,
        path: &mut Vec<Val>,
        with_enum: bool,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        let mut current = value;
        let payload_spec = get(node, "payload")
            .filter(|spec| !matches!(spec, Val::Null))
            .cloned();
        let payload = match &current {
            Val::Map(entries) => crate::val::str_entry(entries, "$val").cloned(),
            _ => None,
        };
        if let (Some(spec), Some(payload)) = (payload_spec, payload) {
            match self.check_value(payload.clone(), &spec, path)? {
                Ok(checked) => {
                    if checked != payload {
                        current = with_payload(&current, checked);
                    }
                }
                Err(failure) => return Ok(Err(failure)),
            }
        }
        match get(node, "enum") {
            Some(enum_spec) if with_enum && !matches!(enum_spec, Val::Null) => {
                let enum_spec = enum_spec.clone();
                self.check_value(current, &enum_spec, path)
            }
            _ => Ok(Ok(current)),
        }
    }

    fn check_refinement(
        &mut self,
        value: Val,
        node: &Val,
        path: &mut Vec<Val>,
    ) -> VmResult<Result<Val, Box<Failure>>> {
        let constraint = get_str(node, "constraint")
            .unwrap_or("<inline>")
            .to_string();
        let predicate_source = get_str(node, "source").unwrap_or_default().to_string();
        let location = get(node, "location").cloned().unwrap_or(Val::Null);
        let base = get(node, "base").cloned().unwrap_or(Val::Null);
        let checked = match self.check_value(value, &base, path)? {
            Ok(checked) => checked,
            Err(mut failure) => {
                if failure.constraint.is_empty() {
                    failure.constraint = constraint;
                    failure.predicate = predicate_source;
                    failure.location = location;
                }
                return Ok(Err(failure));
            }
        };
        // Canonical shapes are checked here without calling the predicate.
        if let Some(fast) = get(node, "fast")
            && let Some(passed) = fast_check(&checked, fast)
        {
            if passed {
                return Ok(Ok(checked));
            }
            let mut failure = self.failure(FailureKind::Violation, &checked, path);
            failure.constraint = constraint;
            failure.predicate = predicate_source;
            failure.location = location;
            return Ok(Err(failure));
        }
        let predicate = get_str(node, "pred").unwrap_or_default().to_string();
        let kind = match self.run_predicate(&predicate, &checked) {
            PredicateOutcome::Pass => return Ok(Ok(checked)),
            PredicateOutcome::Fail => FailureKind::Violation,
            PredicateOutcome::NotBool(type_name) => {
                let shown = crate::lang::compiler::local_names::strip_local_owner(&type_name);
                FailureKind::Evaluation {
                    cause: Val::from(format!(
                        "the predicate returned {}, not a Bool",
                        with_article(&shown)
                    )),
                }
            }
            PredicateOutcome::Err(cause) => FailureKind::Evaluation { cause },
            PredicateOutcome::Halted(message) => FailureKind::Evaluation {
                cause: Val::from(message),
            },
            PredicateOutcome::Native(name) => FailureKind::Evaluation {
                cause: Val::from(format!(
                    "the predicate calls `{name}`, which isn't allowed in a `where` predicate"
                )),
            },
            PredicateOutcome::Budget(budget, limit) => FailureKind::Budget { budget, limit },
        };
        let mut failure = self.failure(kind, &checked, path);
        failure.constraint = constraint;
        failure.predicate = predicate_source;
        failure.location = location;
        Ok(Err(failure))
    }

    /// Run a predicate function on a candidate, with the JIT off, natives
    /// restricted to pure ones, and a budget. A halt inside the predicate
    /// (`fail()`, a runtime error) is contained and reported as its outcome.
    fn run_predicate(&mut self, predicate: &str, candidate: &Val) -> PredicateOutcome {
        let outermost = self.constraint.is_none();
        if outermost {
            self.constraint = Some(ConstraintGuard::new(self.user_function_depth));
        }
        let failed_before = self.has_failed();
        let cancelled_before = self.has_cancelled();
        let result =
            crate::lang::hot::coll::call_function_with_vm(self, &Val::from(predicate), candidate);
        let stopped = self.constraint.as_ref().and_then(|g| g.stopped.clone());
        if outermost {
            self.constraint = None;
        }
        let halted =
            (!failed_before && self.has_failed()) || (!cancelled_before && self.has_cancelled());
        let halt_message = if halted {
            self.get_failure().map(|f| f.msg)
        } else {
            None
        };
        if halted {
            self.reset_failure_state();
            self.reset_cancellation_state();
        }
        if let Some(stop) = stopped {
            return match stop {
                GuardStop::Fuel => PredicateOutcome::Budget("instructions", PREDICATE_FUEL as i64),
                GuardStop::Depth => PredicateOutcome::Budget("depth", PREDICATE_DEPTH as i64),
                GuardStop::Native(name) => PredicateOutcome::Native(name),
            };
        }
        match result {
            Ok(Val::Bool(true)) => PredicateOutcome::Pass,
            Ok(Val::Bool(false)) => PredicateOutcome::Fail,
            Ok(value) if value.is_err() => {
                PredicateOutcome::Err(value.unwrap_err().cloned().unwrap_or(Val::Null))
            }
            Ok(value) => PredicateOutcome::NotBool(self.type_name_of(&value)),
            Err(message) => PredicateOutcome::Halted(halt_message.unwrap_or(message)),
        }
    }

    /// The `Result.Err` holding a `ConstraintError` for a failed check.
    fn constraint_error(&self, failure: &Failure, boundary: &Boundary) -> Val {
        let subject = boundary.subject();
        let at = if failure.path.is_empty() {
            String::new()
        } else {
            format!(" at `{}`", path_text(&failure.path))
        };
        let constraint = if failure.constraint.is_empty() {
            boundary
                .declared_type
                .clone()
                .unwrap_or_else(|| "<inline>".to_string())
        } else {
            failure.constraint.clone()
        };
        // A type's own constructor or update names the type already.
        let names_subject = matches!(boundary.kind.as_str(), "constructor" | "update")
            && boundary.declared_type.as_deref() == Some(constraint.as_str());
        let what = if constraint == "<inline>" || constraint.contains("$Where-") || names_subject {
            format!("`{}`", failure.predicate)
        } else if failure.predicate.is_empty() {
            format!("`{}`", short_name(&constraint))
        } else {
            format!("`{}` ({})", short_name(&constraint), failure.predicate)
        };
        let (variant, message, extra) = match &failure.kind {
            FailureKind::Violation => ("Violation", format!("{subject}{at} failed {what}"), vec![]),
            FailureKind::BaseMismatch { expected } => (
                "Violation",
                format!(
                    "{subject}{at} expected {expected}, got {}",
                    failure.value_type
                ),
                vec![],
            ),
            FailureKind::Ambiguous { expected, among } => (
                "Violation",
                format!(
                    "{subject}{at} expected {expected}, got a {} that fits more than one {among}",
                    failure.value_type
                ),
                vec![],
            ),
            FailureKind::Missing { fields } => (
                "Violation",
                format!(
                    "{subject}{at} is missing required field(s): {}",
                    fields.join(", ")
                ),
                vec![],
            ),
            FailureKind::Refused { cause } => (
                "Violation",
                format!("{subject}{at}: {}", error_text(cause)),
                vec![("cause", cause.clone())],
            ),
            FailureKind::NotOneOf => (
                "Violation",
                format!("{subject}{at} must be one of {}", failure.predicate),
                vec![],
            ),
            FailureKind::Evaluation { cause } => {
                let cause_text = match cause {
                    Val::Str(s) => s.to_string(),
                    other => {
                        let ty = self.type_name_of(other);
                        let shown = crate::lang::compiler::local_names::strip_local_owner(&ty);
                        format!("the predicate returned an error ({shown})")
                    }
                };
                (
                    "EvaluationFailed",
                    format!("{subject}{at}: could not check {what}: {cause_text}"),
                    vec![("cause", cause.clone())],
                )
            }
            FailureKind::Budget { budget, limit } => (
                "BudgetExceeded",
                format!(
                    "{subject}{at}: {what} ran out of its {} budget",
                    if *budget == "depth" {
                        "call-depth"
                    } else {
                        "instruction"
                    }
                ),
                vec![("budget", Val::from(*budget)), ("limit", Val::Int(*limit))],
            ),
            FailureKind::TooDeep => (
                "BudgetExceeded",
                format!("{subject}{at} is nested too deeply to check"),
                vec![
                    ("budget", Val::from("nesting")),
                    ("limit", Val::Int(failure.path.len() as i64)),
                ],
            ),
        };
        // The message names a function or type declared in a body as it
        // is written; the fields keep the name it has.
        let mut message = message;
        let expected = match &failure.kind {
            FailureKind::BaseMismatch { expected } | FailureKind::Ambiguous { expected, .. } => {
                expected.as_str()
            }
            _ => "",
        };
        crate::lang::compiler::local_names::show_written(
            &mut message,
            &[
                constraint.as_str(),
                expected,
                failure.value_type.as_str(),
                boundary.declared_type.as_deref().unwrap_or(""),
                boundary.function.as_deref().unwrap_or(""),
            ],
        );
        let optional = |value: &Option<String>| value.clone().map(Val::from).unwrap_or(Val::Null);
        let constraint_name =
            if constraint.starts_with("$Where-") || constraint.contains("/$Where-") {
                "<inline>".to_string()
            } else {
                constraint
            };
        let mut fields = vec![
            ("message", Val::from(message)),
            ("constraint", Val::from(constraint_name)),
            ("predicate", Val::from(failure.predicate.clone())),
            ("boundary", Val::from(boundary.kind.clone())),
            ("path", Val::vec(failure.path.clone())),
            ("declared-type", optional(&boundary.declared_type)),
            ("function", optional(&boundary.function)),
            ("parameter", optional(&boundary.parameter)),
            ("location", failure.location.clone()),
            ("value-type", Val::from(failure.value_type.clone())),
        ];
        fields.extend(extra);
        let payload = Val::map_from_iter(fields.into_iter().map(|(k, v)| (Val::from(k), v)));
        Val::err(Val::map_from_iter([
            (
                Val::from("$type"),
                Val::from(format!("::hot::type/ConstraintError.{variant}")),
            ),
            (Val::from("$val"), payload),
        ]))
    }
}

/// The value a literal type annotation (`"red"`, `5`, `true`, `null`)
/// stands for; `None` for any other annotation.
fn literal_annotation(annotation: &str) -> Option<Val> {
    match annotation {
        "true" => return Some(Val::Bool(true)),
        "false" => return Some(Val::Bool(false)),
        "null" => return Some(Val::Null),
        _ => {}
    }
    if annotation.starts_with('"') {
        return crate::lang::ast::str_literal_text(annotation).map(|text| Val::from(&*text));
    }
    let first = annotation.chars().next()?;
    if !(first.is_ascii_digit() || first == '-') {
        return None;
    }
    if let Ok(n) = annotation.parse::<i64>() {
        return Some(Val::Int(n));
    }
    annotation.parse::<D256>().ok().map(Val::Dec)
}

/// Whether `value` is a var-imported function or type, a `FunctionAlias`.
fn is_function_alias(value: &Val) -> bool {
    matches!(value, Val::Map(map)
        if crate::val::tagged_type_name(map) == Some("::hot::type/FunctionAlias"))
}

/// Check a value against a predicate's fast form (see
/// `constraint_specs::fast_form`). `None` when the value doesn't fit the
/// shapes, so the predicate itself must decide.
fn fast_check(value: &Val, fast: &Val) -> Option<bool> {
    let Val::Map(keywords) = fast else {
        return None;
    };
    let number = |v: &Val| match v {
        Val::Int(n) => Some(D256::from(*n)),
        Val::Dec(d) => Some(*d),
        _ => None,
    };
    // Hot's `length`: characters of a Str, entries of a Vec or Map.
    // A refined newtype's value is still tagged here: `length` counts what
    // it holds (`ShortName(Name("abc"))` is 3 long), not the wrapper's keys.
    let length = |v: &Val| match crate::val::as_collection(v)? {
        Val::Str(s) => Some(s.chars().count() as i64),
        Val::Vec(items) => Some(items.len() as i64),
        Val::Map(entries) => Some(entries.len() as i64),
        _ => None,
    };
    let int = |v: &Val| match v {
        Val::Int(n) => Some(*n),
        _ => None,
    };
    let mut passed = true;
    for (keyword, bound) in keywords.iter() {
        let Val::Str(keyword) = keyword else {
            return None;
        };
        let ok = match keyword.as_ref() {
            "minimum" => number(value)? >= number(bound)?,
            "maximum" => number(value)? <= number(bound)?,
            "exclusiveMinimum" => number(value)? > number(bound)?,
            "exclusiveMaximum" => number(value)? < number(bound)?,
            "$minLength" => length(value)? >= int(bound)?,
            "$maxLength" => length(value)? <= int(bound)?,
            // Only same-typed values decide here; `eq` and `in` may treat
            // other pairs (such as `5` and `5.0`) as equal.
            "enum" => match bound {
                Val::Vec(values) if values.contains(value) => true,
                Val::Vec(values)
                    if values
                        .iter()
                        .all(|v| std::mem::discriminant(v) == std::mem::discriminant(value)) =>
                {
                    false
                }
                _ => return None,
            },
            "const" if std::mem::discriminant(value) == std::mem::discriminant(bound) => {
                value == bound
            }
            "const" => return None,
            // `::hot::regex/is-match` itself, with its pattern cache and
            // limits. Its errors, such as a value that isn't a Str, are the
            // predicate's to report.
            "pattern" => match crate::lang::hot::regex::is_match(&[value.clone(), bound.clone()]) {
                crate::lang::hot::r#type::HotResult::Ok(Val::Bool(matched)) => matched,
                _ => return None,
            },
            _ => return None,
        };
        passed &= ok;
    }
    Some(passed)
}

/// `an Int`, `a Str`.
fn with_article(type_name: &str) -> String {
    let article = if type_name.starts_with(['A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {type_name}")
}

/// `value` with one field replaced, keeping a typed value's tag.
/// `original`, a tagged value, holding `payload` as its `$val`.
fn with_payload(original: &Val, payload: Val) -> Val {
    match original {
        Val::Map(map) => {
            let mut map = map.as_ref().clone().into_inner();
            map.insert(Val::from("$val"), payload);
            Val::map(map)
        }
        _ => payload,
    }
}

fn with_field(value: &Val, field: Val, field_value: Val) -> Val {
    let mut fields = match crate::val::as_fields(value) {
        Val::Map(fields) => fields.as_ref().clone().into_inner(),
        _ => ValIndexMap::default(),
    };
    fields.insert(field, field_value);
    crate::val::with_type_of(value, Val::map(fields))
}

/// Whether a typed value is anywhere inside `value`, read without copying
/// anything, so a walk of plain data costs no more than the read. A value
/// deeper than this looks is taken to hold one, for the full check to
/// answer.
fn holds_tagged_value(value: &Val, depth: usize) -> bool {
    if depth > 256 {
        return true;
    }
    match value {
        // A typed value is a tagged wrapper or a flat native record (`hot_tag`).
        Val::Map(map) => {
            crate::val::hot_tag(map).is_some()
                || map.values().any(|nested| {
                    matches!(nested, Val::Map(_) | Val::Vec(_))
                        && holds_tagged_value(nested, depth + 1)
                })
        }
        Val::Vec(items) => items.iter().any(|nested| {
            matches!(nested, Val::Map(_) | Val::Vec(_)) && holds_tagged_value(nested, depth + 1)
        }),
        _ => false,
    }
}

/// Whether a check gave back the value it was given: the same collection,
/// which a check that converted nothing returns, is that without a walk.
fn unchanged(checked: &Val, given: &Val) -> bool {
    match (checked, given) {
        (Val::Map(a), Val::Map(b)) if std::sync::Arc::ptr_eq(a, b) => true,
        (Val::Vec(a), Val::Vec(b)) if std::sync::Arc::ptr_eq(a, b) => true,
        _ => checked == given,
    }
}

/// `value` with `item` at `key`, where `path_step` reads it: a field of a
/// Map or a record, or an item of a Vec, a Vec newtype's included.
fn with_step(value: &Val, key: &Val, item: Val) -> Val {
    match value {
        Val::Vec(items) => with_vec_item(items, key, item).unwrap_or_else(|| value.clone()),
        Val::Map(entries) => match crate::val::tagged_wrapper_parts(entries) {
            Some((_, Some(Val::Vec(items)))) => match with_vec_item(items, key, item) {
                Some(items) => with_payload(value, items),
                None => value.clone(),
            },
            _ => with_field(value, key.clone(), item),
        },
        _ => value.clone(),
    }
}

fn with_vec_item(items: &[Val], key: &Val, item: Val) -> Option<Val> {
    let index = match key {
        Val::Int(index) => usize::try_from(*index).ok()?,
        _ => return None,
    };
    let mut items = items.to_vec();
    *items.get_mut(index)? = item;
    Some(Val::vec(items))
}

/// The value at `key` inside `value`, looking through a typed value's tag.
fn path_step(value: &Val, key: &Val) -> Option<Val> {
    match value {
        Val::Map(entries) => {
            let fields = match crate::val::tagged_wrapper_parts(entries) {
                Some((_, Some(payload))) => payload,
                _ => value,
            };
            match fields {
                Val::Map(fields) => crate::val::map_entry(fields, key).cloned(),
                Val::Vec(items) => vec_item(items, key),
                _ => None,
            }
        }
        Val::Vec(items) => vec_item(items, key),
        _ => None,
    }
}

fn vec_item(items: &[Val], key: &Val) -> Option<Val> {
    match key {
        Val::Int(index) => usize::try_from(*index)
            .ok()
            .and_then(|index| items.get(index).cloned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_patterns_use_regex_is_match() {
        let fast = |pattern: &str| Val::map_from_iter([(Val::from("pattern"), Val::from(pattern))]);
        assert_eq!(
            fast_check(&Val::from("AB-12"), &fast("^[A-Z]{2}-")),
            Some(true)
        );
        assert_eq!(
            fast_check(&Val::from("ab-12"), &fast("^[A-Z]{2}-")),
            Some(false)
        );
        // What `is-match` itself rejects goes to the predicate.
        assert_eq!(fast_check(&Val::Int(5), &fast("^[A-Z]")), None);
        assert_eq!(fast_check(&Val::from("A"), &fast("(")), None);
    }

    fn spec(kind: &str, entries: Vec<(&str, Val)>) -> Val {
        Val::map_from_iter(
            std::iter::once((Val::from("kind"), Val::from(kind)))
                .chain(entries.into_iter().map(|(k, v)| (Val::from(k), v))),
        )
    }

    fn named(name: &str) -> Val {
        spec("named", vec![("type", Val::from(name))])
    }

    fn literal(value: &str) -> Val {
        spec(
            "literal",
            vec![("values", Val::vec(vec![Val::from(value)]))],
        )
    }

    /// A VM whose program declares the given named specs.
    fn vm_with_specs(specs: Vec<(&str, Val)>) -> VirtualMachine {
        let mut program = crate::lang::bytecode::BytecodeProgram::new();
        for (name, spec) in specs {
            let id = program.add_constant(crate::lang::bytecode::Constant::Val(spec));
            program.constraint_types.push((name.to_string(), id));
        }
        VirtualMachine::new(
            std::sync::Arc::new(program),
            None,
            std::sync::Arc::new(indexmap::IndexMap::new()),
            std::sync::Arc::new(indexmap::IndexMap::new()),
            std::sync::Arc::new(indexmap::IndexMap::new()),
            std::sync::Arc::new(crate::lang::compiler::core_registry::CoreVariableRegistry::new()),
            None,
        )
    }

    fn boundary(name: &str) -> Val {
        Val::map_from_iter([
            (Val::from("type"), named(name)),
            (Val::from("boundary"), Val::from("parameter")),
        ])
    }

    // `A type B | "x"` with `B type A`, and `T type T where …`: a check
    // used to recurse until the process overflowed its stack. It is now a
    // runtime error, whatever the value.
    #[test]
    fn a_type_defined_in_terms_of_itself_is_an_error_not_a_stack_overflow() {
        let refine_self = spec(
            "refine",
            vec![
                ("base", named("::t/T")),
                ("pred", Val::from("::t/$where-t")),
            ],
        );
        let mut vm = vm_with_specs(vec![
            (
                "::t/A",
                spec(
                    "union",
                    vec![("members", Val::vec(vec![named("::t/B"), literal("x")]))],
                ),
            ),
            ("::t/B", named("::t/A")),
            ("::t/T", refine_self),
            (
                "::t/Self",
                spec(
                    "union",
                    vec![("members", Val::vec(vec![literal("x"), named("::t/Self")]))],
                ),
            ),
        ]);
        for (name, cycle) in [
            ("::t/A", "A -> B -> A"),
            ("::t/B", "B -> A -> B"),
            ("::t/T", "T -> T"),
            ("::t/Self", "Self -> Self"),
        ] {
            for test in [false, true] {
                let error = vm
                    .execute_check_constraint(Val::from("y"), &boundary(name), test)
                    .expect_err("checking a cyclic type is an error");
                assert!(
                    error.to_string().contains(&format!("({cycle})")),
                    "{name}: {error}"
                );
            }
        }
    }

    // Recursion through a part of the value (a field, an element) ends with
    // the value, so it is no cycle.
    #[test]
    fn recursion_through_a_field_or_element_is_not_a_cycle() {
        let node = spec(
            "struct",
            vec![
                ("type", Val::from("::t/Node")),
                (
                    "fields",
                    Val::map_from_iter([(
                        Val::from("next"),
                        spec("optional", vec![("inner", named("::t/Node"))]),
                    )]),
                ),
                ("invariant", Val::Null),
            ],
        );
        let json = spec(
            "union",
            vec![(
                "members",
                Val::vec(vec![
                    literal("leaf"),
                    spec("vec", vec![("elem", named("::t/Json"))]),
                ]),
            )],
        );
        let mut vm = vm_with_specs(vec![("::t/Node", node), ("::t/Json", json)]);
        assert!(vm.constraint_specs().cycles.is_empty());

        let leaf = Val::map_from_iter([(Val::from("next"), Val::Null)]);
        let list = Val::map_from_iter([(Val::from("next"), leaf)]);
        let checked = vm
            .execute_check_constraint(list.clone(), &boundary("::t/Node"), false)
            .expect("a recursive record checks");
        assert_eq!(checked, list);

        let nested = Val::vec(vec![Val::from("leaf"), Val::vec(vec![Val::from("leaf")])]);
        let checked = vm
            .execute_check_constraint(nested.clone(), &boundary("::t/Json"), true)
            .expect("a recursive collection checks");
        assert_eq!(checked, Val::Bool(true));
    }

    fn tagged(type_name: &str, payload: Option<Val>) -> Val {
        let mut entries = vec![(Val::from("$type"), Val::from(type_name))];
        if let Some(payload) = payload {
            entries.push((Val::from("$val"), payload));
        }
        Val::map_from_iter(entries)
    }

    fn meta(kind: crate::lang::bytecode::TypeKind) -> crate::lang::bytecode::TypeMeta {
        crate::lang::bytecode::TypeMeta {
            kind,
            refined: false,
            open: false,
        }
    }

    /// A VM whose program declares the given specs and type kinds.
    fn vm_with_types(
        specs: Vec<(&str, Val)>,
        types: Vec<(&str, crate::lang::bytecode::TypeKind)>,
    ) -> VirtualMachine {
        let mut vm = vm_with_specs(specs);
        let mut program = (*vm.program).clone();
        for (name, kind) in types {
            program.type_meta.insert(name.to_string(), meta(kind));
        }
        vm.program = std::sync::Arc::new(program);
        vm
    }

    fn passes(vm: &mut VirtualMachine, value: Val, type_spec: Val) -> bool {
        let spec = Val::map_from_iter([
            (Val::from("type"), type_spec),
            (Val::from("boundary"), Val::from("parameter")),
        ]);
        vm.execute_check_constraint(value, &spec, true)
            .expect("the check runs")
            == Val::Bool(true)
    }

    /// What a check that converts (a parameter's, a field's) gives `value`.
    fn checked(vm: &mut VirtualMachine, value: Val, type_spec: Val) -> Val {
        let spec = Val::map_from_iter([
            (Val::from("type"), type_spec),
            (Val::from("boundary"), Val::from("parameter")),
        ]);
        vm.execute_check_constraint(value, &spec, false)
            .expect("the check runs")
    }

    fn base(type_name: &str, tagged: bool) -> Val {
        spec(
            "base",
            vec![
                ("type", Val::from(type_name)),
                ("tagged", Val::Bool(tagged)),
            ],
        )
    }

    fn rule_types() -> Vec<(&'static str, crate::lang::bytecode::TypeKind)> {
        use crate::lang::bytecode::TypeKind;
        vec![
            ("::t/Rec", TypeKind::Struct { info: None }),
            (
                "::t/Meters",
                TypeKind::Newtype {
                    base: "Int".to_string(),
                },
            ),
            (
                "::t/Tags",
                TypeKind::Newtype {
                    base: "Vec<Str>".to_string(),
                },
            ),
            (
                "::t/E",
                TypeKind::Enum {
                    variants: vec!["A".to_string(), "U".to_string()],
                },
            ),
            (
                "::t/E.A",
                TypeKind::Variant {
                    enum_name: "::t/E".to_string(),
                    payload: Some("Int".to_string()),
                },
            ),
            (
                "::t/E.U",
                TypeKind::Variant {
                    enum_name: "::t/E".to_string(),
                    payload: None,
                },
            ),
        ]
    }

    // R-A1: only a type declared over a built-in passes as one, as the value
    // it holds; a variant carrying the same value doesn't. A test (`is-type`)
    // reads neither through.
    #[test]
    fn a_variant_never_passes_a_built_in_check() {
        let mut vm = vm_with_types(Vec::new(), rule_types());
        let meters = tagged("::t/Meters", Some(Val::Int(5)));
        let variant = tagged("::t/E.A", Some(Val::Int(5)));
        assert_eq!(
            checked(&mut vm, meters.clone(), base("Int", true)),
            Val::Int(5)
        );
        assert!(checked(&mut vm, variant.clone(), base("Int", true)).is_err());
        assert!(!passes(&mut vm, meters.clone(), base("Int", true)));
        assert!(!passes(&mut vm, variant.clone(), base("Int", true)));
        assert_eq!(vm.newtype_inner(&meters), Some(&Val::Int(5)));
        assert_eq!(vm.newtype_inner(&variant), None);
    }

    // R-A2, R-C3, R-C7: one `Map` rule. Untagged maps and records are Maps;
    // variants, unit variants and newtypes over anything but a Map aren't.
    #[test]
    fn map_takes_untagged_maps_and_records_only() {
        let mut vm = vm_with_types(Vec::new(), rule_types());
        let record = tagged(
            "::t/Rec",
            Some(Val::map_from_iter([(Val::from("x"), Val::Int(1))])),
        );
        let plain = Val::map_from_iter([(Val::from("x"), Val::Int(1))]);
        for (value, expected) in [
            (plain, true),
            (record, true),
            (tagged("::t/Meters", Some(Val::Int(5))), false),
            (tagged("::t/E.A", Some(Val::Int(5))), false),
            (tagged("::t/E.U", None), false),
            (Val::err(Val::from("boom")), false),
        ] {
            assert_eq!(vm.is_structural_map(&value), expected, "{value:?}");
            assert_eq!(
                vm.value_matches_type_path(&value, "::hot::type/Map"),
                expected,
                "{value:?}"
            );
            assert_eq!(passes(&mut vm, value.clone(), base("Map", true)), expected);
            let mask = crate::lang::bytecode::param_mask::MAP;
            assert!(
                !crate::lang::bytecode::param_mask::accepts(&value, mask)
                    || !value_is_tagged(&value),
                "a tagged map always goes to the full check"
            );
        }
    }

    fn value_is_tagged(value: &Val) -> bool {
        matches!(value, Val::Map(entries) if crate::val::tagged_type_name(entries).is_some())
    }

    /// `StrKey` finds what a `Val::Str` key of the same text does, and
    /// nothing else.
    #[test]
    fn str_keys_find_what_str_vals_do() {
        let map = Val::map_from_iter([
            (Val::from("kind"), Val::from("base")),
            (Val::Int(1), Val::from("one")),
            (Val::from(""), Val::from("empty")),
        ]);
        assert_eq!(get(&map, "kind"), Some(&Val::from("base")));
        assert_eq!(get(&map, ""), Some(&Val::from("empty")));
        assert_eq!(get(&map, "1"), None);
        assert_eq!(get(&map, "kin"), None);
        // A larger map is hashed rather than scanned, and finds the same.
        let large = Val::map_from_iter(
            (0..12)
                .map(|i| (Val::from(format!("k{i}")), Val::Int(i)))
                .chain([(Val::Int(1), Val::from("one"))]),
        );
        assert_eq!(get(&large, "k11"), Some(&Val::Int(11)));
        assert_eq!(get(&large, "k0"), Some(&Val::Int(0)));
        assert_eq!(get(&large, "1"), None);
        assert_eq!(get(&large, "k12"), None);
    }

    // R-A3: a type over a `Vec` holding the wrong items fails a `Vec<T>`
    // check, and a passing one gives the Vec it holds.
    #[test]
    fn a_tagged_vec_checks_its_items_and_gives_what_it_holds() {
        let mut vm = vm_with_types(Vec::new(), rule_types());
        let elems = spec(
            "vec",
            vec![("elem", base("Str", false)), ("tagged", Val::Bool(true))],
        );
        let bad = tagged("::t/Tags", Some(Val::vec(vec![Val::Int(1)])));
        assert!(!passes(&mut vm, bad, elems.clone()));
        let good = tagged("::t/Tags", Some(Val::vec(vec![Val::from("a")])));
        let spec = Val::map_from_iter([
            (Val::from("type"), elems),
            (Val::from("boundary"), Val::from("parameter")),
        ]);
        assert_eq!(
            vm.execute_check_constraint(good, &spec, false)
                .expect("the check runs"),
            Val::vec(vec![Val::from("a")])
        );
    }

    // R-A8: `Fn` takes function values and names that resolve, not any Str.
    #[test]
    fn fn_takes_no_unresolved_name() {
        let mut vm = vm_with_types(Vec::new(), rule_types());
        assert!(!passes(
            &mut vm,
            Val::from("definitely-not-a-function"),
            base("Fn", false)
        ));
        assert!(!passes(&mut vm, Val::Int(1), base("Fn", false)));
    }

    // R-A7: a value nested deeper than the stack allows fails its check
    // instead of overflowing.
    #[test]
    fn a_value_too_deep_to_check_fails() {
        let tree = spec(
            "union",
            vec![(
                "members",
                Val::vec(vec![
                    literal("leaf"),
                    spec("vec", vec![("elem", named("::t/Tree"))]),
                ]),
            )],
        );
        let mut vm = vm_with_specs(vec![("::t/Tree", tree)]);
        let mut value = Val::from("leaf");
        for _ in 0..100_000 {
            value = Val::vec(vec![value]);
        }
        let result = vm
            .execute_check_constraint(value.clone(), &boundary("::t/Tree"), false)
            .expect("the check runs");
        let failed = result.is_err();
        // Dropping a value this deep recurses too; leak it.
        std::mem::forget(value);
        std::mem::forget(result);
        assert!(failed);
    }

    // R-D1: a variant's spec checks its payload, as an update of the
    // variant does.
    #[test]
    fn a_variant_spec_checks_its_payload() {
        let variant = spec(
            "variant",
            vec![
                ("type", Val::from("::t/E.A")),
                ("payload", named("::t/Code")),
                ("enum", Val::Null),
            ],
        );
        let mut vm = vm_with_types(
            vec![("::t/Code", literal("a")), ("::t/E.A", variant)],
            rule_types(),
        );
        let ok = vm
            .check_typed_value(tagged("::t/E.A", Some(Val::from("a"))), "update")
            .expect("the check runs");
        assert!(!ok.is_err());
        let failed = vm
            .check_typed_value(tagged("::t/E.A", Some(Val::from("b"))), "update")
            .expect("the check runs");
        assert!(failed.is_err());
    }
}
