//! Constraint specs for the `CheckConstraint` instruction.
//!
//! A spec is a constant map describing what a value must satisfy at a
//! boundary. Its `type` entry is a tree of nodes keyed by `kind`:
//!
//! - `refine`: `base` must pass, then the predicate function `pred` must
//!   return `true`. Carries `constraint`, `source` and `location` for errors.
//! - `base`: the value's runtime type must be `type` (strict; only exact
//!   numeric conversions apply). A value of a type declared over a built-in
//!   one is read as the value it holds, which passes on untagged (the newtype
//!   rule). With `tagged`, an Err fails, and a value tagged with a type no
//!   declaration names is read by its shape and kept.
//! - `literal`: the value must equal one of `values`, read as for `base`.
//! - `vec` / `map`: every element, or every map value, must pass `elem`.
//!   A map's keys must also pass `key` when present, as themselves or as the
//!   JSON number they spell. A newtype is read as for `base`; a record's
//!   fields are its entries, and it keeps its tag.
//! - `nominal`: a value of the declared `type`, by its tag (see
//!   `VirtualMachine::value_is_of_type`). Outside a test a plain Map passes
//!   for a record or an open enum; `base`, when present, takes an untagged
//!   value of a newtype's base.
//! - `optional`: `null`, or `inner`.
//! - `union`: at least one of `members`.
//! - `struct`: each constrained field passes its spec, then `invariant`.
//! - `enum`: the whole value passes `invariant`.
//! - `named`: the spec registered for the named type in the program's
//!   `constraint_types` table, which also handles recursive types.
//! - `any`: anything.
//!
//! Only types that contain a refinement or a literal type (an open literal
//! union is constrained to its members' types) are constrained. A parameter with a primitive annotation gets a `base` check
//! through `CheckParam` (see `plain_param_spec`), and a record field or enum
//! payload one at construction (see `plain_field_spec`); every other
//! annotation produces no check at all.

use ahash::AHashSet;

use super::Compiler;
use crate::lang::ast::{
    BuiltinType, LiteralType, Refinement, TypeDef, TypeExpr, WHERE_TYPE_PREFIX,
    is_inline_refinement_type,
};
use crate::lang::bytecode::{
    Constant, ConstantId, FunctionId, Instruction, RegisterId, TypeKind, TypeMeta,
};
use crate::lang::parser::parse_type_annotation;
use crate::val::Val;

/// Where a check runs, for diagnostics: `ConstraintViolation.boundary` and
/// the identity fields that go with it.
pub(super) struct Boundary<'a> {
    pub kind: &'static str,
    pub function: Option<&'a str>,
    pub parameter: Option<&'a str>,
    pub binding: Option<&'a str>,
    pub declared_type: Option<&'a str>,
    /// For a prologue check: the function and the parameter's index, which
    /// a call site's `ProvenArgs` names to skip the check.
    pub proof: Option<(FunctionId, usize)>,
}

impl<'a> Boundary<'a> {
    pub fn new(kind: &'static str) -> Self {
        Self {
            kind,
            function: None,
            parameter: None,
            binding: None,
            declared_type: None,
            proof: None,
        }
    }
}

fn node(kind: &str, entries: Vec<(&str, Val)>) -> Val {
    Val::map_from_iter(
        std::iter::once((Val::from("kind"), Val::from(kind)))
            .chain(entries.into_iter().map(|(k, v)| (Val::from(k), v))),
    )
}

fn literal_val(literal: &LiteralType) -> Val {
    match literal {
        LiteralType::Str(s) => Val::from(s.clone()),
        LiteralType::Int(n) => Val::Int(*n),
        LiteralType::Dec(d) => d
            .parse::<fastnum::D256>()
            .map(Val::Dec)
            .unwrap_or_else(|_| Val::from(d.clone())),
        LiteralType::Bool(b) => Val::Bool(*b),
        LiteralType::Null => Val::Null,
    }
}

fn builtin_name(builtin: &BuiltinType) -> &'static str {
    match builtin {
        BuiltinType::Str => "Str",
        BuiltinType::Int => "Int",
        BuiltinType::Dec => "Dec",
        BuiltinType::Bool => "Bool",
        BuiltinType::Vec => "Vec",
        BuiltinType::Map => "Map",
        BuiltinType::Null => "Null",
    }
}

/// The kinds a primitive spec accepts without converting, for `CheckParam`.
fn spec_mask(spec: &Val) -> u32 {
    use crate::lang::bytecode::param_mask as kinds;
    match get_str(spec, "kind") {
        Some("base") => match get_str(spec, "type") {
            Some("Int") => kinds::INT,
            Some("Dec") => kinds::DEC,
            Some("Str") => kinds::STR,
            Some("Bool") => kinds::BOOL,
            Some("Vec") => kinds::VEC,
            Some("Map") => kinds::MAP,
            Some("Bytes") => kinds::BYTES,
            Some("Byte") => kinds::BYTE,
            Some("Null") => kinds::NULL,
            _ => 0,
        },
        Some("optional") => kinds::NULL | spec_entry(spec, "inner").map_or(0, spec_mask),
        Some("union") => match spec_entry(spec, "members") {
            Some(Val::Vec(members)) => members.iter().map(spec_mask).fold(0, |a, b| a | b),
            _ => 0,
        },
        _ => 0,
    }
}

fn spec_entry<'a>(spec: &'a Val, key: &str) -> Option<&'a Val> {
    match spec {
        Val::Map(entries) => entries.get(&Val::from(key)),
        _ => None,
    }
}

fn get_str<'a>(spec: &'a Val, key: &str) -> Option<&'a str> {
    match spec_entry(spec, key) {
        Some(Val::Str(s)) => Some(s),
        _ => None,
    }
}

/// The `base` check of a primitive annotation; `None` for an annotation that
/// names anything else, such as a user type, `Any` or `Fn`. `Vec<T>` and
/// `Map<K, V>` check only the container, so a call stays O(1).
fn plain_param_spec(type_expr: &TypeExpr) -> Option<Val> {
    let base = |name: &str| node("base", vec![("type", Val::from(name))]);
    let primitive = |name: &str| is_base_type_name(name) && name != "Fn";
    match type_expr {
        TypeExpr::Builtin(builtin) => Some(base(builtin_name(builtin))),
        TypeExpr::Simple(name) | TypeExpr::Named(name) => primitive(name).then(|| base(name)),
        TypeExpr::Generic(name, _) if matches!(name.as_str(), "Vec" | "Map") => Some(base(name)),
        TypeExpr::Optional(inner) => {
            let inner = plain_param_spec(inner)?;
            Some(node("optional", vec![("inner", inner)]))
        }
        TypeExpr::Union(members) => {
            let members = members
                .iter()
                .map(plain_param_spec)
                .collect::<Option<Vec<Val>>>()?;
            Some(node("union", vec![("members", Val::vec(members))]))
        }
        _ => None,
    }
}

/// What a parameter annotation asks of a call (see
/// `Compiler::param_annotation`).
#[derive(Clone)]
pub(super) struct ParamAnnotation {
    /// A type a call checks or converts its argument to, rather than `Any`
    /// or a built-in type the body's `CheckParam` checks.
    declared: bool,
    /// The `CheckParam` spec of a built-in annotation (`plain_param_spec`).
    plain_spec: Option<Val>,
}

impl ParamAnnotation {
    fn of(annotation: &str) -> Self {
        let parsed = parse_type_annotation(annotation);
        let plain_spec = parsed.as_ref().and_then(plain_param_spec);
        let declared = match &parsed {
            Some(TypeExpr::Any) => false,
            Some(TypeExpr::Simple(name) | TypeExpr::Named(name)) if name == "Any" => false,
            Some(_) => plain_spec.is_none(),
            None => true,
        };
        Self {
            declared,
            plain_spec,
        }
    }
}

/// Base check for a `Fn` value at construction (where `plain_field_spec`
/// returns `None` so newtypes over `Fn` stay unrefined).
pub(super) fn fn_field_spec() -> Val {
    node(
        "base",
        vec![("type", Val::from("Fn")), ("tagged", Val::Bool(true))],
    )
}

/// The check of a record field or enum payload's built-in annotation, for its
/// constructor; `None` when it names anything else, such as a user type,
/// `Any` or `Fn`, which construction handles or leaves alone. Unlike a
/// parameter's check it reads into `Vec<T>` and `Map<K, V>`: a record is built
/// far less often than a function is called, and what it holds is trusted
/// from then on.
pub(super) fn plain_field_spec(type_expr: &TypeExpr) -> Option<Val> {
    let base = |name: &str| {
        node(
            "base",
            vec![("type", Val::from(name)), ("tagged", Val::Bool(true))],
        )
    };
    let primitive = |name: &str| is_base_type_name(name) && name != "Fn";
    let contents = |kind: &str, name: &str, elem: &TypeExpr| match plain_field_spec(elem) {
        Some(elem) => node(kind, vec![("elem", elem), ("tagged", Val::Bool(true))]),
        None => base(name),
    };
    match type_expr {
        TypeExpr::Builtin(builtin) => Some(base(builtin_name(builtin))),
        TypeExpr::Simple(name) | TypeExpr::Named(name) => primitive(name).then(|| base(name)),
        TypeExpr::Generic(name, params) => match (name.as_str(), params.as_slice()) {
            ("Vec", [elem]) => Some(contents("vec", "Vec", elem)),
            ("Map", [key, value]) => match (plain_field_spec(key), plain_field_spec(value)) {
                (None, None) => Some(base("Map")),
                (key, value) => {
                    let elem = value.unwrap_or_else(|| node("any", vec![]));
                    let mut entries = vec![("elem", elem), ("tagged", Val::Bool(true))];
                    entries.extend(key.map(|key| ("key", key)));
                    Some(node("map", entries))
                }
            },
            ("Vec" | "Map", _) => Some(base(name)),
            _ => None,
        },
        TypeExpr::Optional(inner) => {
            let inner = plain_field_spec(inner)?;
            Some(node("optional", vec![("inner", inner)]))
        }
        TypeExpr::Union(members) => {
            let members = members
                .iter()
                .map(plain_field_spec)
                .collect::<Option<Vec<Val>>>()?;
            Some(node("union", vec![("members", Val::vec(members))]))
        }
        _ => None,
    }
}

/// A field's entry in a record's `$checks`: `[kinds, item kinds, key kinds,
/// spec]`. A value of `kinds`, whose items are of `item kinds` and whose keys
/// are of `key kinds` when those aren't 0, passes as it is; any other value
/// takes the checked path with `spec`.
pub(super) fn field_check(spec: Val) -> Val {
    use crate::lang::bytecode::param_mask as kinds;
    let elem = spec_entry(&spec, "elem");
    let items = elem.map_or(0, spec_mask);
    let any_items = elem.is_some_and(|elem| get_str(elem, "kind") == Some("any"));
    let key = spec_entry(&spec, "key");
    let keys = key.map_or(0, spec_mask);
    let accepted = match get_str(&spec, "kind") {
        Some("vec") if items != 0 => kinds::VEC,
        Some("map") if (items != 0 || any_items) && (key.is_none() || keys != 0) => kinds::MAP,
        _ => spec_mask(&spec),
    };
    Val::vec(vec![
        Val::Int(i64::from(accepted)),
        Val::Int(i64::from(items)),
        Val::Int(i64::from(keys)),
        spec,
    ])
}

/// Functions a fast predicate form stands for; a namespace that defines one
/// of these itself gets no fast forms.
const FAST_FUNCTIONS: &[&str] = &[
    "and", "between", "eq", "gt", "gte", "in", "length", "lt", "lte",
];

/// Whether a type declaration only adds constructors to a type declared
/// elsewhere in its namespace: `A type fn (…)`, with no fields, alias or
/// variants of its own.
pub(super) fn is_constructor_only(type_def: &TypeDef) -> bool {
    type_def.fields.is_none() && type_def.type_alias.is_none() && type_def.variants.is_none()
}

/// What a value is built from, as its own constructor passes it to its
/// default one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BuiltFrom {
    Map,
    Other,
}

/// The kind of a type declared only by constructors (`AddItem type fn
/// (price: Int): AddItem { AddItem({price}) }`), as its constructors build
/// it through its default one, which makes a record of a Map and holds any
/// other value. It's a record with no declared fields, unless they build it
/// only from values that aren't Maps (`Lbl type fn (n: Int): Lbl {
/// Lbl(Str(n)) }`), which makes it a type over `Any`. `None` when no
/// constructor shows what it builds from, as for a core type (`Str type fn
/// (value: Any): Str`) or one whose values a native function builds: such a
/// value is read by its shape.
fn constructor_only_kind(qualified: &str, type_def: &TypeDef) -> Option<TypeKind> {
    let short = qualified.rsplit('/').next().unwrap_or(qualified);
    let mut built = Vec::new();
    for def in type_def.constructor_functions.iter().flatten() {
        let mut bindings: Vec<(&str, &crate::lang::ast::Value)> = Vec::new();
        let mut self_calls = Vec::new();
        super::type_checker::walk_values(&def.body, &mut |value| match value {
            crate::lang::ast::Value::Flow(flow) => {
                for pair in flow.expressions.windows(2) {
                    if let crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(var_ref)) =
                        &pair[0]
                        && var_ref.var.deep_path.is_none()
                        && var_ref.var.deep_set.is_none()
                    {
                        bindings.push((var_ref.var.sym.name(), &pair[1]));
                    }
                }
            }
            // A same-line binding (`s Str(n)`) is one element.
            crate::lang::ast::Value::MultipleValues(values) if values.len() == 2 => {
                if let crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(var_ref)) =
                    &values[0]
                    && var_ref.var.deep_path.is_none()
                    && var_ref.var.deep_set.is_none()
                {
                    bindings.push((var_ref.var.sym.name(), &values[1]));
                }
            }
            crate::lang::ast::Value::FnCall(call)
                if call.args.len() == 1
                    && !call.args[0].spread
                    && call_names(call).is_some_and(|name| {
                        name == qualified || name.rsplit('/').next() == Some(short)
                    }) =>
            {
                self_calls.push(&call.args[0].value);
            }
            _ => {}
        });
        built.extend(
            self_calls
                .into_iter()
                .filter_map(|arg| built_from(arg, def, &bindings, 0)),
        );
    }
    if built.is_empty() {
        None
    } else if built.iter().all(|from| *from == BuiltFrom::Other) {
        Some(TypeKind::Newtype {
            base: "Any".to_string(),
        })
    } else {
        Some(TypeKind::Struct { info: None })
    }
}

/// The name a call's function is referenced by, when it's a plain name.
fn call_names(call: &crate::lang::ast::FnCall) -> Option<&str> {
    match call.function.as_ref() {
        crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(var_ref))
            if var_ref.var.deep_path.is_none() =>
        {
            Some(var_ref.var.sym.name())
        }
        _ => None,
    }
}

/// What a constructor's argument to its type's default constructor is
/// built from, as far as its form shows: a Map or another literal, a
/// parameter by its annotation, a local binding by its value, or a built-in
/// type's conversion. `None` when the form doesn't show it.
fn built_from(
    value: &crate::lang::ast::Value,
    def: &crate::lang::ast::FnDef,
    bindings: &[(&str, &crate::lang::ast::Value)],
    depth: usize,
) -> Option<BuiltFrom> {
    use crate::lang::ast::{Ref, Value};
    let of_annotation = |annotation: &str| {
        let name = annotation.split('<').next().unwrap_or(annotation).trim();
        let name = name.rsplit('/').next().unwrap_or(name);
        if name == "Map" {
            Some(BuiltFrom::Map)
        } else if is_base_type_name(name) && !annotation.contains(['|', '?']) {
            Some(BuiltFrom::Other)
        } else {
            None
        }
    };
    match value {
        Value::Val(Val::Map(_), _) | Value::MapWithSpread { .. } => Some(BuiltFrom::Map),
        Value::Val(Val::Null, _) => None,
        Value::Val(_, _) | Value::TemplateLiteral(_) => Some(BuiltFrom::Other),
        Value::Ref(Ref::Var(var_ref))
            if var_ref.var.deep_path.is_none() && var_ref.var.deep_set.is_none() =>
        {
            let name = var_ref.var.sym.name();
            if let Some((_, bound)) = bindings.iter().rev().find(|(bound, _)| *bound == name) {
                return (depth < 8)
                    .then(|| built_from(bound, def, bindings, depth + 1))
                    .flatten();
            }
            def.args
                .args
                .iter()
                .find(|arg| arg.var.sym.name() == name)
                .and_then(|arg| arg.type_annotation.as_deref())
                .and_then(of_annotation)
        }
        Value::FnCall(call) => call_names(call).and_then(of_annotation),
        _ => None,
    }
}

/// Merge a later declaration of a type into an earlier one of the same
/// namespace. A constructor-only declaration adds its constructors to the
/// one that declares the fields and `where` clause, whichever comes first;
/// a later full declaration replaces an earlier one.
fn merge_type_declaration(def: &mut TypeDef, later: &TypeDef) {
    let constructors = if is_constructor_only(later) {
        let mut constructors = def.constructor_functions.take().unwrap_or_default();
        constructors.extend(later.constructor_functions.iter().flatten().cloned());
        constructors
    } else if is_constructor_only(def) {
        let mut constructors = def.constructor_functions.take().unwrap_or_default();
        *def = later.clone();
        constructors.extend(def.constructor_functions.take().unwrap_or_default());
        constructors
    } else {
        *def = later.clone();
        return;
    };
    def.constructor_functions = (!constructors.is_empty()).then_some(constructors);
}

/// The namespace of a qualified name: `::a` for `::a/Pos`.
pub(super) fn namespace_of(qualified: &str) -> &str {
    qualified.rsplit_once('/').map_or("", |(ns, _)| ns)
}

/// Runtime type names a strict base check understands.
pub(super) fn is_base_type_name(name: &str) -> bool {
    matches!(
        name,
        "Str" | "Int" | "Dec" | "Bool" | "Vec" | "Map" | "Null" | "Fn" | "Bytes" | "Byte"
    )
}

impl Compiler {
    /// Record the program's type declarations, so constraint specs can be
    /// built for any annotation during emission.
    pub(super) fn collect_constraint_types(&mut self, program: &crate::lang::ast::Program) {
        let mut declared = AHashSet::new();
        for (ns_path, namespace) in &program.namespaces {
            if !namespace.aliases.is_empty() {
                self.constraint_ns_aliases
                    .insert(ns_path.to_string(), namespace.aliases.clone());
            }
            for (var, value) in &namespace.scope.vars {
                let name = var.sym.name();
                // `A type { … } where …` and a separate `A type fn (…)`
                // declare one type, in either order.
                let mut declare = |name: &str, type_def: &crate::lang::ast::TypeDef| {
                    let qualified = format!("{ns_path}/{name}");
                    match self.constraint_type_defs.get_mut(&qualified) {
                        Some(earlier) if declared.contains(&qualified) => {
                            merge_type_declaration(earlier, type_def);
                        }
                        _ => {
                            self.constraint_type_defs
                                .insert(qualified.clone(), type_def.clone());
                            declared.insert(qualified);
                        }
                    }
                };
                // A type declared in a function body is a type of its own,
                // under the name the compiler gave it.
                super::local_names::for_each_local(value, &mut |local, bound| {
                    if let crate::lang::ast::Value::TypeDef(type_def) = bound {
                        declare(local, type_def);
                    }
                });
                match value {
                    crate::lang::ast::Value::TypeDef(type_def) => declare(name, type_def),
                    crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Ns(ns_ref)) => {
                        if let Some(target) = &ns_ref.function_name {
                            let target_ns = namespace
                                .aliases
                                .get(&ns_ref.ns)
                                .map_or_else(|| ns_ref.ns.to_string(), |ns| ns.to_string());
                            self.constraint_var_imports.insert(
                                format!("{ns_path}/{name}"),
                                format!("{target_ns}/{target}"),
                            );
                        }
                    }
                    crate::lang::ast::Value::Fn(defs) => {
                        if crate::lang::ast::is_where_predicate(name)
                            && let Some(def) = defs.first()
                            && let Some(param) = def.args.args.first()
                        {
                            self.constraint_predicates.insert(
                                format!("{ns_path}/{name}"),
                                (param.var.sym.name().to_string(), def.body.clone()),
                            );
                            if !crate::lang::json_schema::predicate_calls_are_canonical(
                                &def.body, namespace,
                            ) {
                                self.non_canonical_predicates
                                    .insert(format!("{ns_path}/{name}"));
                            }
                        } else if FAST_FUNCTIONS.contains(&name)
                            && !matches!(
                                ns_path.to_string().as_str(),
                                "::hot::cmp" | "::hot::bool" | "::hot::coll" | "::hot::str"
                            )
                        {
                            self.shadowing_namespaces.insert(ns_path.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        self.constrained_types.clear();
        self.collect_composed_aliases();
        self.collect_contents_builders();
        self.constraint_spec_ids = self.program.constraint_types.iter().cloned().collect();
        // A type declared again (a REPL input redefining it) gets a fresh spec;
        // the VM reads the table's last entry for a name.
        for qualified in &declared {
            self.constraint_spec_ids.remove(qualified);
        }
        self.collect_param_annotations(program);
    }

    /// Find the aliases composed of constrained aliases, literals and base
    /// types (see `composed_aliases`), to a fixed point, as one can name
    /// another.
    fn collect_composed_aliases(&mut self) {
        enum Member {
            Literal,
            Base,
            Alias(String),
        }
        let mut candidates = Vec::new();
        let names: Vec<String> = self.constraint_type_defs.keys().cloned().collect();
        for qualified in names {
            let Some(type_def) = self.constraint_type_defs.get(&qualified) else {
                continue;
            };
            if type_def.is_open || Self::is_constrained_alias(type_def) {
                continue;
            }
            // `T?` is `T | Null`, and a `Vec` or `Map` is composed of
            // what it holds (`Vec<Pos>` of `Pos`).
            fn flatten(type_expr: &TypeExpr, members: &mut Vec<TypeExpr>) {
                match type_expr {
                    TypeExpr::Union(union) => {
                        union.iter().for_each(|member| flatten(member, members))
                    }
                    TypeExpr::Optional(inner) => {
                        flatten(inner, members);
                        members.push(TypeExpr::Named("Null".to_string()));
                    }
                    TypeExpr::Generic(name, params) if matches!(name.as_str(), "Vec" | "Map") => {
                        members.push(TypeExpr::Named(name.clone()));
                        params.iter().for_each(|param| flatten(param, members));
                    }
                    other => members.push(other.clone()),
                }
            }
            let mut members = Vec::new();
            match &type_def.type_alias {
                Some(alias) => flatten(alias, &mut members),
                None => continue,
            }
            let resolved: Option<Vec<Member>> = self.in_declaring_namespace(&qualified, |this| {
                members
                    .iter()
                    .map(|member| match member {
                        TypeExpr::Literal(_) => Some(Member::Literal),
                        TypeExpr::Any | TypeExpr::Builtin(_) => Some(Member::Base),
                        TypeExpr::Simple(name) | TypeExpr::Named(name)
                            if is_base_type_name(name) =>
                        {
                            Some(Member::Base)
                        }
                        TypeExpr::Simple(name) | TypeExpr::Named(name) => {
                            this.resolve_constraint_type(name).map(Member::Alias)
                        }
                        _ => None,
                    })
                    .collect()
            });
            if let Some(resolved) = resolved {
                candidates.push((qualified, resolved));
            }
        }
        self.composed_aliases.clear();
        loop {
            let mut changed = false;
            for (qualified, members) in &candidates {
                if self.composed_aliases.contains(qualified) {
                    continue;
                }
                let plain = members.iter().all(|member| match member {
                    Member::Literal | Member::Base => true,
                    Member::Alias(alias) => self.is_plain_alias(alias),
                });
                if plain && members.iter().any(|m| !matches!(m, Member::Base)) {
                    self.composed_aliases.insert(qualified.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Find the types over a built-in one whose constructor builds what they
    /// hold (see `contents_builders`), each in the namespace that declares
    /// it, to a fixed point, as one can be over another declared elsewhere.
    fn collect_contents_builders(&mut self) {
        self.contents_builders.clear();
        let candidates: Vec<String> = self
            .constraint_type_defs
            .iter()
            .filter(|(_, def)| {
                def.type_alias.is_some() && def.fields.is_none() && def.variants.is_none()
            })
            .map(|(qualified, _)| qualified.clone())
            .collect();
        loop {
            let mut changed = false;
            for qualified in &candidates {
                if self.contents_builders.contains(qualified) {
                    continue;
                }
                let Some(def) = self.constraint_type_defs.get(qualified).cloned() else {
                    continue;
                };
                let builds = self.in_declaring_namespace(qualified, |this| {
                    this.declared_contents_info(namespace_of(qualified), &def)
                        .is_some()
                });
                if builds {
                    self.contents_builders.insert(qualified.clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// The constraint spec for the type `annotation` names in the current
    /// namespace, or `None` when that type has no constraints.
    pub(super) fn constraint_spec_for_annotation(&mut self, annotation: &str) -> Option<Val> {
        let type_expr = parse_type_annotation(annotation)?;
        self.constraint_spec(&type_expr)
    }

    /// Spec for a constrained type expression; `None` when unconstrained.
    fn constraint_spec(&mut self, type_expr: &TypeExpr) -> Option<Val> {
        match type_expr {
            TypeExpr::Any | TypeExpr::Builtin(_) => None,
            TypeExpr::Simple(name) | TypeExpr::Named(name) => {
                if is_base_type_name(name) || name == "Any" {
                    return None;
                }
                let qualified = self.resolve_constraint_type(name)?;
                if !self.type_is_constrained(&qualified, &mut AHashSet::new()) {
                    return None;
                }
                self.named_spec_id(&qualified)?;
                Some(node("named", vec![("type", Val::from(qualified))]))
            }
            TypeExpr::Generic(name, params) => match (name.as_str(), params.as_slice()) {
                ("Vec", [elem]) => {
                    let elem = self.constraint_spec(elem)?;
                    Some(node("vec", vec![("elem", elem)]))
                }
                ("Map", [key, value]) => {
                    let key_spec = self.constraint_spec(key);
                    let value_spec = self.constraint_spec(value);
                    if key_spec.is_none() && value_spec.is_none() {
                        return None;
                    }
                    Some(node(
                        "map",
                        vec![
                            ("key", key_spec.unwrap_or_else(|| self.base_spec(key))),
                            ("elem", value_spec.unwrap_or_else(|| self.base_spec(value))),
                        ],
                    ))
                }
                _ => None,
            },
            TypeExpr::Optional(inner) => {
                let inner = self.constraint_spec(inner)?;
                Some(node("optional", vec![("inner", inner)]))
            }
            TypeExpr::Union(members) => {
                if members.iter().all(|m| matches!(m, TypeExpr::Literal(_))) {
                    return Some(self.literal_spec(members, None));
                }
                let constrained: Vec<Option<Val>> =
                    members.iter().map(|m| self.constraint_spec(m)).collect();
                if constrained.iter().all(Option::is_none) {
                    return None;
                }
                let members = constrained
                    .into_iter()
                    .zip(members)
                    .map(|(spec, member)| spec.unwrap_or_else(|| self.base_spec(member)))
                    .collect();
                Some(node("union", vec![("members", Val::vec(members))]))
            }
            TypeExpr::Literal(_) => Some(self.literal_spec(std::slice::from_ref(type_expr), None)),
        }
    }

    /// Spec for any type: the constrained spec when there is one, otherwise
    /// a strict base check. Used inside refinements, where the base type is
    /// enforced too.
    fn full_spec(&mut self, type_expr: &TypeExpr) -> Val {
        match self.constraint_spec(type_expr) {
            Some(spec) => spec,
            None => self.base_spec(type_expr),
        }
    }

    /// A strict base-type check for an unconstrained type. A declared type
    /// is checked by its tag (see `declared_type_spec`); a name that resolves
    /// to no declaration is not checked (gradual typing).
    fn base_spec(&mut self, type_expr: &TypeExpr) -> Val {
        match type_expr {
            TypeExpr::Any => node("any", vec![]),
            TypeExpr::Builtin(builtin) => {
                node("base", vec![("type", Val::from(builtin_name(builtin)))])
            }
            TypeExpr::Simple(name) | TypeExpr::Named(name) => {
                if is_base_type_name(name) {
                    node("base", vec![("type", Val::from(name.as_str()))])
                } else {
                    match self.resolve_constraint_type(name) {
                        Some(qualified) => {
                            self.declared_type_spec(&qualified, &mut AHashSet::new())
                        }
                        None => node("any", vec![]),
                    }
                }
            }
            TypeExpr::Generic(name, params) => match (name.as_str(), params.as_slice()) {
                ("Vec", [elem]) => {
                    let elem = self.full_spec(elem);
                    node("vec", vec![("elem", elem)])
                }
                ("Map", [key, value]) => {
                    let key = self.full_spec(key);
                    let value = self.full_spec(value);
                    node("map", vec![("key", key), ("elem", value)])
                }
                ("Vec", _) | ("Map", _) => node("base", vec![("type", Val::from(name.as_str()))]),
                _ => node("any", vec![]),
            },
            TypeExpr::Optional(inner) => {
                let inner = self.full_spec(inner);
                node("optional", vec![("inner", inner)])
            }
            TypeExpr::Union(members) => {
                let members = members.iter().map(|m| self.full_spec(m)).collect();
                node("union", vec![("members", Val::vec(members))])
            }
            TypeExpr::Literal(_) => self.literal_spec(std::slice::from_ref(type_expr), None),
        }
    }

    /// The spec of an unconstrained declared type: a `nominal` node, which
    /// takes the type's own values by their tag, for a record, an enum, a
    /// variant or a type over a built-in one. A union of declared types is
    /// structural, the union of its members' specs, and an alias is its
    /// target's. `Result` is never checked here: a parameter declared with
    /// it keeps its argument as it is.
    fn declared_type_spec(&mut self, qualified: &str, visiting: &mut AHashSet<String>) -> Val {
        let nominal = || node("nominal", vec![("type", Val::from(qualified))]);
        if qualified == "::hot::type/Result" {
            return node("any", vec![]);
        }
        let Some(type_def) = self.constraint_type_defs.get(qualified).cloned() else {
            return nominal();
        };
        let Some(alias) = type_def.type_alias.clone() else {
            return nominal();
        };
        if type_def.variants.is_some() || type_def.fields.is_some() {
            return nominal();
        }
        if self
            .newtype_base(namespace_of(qualified), &type_def)
            .is_some()
            && !self.is_plain_alias(qualified)
        {
            return nominal();
        }
        if !visiting.insert(qualified.to_string()) {
            return nominal();
        }
        let spec = self.in_declaring_namespace(qualified, |this| match &alias {
            TypeExpr::Union(members) => {
                let members = members
                    .iter()
                    .map(|member| this.member_spec(member, visiting))
                    .collect();
                node("union", vec![("members", Val::vec(members))])
            }
            other => this.member_spec(other, visiting),
        });
        visiting.remove(qualified);
        spec
    }

    /// The spec of a union member or alias target inside
    /// `declared_type_spec`, resolved in the current namespace.
    fn member_spec(&mut self, type_expr: &TypeExpr, visiting: &mut AHashSet<String>) -> Val {
        match type_expr {
            TypeExpr::Simple(name) | TypeExpr::Named(name)
                if !is_base_type_name(name) && name != "Any" =>
            {
                match self.resolve_constraint_type(name) {
                    Some(qualified)
                        if self.type_is_constrained(&qualified, &mut AHashSet::new())
                            && self.named_spec_id(&qualified).is_some() =>
                    {
                        node("named", vec![("type", Val::from(qualified))])
                    }
                    Some(qualified) => self.declared_type_spec(&qualified, visiting),
                    None => node("any", vec![]),
                }
            }
            other => self.full_spec(other),
        }
    }

    /// The spec a refinement over a type declared over a built-in one
    /// (`Short type Name where …`) refines: values of that type, by their
    /// tag, or untagged values of its base, which its constructor makes.
    fn refined_newtype_spec(&mut self, alias: &TypeExpr) -> Option<Val> {
        let (TypeExpr::Simple(name) | TypeExpr::Named(name)) = alias else {
            return None;
        };
        if is_base_type_name(name) {
            return None;
        }
        let qualified = self.resolve_constraint_type(name)?;
        let type_def = self.constraint_type_defs.get(&qualified)?.clone();
        let namespace = namespace_of(&qualified);
        if self.is_plain_alias(&qualified) || self.newtype_base(namespace, &type_def).is_none() {
            return None;
        }
        let base = self.declared_base_spec(namespace, &type_def)?;
        Some(node(
            "nominal",
            vec![("type", Val::from(qualified)), ("base", base)],
        ))
    }

    fn literal_spec(&self, members: &[TypeExpr], type_name: Option<&str>) -> Val {
        let values = members
            .iter()
            .filter_map(|m| match m {
                TypeExpr::Literal(literal) => Some(literal_val(literal)),
                _ => None,
            })
            .collect();
        let mut entries = vec![("values", Val::vec(values))];
        if let Some(type_name) = type_name {
            entries.push(("type", Val::from(type_name)));
        }
        node("literal", entries)
    }

    /// Qualified name of a declared type, or `None` when it isn't one. A
    /// namespace alias wins over a namespace of the same name, as it does
    /// for every other name, and a var import (`P ::lib/Pos`) names its
    /// target.
    pub(super) fn resolve_constraint_type(&self, name: &str) -> Option<String> {
        let dealiased = self.dealias_type_name(name);
        if let Some(dealiased) = &dealiased
            && self.constraint_type_defs.contains_key(dealiased)
        {
            return Some(dealiased.clone());
        }
        if self.constraint_type_defs.contains_key(name) {
            return Some(name.to_string());
        }
        let (resolved, _) = self.resolve_type_path(name);
        if self.constraint_type_defs.contains_key(&resolved) {
            return Some(resolved);
        }
        let local = format!("{}/{}", self.current_namespace, name);
        if self.constraint_type_defs.contains_key(&local) {
            return Some(local);
        }
        // A var import, followed from the declarations themselves: the
        // compiler registers imports after `collect_composed_aliases` runs.
        // A qualified name may reach one another namespace re-exports
        // (`::b/Pos` for `Pos ::a/Pos` in `::b`).
        [Some(local), dealiased, Some(resolved)]
            .into_iter()
            .flatten()
            .find_map(|start| self.follow_type_import(&start))
    }

    /// `name` as written in `namespace`: in the current namespace as
    /// [`Self::resolve_constraint_type`] resolves it, in another by that
    /// namespace's declarations, aliases and imports.
    pub(super) fn resolve_constraint_type_in(&self, name: &str, namespace: &str) -> Option<String> {
        if namespace == self.current_namespace {
            return self.resolve_constraint_type(name);
        }
        let mut candidates = Vec::new();
        if let Some((ns, type_name)) = name.strip_prefix("::").and_then(|n| n.rsplit_once('/')) {
            if let Some(source) = self
                .constraint_ns_aliases
                .get(namespace)
                .and_then(|aliases| aliases.get(&crate::lang::ast::NsPath::from(ns)))
            {
                candidates.push(format!("{source}/{type_name}"));
            }
            candidates.push(name.to_string());
        } else {
            candidates.push(format!("{namespace}/{name}"));
            if let Some(core) = self.core_variables.get(name) {
                candidates.push(format!("{}/{}", core.namespace_path, name));
            }
        }
        if let Some(found) = candidates
            .iter()
            .find(|candidate| self.constraint_type_defs.contains_key(candidate.as_str()))
        {
            return Some(found.clone());
        }
        candidates
            .iter()
            .find_map(|start| self.follow_type_import(start))
    }

    /// The declared type a var import of a type (`P ::lib/Pos`) names,
    /// through any chain of them.
    fn follow_type_import(&self, start: &str) -> Option<String> {
        let mut target = self.constraint_var_imports.get(start)?;
        for _ in 0..16 {
            if self.constraint_type_defs.contains_key(target.as_str()) {
                return Some(target.clone());
            }
            target = self.constraint_var_imports.get(target.as_str())?;
        }
        None
    }

    /// `::alias/Type` with the alias replaced by the namespace it names in the
    /// current namespace, or `None` when the prefix isn't one of its aliases.
    fn dealias_type_name(&self, name: &str) -> Option<String> {
        let (ns, type_name) = name.strip_prefix("::")?.rsplit_once('/')?;
        let source = self
            .constraint_ns_aliases
            .get(&self.current_namespace)?
            .get(&crate::lang::ast::NsPath::from(ns))?;
        Some(format!("{source}/{type_name}"))
    }

    /// Whether a declared type carries a constraint: a refinement, a closed
    /// literal union, or a constrained field or alias target.
    pub(super) fn type_is_constrained(
        &mut self,
        qualified: &str,
        visiting: &mut AHashSet<String>,
    ) -> bool {
        if let Some(known) = self.constrained_types.get(qualified) {
            return *known;
        }
        if !visiting.insert(qualified.to_string()) {
            // A type on the path being checked counts as unconstrained here;
            // whoever started the walk adds what it has itself.
            self.constraint_cycle_seen = true;
            return false;
        }
        let Some(type_def) = self.constraint_type_defs.get(qualified).cloned() else {
            visiting.remove(qualified);
            return false;
        };
        let outer_cycle_seen = std::mem::take(&mut self.constraint_cycle_seen);
        // The declaration names other types in its own namespace, which a
        // type of the body being compiled doesn't shadow.
        let constrained = type_def.refinement.is_some()
            || self.in_declaring_namespace(qualified, |this| {
                match (&type_def.type_alias, &type_def.fields) {
                    (Some(alias), _) => this.type_expr_is_constrained(alias, visiting),
                    (None, Some(fields)) => fields
                        .iter()
                        .any(|f| this.type_expr_is_constrained(&f.type_expr, visiting)),
                    _ => false,
                }
            });
        visiting.remove(qualified);
        // `false` reached through a type still being checked holds only for
        // the walk's own start (`Beta { a: Alpha? }` inside `Alpha { b:
        // Beta?, p: Pos }` is constrained through `Alpha`), so it is kept
        // only once no other type of the walk is open.
        let cycle_seen = self.constraint_cycle_seen;
        self.constraint_cycle_seen = outer_cycle_seen || cycle_seen;
        if constrained || !cycle_seen || visiting.is_empty() {
            self.constrained_types
                .insert(qualified.to_string(), constrained);
        }
        constrained
    }

    /// Run `f` with the namespace that declares `qualified` current, its
    /// aliases in effect.
    pub(super) fn in_declaring_namespace<R>(
        &mut self,
        qualified: &str,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let namespace = namespace_of(qualified);
        let switched = (namespace != self.current_namespace).then(|| {
            let aliases = self
                .constraint_ns_aliases
                .get(namespace)
                .cloned()
                .unwrap_or_default();
            (
                std::mem::replace(&mut self.current_namespace, namespace.to_string()),
                std::mem::replace(&mut self.current_aliases, aliases),
            )
        });
        let result = f(self);
        if let Some((namespace, aliases)) = switched {
            self.current_namespace = namespace;
            self.current_aliases = aliases;
        }
        result
    }

    fn type_expr_is_constrained(
        &mut self,
        type_expr: &TypeExpr,
        visiting: &mut AHashSet<String>,
    ) -> bool {
        match type_expr {
            TypeExpr::Any | TypeExpr::Builtin(_) => false,
            // A literal union is constrained: a closed one to its values, an
            // open one to their types.
            TypeExpr::Literal(_) => true,
            TypeExpr::Simple(name) | TypeExpr::Named(name) => {
                if is_base_type_name(name) {
                    return false;
                }
                match self.resolve_constraint_type(name) {
                    Some(qualified) => self.type_is_constrained(&qualified, visiting),
                    None => false,
                }
            }
            TypeExpr::Generic(_, params) => params
                .iter()
                .any(|p| self.type_expr_is_constrained(p, visiting)),
            TypeExpr::Optional(inner) => self.type_expr_is_constrained(inner, visiting),
            TypeExpr::Union(members) => {
                if members.iter().all(|m| matches!(m, TypeExpr::Literal(_))) {
                    return true;
                }
                members
                    .iter()
                    .any(|m| self.type_expr_is_constrained(m, visiting))
            }
        }
    }

    /// The constant id of a constrained named type's spec, building and
    /// registering it on first use.
    fn named_spec_id(&mut self, qualified: &str) -> Option<ConstantId> {
        if let Some(id) = self.constraint_spec_ids.get(qualified) {
            return Some(*id);
        }
        let type_def = self.constraint_type_defs.get(qualified)?.clone();
        // Reserve the entry first so recursive references resolve to it.
        let placeholder = self.program.add_constant(Constant::Val(Val::Null));
        self.constraint_spec_ids
            .insert(qualified.to_string(), placeholder);
        let spec = self.in_declaring_namespace(qualified, |this| {
            this.build_named_spec(qualified, &type_def)
        });
        // Constants are interned, so store the spec under a fresh id and
        // point the table at it.
        let id = self.program.add_constant(Constant::Val(spec));
        self.constraint_spec_ids.insert(qualified.to_string(), id);
        self.program
            .constraint_types
            .push((qualified.to_string(), id));
        Some(id)
    }

    fn build_named_spec(&mut self, qualified: &str, type_def: &TypeDef) -> Val {
        let display_name = if is_inline_refinement_type(qualified) {
            "<inline>".to_string()
        } else {
            qualified.to_string()
        };
        if let Some(alias) = &type_def.type_alias {
            // An open literal union checks its members' base types, then
            // its `where` clause as any other alias does.
            let base = match (self.open_union_spec(type_def), alias) {
                (Some(spec), _) => spec,
                (None, TypeExpr::Literal(_)) if !type_def.is_open => {
                    self.literal_spec(std::slice::from_ref(alias), Some(qualified))
                }
                (None, TypeExpr::Union(members))
                    if !type_def.is_open
                        && members.iter().all(|m| matches!(m, TypeExpr::Literal(_))) =>
                {
                    self.literal_spec(members, Some(qualified))
                }
                (None, _)
                    if type_def.refinement.is_some()
                        && self.constraint_spec(alias).is_none()
                        && let Some(spec) = self.refined_newtype_spec(alias) =>
                {
                    spec
                }
                (None, _) => self.full_spec(alias),
            };
            return match &type_def.refinement {
                Some(refinement) => self.refine_node(base, refinement, &display_name),
                None => base,
            };
        }
        let invariant = type_def
            .refinement
            .as_ref()
            .map(|r| self.refine_node(node("any", vec![]), r, &display_name))
            .unwrap_or(Val::Null);
        if let Some(fields) = &type_def.fields {
            let mut field_specs = Vec::new();
            for field in fields {
                if let Some(spec) = self.constraint_spec(&field.type_expr) {
                    field_specs.push((Val::from(field.name.name().to_string()), spec));
                }
            }
            return node(
                "struct",
                vec![
                    ("type", Val::from(qualified)),
                    ("fields", Val::map_from_iter(field_specs)),
                    ("invariant", invariant),
                ],
            );
        }
        node(
            "enum",
            vec![("type", Val::from(qualified)), ("invariant", invariant)],
        )
    }

    /// The spec of an argument-list precondition: a refinement of the record
    /// of bound arguments.
    pub(super) fn precondition_spec(&self, refinement: &Refinement) -> Val {
        self.refine_node(
            node("base", vec![("type", Val::from("Map"))]),
            refinement,
            "<inline>",
        )
    }

    /// The fast form of a predicate made only of canonical shapes: bounds,
    /// lengths, `in` and `eq` with literals, and `::hot::regex/is-match` with
    /// a literal pattern, joined by `and`. The VM checks it without calling
    /// the predicate. `None` when any part needs the call.
    fn fast_form(&self, refinement: &Refinement) -> Option<Val> {
        let (namespace, _) = refinement.predicate.rsplit_once('/')?;
        if self.shadowing_namespaces.contains(namespace) {
            return None;
        }
        if self
            .non_canonical_predicates
            .contains(&refinement.predicate)
        {
            return None;
        }
        let (param, body) = self.constraint_predicates.get(&refinement.predicate)?;
        let schema = crate::lang::json_schema::refinement_schema(body, param, &refinement.source);
        if schema.describe || schema.keywords.is_empty() {
            return None;
        }
        Some(Val::map_from_iter(
            schema.keywords.into_iter().map(|(k, v)| (Val::from(k), v)),
        ))
    }

    fn refine_node(&self, base: Val, refinement: &Refinement, constraint: &str) -> Val {
        let mut node = refine_node(base, refinement, constraint);
        if let (Some(fast), Val::Map(entries)) = (self.fast_form(refinement), &mut node) {
            std::sync::Arc::make_mut(entries).insert(Val::from("fast"), fast);
        }
        node
    }

    /// Emit a check of `src` against `type_spec`, returning the register that
    /// holds the checked value (or the `ConstraintError`), or a `Bool` when
    /// `test` is set.
    pub(super) fn emit_constraint_check(
        &mut self,
        src: RegisterId,
        type_spec: Val,
        boundary: &Boundary,
        test: bool,
    ) -> RegisterId {
        let spec = self.constraint_boundary_constant(type_spec, boundary);
        let dest = self.allocate_register();
        self.emit_instruction(Instruction::CheckConstraint {
            dest,
            src,
            spec,
            test,
        });
        dest
    }
}

fn refine_node(base: Val, refinement: &Refinement, constraint: &str) -> Val {
    let location = refinement
        .src
        .as_ref()
        .map(|src| {
            Val::map_from_iter([
                (
                    Val::from("file"),
                    src.file.clone().map(Val::from).unwrap_or(Val::Null),
                ),
                (Val::from("line"), Val::Int(src.line as i64)),
                (Val::from("column"), Val::Int(src.column as i64)),
            ])
        })
        .unwrap_or(Val::Null);
    node(
        "refine",
        vec![
            ("base", base),
            ("pred", Val::from(refinement.predicate.clone())),
            ("constraint", Val::from(constraint)),
            ("source", Val::from(refinement.source.clone())),
            ("location", location),
        ],
    )
}

/// The `where` checks a function signature declares.
pub(super) struct SignatureChecks {
    function: String,
    /// Refined parameters: name, spec, declared type.
    pub(super) params: Vec<(String, Val, String)>,
    /// Primitive parameters: name, spec, declared type, and whether the
    /// parameter is variadic.
    primitive_params: Vec<(String, Val, String, bool)>,
    /// All parameter names, for the precondition's record of arguments.
    param_names: Vec<String>,
    precondition: Option<Val>,
    /// Return spec and declared type.
    pub(super) ret: Option<(Val, String)>,
}

impl Compiler {
    /// What the parameter annotation `annotation` asks of a call. It reads
    /// the same in any namespace, so it's worked out once per text.
    fn param_annotation(&mut self, annotation: &str) -> &ParamAnnotation {
        if !self.param_annotation_reads.contains_key(annotation) {
            self.param_annotation_reads
                .insert(annotation.to_string(), ParamAnnotation::of(annotation));
        }
        &self.param_annotation_reads[annotation]
    }

    /// `FunctionInfo::param_types` for `args`: a parameter declared with a
    /// type a call checks or converts its argument to, rather than `Any` or
    /// a built-in type the body's `CheckParam` checks, is
    /// [`DECLARED_PARAM_TYPE`].
    ///
    /// [`DECLARED_PARAM_TYPE`]: crate::lang::bytecode::DECLARED_PARAM_TYPE
    pub(super) fn declared_param_types(
        &mut self,
        args: &crate::lang::ast::FnArgs,
    ) -> Vec<crate::lang::bytecode::TypeId> {
        args.args
            .iter()
            .map(|arg| {
                let declared = arg
                    .type_annotation
                    .as_deref()
                    .is_some_and(|annotation| self.param_annotation(annotation).declared);
                if declared {
                    crate::lang::bytecode::DECLARED_PARAM_TYPE
                } else {
                    0
                }
            })
            .collect()
    }

    /// The checks a signature needs, or `None` when it has none. `keeps_result`
    /// says the first parameter holds its argument unconsumed, as a `fn match`
    /// with `Result` arms does, so its annotation can't be checked on entry.
    pub(super) fn signature_checks(
        &mut self,
        function_name: &str,
        args: &crate::lang::ast::FnArgs,
        return_type: Option<&str>,
        precondition: Option<&Refinement>,
        keeps_result: bool,
    ) -> Option<SignatureChecks> {
        let mut params = Vec::new();
        let mut primitive_params = Vec::new();
        for (index, arg) in args.args.iter().enumerate() {
            // Lazy parameters are rejected statically (`unsupported-constraint`).
            // A first parameter kept unconsumed is tested by the arms instead.
            if arg.lazy || (keeps_result && index == 0) {
                continue;
            }
            let Some(annotation) = arg.type_annotation.as_deref() else {
                continue;
            };
            let variadic = args.variadic && index + 1 == args.args.len();
            let Some(spec) = self.constraint_spec_for_annotation(annotation) else {
                if let Some(spec) = self.param_annotation(annotation).plain_spec.clone() {
                    primitive_params.push((
                        arg.var.sym.name().to_string(),
                        spec,
                        self.display_annotation(annotation),
                        variadic,
                    ));
                }
                continue;
            };
            // A variadic parameter's annotation types each of its values.
            let spec = if variadic {
                node("vec", vec![("elem", spec)])
            } else {
                spec
            };
            params.push((
                arg.var.sym.name().to_string(),
                spec,
                self.display_annotation(annotation),
            ));
        }
        let precondition = precondition.map(|r| self.precondition_spec(r));
        let ret = return_type.and_then(|annotation| {
            self.constraint_spec_for_annotation(annotation)
                .map(|spec| (spec, self.display_annotation(annotation)))
        });
        if params.is_empty()
            && primitive_params.is_empty()
            && precondition.is_none()
            && ret.is_none()
        {
            return None;
        }
        let function = if function_name.starts_with("::") {
            function_name.to_string()
        } else {
            format!("{}/{}", self.current_namespace, function_name)
        };
        Some(SignatureChecks {
            function,
            params,
            primitive_params,
            param_names: args
                .args
                .iter()
                .map(|a| a.var.sym.name().to_string())
                .collect(),
            precondition,
            ret,
        })
    }

    /// Check each primitive parameter, then each refined one, rebinding it to
    /// the checked value, then the argument-list precondition. A failure
    /// returns its `Err` before the body runs.
    pub(super) fn emit_signature_prologue(
        &mut self,
        checks: &SignatureChecks,
    ) -> Result<(), String> {
        for (name, spec, annotation, each) in &checks.primitive_params {
            let var_name = self
                .program
                .add_constant(Constant::Val(Val::from(name.as_str())));
            let boundary = Boundary {
                function: Some(&checks.function),
                parameter: Some(name),
                declared_type: Some(annotation),
                ..Boundary::new("parameter")
            };
            let mask = spec_mask(spec);
            let type_spec = if *each {
                node("vec", vec![("elem", spec.clone())])
            } else {
                spec.clone()
            };
            let spec = self.constraint_boundary_constant(type_spec, &boundary);
            self.emit_instruction(Instruction::CheckParam {
                var_name,
                spec,
                mask,
                each: *each,
            });
        }
        for (name, spec, annotation) in &checks.params {
            let var_name = self
                .program
                .add_constant(Constant::Val(Val::from(name.as_str())));
            let reg = self.allocate_register();
            self.emit_instruction(Instruction::LoadVar {
                dest: reg,
                var_name,
            });
            let index = checks.param_names.iter().position(|n| n == name);
            let boundary = Boundary {
                function: Some(&checks.function),
                parameter: Some(name),
                declared_type: Some(annotation),
                proof: self
                    .current_function_id
                    .zip(index)
                    .filter(|(_, index)| *index < 64),
                ..Boundary::new("parameter")
            };
            let checked = self.emit_constraint_check(reg, spec.clone(), &boundary, false);
            self.emit_instruction(Instruction::ReturnIfErr { src: checked });
            self.emit_instruction(Instruction::StoreVar {
                var_name,
                value: checked,
            });
        }
        if let Some(spec) = &checks.precondition {
            let record = crate::lang::ast::Value::Val(
                Val::map_from_iter(checks.param_names.iter().map(|name| {
                    (
                        Val::from(name.as_str()),
                        Val::Box(Box::new(crate::lang::ast::AstNode(
                            crate::lang::ast::Value::Ref(crate::lang::ast::Ref::Var(
                                crate::lang::ast::VarRef {
                                    var: crate::lang::ast::Var {
                                        sym: crate::lang::ast::Sym::String(name.clone()),
                                        deep_set: None,
                                        deep_path: None,
                                        meta: None,
                                        type_annotation: None,
                                        src: None,
                                    },
                                    src: None,
                                },
                            )),
                        ))),
                    )
                })),
                None,
            );
            let reg = self.compile_value(&record)?;
            let boundary = Boundary {
                function: Some(&checks.function),
                ..Boundary::new("arguments")
            };
            let checked = self.emit_constraint_check(reg, spec.clone(), &boundary, false);
            self.emit_instruction(Instruction::ReturnIfErr { src: checked });
        }
        Ok(())
    }

    /// Check a successful return value; an `Err` passes through unchanged.
    pub(super) fn emit_return_check(
        &mut self,
        checks: &SignatureChecks,
        result: RegisterId,
    ) -> RegisterId {
        let Some((spec, annotation)) = &checks.ret else {
            return result;
        };
        let boundary = Boundary {
            function: Some(&checks.function),
            declared_type: Some(annotation),
            ..Boundary::new("return")
        };
        self.emit_constraint_check(result, spec.clone(), &boundary, false)
    }

    /// Check a typed binding's value against its declared type's
    /// constraints, returning the register to store.
    pub(super) fn constrain_binding(
        &mut self,
        var: &crate::lang::ast::Var,
        value: &crate::lang::ast::Value,
        reg: RegisterId,
    ) -> RegisterId {
        let Some(annotation) = var.type_annotation.clone() else {
            return reg;
        };
        let Some(spec) = self.constraint_spec_for_annotation(&annotation) else {
            return reg;
        };
        if self.is_proven(value, &spec) {
            return reg;
        }
        let declared_type = self.display_annotation(&annotation);
        let boundary = Boundary {
            binding: Some(var.sym.name()),
            declared_type: Some(&declared_type),
            ..Boundary::new("binding")
        };
        self.emit_constraint_check(reg, spec, &boundary, false)
    }
}

impl Compiler {
    /// A type annotation for messages: an inline refinement shows as
    /// `Base where predicate` rather than its hidden alias name.
    pub(super) fn display_annotation(&self, annotation: &str) -> String {
        if !annotation.contains(WHERE_TYPE_PREFIX) {
            return annotation.to_string();
        }
        match parse_type_annotation(annotation) {
            Some(type_expr) => self.display_type(&type_expr),
            None => annotation.to_string(),
        }
    }

    fn display_type(&self, type_expr: &TypeExpr) -> String {
        let join = |types: &[TypeExpr], separator: &str| {
            types
                .iter()
                .map(|t| self.display_type(t))
                .collect::<Vec<_>>()
                .join(separator)
        };
        match type_expr {
            TypeExpr::Named(name) | TypeExpr::Simple(name) if is_inline_refinement_type(name) => {
                match self
                    .resolve_constraint_type(name)
                    .and_then(|qualified| self.constraint_type_defs.get(&qualified))
                {
                    Some(TypeDef {
                        type_alias: Some(base),
                        refinement: Some(refinement),
                        ..
                    }) => format!("{} where {}", self.display_type(base), refinement.source),
                    _ => name.clone(),
                }
            }
            TypeExpr::Generic(name, params) => format!("{}<{}>", name, join(params, ", ")),
            TypeExpr::Optional(inner) => format!("{}?", self.display_type(inner)),
            TypeExpr::Union(members) => join(members, " | "),
            other => other.to_string(),
        }
    }

    /// The constant for a `CheckConstraint` at a boundary.
    pub(super) fn constraint_boundary_constant(
        &mut self,
        type_spec: Val,
        boundary: &Boundary,
    ) -> ConstantId {
        let mut entries = vec![
            (Val::from("type"), type_spec),
            (Val::from("boundary"), Val::from(boundary.kind)),
        ];
        for (key, value) in [
            ("function", boundary.function),
            ("parameter", boundary.parameter),
            ("binding", boundary.binding),
            ("declared-type", boundary.declared_type),
        ] {
            if let Some(value) = value {
                entries.push((Val::from(key), Val::from(value)));
            }
        }
        if let Some((function, index)) = boundary.proof {
            entries.push((
                Val::from("proof"),
                Val::vec(vec![Val::Int(i64::from(function)), Val::Int(index as i64)]),
            ));
        }
        self.program
            .add_constant(Constant::Val(Val::map_from_iter(entries)))
    }

    /// An open literal union's spec: its values are plain values of the
    /// members' base types, and any value of those types is accepted.
    fn open_union_spec(&mut self, type_def: &TypeDef) -> Option<Val> {
        if !type_def.is_open {
            return None;
        }
        let members = match type_def.type_alias.as_ref()? {
            TypeExpr::Union(members) => members.clone(),
            literal @ TypeExpr::Literal(_) => vec![literal.clone()],
            _ => return None,
        };
        let mut bases: Vec<&str> = Vec::new();
        for member in &members {
            let TypeExpr::Literal(literal) = member else {
                return None;
            };
            let base = match literal {
                LiteralType::Str(_) => "Str",
                LiteralType::Int(_) => "Int",
                LiteralType::Dec(_) => "Dec",
                LiteralType::Bool(_) => "Bool",
                LiteralType::Null => "Null",
            };
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
        let specs: Vec<Val> = bases
            .into_iter()
            .map(|base| node("base", vec![("type", Val::from(base))]))
            .collect();
        Some(match specs.len() {
            1 => specs.into_iter().next().unwrap_or(Val::Null),
            _ => node("union", vec![("members", Val::vec(specs))]),
        })
    }

    /// The boundary constant for a constrained type's constructor, or `None`
    /// when the type has no constraints. An open literal union counts: its
    /// constructor checks the base type and keeps the value plain.
    pub(super) fn constructor_check_constant(&mut self, qualified: &str) -> Option<ConstantId> {
        let open_union = self
            .constraint_type_defs
            .get(qualified)
            .is_some_and(|t| t.is_open && Self::is_literal_union(t));
        if !open_union && !self.type_is_constrained(qualified, &mut AHashSet::new()) {
            return None;
        }
        self.named_spec_id(qualified)?;
        let spec = node("named", vec![("type", Val::from(qualified))]);
        let boundary = Boundary {
            declared_type: Some(qualified),
            ..Boundary::new("constructor")
        };
        Some(self.constraint_boundary_constant(spec, &boundary))
    }

    /// Register the spec of a variant whose payload or enum has
    /// constraints, so an update of a variant value checks them. The result
    /// is the enum's constructor check, for the variant's constructor.
    pub(super) fn register_variant_spec(
        &mut self,
        enum_name: &str,
        variant_type: &str,
        payload: Option<&str>,
    ) -> Option<ConstantId> {
        let enum_check = self.constructor_check_constant(enum_name);
        if self.constraint_spec_ids.contains_key(variant_type) {
            return enum_check;
        }
        let payload_spec = payload.and_then(|p| self.constraint_spec_for_annotation(p));
        if payload_spec.is_none() && enum_check.is_none() {
            return None;
        }
        let enum_spec = if enum_check.is_some() {
            node("named", vec![("type", Val::from(enum_name))])
        } else {
            Val::Null
        };
        let spec = node(
            "variant",
            vec![
                ("type", Val::from(variant_type)),
                ("payload", payload_spec.unwrap_or(Val::Null)),
                ("enum", enum_spec),
            ],
        );
        let id = self.program.add_constant(Constant::Val(spec));
        self.constraint_spec_ids
            .insert(variant_type.to_string(), id);
        self.program
            .constraint_types
            .push((variant_type.to_string(), id));
        enum_check
    }

    /// A refinement alias (`Port type Int where …`) or a literal union
    /// (`Fruit type "apple" | "banana"`, closed or open): its values stay
    /// plain base values.
    pub(super) fn is_constrained_alias(type_def: &TypeDef) -> bool {
        (type_def.type_alias.is_some() && type_def.refinement.is_some())
            || Self::is_literal_union(type_def)
    }

    /// A constrained alias, or an alias composed of them, literals and base
    /// types (`Day type Weekday | Weekend`), by qualified name: its values
    /// stay plain base values, so its constructor, `match` arms and
    /// `is-type` check them against its constraints.
    pub(super) fn is_plain_alias(&self, qualified: &str) -> bool {
        self.composed_aliases.contains(qualified)
            || self
                .constraint_type_defs
                .get(qualified)
                .is_some_and(Self::is_constrained_alias)
    }

    fn is_literal_union(type_def: &TypeDef) -> bool {
        match &type_def.type_alias {
            Some(TypeExpr::Literal(_)) => true,
            Some(TypeExpr::Union(members)) => {
                members.iter().all(|m| matches!(m, TypeExpr::Literal(_)))
            }
            _ => false,
        }
    }

    /// The spec of a refinement alias or literal union, or an alias composed
    /// of them, for a `match` arm that guards on it.
    pub(super) fn untagged_alias_spec(&mut self, qualified: &str) -> Option<Val> {
        if !self.is_plain_alias(qualified) {
            return None;
        }
        self.named_spec_id(qualified)?;
        Some(node("named", vec![("type", Val::from(qualified))]))
    }

    /// Whether a value of `qualified` comes only from its constructor: a record
    /// with fields, an enum, or a type declared over a built-in one. A field of
    /// that type can't just wrap what it was given.
    pub(super) fn is_constructed_type(&self, qualified: &str) -> bool {
        self.constraint_type_defs.get(qualified).is_some_and(|def| {
            def.variants.is_some()
                || def.fields.as_ref().is_some_and(|f| !f.is_empty())
                || self
                    .declared_base_spec(namespace_of(qualified), def)
                    .is_some()
        })
    }

    /// Whether `qualified` is an enum with no variants but those it declares.
    pub(super) fn is_closed_enum(&self, qualified: &str) -> bool {
        self.constraint_type_defs
            .get(qualified)
            .is_some_and(|def| def.variants.is_some() && !def.is_open)
    }

    /// The check of what a type declared over a built-in one holds, as for
    /// `Meters type Int` or `Distance type Meters` over it; `None` for any
    /// other type, such as one over `Any`, `Fn` or a record.
    /// `namespace` is the one that declares `type_def`; each type of the
    /// chain names the next in its own.
    pub(super) fn declared_base_spec(&self, namespace: &str, type_def: &TypeDef) -> Option<Val> {
        let mut seen = AHashSet::new();
        let mut alias = type_def.type_alias.as_ref()?;
        let mut namespace = namespace.to_string();
        loop {
            match alias {
                TypeExpr::Simple(name) | TypeExpr::Named(name) if !is_base_type_name(name) => {
                    let qualified = self.resolve_constraint_type_in(name, &namespace)?;
                    let declared = self.constraint_type_defs.get(&qualified)?;
                    alias = declared.type_alias.as_ref()?;
                    namespace = namespace_of(&qualified).to_string();
                    if !seen.insert(qualified) {
                        return None;
                    }
                }
                _ => return plain_field_spec(alias),
            }
        }
    }

    /// How to build what a type over a built-in one holds, where that takes
    /// more than its check: `Circles type Vec<Circle>` builds each `Circle`.
    /// Over another declared type it's that type's constructor, which builds
    /// its contents in the namespace that declares them.
    pub(super) fn declared_contents_info(
        &self,
        namespace: &str,
        type_def: &TypeDef,
    ) -> Option<Val> {
        self.declared_base_spec(namespace, type_def)?;
        let alias = type_def.type_alias.as_ref()?;
        let info = self.build_field_type_info_from_expr(alias, false);
        let builds = match alias {
            TypeExpr::Simple(name) | TypeExpr::Named(name) => self.builds_declared_contents(name),
            _ => Self::builds_contents(&info),
        };
        builds.then_some(info)
    }

    /// Whether the type `name` is one over a built-in one whose constructor
    /// builds what it holds, as worked out where it's declared (what it
    /// holds is named there).
    pub(super) fn builds_declared_contents(&self, name: &str) -> bool {
        self.resolve_constraint_type(name)
            .is_some_and(|qualified| self.contents_builders.contains(&qualified))
    }

    /// Whether this type info builds the items of a `Vec` or values of a
    /// `Map`, for itself or a member of its union.
    fn builds_contents(type_info: &Val) -> bool {
        let Val::Map(entries) = type_info else {
            return false;
        };
        match entries.get(&Val::from("$union")) {
            Some(Val::Vec(members)) => members.iter().any(Self::builds_contents),
            _ => {
                entries.contains_key(&Val::from("$item_type"))
                    || entries.contains_key(&Val::from("$value_type"))
            }
        }
    }

    /// What the declaration of `qualified` makes it, as its constructor
    /// builds its values (see `TypeKind`); `None` for a declaration that only
    /// adds constructors to a type declared elsewhere.
    pub(super) fn type_meta_of(&self, qualified: &str, type_def: &TypeDef) -> Option<TypeMeta> {
        if is_constructor_only(type_def) {
            // Declared only by constructors, here and in every other
            // declaration of the namespace: its values are what its
            // constructors build through its default one.
            let declared = self.constraint_type_defs.get(qualified).unwrap_or(type_def);
            if !is_constructor_only(declared) {
                return None;
            }
            return Some(TypeMeta {
                kind: constructor_only_kind(qualified, declared)?,
                refined: false,
                open: false,
            });
        }
        let kind = if let Some(variants) = &type_def.variants {
            TypeKind::Enum {
                variants: variants.iter().map(|v| v.name.name().to_string()).collect(),
            }
        } else if type_def.fields.is_some() {
            TypeKind::Struct { info: None }
        } else {
            let alias = type_def.type_alias.as_ref()?;
            // A refinement, a literal union or an alias composed of them
            // keeps its values plain; another type over a built-in one tags
            // them.
            let plain =
                self.constraint_type_defs.contains_key(qualified) && self.is_plain_alias(qualified);
            match (plain, self.newtype_base(namespace_of(qualified), type_def)) {
                (false, Some(base)) => TypeKind::Newtype {
                    base: base.to_string(),
                },
                _ => match alias {
                    TypeExpr::Union(members) => TypeKind::Union {
                        members: members.iter().map(|m| self.qualify_type_expr(m)).collect(),
                    },
                    other => TypeKind::Alias {
                        target: self.qualify_type_expr(other),
                    },
                },
            }
        };
        Some(TypeMeta {
            kind,
            refined: type_def.refinement.is_some(),
            open: type_def.is_open,
        })
    }

    /// An annotation with each declared type in it qualified.
    fn qualify_type_expr(&self, type_expr: &TypeExpr) -> String {
        match type_expr {
            TypeExpr::Simple(name) | TypeExpr::Named(name) if !is_base_type_name(name) => self
                .resolve_constraint_type(name)
                .unwrap_or_else(|| name.clone()),
            TypeExpr::Optional(inner) => format!("{}?", self.qualify_type_expr(inner)),
            TypeExpr::Union(members) => members
                .iter()
                .map(|m| self.qualify_type_expr(m))
                .collect::<Vec<_>>()
                .join(" | "),
            other => other.to_string(),
        }
    }

    /// The built-in annotation a type over one holds, following other such
    /// types as `declared_base_spec` does; also `Any` and `Fn`, which the
    /// constructor wraps as they are.
    fn newtype_base(&self, namespace: &str, type_def: &TypeDef) -> Option<TypeExpr> {
        let mut seen = AHashSet::new();
        let mut alias = type_def.type_alias.as_ref()?;
        let mut namespace = namespace.to_string();
        loop {
            match alias {
                TypeExpr::Any => return Some(TypeExpr::Any),
                TypeExpr::Simple(name) | TypeExpr::Named(name) if name == "Any" || name == "Fn" => {
                    return Some(alias.clone());
                }
                TypeExpr::Simple(name) | TypeExpr::Named(name) if !is_base_type_name(name) => {
                    let qualified = self.resolve_constraint_type_in(name, &namespace)?;
                    let declared = self.constraint_type_defs.get(&qualified)?;
                    alias = declared.type_alias.as_ref()?;
                    namespace = namespace_of(&qualified).to_string();
                    if !seen.insert(qualified) {
                        return None;
                    }
                }
                _ => return plain_field_spec(alias).is_some().then(|| alias.clone()),
            }
        }
    }

    /// What a refinement declared in the current namespace refines, when
    /// that's a type whose values its constructor builds (a record, an enum,
    /// a type over a built-in one): `Draft` for `d: Draft where …`.
    pub(super) fn refinement_target(&self, name: &str) -> Option<TypeExpr> {
        let qualified = self.resolve_constraint_type(name)?;
        let (namespace, _) = qualified.rsplit_once('/')?;
        if namespace != self.current_namespace {
            return None;
        }
        let type_def = self.constraint_type_defs.get(&qualified)?;
        type_def.refinement.as_ref()?;
        let target = type_def.type_alias.as_ref()?;
        let (TypeExpr::Simple(target_name) | TypeExpr::Named(target_name)) = target else {
            return None;
        };
        if is_base_type_name(target_name) || target_name == "Any" {
            return None;
        }
        let target_qualified = self.resolve_constraint_type(target_name)?;
        (!self.is_plain_alias(&target_qualified) && self.is_constructed_type(&target_qualified))
            .then(|| target.clone())
    }

    /// Whether a type name resolves to a constrained alias, or an alias
    /// composed of them.
    pub(super) fn names_constrained_alias(&self, name: &str) -> bool {
        self.resolve_constraint_type(name)
            .is_some_and(|qualified| self.is_plain_alias(&qualified))
    }
}
