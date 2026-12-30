//! Static checks for `where` constraints. They run on every compile, so
//! `hot check`, the LSP and `hot run` report the same diagnostics.
//!
//! - `impure-constraint`: a predicate reaches a native that isn't pure.
//! - `constraint-not-bool`: a predicate's result is definitely not a `Bool`.
//! - `unsupported-constraint`: a refined `lazy` parameter, or a precondition
//!   on a signature with `lazy` parameters.
//! - `constraint-violation`: a literal that bounded constant evaluation
//!   proves fails its constraint.
//! - `unknown-literal` (warning): a literal outside an open union's known
//!   values.
//! - `where-changes-representation` (warning): a refined primitive type used
//!   with `is-type` or as a `match` arm. Its values are untagged, so those
//!   checks run the predicate instead of comparing a tag.
//! - `invalid-registry-auth`: a literal `registry-auth` of a box
//!   configuration that is anything but `{secret: Str}`, so a registry token
//!   is never written into source.
//! - `circular-type-reference`: a type defined in terms of itself, such as
//!   `A type B | "x"` with `B type A`. No value could be checked against it.

use crate::val::ValIndexMap;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;

use super::constraint_specs::is_constructor_only;
use super::core_registry::CoreVariableRegistry;
use super::local_names;
use super::refinements::error_location;
use crate::lang::ast::{
    AstNode, BuiltinType, DeepPath, Flow, FlowType, FnArgs, FnCall, FnDef, LiteralType, MatchArm,
    NamespaceAliases, NsRef, Program, Ref, Refinement, Source, TemplatePart, TypeDef, TypeExpr,
    Value, Var, VarRef, WHERE_TYPE_PREFIX, is_inline_refinement_type, is_where_predicate,
};
use crate::lang::errors::{CompilerError, ErrorLocation};
use crate::lang::hot::libmap::is_pure_native;
use crate::lang::parser::parse_type_annotation;
use crate::val::Val;

/// Diagnostics from the constraint checks.
#[derive(Default)]
pub(crate) struct ConstraintDiagnostics {
    pub errors: Vec<CompilerError>,
    pub warnings: Vec<CompilerError>,
}

/// Run every static constraint check on a lowered program.
pub(crate) fn check_constraints(
    program: &Program,
    core: &CoreVariableRegistry,
) -> ConstraintDiagnostics {
    let index = Index::new(program, core);
    let mut out = ConstraintDiagnostics::default();
    index.check_alias_cycles(&mut out);
    index.check_predicates(&mut out);
    index.check_signatures(&mut out);
    index.check_literals(program, &mut out);
    out
}

const PURITY_HELP: &str = "a predicate must be deterministic and free of side effects: no clock, \
     randomness, environment, context, files, stores, HTTP, events, tasks or sockets";

fn diagnostic(
    code: &'static str,
    message: String,
    help: Option<&str>,
    warning: bool,
    location: Option<ErrorLocation>,
) -> CompilerError {
    CompilerError::Constraint {
        code,
        message,
        help: help.map(str::to_string),
        warning,
        location,
    }
}

/// Visit `value` and everything inside it.
fn walk<'v>(value: &'v Value, visit: &mut dyn FnMut(&'v Value)) {
    visit(value);
    match value {
        Value::FnCall(call) => {
            walk(&call.function, visit);
            for arg in &call.args {
                walk(&arg.value, visit);
            }
        }
        Value::Flow(flow) | Value::CondDefault(flow) => {
            for expr in &flow.expressions {
                walk(expr, visit);
            }
        }
        Value::Cond(_, condition, flow) => {
            walk(condition, visit);
            for expr in &flow.expressions {
                walk(expr, visit);
            }
        }
        Value::Lambda(lambda) => walk(&lambda.body, visit),
        Value::Fn(defs) => {
            for def in defs {
                walk(&def.body, visit);
            }
        }
        Value::TypeDef(def) => {
            for ctor in def.constructor_functions.iter().flatten() {
                walk(&ctor.body, visit);
            }
            for arrow in def.implementations.iter().flatten() {
                walk(&arrow.implementation, visit);
            }
        }
        Value::TypeImplementation(arrow) => walk(&arrow.implementation, visit),
        Value::MultipleValues(values) => {
            for value in values {
                walk(value, visit);
            }
        }
        Value::TemplateLiteral(template) => {
            for part in &template.parts {
                if let TemplatePart::Expression(expr) = part {
                    walk(expr, visit);
                }
            }
        }
        Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => walk(inner, visit),
        Value::Match(m) => {
            walk(&m.value, visit);
            for arm in &m.arms {
                walk_match_arm(arm, visit);
            }
        }
        Value::MatchArm(arm) => walk_match_arm(arm, visit),
        Value::MapWithSpread {
            base_entries,
            spread_entries,
        } => {
            for value in base_entries.values() {
                walk_val(value, visit);
            }
            for (_, value) in spread_entries {
                walk(value, visit);
            }
        }
        Value::Val(val, _) => walk_val(val, visit),
        _ => {}
    }
}

fn walk_match_arm<'v>(arm: &'v MatchArm, visit: &mut dyn FnMut(&'v Value)) {
    if let Some(literal) = &arm.value_literal {
        walk(literal, visit);
    }
    for alt in &arm.alternatives {
        if let Some(literal) = &alt.value_literal {
            walk(literal, visit);
        }
    }
    walk(&arm.body, visit);
}

/// [`walk`] over the expressions a literal's entry holds.
pub(super) fn walk_val<'v>(val: &'v Val, visit: &mut dyn FnMut(&'v Value)) {
    match val {
        Val::Box(boxed) => {
            if let Some(node) = boxed.as_any().downcast_ref::<AstNode>() {
                walk(&node.0, visit);
            } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                walk(&call.function, visit);
                for arg in &call.args {
                    walk(&arg.value, visit);
                }
            }
        }
        Val::Vec(items) => {
            for item in items.iter() {
                walk_val(item, visit);
            }
        }
        Val::Map(entries) => {
            for value in entries.values() {
                walk_val(value, visit);
            }
        }
        _ => {}
    }
}

/// What is around a value `LocalsWalk` visits.
struct Around<'w, 'v> {
    /// The variables of the bodies and blocks around it, innermost last.
    locals: &'w [&'v str],
    /// For a pipe stage, the value piped into it: the pipe's head, or
    /// `None` for what an earlier stage gave.
    piped: Option<Option<&'v Value>>,
}

impl Around<'_, '_> {
    /// Whether a variable in scope takes the name `function` calls, so the
    /// call is to that and not to what the namespace declares.
    fn shadows(&self, function: &Value) -> bool {
        matches!(function, Value::Ref(Ref::Var(called))
            if self.locals.contains(&called.var.sym.name()))
    }
}

/// Visit what `walk` does, with what is around each value. `value` is the
/// body of a function with the parameters `args`, or a value of its own.
fn walk_with_locals<'v>(
    args: Option<&'v FnArgs>,
    value: &'v Value,
    visit: &mut dyn FnMut(&'v Value, &Around<'_, 'v>),
) {
    let args = args.into_iter().flat_map(|args| &args.args);
    LocalsWalk {
        locals: args.map(|arg| arg.var.sym.name()).collect(),
        visit,
    }
    .value(value, None);
}

/// The state of `walk_with_locals`.
struct LocalsWalk<'v, 'f> {
    locals: Vec<&'v str>,
    visit: &'f mut dyn FnMut(&'v Value, &Around<'_, 'v>),
}

impl<'v> LocalsWalk<'v, '_> {
    fn visit(&mut self, value: &'v Value, piped: Option<Option<&'v Value>>) {
        (self.visit)(
            value,
            &Around {
                locals: &self.locals,
                piped,
            },
        );
    }

    /// Walk what `walk` leaves in a scope of its own.
    fn scoped(&mut self, walk: impl FnOnce(&mut Self)) {
        let mark = self.locals.len();
        walk(self);
        self.locals.truncate(mark);
    }

    fn def(&mut self, def: &'v FnDef) {
        self.scoped(|this| {
            this.locals
                .extend(def.args.args.iter().map(|arg| arg.var.sym.name()));
            this.value(&def.body, None);
        });
    }

    fn value(&mut self, value: &'v Value, piped: Option<Option<&'v Value>>) {
        self.visit(value, piped);
        match value {
            Value::FnCall(call) => self.call(call),
            Value::Flow(flow) => self.flow(flow),
            // A branch's variables end with it.
            Value::CondDefault(flow) => self.scoped(|this| this.flow(flow)),
            Value::Cond(_, condition, flow) => {
                self.value(condition, None);
                self.scoped(|this| this.flow(flow));
            }
            Value::Lambda(lambda) => self.scoped(|this| {
                this.locals
                    .extend(lambda.args.args.iter().map(|arg| arg.var.sym.name()));
                this.value(&lambda.body, None);
            }),
            Value::Fn(defs) => defs.iter().for_each(|def| self.def(def)),
            Value::TypeDef(def) => {
                for ctor in def.constructor_functions.iter().flatten() {
                    self.def(ctor);
                }
                for arrow in def.implementations.iter().flatten() {
                    self.value(&arrow.implementation, None);
                }
            }
            Value::TypeImplementation(arrow) => self.value(&arrow.implementation, None),
            Value::MultipleValues(values) => match local_binding(values) {
                Some((target, bound)) => {
                    self.visit(&values[0], None);
                    self.binding(target, bound);
                }
                None => values.iter().for_each(|value| self.value(value, None)),
            },
            Value::TemplateLiteral(template) => {
                for part in &template.parts {
                    if let TemplatePart::Expression(expr) = part {
                        self.value(expr, None);
                    }
                }
            }
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => self.value(inner, None),
            Value::Match(m) => {
                self.value(&m.value, None);
                m.arms.iter().for_each(|arm| self.arm(arm));
            }
            Value::MatchArm(arm) => self.arm(arm),
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                base_entries.values().for_each(|value| self.val(value));
                for (_, value) in spread_entries {
                    self.value(value, None);
                }
            }
            Value::Val(val, _) => self.val(val),
            _ => {}
        }
    }

    fn call(&mut self, call: &'v FnCall) {
        self.value(&call.function, None);
        for arg in &call.args {
            self.scoped(|this| this.value(&arg.value, None));
        }
    }

    /// A block. What it binds stays in scope after it, as the caller ends
    /// the branch or body the block is in.
    fn flow(&mut self, flow: &'v Flow) {
        if flow.flow_type == FlowType::Pipe {
            for (i, stage) in flow.expressions.iter().enumerate() {
                let head = flow.expressions.first().filter(|_| i == 1);
                self.value(stage, (i > 0).then_some(head));
            }
            return;
        }
        let is_parallel = is_parallel(flow);
        let mut i = 0;
        while is_parallel && i < flow.expressions.len() {
            // The bindings of a `parallel` block read each other in any
            // order.
            let (statement, next) = statement_at(&flow.expressions, i);
            if let Statement::Binding(target, bound) = statement {
                self.bind(target, bound);
            }
            i = next;
        }
        let mut i = 0;
        while i < flow.expressions.len() {
            let (statement, next) = statement_at(&flow.expressions, i);
            match statement {
                Statement::Binding(target, bound) => {
                    // The reference alone, or the pair with its reference.
                    self.visit(&flow.expressions[i], None);
                    if let Value::MultipleValues(values) = &flow.expressions[i] {
                        self.visit(&values[0], None);
                    }
                    self.binding(target, bound);
                }
                Statement::Other(expr) => self.value(expr, None),
            }
            i = next;
        }
    }

    fn binding(&mut self, target: &'v VarRef, bound: &'v Value) {
        // A lambda may call itself by the name being bound. Any other value
        // is read before the name is the block's.
        if matches!(bound, Value::Lambda(_)) {
            self.bind(target, bound);
            self.value(bound, None);
        } else {
            self.value(bound, None);
            self.bind(target, bound);
        }
    }

    /// Put a binding's name in scope. A function or type a block declares is
    /// a declaration, found by its name, and a deep set binds nothing.
    fn bind(&mut self, target: &'v VarRef, bound: &'v Value) {
        if !matches!(bound, Value::Fn(_) | Value::TypeDef(_)) && target.var.deep_set.is_none() {
            self.locals.push(target.var.sym.name());
        }
    }

    fn arm(&mut self, arm: &'v MatchArm) {
        let alternatives = arm.alternatives.iter().map(|alt| &alt.value_literal);
        for literal in std::iter::once(&arm.value_literal)
            .chain(alternatives)
            .flatten()
        {
            self.value(literal, None);
        }
        self.scoped(|this| {
            this.locals.extend(arm.binding.as_deref());
            this.value(&arm.body, None);
        });
    }

    fn val(&mut self, val: &'v Val) {
        match val {
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any().downcast_ref::<AstNode>() {
                    self.value(&node.0, None);
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    self.call(call);
                }
            }
            Val::Vec(items) => items.iter().for_each(|item| self.val(item)),
            Val::Map(entries) => entries.values().for_each(|value| self.val(value)),
            _ => {}
        }
    }
}

/// A literal value, when `value` is one.
fn literal(value: &Value) -> Option<&Val> {
    match value {
        Value::Val(val, _) => scalar_literal(val),
        _ => None,
    }
}

/// Whether an annotation that names only built-in types (`Str`,
/// `Int | Null`) rules out a literal of another kind. A whole Dec is an Int
/// and an Int a Dec, as a parameter converts them. Other types are left to
/// `literal_problem`.
fn literal_kind_rules_out(ty: &TypeExpr, literal: &Val) -> bool {
    let fits = |name: &str| match name.rsplit('/').next().unwrap_or(name) {
        "Int" => {
            matches!(literal, Val::Int(_)) || matches!(literal, Val::Dec(d) if d.floor() == *d)
        }
        "Dec" => matches!(literal, Val::Int(_) | Val::Dec(_)),
        "Str" => matches!(literal, Val::Str(_)),
        "Bool" => matches!(literal, Val::Bool(_)),
        "Null" => matches!(literal, Val::Null),
        _ => false,
    };
    let builtin = |name: &str| {
        matches!(
            name.rsplit('/').next().unwrap_or(name),
            "Int" | "Dec" | "Str" | "Bool" | "Null" | "Vec" | "Map" | "Bytes"
        )
    };
    match ty {
        TypeExpr::Simple(name) | TypeExpr::Named(name) => builtin(name) && !fits(name),
        TypeExpr::Builtin(b) => !fits(&b.to_string()),
        TypeExpr::Generic(name, _) => matches!(name.as_str(), "Vec" | "Map"),
        TypeExpr::Optional(inner) => {
            !matches!(literal, Val::Null) && literal_kind_rules_out(inner, literal)
        }
        TypeExpr::Union(members) => members.iter().all(|m| literal_kind_rules_out(m, literal)),
        TypeExpr::Literal(_) | TypeExpr::Any => false,
    }
}

/// A scalar literal, when a Map literal's entry is one.
fn scalar_literal(val: &Val) -> Option<&Val> {
    match val {
        Val::Int(_) | Val::Dec(_) | Val::Str(_) | Val::Bool(_) | Val::Null => Some(val),
        Val::Box(boxed) => match boxed.as_any().downcast_ref::<AstNode>() {
            Some(AstNode(value)) => literal(value),
            None => None,
        },
        _ => None,
    }
}

/// The reference and value of a local binding, `name value`: as in the
/// compiler, two values whose first is a reference.
fn local_binding(values: &[Value]) -> Option<(&VarRef, &Value)> {
    match values {
        [Value::Ref(Ref::Var(var_ref)), value] => Some((var_ref, value)),
        _ => None,
    }
}

/// The payload annotation of the enum variant a call names, as `Hours` in
/// `Due.Hours(0)`.
fn variant_payload<'t>(function: &Value, type_def: &'t TypeDef) -> Option<&'t str> {
    let Value::Ref(Ref::Var(var_ref)) = function else {
        return None;
    };
    let Some(DeepPath::Key(variant)) = &var_ref.var.deep_path else {
        return None;
    };
    type_def
        .variants
        .as_ref()?
        .iter()
        .find(|v| v.name.name() == variant)?
        .type_ref
        .as_deref()
}

/// The entries of a Map literal, when `val` is one.
fn map_literal(val: &Val) -> Option<&ValIndexMap> {
    match val {
        Val::Map(entries) => Some(entries),
        Val::Box(boxed) => match boxed.as_any().downcast_ref::<AstNode>() {
            Some(AstNode(Value::Val(val, _))) => map_literal(val),
            _ => None,
        },
        _ => None,
    }
}

/// The `registry-auth` value a literal argument gives `::hot::box/start`,
/// `BoxConf` or `BoxRegistryAuth`.
fn registry_auth_arg<'v>(callee_ns: &str, callee: &str, arg: &'v Value) -> Option<&'v Val> {
    if callee_ns != "::hot::box" {
        return None;
    }
    let Value::Val(val, _) = arg else {
        return None;
    };
    match callee {
        "BoxRegistryAuth" => Some(val),
        "BoxConf" | "start" => map_literal(val)?.get(&Val::from("registry-auth")),
        _ => None,
    }
}

/// `registry-auth` names a context secret and holds nothing else, so a
/// registry token can't be written into source. Messages never repeat the
/// literal: it may be the token.
fn check_registry_auth(
    value: &Val,
    location: Option<ErrorLocation>,
    out: &mut ConstraintDiagnostics,
) {
    const HELP: &str = "keep the registry, username and token in a context secret \
         (::hot::ctx/set-secret, or the environment's context variables) and write \
         `registry-auth: {secret: \"<its name>\"}`";
    let problem = if let Some(entries) = map_literal(value) {
        // A spread or computed key makes the map's shape a run-time matter.
        if entries.keys().any(|key| !matches!(key, Val::Str(_))) {
            return;
        }
        let extra = entries.keys().find_map(|key| match key {
            Val::Str(key) if &**key != "secret" => Some(key.to_string()),
            _ => None,
        });
        match (extra, entries.get(&Val::from("secret"))) {
            (Some(key), _) => Some(format!(
                "`registry-auth` takes only `secret`, the name of a context secret, not `{key}`"
            )),
            (None, None) => {
                Some("`registry-auth` needs `secret`, the name of a context secret".to_string())
            }
            (None, Some(secret)) => match scalar_literal(secret) {
                Some(Val::Str(name)) if name.trim().is_empty() => {
                    Some("`registry-auth.secret` must name a context secret".to_string())
                }
                Some(Val::Str(_)) | None => None,
                Some(_) => {
                    Some("`registry-auth.secret` must be a Str naming a context secret".to_string())
                }
            },
        }
    } else {
        match scalar_literal(value) {
            None | Some(Val::Null) => None,
            Some(_) => Some(
                "`registry-auth` must be a map like {secret: \"ghcr-pull\"} naming a context secret"
                    .to_string(),
            ),
        }
    };
    if let Some(message) = problem {
        out.errors.push(diagnostic(
            "invalid-registry-auth",
            message,
            Some(HELP),
            false,
            location,
        ));
    }
}

/// The constructor call whose Map literal is being checked, and the path
/// to the field being checked in it.
struct RecordSite {
    shown: String,
    location: Option<ErrorLocation>,
    path: Vec<String>,
}

impl RecordSite {
    /// Where a field's problem is, for its message: ` at `inner.n` of `Outer``.
    fn at(&self) -> String {
        if self.path.is_empty() {
            String::new()
        } else {
            format!(" at `{}` of `{}`", self.path.join("."), self.shown)
        }
    }
}

/// A diagnostic about a literal, before it has a location.
struct LiteralProblem {
    code: &'static str,
    message: String,
    help: Option<&'static str>,
    warning: bool,
}

impl LiteralProblem {
    fn report(
        self,
        suffix: String,
        location: Option<ErrorLocation>,
        out: &mut ConstraintDiagnostics,
    ) {
        let found = diagnostic(
            self.code,
            format!("{}{suffix}", self.message),
            self.help,
            self.warning,
            location,
        );
        if self.warning {
            out.warnings.push(found);
        } else {
            out.errors.push(found);
        }
    }
}

fn literal_type_val(literal: &LiteralType) -> Val {
    match literal {
        LiteralType::Str(s) => Val::from(s.clone()),
        LiteralType::Int(n) => Val::Int(*n),
        LiteralType::Dec(d) => d
            .parse::<fastnum::D256>()
            .map(Val::Dec)
            .unwrap_or(Val::Null),
        LiteralType::Bool(b) => Val::Bool(*b),
        LiteralType::Null => Val::Null,
    }
}

/// The known values of a literal-union alias.
fn union_members(type_def: &TypeDef) -> Option<Vec<Val>> {
    match type_def.type_alias.as_ref()? {
        TypeExpr::Literal(literal) => Some(vec![literal_type_val(literal)]),
        TypeExpr::Union(members) => members
            .iter()
            .map(|m| match m {
                TypeExpr::Literal(literal) => Some(literal_type_val(literal)),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The members of a union, nested unions flattened.
fn flatten_union<'t>(members: &'t [TypeExpr], out: &mut Vec<&'t TypeExpr>) {
    for member in members {
        match member {
            TypeExpr::Union(inner) => flatten_union(inner, out),
            other => out.push(other),
        }
    }
}

fn val_text(val: &Val) -> String {
    match val {
        Val::Str(s) => format!("\"{s}\""),
        other => other.to_string(),
    }
}

/// The variables of the function bodies around a point, innermost last. A
/// block that is in no function binds names of its namespace, which a
/// predicate may read, so nothing is in scope there.
#[derive(Default)]
struct BodyScope {
    names: Vec<String>,
    /// How many function, lambda and constructor bodies are around the point.
    depth: usize,
}

impl BodyScope {
    fn bind(&mut self, name: &str) {
        if self.depth > 0 {
            self.names.push(name.to_string());
        }
    }

    /// Enter a function body. The result is what `leave_body` takes.
    fn enter_body(&mut self) -> usize {
        self.depth += 1;
        self.names.len()
    }

    fn leave_body(&mut self, mark: usize) {
        self.depth -= 1;
        self.names.truncate(mark);
    }
}

/// A statement of a block.
enum Statement<'v> {
    /// `name value`
    Binding(&'v VarRef, &'v Value),
    Other(&'v Value),
}

/// The statement at `expressions[i]` and the index of the next one. A
/// binding is a reference followed by its value, or the two in one
/// `MultipleValues`.
fn statement_at(expressions: &[Value], i: usize) -> (Statement<'_>, usize) {
    match &expressions[i] {
        Value::Ref(Ref::Var(target)) if i + 1 < expressions.len() => {
            (Statement::Binding(target, &expressions[i + 1]), i + 2)
        }
        Value::MultipleValues(values) => match local_binding(values) {
            Some((target, bound)) => (Statement::Binding(target, bound), i + 1),
            None => (Statement::Other(&expressions[i]), i + 1),
        },
        other => (Statement::Other(other), i + 1),
    }
}

fn is_parallel(flow: &Flow) -> bool {
    matches!(flow.flow_type, FlowType::Parallel | FlowType::ParallelShort)
}

/// Whether `value` is a Map literal, with or without a spread.
fn is_map_literal(value: &Value) -> bool {
    match value {
        Value::MapWithSpread { .. } => true,
        Value::Val(val, _) => map_literal(val).is_some(),
        _ => false,
    }
}

/// The functions a block declares, by name, in source order.
type BlockFunctions<'a> = IndexMap<String, &'a [FnDef], ahash::RandomState>;

/// The program's declarations, indexed for the checks.
struct Index<'a> {
    /// Declarations by namespace and name, in source order.
    vars: IndexMap<(String, String), (&'a Var, &'a Value), ahash::RandomState>,
    aliases: AHashMap<String, &'a NamespaceAliases>,
    core: &'a CoreVariableRegistry,
    /// Every `where` clause, with a description of what it constrains.
    refinements: Vec<&'a Refinement>,
    /// Type declarations by qualified name. A separate constructor-only
    /// declaration (`A type fn (…)`) doesn't replace the one with the
    /// fields and `where` clause.
    types: AHashMap<String, &'a TypeDef>,
    /// Custom constructors of each type by qualified name, from every
    /// declaration of it.
    constructors: AHashMap<String, Vec<&'a FnDef>>,
    /// The function or constructor each argument-list precondition (by
    /// qualified `$where-...` name) belongs to.
    preconditions: AHashMap<String, &'a FnDef>,
    /// Where each function and type declared in a body is declared.
    local_sources: AHashMap<(String, String), &'a Source>,
    /// Members of each literal union by qualified name, accumulated across
    /// every declaration (an open union can be extended).
    literal_members: AHashMap<String, Vec<Val>>,
    /// Enclosing body variables in scope where each `where` predicate (by
    /// qualified `$where-...` name) was written.
    refinement_enclosing: AHashMap<String, AHashSet<String>>,
    /// Enclosing body variables in scope where each local function or type
    /// `(ns, name)` was declared.
    fn_enclosing: AHashMap<(String, String), AHashSet<String>>,
    /// The variables the block around each such declaration has bound by
    /// its end. One that isn't in `fn_enclosing` is bound after the
    /// declaration, which reads it once it is bound; a call the declaration
    /// makes by such a name was compiled before the variable was there.
    fn_later: AHashMap<(String, String), AHashSet<String>>,
    /// The functions each block at the top of a namespace declares, by the
    /// namespace, the block's place among its declarations and the name as
    /// written. Another block may declare the name again, and a call in a
    /// block is to the block's own.
    block_functions: IndexMap<(String, usize), BlockFunctions<'a>, ahash::RandomState>,
}

impl<'a> Index<'a> {
    fn new(program: &'a Program, core: &'a CoreVariableRegistry) -> Self {
        let mut index = Index {
            vars: IndexMap::default(),
            aliases: AHashMap::new(),
            core,
            refinements: Vec::new(),
            types: AHashMap::new(),
            constructors: AHashMap::new(),
            preconditions: AHashMap::new(),
            local_sources: AHashMap::new(),
            literal_members: AHashMap::new(),
            refinement_enclosing: AHashMap::new(),
            fn_enclosing: AHashMap::new(),
            fn_later: AHashMap::new(),
            block_functions: IndexMap::default(),
        };
        for (ns_path, namespace) in &program.namespaces {
            let ns = ns_path.to_string();
            index.aliases.insert(ns.clone(), &namespace.aliases);
            for (place, (var, value)) in namespace.scope.vars.iter().enumerate() {
                index.declare(&ns, var, value);
                // Functions and types declared in function bodies, under
                // the names the compiler gave them.
                local_names::for_each_local_declaration(value, &mut |target, bound| {
                    index.declare(&ns, &target.var, bound);
                    let name = target.var.sym.name();
                    if let Value::Fn(defs) = bound
                        && !local_names::is_local_name(name)
                    {
                        index
                            .block_functions
                            .entry((ns.clone(), place))
                            .or_default()
                            .insert(name.to_string(), defs.as_slice());
                    }
                    if let Some(src) = target.src.as_ref().or(target.var.src.as_ref()) {
                        let name = target.var.sym.name().to_string();
                        index.local_sources.insert((ns.clone(), name), src);
                    }
                });
            }
        }
        for (ns_path, namespace) in &program.namespaces {
            let ns = ns_path.to_string();
            for (var, value) in &namespace.scope.vars {
                let name = var.sym.name();
                if is_where_predicate(name) || is_inline_refinement_type(name) {
                    continue;
                }
                index.collect_enclosing(&ns, value, &mut BodyScope::default());
            }
        }
        index
    }

    /// Record the declaration of `var` as `value` in namespace `ns`.
    fn declare(&mut self, ns: &str, var: &'a Var, value: &'a Value) {
        let name = var.sym.name().to_string();
        match value {
            Value::TypeDef(type_def) => {
                let qualified = format!("{ns}/{name}");
                if let Some(members) = union_members(type_def) {
                    let known = self.literal_members.entry(qualified.clone()).or_default();
                    for member in members {
                        if !known.contains(&member) {
                            known.push(member);
                        }
                    }
                }
                self.constructors
                    .entry(qualified.clone())
                    .or_default()
                    .extend(type_def.constructor_functions.iter().flatten());
                if !(is_constructor_only(type_def) && self.types.contains_key(&qualified)) {
                    self.types.insert(qualified, type_def);
                }
                if let Some(refinement) = &type_def.refinement {
                    self.refinements.push(refinement);
                }
                for ctor in type_def.constructor_functions.iter().flatten() {
                    self.declare_precondition(ctor);
                }
            }
            Value::Fn(defs) => {
                for def in defs {
                    self.declare_precondition(def);
                }
            }
            _ => {}
        }
        self.vars.insert((ns.to_string(), name), (var, value));
    }

    fn declare_precondition(&mut self, def: &'a FnDef) {
        if let Some(refinement) = &def.precondition {
            self.refinements.push(refinement);
            self.preconditions.insert(refinement.predicate.clone(), def);
        }
    }

    fn record_refinement_enclosing(&mut self, refinement: &Option<Refinement>, scope: &BodyScope) {
        if scope.names.is_empty() {
            return;
        }
        if let Some(r) = refinement {
            self.refinement_enclosing
                .entry(r.predicate.clone())
                .or_default()
                .extend(scope.names.iter().cloned());
        }
    }

    fn record_annotation_enclosing(
        &mut self,
        ns: &str,
        annotation: Option<&str>,
        scope: &BodyScope,
    ) {
        if scope.names.is_empty() {
            return;
        }
        let Some(annotation) = annotation else {
            return;
        };
        let mut rest = annotation;
        while let Some(start) = rest.find(WHERE_TYPE_PREFIX) {
            let after_prefix = start + WHERE_TYPE_PREFIX.len();
            let end = rest[after_prefix..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .map_or(rest.len(), |i| after_prefix + i);
            let where_type = &rest[start..end];
            if let Some(predicate) = self
                .types
                .get(&format!("{ns}/{where_type}"))
                .and_then(|t| t.refinement.as_ref())
                .map(|r| r.predicate.clone())
            {
                self.refinement_enclosing
                    .entry(predicate)
                    .or_default()
                    .extend(scope.names.iter().cloned());
            }
            rest = &rest[end..];
        }
    }

    /// Record, for each `where` predicate and each function or type declared
    /// in a body inside `value`, the body variables in scope there.
    fn collect_enclosing(&mut self, ns: &str, value: &'a Value, scope: &mut BodyScope) {
        match value {
            Value::Fn(defs) => {
                for def in defs {
                    self.collect_fn_def_enclosing(ns, def, scope);
                }
            }
            Value::Lambda(lambda) => {
                let mark = scope.enter_body();
                for arg in &lambda.args.args {
                    scope.bind(arg.var.sym.name());
                }
                for arg in &lambda.args.args {
                    self.record_annotation_enclosing(ns, arg.type_annotation.as_deref(), scope);
                }
                self.record_annotation_enclosing(ns, lambda.return_type.as_deref(), scope);
                self.collect_enclosing(ns, &lambda.body, scope);
                scope.leave_body(mark);
            }
            Value::TypeDef(type_def) => {
                self.record_refinement_enclosing(&type_def.refinement, scope);
                if let Some(alias) = &type_def.type_alias {
                    let text = alias.to_string();
                    self.record_annotation_enclosing(ns, Some(&text), scope);
                }
                for field in type_def.fields.iter().flatten() {
                    self.record_annotation_enclosing(ns, Some(&field.type_annotation), scope);
                }
                for variant in type_def.variants.iter().flatten() {
                    self.record_annotation_enclosing(ns, variant.type_ref.as_deref(), scope);
                }
                for ctor in type_def.constructor_functions.iter().flatten() {
                    self.collect_fn_def_enclosing(ns, ctor, scope);
                }
                for arrow in type_def.implementations.iter().flatten() {
                    self.record_annotation_enclosing(ns, Some(&arrow.source_type), scope);
                    self.record_annotation_enclosing(ns, Some(&arrow.target_type), scope);
                    self.collect_enclosing(ns, &arrow.implementation, scope);
                }
            }
            Value::TypeImplementation(arrow) => {
                self.record_annotation_enclosing(ns, Some(&arrow.source_type), scope);
                self.record_annotation_enclosing(ns, Some(&arrow.target_type), scope);
                self.collect_enclosing(ns, &arrow.implementation, scope);
            }
            // A block's variables last to the end of the body around it.
            Value::Flow(flow) => self.collect_flow_enclosing(ns, flow, scope),
            // A branch's variables end with it.
            Value::CondDefault(flow) => {
                let mark = scope.names.len();
                self.collect_flow_enclosing(ns, flow, scope);
                scope.names.truncate(mark);
            }
            Value::Cond(_, cond, flow) => {
                self.collect_enclosing(ns, cond, scope);
                let mark = scope.names.len();
                self.collect_flow_enclosing(ns, flow, scope);
                scope.names.truncate(mark);
            }
            Value::Match(m) => {
                self.collect_enclosing(ns, &m.value, scope);
                for arm in &m.arms {
                    self.collect_match_arm_enclosing(ns, arm, scope);
                }
            }
            Value::MatchArm(arm) => self.collect_match_arm_enclosing(ns, arm, scope),
            Value::MultipleValues(values) => {
                if let Some((target, bound)) = local_binding(values) {
                    let mut declared = Vec::new();
                    self.collect_binding_enclosing(ns, target, bound, scope, &mut declared);
                } else {
                    for v in values {
                        self.collect_enclosing(ns, v, scope);
                    }
                }
            }
            Value::FnCall(call) => self.collect_call_enclosing(ns, call, scope),
            Value::TemplateLiteral(template) => {
                for part in &template.parts {
                    if let TemplatePart::Expression(expr) = part {
                        self.collect_enclosing(ns, expr, scope);
                    }
                }
            }
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => {
                self.collect_enclosing(ns, inner, scope);
            }
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                for value in base_entries.values() {
                    self.collect_val_enclosing(ns, value, scope);
                }
                for (_, value) in spread_entries {
                    self.collect_enclosing(ns, value, scope);
                }
            }
            Value::Val(val, annotation) => {
                self.record_annotation_enclosing(ns, annotation.as_deref(), scope);
                self.collect_val_enclosing(ns, val, scope);
            }
            Value::Ref(_)
            | Value::Unbound(_)
            | Value::VariadicExpansion(_)
            | Value::Placeholder(_) => {}
        }
    }

    /// A function or constructor signature and its body. A parameter's
    /// predicate sees its own value alone (`check_captured_parameters`
    /// reports another parameter in it). The return type's predicate is
    /// written where the parameters are in scope, so a parameter named bare
    /// in it is a read of the body's variable. The precondition is recorded
    /// with the variables of the bodies around the function:
    /// `check_predicates` adds the parameters, which a precondition reaches
    /// through `%` alone.
    fn collect_fn_def_enclosing(&mut self, ns: &str, def: &'a FnDef, scope: &mut BodyScope) {
        for arg in &def.args.args {
            self.record_annotation_enclosing(ns, arg.type_annotation.as_deref(), scope);
        }
        self.record_refinement_enclosing(&def.precondition, scope);
        let mark = scope.enter_body();
        for arg in &def.args.args {
            scope.bind(arg.var.sym.name());
        }
        self.record_annotation_enclosing(ns, def.return_type.as_deref(), scope);
        self.collect_enclosing(ns, &def.body, scope);
        scope.leave_body(mark);
    }

    fn collect_call_enclosing(&mut self, ns: &str, call: &'a FnCall, scope: &mut BodyScope) {
        self.collect_enclosing(ns, &call.function, scope);
        for arg in &call.args {
            // A block passed as an argument is a branch: it may run where
            // it is forced.
            let mark = scope.names.len();
            self.collect_enclosing(ns, &arg.value, scope);
            if matches!(arg.value, Value::Flow(_)) {
                scope.names.truncate(mark);
            }
        }
    }

    fn collect_val_enclosing(&mut self, ns: &str, val: &'a Val, scope: &mut BodyScope) {
        match val {
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any().downcast_ref::<AstNode>() {
                    self.collect_enclosing(ns, &node.0, scope);
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    self.collect_call_enclosing(ns, call, scope);
                }
            }
            Val::Vec(items) => {
                for item in items.iter() {
                    self.collect_val_enclosing(ns, item, scope);
                }
            }
            Val::Map(entries) => {
                for value in entries.values() {
                    self.collect_val_enclosing(ns, value, scope);
                }
            }
            _ => {}
        }
    }

    fn collect_match_arm_enclosing(&mut self, ns: &str, arm: &'a MatchArm, scope: &mut BodyScope) {
        if let Some(literal) = &arm.value_literal {
            self.collect_enclosing(ns, literal, scope);
        }
        for alt in &arm.alternatives {
            if let Some(literal) = &alt.value_literal {
                self.collect_enclosing(ns, literal, scope);
            }
        }
        let mark = scope.names.len();
        if let Some(binding) = &arm.binding {
            scope.bind(binding);
        }
        self.collect_enclosing(ns, &arm.body, scope);
        scope.names.truncate(mark);
    }

    /// A block. What it binds stays in scope after it, as the caller ends
    /// the branch or body the block is in.
    fn collect_flow_enclosing(&mut self, ns: &str, flow: &'a Flow, scope: &mut BodyScope) {
        if flow.flow_type == FlowType::Pipe {
            for expr in &flow.expressions {
                self.collect_enclosing(ns, expr, scope);
            }
            return;
        }
        let is_parallel = is_parallel(flow);
        let mark = scope.names.len();
        if is_parallel {
            // The bindings of a `parallel` block read each other in any
            // order.
            let mut i = 0;
            while i < flow.expressions.len() {
                let (statement, next) = statement_at(&flow.expressions, i);
                if let Statement::Binding(target, _) = statement {
                    scope.bind(target.var.sym.name());
                }
                i = next;
            }
        }
        let mut declared = Vec::new();
        let mut i = 0;
        while i < flow.expressions.len() {
            let (statement, next) = statement_at(&flow.expressions, i);
            i = next;
            match statement {
                Statement::Binding(target, bound) => {
                    let arm_mark = scope.names.len();
                    self.collect_binding_enclosing(ns, target, bound, scope, &mut declared);
                    if is_parallel {
                        // Each binding's value is a body of its own.
                        scope.names.truncate(arm_mark);
                    }
                }
                Statement::Other(expr) => self.collect_enclosing(ns, expr, scope),
            }
        }
        if !is_parallel && !declared.is_empty() && scope.names.len() > mark {
            for name in declared {
                self.fn_later
                    .entry((ns.to_string(), name))
                    .or_default()
                    .extend(scope.names[mark..].iter().cloned());
            }
        }
    }

    fn collect_binding_enclosing(
        &mut self,
        ns: &str,
        target: &'a VarRef,
        bound: &'a Value,
        scope: &mut BodyScope,
        declared: &mut Vec<String>,
    ) {
        self.record_annotation_enclosing(ns, target.var.type_annotation.as_deref(), scope);
        let name = target.var.sym.name();
        if target.var.deep_path.is_none()
            && target.var.deep_set.is_none()
            && matches!(bound, Value::Fn(_) | Value::TypeDef(_))
        {
            if !scope.names.is_empty() {
                self.fn_enclosing
                    .entry((ns.to_string(), name.to_string()))
                    .or_default()
                    .extend(scope.names.iter().cloned());
            }
            declared.push(name.to_string());
            self.collect_enclosing(ns, bound, scope);
            return;
        }
        // A lambda may call itself by the name being bound. Any other
        // value, and a deep set (`config.limit 1`), is read before the name
        // is the body's.
        if matches!(bound, Value::Lambda(_)) {
            scope.bind(name);
            self.collect_enclosing(ns, bound, scope);
        } else {
            self.collect_enclosing(ns, bound, scope);
            scope.bind(name);
        }
    }

    /// The namespace and name a call's function refers to, through var
    /// imports (`BoxConf ::hot::box/BoxConf`).
    fn resolve(&self, ns: &str, function: &Value) -> Option<(String, String)> {
        let (mut ns, mut name) = match function {
            Value::Ref(Ref::Var(var_ref)) => {
                let name = var_ref.var.sym.name();
                if self.vars.contains_key(&(ns.to_string(), name.to_string())) {
                    (ns.to_string(), name.to_string())
                } else {
                    let info = self.core.get(name)?;
                    (info.namespace_path.clone(), name.to_string())
                }
            }
            Value::Ref(Ref::Ns(ns_ref)) => self.ns_ref_target(ns, ns_ref)?,
            _ => return None,
        };
        let mut seen = AHashSet::new();
        while let Some(target) = self.import_target(&ns, &name) {
            if !seen.insert(target.clone()) {
                break;
            }
            (ns, name) = target;
        }
        Some((ns, name))
    }

    /// The namespace and name `::alias/name` refers to in `ns`, through the
    /// namespace's aliases.
    fn ns_ref_target(&self, ns: &str, ns_ref: &NsRef) -> Option<(String, String)> {
        let name = ns_ref.function_name.clone()?;
        let target = self
            .aliases
            .get(ns)
            .and_then(|aliases| aliases.get(&ns_ref.ns))
            .unwrap_or(&ns_ref.ns);
        Some((target.to_string(), name))
    }

    /// The core function a call names, when it isn't shadowed locally.
    fn core_call<'c>(&self, ns: &str, call: &'c FnCall) -> Option<&'c str> {
        let Value::Ref(Ref::Var(var_ref)) = call.function.as_ref() else {
            return None;
        };
        let name = var_ref.var.sym.name();
        if self.vars.contains_key(&(ns.to_string(), name.to_string())) {
            return None;
        }
        self.core.get(name).map(|_| name)
    }

    /// The native a `call-lib(::ns/fn, [...])` call invokes.
    fn call_lib_native(&self, ns: &str, call: &FnCall) -> Option<String> {
        // `call-lib` is a compiler builtin, not a declared function.
        let Value::Ref(Ref::Var(callee)) = call.function.as_ref() else {
            return None;
        };
        if callee.var.sym.name() != "call-lib" {
            return None;
        }
        let Value::Ref(Ref::Ns(ns_ref)) = &call.args.first()?.value else {
            return None;
        };
        let function = ns_ref.function_name.as_deref()?;
        let target = self
            .aliases
            .get(ns)
            .and_then(|aliases| aliases.get(&ns_ref.ns))
            .cloned()
            .unwrap_or_else(|| ns_ref.ns.clone());
        Some(format!("{target}/{function}"))
    }

    fn function_defs(&self, ns: &str, name: &str) -> Option<&'a [FnDef]> {
        match self.vars.get(&(ns.to_string(), name.to_string())) {
            Some((_, Value::Fn(defs))) => Some(defs.as_slice()),
            _ => None,
        }
    }

    fn predicate_defs<'r>(&self, refinement: &'r Refinement) -> Option<(&'r str, &'a [FnDef])> {
        let (ns, name) = refinement.predicate.rsplit_once('/')?;
        Some((ns, self.function_defs(ns, name)?))
    }

    /// The first impure native a call of `def` reaches, and the functions on the way.
    fn find_impure(
        &self,
        ns: &str,
        def: &FnDef,
        visited: &mut AHashSet<(String, String)>,
        chain: &mut Vec<String>,
    ) -> Option<String> {
        let mut calls = Vec::new();
        walk_with_locals(Some(&def.args), &def.body, &mut |v, around| {
            if let Value::FnCall(call) = v
                && !around.shadows(&call.function)
            {
                calls.push(call);
            }
        });
        for call in calls {
            if let Some(native) = self.call_lib_native(ns, call) {
                if !is_pure_native(&native) {
                    return Some(native);
                }
                continue;
            }
            let Some((callee_ns, callee)) = self.resolve(ns, &call.function) else {
                continue;
            };
            if let Some(defs) = self.function_defs(&callee_ns, &callee) {
                if !visited.insert((callee_ns.clone(), callee.clone())) {
                    continue;
                }
                chain.push(format!("{callee_ns}/{callee}"));
                for def in defs {
                    if let Some(native) = self.find_impure(&callee_ns, def, visited, chain) {
                        return Some(native);
                    }
                }
                chain.pop();
            } else if let Some(ctors) = self.constructors.get(&format!("{callee_ns}/{callee}")) {
                let form = self.constructor_call(&callee_ns, &callee, call);
                if !visited.insert((callee_ns.clone(), form.key(&callee))) {
                    continue;
                }
                chain.push(format!("{callee_ns}/{callee}"));
                for ctor in ctors {
                    if !form.runs(ctor) {
                        continue;
                    }
                    if let Some(native) = self.find_impure(&callee_ns, ctor, visited, chain) {
                        return Some(native);
                    }
                }
                chain.pop();
            }
        }
        None
    }

    /// Which of its own constructors a call of the type `name` runs.
    ///
    /// A call that passes the type's fields, as named arguments or one Map
    /// literal, to a type with a default constructor for them (a record, or
    /// a type declared by its constructors alone) runs none of the type's
    /// own, unless one takes a Map.
    fn constructor_call(&self, ns: &str, name: &str, call: &FnCall) -> ConstructorCall {
        let fields = call.args.iter().any(|arg| arg.name.is_some())
            || matches!(call.args.as_slice(), [arg] if !arg.spread && is_map_literal(&arg.value));
        let default_takes_fields = || {
            self.types.get(&format!("{ns}/{name}")).is_some_and(|t| {
                t.fields.is_some() || (t.type_alias.is_none() && t.variants.is_none())
            })
        };
        if fields && default_takes_fields() {
            ConstructorCall::Fields
        } else if call.args.iter().any(|arg| arg.spread) {
            ConstructorCall::Spread
        } else {
            ConstructorCall::Arity(call.args.len())
        }
    }

    /// A variable of an enclosing body that `value` reads through a function
    /// or custom constructor declared in that body, with the callee's name as
    /// written.
    ///
    /// A predicate is checked wherever a value of its type is made, long
    /// after the body it is written in may have returned, so nothing of
    /// that body is there to read.
    fn find_body_read(
        &self,
        ns: &str,
        value: &Value,
        visited: &mut AHashSet<String>,
    ) -> Option<(String, BodyRead)> {
        // The declarations `value` names, each with the call that names it
        // when it is called.
        let mut reached: Vec<(&str, Option<&FnCall>)> = Vec::new();
        let declared_in_body = |name: &str| {
            local_names::is_local_name(name)
                || (!(self.fn_enclosing.is_empty() && self.fn_later.is_empty()) && {
                    let key = (ns.to_string(), name.to_string());
                    self.fn_enclosing.contains_key(&key) || self.fn_later.contains_key(&key)
                })
        };
        // `walk` visits a call, then the function it calls.
        let mut callee: Option<&VarRef> = None;
        walk(value, &mut |v| match v {
            Value::FnCall(call) => {
                if let Value::Ref(Ref::Var(function)) = call.function.as_ref()
                    && declared_in_body(function.var.sym.name())
                {
                    reached.push((function.var.sym.name(), Some(call)));
                    callee = Some(function);
                }
            }
            Value::Ref(Ref::Var(var_ref)) => {
                let called = callee.take().is_some_and(|c| std::ptr::eq(c, var_ref));
                if !called && declared_in_body(var_ref.var.sym.name()) {
                    reached.push((var_ref.var.sym.name(), None));
                }
            }
            _ => {}
        });
        for (name, call) in reached {
            let fn_defs = self.function_defs(ns, name);
            let ctor_defs = self.constructors.get(&format!("{ns}/{name}"));
            if fn_defs.is_none() && ctor_defs.is_none() {
                continue;
            }
            // A call of a type runs the constructors its arguments choose.
            // A type named any other way may run any of them.
            let form = call
                .filter(|_| fn_defs.is_none())
                .map(|call| self.constructor_call(ns, name, call));
            let visit_key = match &form {
                Some(form) => form.key(name),
                None => name.to_string(),
            };
            if !visited.insert(visit_key) {
                continue;
            }
            let enclosing = self.declaration_enclosing(ns, name);
            let ctor_defs = ctor_defs
                .into_iter()
                .flatten()
                .copied()
                .filter(|ctor| form.as_ref().is_none_or(|form| form.runs(ctor)));
            for def in fn_defs.into_iter().flatten().chain(ctor_defs) {
                if let Some((enclosing, functions)) = &enclosing {
                    let mut bound: Vec<String> = def
                        .args
                        .args
                        .iter()
                        .map(|a| a.var.sym.name().to_string())
                        .collect();
                    if let Some(read) = first_free_read(&def.body, &mut bound, enclosing, functions)
                    {
                        return Some((local_names::written_name(name).to_string(), read));
                    }
                }
                if let Some(found) = self.find_body_read(ns, &def.body, visited) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// The body variables a function or type declared in a body can read,
    /// and those of them that are a function outside the body when the
    /// declaration calls them: a variable its block binds after the
    /// declaration wasn't there when the call was compiled, so the call is
    /// to the function the name had then.
    fn declaration_enclosing(
        &self,
        ns: &str,
        name: &str,
    ) -> Option<(AHashSet<String>, AHashSet<String>)> {
        let key = (ns.to_string(), name.to_string());
        let declared = self.fn_enclosing.get(&key);
        let later = self.fn_later.get(&key);
        if declared.is_none() && later.is_none() {
            return None;
        }
        let mut enclosing = declared.cloned().unwrap_or_default();
        let mut functions = AHashSet::new();
        for variable in later.into_iter().flatten() {
            if enclosing.insert(variable.clone()) && self.names_function(ns, variable) {
                functions.insert(variable.clone());
            }
        }
        Some((enclosing, functions))
    }

    /// `impure-constraint`, `invalid-constraint` and `constraint-not-bool`.
    fn check_predicates(&self, out: &mut ConstraintDiagnostics) {
        for refinement in &self.refinements {
            let Some((ns, defs)) = self.predicate_defs(refinement) else {
                continue;
            };
            let location = refinement.src.as_ref().map(error_location);
            let mut visited = AHashSet::new();
            let mut chain = Vec::new();
            for def in defs {
                if let Some(native) = self.find_impure(ns, def, &mut visited, &mut chain) {
                    let through = if chain.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " (through {})",
                            chain
                                .iter()
                                .map(|f| format!("`{f}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    out.errors.push(diagnostic(
                        "impure-constraint",
                        format!(
                            "The `where` predicate `{}` calls `{native}`{through}, which isn't allowed in a predicate",
                            refinement.source
                        ),
                        Some(PURITY_HELP),
                        false,
                        location.clone(),
                    ));
                    break;
                }
            }
            let no_names = AHashSet::new();
            let around = self
                .refinement_enclosing
                .get(&refinement.predicate)
                .unwrap_or(&no_names);
            // A precondition reaches its parameters through `%` alone. A
            // parameter's name is otherwise what it is outside the function:
            // called, the function of that name when there is one.
            let mut parameters = AHashSet::new();
            let mut functions = AHashSet::new();
            if let Some(owner) = self.preconditions.get(&refinement.predicate) {
                for parameter in &owner.args.args {
                    let name = parameter.var.sym.name();
                    if around.contains(name) {
                        continue;
                    }
                    if self.names_function(ns, name) {
                        functions.insert(name.to_string());
                    }
                    parameters.insert(name.to_string());
                }
            }
            let with_parameters;
            let enclosing = if parameters.is_empty() {
                around
            } else {
                with_parameters = around | &parameters;
                &with_parameters
            };
            let direct_read = defs.iter().find_map(|def| {
                if enclosing.is_empty() {
                    return None;
                }
                let mut bound: Vec<String> = def
                    .args
                    .args
                    .iter()
                    .map(|a| a.var.sym.name().to_string())
                    .collect();
                first_free_read(&def.body, &mut bound, enclosing, &functions)
            });
            if let Some(read) = direct_read {
                let own_parameter = parameters.contains(&read.name);
                out.errors
                    .push(self.body_read_error(ns, refinement, &read, None, own_parameter));
            } else {
                let mut reached = AHashSet::new();
                if let Some((function, read)) = defs
                    .iter()
                    .find_map(|def| self.find_body_read(ns, &def.body, &mut reached))
                {
                    out.errors.push(self.body_read_error(
                        ns,
                        refinement,
                        &read,
                        Some(&function),
                        false,
                    ));
                }
            }
            if let Some(def) = defs.first()
                && let Some(types) = self.result_types(ns, &def.body, 0)
                && !types.iter().any(|t| t == "Bool" || t == "Any")
            {
                out.errors.push(diagnostic(
                    "constraint-not-bool",
                    format!(
                        "The `where` predicate `{}` returns {}, not a Bool",
                        refinement.source,
                        types.join(" | ")
                    ),
                    Some("a predicate must return true or false; truthy values don't pass"),
                    false,
                    location,
                ));
            }
        }
    }

    /// `invalid-constraint` for a predicate that reads a body's variable: in
    /// its own text, or through `function`, declared in that body.
    /// `own_parameter` says the variable is a parameter of the signature the
    /// predicate is the precondition of.
    fn body_read_error(
        &self,
        ns: &str,
        refinement: &Refinement,
        read: &BodyRead,
        function: Option<&str>,
        own_parameter: bool,
    ) -> CompilerError {
        let variable = &read.name;
        let source = &refinement.source;
        // The name is called, and a function has it outside the body: the
        // body's variable hides the function the predicate means.
        let hides_function = read.called && self.names_function(ns, variable);
        let message = match function {
            Some(function) => format!(
                "The `where` predicate `{source}` calls `{function}`, which reads `{variable}` of the body it is declared in. A predicate can't read a body's variables"
            ),
            None if own_parameter => format!(
                "The precondition `{source}` reads the parameter `{variable}` by its name. A precondition reads a parameter through `%`"
            ),
            None => format!(
                "The `where` predicate `{source}` reads `{variable}` of the body it is written in. A predicate can't read a body's variables"
            ),
        };
        let help = match function {
            _ if own_parameter => format!(
                "write `%.{variable}`, or rename the parameter if `{variable}` is to be another value"
            ),
            Some(function) if hides_function => format!(
                "`{variable}` is a variable of that body, which hides the function `{variable}`: rename the variable, or declare `{function}` at the top of the namespace"
            ),
            None if hides_function => format!(
                "`{variable}` is a variable of the body here, which hides the function `{variable}`: rename the variable, or declare the constrained type at the top of the namespace"
            ),
            _ => "check the value in the body instead".to_string(),
        };
        diagnostic(
            "invalid-constraint",
            message,
            Some(&help),
            false,
            refinement.src.as_ref().map(error_location),
        )
    }

    /// Whether `name` is a function outside any body: a core one, or one
    /// declared at the top of `ns` or imported there (`sha ::hot::hash/sha256`).
    fn names_function(&self, ns: &str, name: &str) -> bool {
        let (mut ns, mut name) = (ns.to_string(), name.to_string());
        let mut seen = AHashSet::new();
        while let Some(target) = self.import_target(&ns, &name) {
            if !seen.insert(target.clone()) {
                return false;
            }
            (ns, name) = target;
        }
        match self.vars.get(&(ns, name.clone())) {
            Some((_, value)) => matches!(value, Value::Fn(_)),
            None => self.core.get(&name).is_some_and(|info| {
                info.variable_type
                    == crate::lang::compiler::core_registry::CoreVariableType::Function
            }),
        }
    }

    /// The types an expression can return, or `None` when unknown.
    fn result_types(&self, ns: &str, expr: &Value, depth: usize) -> Option<Vec<String>> {
        if depth > 8 {
            return None;
        }
        let union = |lists: Vec<Option<Vec<String>>>| -> Option<Vec<String>> {
            let mut out: Vec<String> = Vec::new();
            for list in lists {
                for t in list? {
                    if !out.contains(&t) {
                        out.push(t);
                    }
                }
            }
            Some(out)
        };
        match expr {
            Value::Val(val, _) => Some(vec![
                match val {
                    Val::Bool(_) => "Bool",
                    Val::Int(_) => "Int",
                    Val::Dec(_) => "Dec",
                    Val::Str(_) => "Str",
                    Val::Vec(_) => "Vec",
                    Val::Map(_) => "Map",
                    Val::Null => "Null",
                    _ => return None,
                }
                .to_string(),
            ]),
            Value::Flow(flow) => self.result_types(ns, flow.expressions.last()?, depth + 1),
            Value::FnCall(call) => match self.core_call(ns, call) {
                Some("not") => Some(vec!["Bool".to_string()]),
                Some("and" | "or") => union(
                    call.args
                        .iter()
                        .map(|a| self.result_types(ns, &a.value, depth + 1))
                        .collect(),
                ),
                Some("if") => {
                    let mut branches: Vec<Option<Vec<String>>> = call
                        .args
                        .iter()
                        .skip(1)
                        .map(|a| self.result_types(ns, &a.value, depth + 1))
                        .collect();
                    if call.args.len() == 2 {
                        branches.push(Some(vec!["Null".to_string()]));
                    }
                    union(branches)
                }
                _ => {
                    let (callee_ns, callee) = self.resolve(ns, &call.function)?;
                    let defs = self.function_defs(&callee_ns, &callee)?;
                    let mut types: Vec<String> = Vec::new();
                    for def in defs {
                        let declared = def.return_type.as_deref()?;
                        if !matches!(
                            declared,
                            "Bool" | "Int" | "Dec" | "Str" | "Vec" | "Map" | "Null"
                        ) {
                            return None;
                        }
                        if !types.iter().any(|t| t == declared) {
                            types.push(declared.to_string());
                        }
                    }
                    (!types.is_empty()).then_some(types)
                }
            },
            _ => None,
        }
    }

    /// The type declaration a type name refers to.
    fn type_def(&self, ns: &str, name: &str) -> Option<&'a TypeDef> {
        self.type_key(ns, name)
            .and_then(|key| self.types.get(&key).copied())
    }

    /// The qualified name of the type `name` names in `ns`, through the
    /// namespace's aliases (`::alias/Type`) when it uses one, and through
    /// var imports of a type (`Port ::a/Port`).
    fn type_key(&self, ns: &str, name: &str) -> Option<String> {
        let mut seen = AHashSet::new();
        let (mut ns, mut name) = (ns.to_string(), name.to_string());
        loop {
            if let Some(key) = self.declared_type_key(&ns, &name) {
                return Some(key);
            }
            let (target_ns, target) = self.import_target(&ns, &name)?;
            if !seen.insert((target_ns.clone(), target.clone())) {
                return None;
            }
            (ns, name) = (target_ns, target);
        }
    }

    /// The namespace and name a var import (`Port ::a/Port`) names, when
    /// `name` in `ns` is one. One step: the target may be an import too.
    fn import_target(&self, ns: &str, name: &str) -> Option<(String, String)> {
        // A qualified name (`::c/Port`) names an import declared in `::c`.
        if name.contains('/') {
            let (source, short) = name.strip_prefix("::")?.rsplit_once('/')?;
            let source = crate::lang::ast::NsPath::from(source);
            let source_ns = self
                .aliases
                .get(ns)
                .and_then(|aliases| aliases.get(&source))
                .unwrap_or(&source)
                .to_string();
            return self.import_target(&source_ns, short);
        }
        let (_, value) = self.vars.get(&(ns.to_string(), name.to_string()))?;
        let target = match value {
            Value::Ref(Ref::Ns(ns_ref)) => ns_ref,
            // `local ::ns/name` parses as `[VarRef(local), Ref::Ns(target)]`.
            Value::MultipleValues(values) => values.iter().find_map(|v| match v {
                Value::Ref(Ref::Ns(ns_ref)) => Some(ns_ref),
                _ => None,
            })?,
            _ => return None,
        };
        self.ns_ref_target(ns, target)
    }

    /// `type_key` for a type declared under `name`, without following
    /// var imports.
    fn declared_type_key(&self, ns: &str, name: &str) -> Option<String> {
        if self.types.contains_key(name) {
            return Some(name.to_string());
        }
        if let Some((alias, type_name)) = name
            .strip_prefix("::")
            .and_then(|rest| rest.rsplit_once('/'))
            && let Some(source) = self
                .aliases
                .get(ns)
                .and_then(|aliases| aliases.get(&crate::lang::ast::NsPath::from(alias)))
        {
            let key = format!("{source}/{type_name}");
            if self.types.contains_key(&key) {
                return Some(key);
            }
        }
        let local = format!("{ns}/{name}");
        if self.types.contains_key(&local) {
            return Some(local);
        }
        let info = self.core.get(name)?;
        let core = format!("{}/{}", info.namespace_path, name);
        self.types.contains_key(&core).then_some(core)
    }

    /// `circular-type-reference`: an alias that names itself again with no
    /// record field or collection element in between (`T type T where …`,
    /// `A type B | "x"` with `B type A`). Checking a value against one
    /// would recurse forever; a field or element (`Node type { next:
    /// Node? }`, `Json type Str | Vec<Json>`) is a part of the value, so a
    /// recursive type through one is fine. One error per cycle.
    fn check_alias_cycles(&self, out: &mut ConstraintDiagnostics) {
        let mut names: Vec<&String> = self.types.keys().collect();
        names.sort();
        let mut reported: AHashSet<String> = AHashSet::new();
        for name in names {
            if reported.contains(name) {
                continue;
            }
            let mut path = vec![name.clone()];
            if !self.alias_reaches(name, name, &mut path, &mut AHashSet::new()) {
                continue;
            }
            reported.extend(path.iter().cloned());
            let (ns, short) = name.rsplit_once('/').unwrap_or(("", name.as_str()));
            let location = self
                .vars
                .get(&(ns.to_string(), short.to_string()))
                .and_then(|(var, _)| var.src.as_ref())
                .map(error_location);
            out.errors.push(CompilerError::CircularTypeReference {
                type_name: short.to_string(),
                cycle_path: path
                    .iter()
                    .map(|step| match step.rsplit_once('/') {
                        Some((step_ns, step_short)) if step_ns == ns => step_short.to_string(),
                        _ => step.clone(),
                    })
                    .collect(),
                location,
            });
        }
    }

    /// Whether the alias of the type `current` names `target`, directly or
    /// through other aliases, outside any field or element. On `true`,
    /// `path` ends with the types from `current` to `target`.
    fn alias_reaches(
        &self,
        current: &str,
        target: &str,
        path: &mut Vec<String>,
        seen: &mut AHashSet<String>,
    ) -> bool {
        let Some(alias) = self.types.get(current).and_then(|t| t.type_alias.as_ref()) else {
            return false;
        };
        let ns = current.rsplit_once('/').map_or("", |(ns, _)| ns);
        let mut names = Vec::new();
        whole_value_names(alias, &mut names);
        for name in names {
            let Some(next) = self.type_key(ns, &name) else {
                continue;
            };
            if next == target {
                path.push(next);
                return true;
            }
            if !seen.insert(next.clone()) {
                continue;
            }
            path.push(next.clone());
            if self.alias_reaches(&next, target, path, seen) {
                return true;
            }
            path.pop();
        }
        false
    }

    /// Whether an annotation names a type with a `where` clause.
    fn annotation_is_refined(&self, ns: &str, annotation: &str) -> bool {
        if annotation.contains(WHERE_TYPE_PREFIX) {
            return true;
        }
        let Some(type_expr) = parse_type_annotation(annotation) else {
            return false;
        };
        let mut names = Vec::new();
        collect_names(&type_expr, &mut names);
        names.iter().any(|name| {
            self.type_def(ns, name)
                .is_some_and(|t| t.refinement.is_some())
        })
    }

    /// `unsupported-constraint`, and a parameter's predicate that names
    /// another parameter: of each function, and of each type's constructors
    /// where the type is first declared. In source order.
    fn check_signatures(&self, out: &mut ConstraintDiagnostics) {
        let start = out.errors.len();
        for ((ns, name), (var, value)) in &self.vars {
            if is_where_predicate(name) {
                continue;
            }
            let (functions, constructors): (&[FnDef], &[&FnDef]) = match value {
                Value::Fn(defs) => (defs, &[]),
                Value::TypeDef(_) => match self.constructors.get(&format!("{ns}/{name}")) {
                    Some(constructors) => (&[], constructors),
                    None => continue,
                },
                _ => continue,
            };
            if functions.is_empty() && constructors.is_empty() {
                continue;
            }
            let src = var
                .src
                .as_ref()
                .or_else(|| self.local_sources.get(&(ns.clone(), name.clone())).copied());
            for def in functions.iter().chain(constructors.iter().copied()) {
                self.check_fn_def_signature(ns, name, src, def, out);
            }
        }
        // A function of a block whose name a later block declares again
        // isn't the one `vars` holds.
        for ((ns, _), functions) in &self.block_functions {
            for (name, defs) in functions {
                let held = self.function_defs(ns, name);
                if held.is_some_and(|held| std::ptr::eq(held, *defs)) {
                    continue;
                }
                for def in *defs {
                    self.check_fn_def_signature(ns, name, None, def, out);
                }
            }
        }
        // The declarations of a body are indexed after the declarations
        // around them, so each file's errors are put in the file's order.
        let file = |e: &CompilerError| e.location().and_then(|l| l.file.clone());
        for run in out.errors[start..].chunk_by_mut(|a, b| file(a) == file(b)) {
            run.sort_by_key(|e| e.location().map(|l| (l.line, l.column)));
        }
    }

    fn check_fn_def_signature(
        &self,
        ns: &str,
        name: &str,
        fallback_src: Option<&Source>,
        def: &FnDef,
        out: &mut ConstraintDiagnostics,
    ) {
        self.check_captured_parameters(ns, name, def, out);
        for arg in def.args.args.iter().filter(|a| a.lazy) {
            if arg
                .type_annotation
                .as_deref()
                .is_some_and(|a| self.annotation_is_refined(ns, a))
            {
                out.errors.push(diagnostic(
                    "unsupported-constraint",
                    format!(
                        "Parameter `{}` of `{}` is lazy, so its `where` constraint can't be checked when `{}` is called",
                        arg.var.sym.name(),
                        name,
                        name
                    ),
                    Some("drop `lazy`, or check the value after forcing it"),
                    false,
                    arg.var
                        .src
                        .as_ref()
                        .or_else(|| self.inline_refinement(ns, arg)?.src.as_ref())
                        .or(fallback_src)
                        .map(error_location),
                ));
            }
        }
        if let Some(precondition) = &def.precondition
            && def.args.args.iter().any(|a| a.lazy)
        {
            out.errors.push(diagnostic(
                "unsupported-constraint",
                format!(
                    "`{name}` has lazy parameters, so its argument-list precondition can't be checked"
                ),
                Some("drop `lazy`, or check the arguments in the body"),
                false,
                precondition.src.as_ref().map(error_location),
            ));
        }
    }

    /// The `where` clause written on a parameter's type, as in
    /// `x: Int where gt(%, 0)`.
    fn inline_refinement(&self, ns: &str, arg: &crate::lang::ast::FnArg) -> Option<&'a Refinement> {
        let annotation = arg.type_annotation.as_deref()?;
        if !annotation.starts_with(WHERE_TYPE_PREFIX) {
            return None;
        }
        self.type_def(ns, annotation)?.refinement.as_ref()
    }

    /// A parameter's predicate sees only its own value, so naming another
    /// parameter is an error that points to argument-list preconditions.
    fn check_captured_parameters(
        &self,
        ns: &str,
        function: &str,
        def: &FnDef,
        out: &mut ConstraintDiagnostics,
    ) {
        for arg in &def.args.args {
            let Some(refinement) = self.inline_refinement(ns, arg) else {
                continue;
            };
            let Some((_, defs)) = self.predicate_defs(refinement) else {
                continue;
            };
            let Some(predicate) = defs.first() else {
                continue;
            };
            let parameter = arg.var.sym.name();
            let others: AHashSet<String> = def
                .args
                .args
                .iter()
                .map(|a| a.var.sym.name())
                .filter(|name| *name != parameter)
                .map(str::to_string)
                .collect();
            let mut bound: Vec<String> = predicate
                .args
                .args
                .iter()
                .map(|a| a.var.sym.name().to_string())
                .collect();
            let Some(read) =
                first_free_read(&predicate.body, &mut bound, &others, &AHashSet::new())
            else {
                continue;
            };
            let other = &read.name;
            let help = if read.called && self.names_function(ns, other) {
                format!(
                    "`{other}` is a parameter here, which hides the function `{other}`: rename the parameter"
                )
            } else {
                format!(
                    "relate parameters in an argument-list precondition: `fn (...) where gte(%.{parameter}, %.{other})`"
                )
            };
            out.errors.push(diagnostic(
                "invalid-constraint",
                format!(
                    "The `where` predicate on parameter `{parameter}` of `{function}` uses `{other}`, another parameter. A parameter's predicate sees only its own value"
                ),
                Some(&help),
                false,
                refinement.src.as_ref().map(error_location),
            ));
        }
    }

    /// `constraint-violation`, `unknown-literal` and
    /// `where-changes-representation`.
    fn check_literals(&self, program: &Program, out: &mut ConstraintDiagnostics) {
        let mut representation_warned: AHashSet<String> = AHashSet::new();
        for (ns_path, namespace) in &program.namespaces {
            let ns = ns_path.to_string();
            for (place, (var, value)) in namespace.scope.vars.iter().enumerate() {
                if is_where_predicate(var.sym.name()) {
                    continue;
                }
                let block_functions = self.block_functions.get(&(ns.clone(), place));
                self.check_top_level_shadow(var, value, out);
                check_overloads(var, value, out);
                // A typed binding with a literal initializer.
                if let (Some(annotation), Some(literal)) =
                    (var.type_annotation.as_deref(), literal(value))
                {
                    let location = var.src.as_ref().map(error_location);
                    self.check_literal_against(&ns, annotation, literal, location, out);
                }
                walk_with_locals(None, value, &mut |v, around| match v {
                    Value::MultipleValues(values) => self.check_local_binding(&ns, values, out),
                    Value::FnCall(call) => {
                        if around.shadows(&call.function) {
                            return;
                        }
                        self.check_call(&ns, call, around.piped, block_functions, out);
                        self.check_representation_call(&ns, call, &mut representation_warned, out);
                    }
                    Value::Ref(Ref::Var(var_ref)) => {
                        self.check_binding_shadows(&ns, &var_ref.var, out)
                    }
                    Value::Match(m) => {
                        for arm in &m.arms {
                            self.check_representation_arm(
                                &ns,
                                arm,
                                &mut representation_warned,
                                out,
                            );
                        }
                    }
                    Value::MatchArm(arm) => {
                        self.check_representation_arm(&ns, arm, &mut representation_warned, out)
                    }
                    _ => {}
                });
            }
        }
    }

    /// A typed binding with a literal value inside a body, `x: Port 0`. Only
    /// a binding's reference carries a type annotation.
    fn check_local_binding(&self, ns: &str, values: &[Value], out: &mut ConstraintDiagnostics) {
        if let Some((var_ref, value)) = local_binding(values)
            && var_ref.var.deep_set.is_none()
            && var_ref.var.deep_path.is_none()
            && let Some(annotation) = var_ref.var.type_annotation.as_deref()
            && let Some(literal) = literal(value)
        {
            let location = var_ref
                .src
                .as_ref()
                .or(var_ref.var.src.as_ref())
                .map(error_location);
            self.check_literal_against(ns, annotation, literal, location, out);
        }
    }

    /// Literal arguments of a call: to a constructor or to refined or
    /// open-union parameters. `block_functions` are the functions declared
    /// by the block at the top of the namespace that the call is in, which
    /// a call there reaches before any other of the name. `piped` is the
    /// value a pipe passes first to its stage, `None` inside when it isn't
    /// written there.
    fn check_call(
        &self,
        ns: &str,
        call: &FnCall,
        piped: Option<Option<&Value>>,
        block_functions: Option<&BlockFunctions<'a>>,
        out: &mut ConstraintDiagnostics,
    ) {
        let Some((callee_ns, callee)) = self.resolve(ns, &call.function) else {
            return;
        };
        let own_function = match call.function.as_ref() {
            Value::Ref(Ref::Var(function)) if callee_ns == ns => block_functions
                .and_then(|functions| functions.get(function.var.sym.name()))
                .copied(),
            _ => None,
        };
        let call_location = call.src.as_ref().map(error_location);
        // The arguments as the callee takes them, up to a spread, whose
        // length isn't known.
        let spread = call.args.iter().any(|arg| arg.spread);
        let args: Vec<(Option<&Value>, Option<ErrorLocation>)> = piped
            .into_iter()
            .map(|value| (value, call_location.clone()))
            .chain(call.args.iter().take_while(|arg| !arg.spread).map(|arg| {
                let location = arg.src.as_ref().map(error_location);
                (Some(&arg.value), location.or_else(|| call_location.clone()))
            }))
            .collect();
        let only_arg = match args.as_slice() {
            [(Some(value), location)] if !spread => Some((*value, location.clone())),
            _ => None,
        };
        if let Some((value, location)) = &only_arg
            && let Some(registry_auth) = registry_auth_arg(&callee_ns, &callee, value)
        {
            check_registry_auth(registry_auth, location.clone(), out);
        }
        let declared = match own_function {
            Some(defs) => Some(Declared::Function(defs)),
            None => match self.vars.get(&(callee_ns.clone(), callee.clone())) {
                Some((_, Value::TypeDef(_))) => Some(Declared::Type),
                Some((_, Value::Fn(defs))) => Some(Declared::Function(defs.as_slice())),
                _ => None,
            },
        };
        match declared {
            Some(Declared::Type) => {
                let Some((value, location)) = only_arg else {
                    return;
                };
                let qualified = format!("{callee_ns}/{callee}");
                let Some(type_def) = self.types.get(&qualified).copied() else {
                    return;
                };
                if let Some(literal) = literal(value) {
                    // A variant call (`Due.Hours(0)`) checks its payload type.
                    let target = match variant_payload(&call.function, type_def) {
                        Some(payload) => payload.to_string(),
                        // A constructor of its own that takes the literal
                        // decides what it makes of it: `Pct(-5)` for
                        // `Pct type fn (n: Int): Pct { ... }`.
                        None if self.own_constructor_takes(&qualified, literal) => return,
                        None => qualified,
                    };
                    self.check_literal_against(&callee_ns, &target, literal, location, out);
                } else if let Value::Val(val, _) = value
                    && let Some(entries) = map_literal(val)
                    && let Some((record_ns, record, shown)) =
                        self.constructed_record(&callee_ns, &callee, &call.function, type_def)
                {
                    let mut site = RecordSite {
                        shown,
                        location,
                        path: Vec::new(),
                    };
                    self.check_record_fields(&record_ns, record, entries, &mut site, out);
                }
            }
            Some(Declared::Function(defs)) => {
                // Overloads dispatch on their arguments, so a literal is
                // reported only when every overload of the call's arity
                // refuses the call: by a literal its type rules out, or by
                // one of another kind (left to the type checker to report).
                let fitting: Vec<&FnDef> = defs
                    .iter()
                    .filter(|d| {
                        let declared = d.args.args.len();
                        if d.args.variadic {
                            spread || args.len() + 1 >= declared
                        } else {
                            declared == args.len() || (spread && declared > args.len())
                        }
                    })
                    .collect();
                let mut reported: Option<Vec<(LiteralProblem, Option<ErrorLocation>)>> = None;
                for def in fitting {
                    if def.args.variadic {
                        // Not judged here: it may take the call.
                        return;
                    }
                    let mut problems = Vec::new();
                    let mut refused = false;
                    for ((value, location), param) in args.iter().zip(&def.args.args) {
                        let (Some(literal), Some(annotation)) =
                            (value.and_then(literal), param.type_annotation.as_deref())
                        else {
                            continue;
                        };
                        if let Some(problem) = self.literal_problem(&callee_ns, annotation, literal)
                        {
                            refused |= !problem.warning;
                            problems.push((problem, location.clone()));
                        } else if parse_type_annotation(annotation)
                            .is_some_and(|ty| literal_kind_rules_out(&ty, literal))
                        {
                            refused = true;
                        }
                    }
                    if !refused {
                        // This overload takes the call; its warnings stand.
                        for (problem, location) in problems {
                            problem.report(String::new(), location, out);
                        }
                        return;
                    }
                    if reported.is_none() && !problems.is_empty() {
                        reported = Some(problems);
                    }
                }
                for (problem, location) in reported.into_iter().flatten() {
                    problem.report(String::new(), location, out);
                }
            }
            None => {}
        }
    }

    /// Whether a type has a constructor of its own (`T type fn (n: Int): T`)
    /// that may take `literal` as its one argument.
    fn own_constructor_takes(&self, qualified: &str, literal: &Val) -> bool {
        self.constructors.get(qualified).is_some_and(|ctors| {
            ctors.iter().any(|ctor| match ctor.args.args.as_slice() {
                [param] => param
                    .type_annotation
                    .as_deref()
                    .and_then(parse_type_annotation)
                    .is_none_or(|ty| !literal_kind_rules_out(&ty, literal)),
                _ => false,
            })
        })
    }

    /// Check a literal against the type an annotation names, in `ns`.
    fn check_literal_against(
        &self,
        ns: &str,
        annotation: &str,
        literal: &Val,
        location: Option<ErrorLocation>,
        out: &mut ConstraintDiagnostics,
    ) {
        if let Some(problem) = self.literal_problem(ns, annotation, literal) {
            problem.report(String::new(), location, out);
        }
    }

    /// What is wrong with a literal for the type an annotation names, in
    /// `ns`, when bounded constant evaluation can tell.
    fn literal_problem(&self, ns: &str, annotation: &str, literal: &Val) -> Option<LiteralProblem> {
        let parsed = parse_type_annotation(annotation)?;
        if let TypeExpr::Union(members) = &parsed {
            return self.union_literal_problem(ns, annotation, members, literal);
        }
        let name = match parsed {
            TypeExpr::Named(name) | TypeExpr::Simple(name) => name,
            TypeExpr::Optional(inner) if *literal != Val::Null => match *inner {
                TypeExpr::Named(name) | TypeExpr::Simple(name) => name,
                _ => return None,
            },
            _ => return None,
        };
        let key = self.type_key(ns, &name)?;
        let type_def = self.types.get(&key).copied()?;
        let short_name = name.rsplit('/').next().unwrap_or(&name);
        if let Some(members) = self.literal_members.get(&key) {
            if members.contains(literal) {
                return None;
            }
            // An open union accepts unknown values, with a warning for a
            // literal; a closed one rejects them.
            return Some(if type_def.is_open {
                LiteralProblem {
                    code: "unknown-literal",
                    message: format!(
                        "{} isn't one of the known values of `{short_name}`",
                        val_text(literal)
                    ),
                    help: Some("open unions accept unknown values; check the spelling"),
                    warning: true,
                }
            } else {
                let known = members.iter().map(val_text).collect::<Vec<_>>().join(" | ");
                LiteralProblem {
                    code: "constraint-violation",
                    message: format!(
                        "{} isn't one of the values of `{short_name}` ({known})",
                        val_text(literal)
                    ),
                    help: Some("declare the union `open` to accept other values"),
                    warning: false,
                }
            });
        }
        let type_ns = key.rsplit_once('/').map_or(ns, |(n, _)| n);
        // An alias of a union (`Lvl type Level | Null`) is checked as the
        // union is.
        if type_def.refinement.is_none()
            && let Some(alias @ (TypeExpr::Union(_) | TypeExpr::Optional(_))) = &type_def.type_alias
        {
            return self.union_literal_problem(
                type_ns,
                annotation,
                std::slice::from_ref(alias),
                literal,
            );
        }
        let failed = self.literal_fails(type_ns, type_def, literal, 0)?;
        let shown = if name.contains(WHERE_TYPE_PREFIX) {
            format!("`{failed}`")
        } else {
            format!("`{short_name}` ({failed})")
        };
        Some(LiteralProblem {
            code: "constraint-violation",
            message: format!("{} fails {shown}", val_text(literal)),
            help: None,
            warning: false,
        })
    }

    /// What is wrong with a literal for an inline union (`"a" | "b"`,
    /// `Level | Null`, `Level | Int`): every member rules it out. A member
    /// this can't judge, such as a struct, takes it. A union of built-in
    /// types only is left to the type checker.
    fn union_literal_problem(
        &self,
        ns: &str,
        annotation: &str,
        members: &[TypeExpr],
        literal: &Val,
    ) -> Option<LiteralProblem> {
        let mut flat = Vec::new();
        flatten_union(members, &mut flat);
        let mut judged_by_value = false;
        for member in &flat {
            match self.member_takes_literal(ns, member, literal, &mut judged_by_value, 0) {
                Some(false) => {}
                // Takes it, or can't tell.
                _ => return None,
            }
        }
        if !judged_by_value {
            return None;
        }
        Some(LiteralProblem {
            code: "constraint-violation",
            message: format!(
                "{} isn't one of the values of `{}`",
                val_text(literal),
                annotation.trim()
            ),
            help: None,
            warning: false,
        })
    }

    /// Whether a union member takes a literal: `Some(true)` or
    /// `Some(false)` when that is certain, `None` otherwise.
    /// `judged_by_value` is set for a member that rules out a literal by its
    /// values (a literal type, a literal union, a refinement), which the
    /// type checker doesn't see.
    fn member_takes_literal(
        &self,
        ns: &str,
        member: &TypeExpr,
        literal: &Val,
        judged_by_value: &mut bool,
        depth: usize,
    ) -> Option<bool> {
        // Only an alias defined in terms of itself nests this deep.
        if depth > 16 {
            return None;
        }
        let built_in = |name: &str| -> Option<bool> {
            Some(match (name, literal) {
                ("Any", _) => true,
                ("Str", Val::Str(_))
                | ("Int", Val::Int(_))
                | ("Dec", Val::Dec(_) | Val::Int(_))
                | ("Bool", Val::Bool(_))
                | ("Null", Val::Null) => true,
                // A whole Dec converts to an Int.
                ("Int", Val::Dec(_)) => return None,
                ("Str" | "Int" | "Dec" | "Bool" | "Null" | "Vec" | "Map" | "Bytes", _) => false,
                _ => return None,
            })
        };
        match member {
            TypeExpr::Any => Some(true),
            TypeExpr::Literal(lit) => {
                *judged_by_value = true;
                // `1` isn't a value of `1.0 | 2.0`: only the types Int and
                // Dec convert a number.
                Some(literal_type_val(lit) == *literal)
            }
            TypeExpr::Builtin(builtin) => built_in(&builtin.to_string()),
            TypeExpr::Optional(inner) => {
                if *literal == Val::Null {
                    return Some(true);
                }
                self.member_takes_literal(ns, inner, literal, judged_by_value, depth)
            }
            TypeExpr::Named(name) | TypeExpr::Simple(name) => {
                if let Some(taken) = built_in(name) {
                    return Some(taken);
                }
                let key = self.type_key(ns, name)?;
                let type_def = self.types.get(&key).copied()?;
                if let Some(values) = self.literal_members.get(&key) {
                    *judged_by_value = true;
                    return Some(type_def.is_open || values.contains(literal));
                }
                let type_ns = key.rsplit_once('/').map_or(ns, |(n, _)| n);
                // An alias (`Lvl type Level | Null`) takes what its target
                // takes.
                if type_def.refinement.is_none()
                    && type_def.fields.is_none()
                    && type_def.variants.is_none()
                    && let Some(alias) = &type_def.type_alias
                {
                    return self.member_takes_literal(
                        type_ns,
                        alias,
                        literal,
                        judged_by_value,
                        depth + 1,
                    );
                }
                type_def.refinement.as_ref()?;
                *judged_by_value = true;
                Some(self.literal_fails(type_ns, type_def, literal, 0).is_none())
            }
            TypeExpr::Union(members) => {
                let mut flat = Vec::new();
                flatten_union(members, &mut flat);
                let mut all_reject = true;
                for inner in flat {
                    match self.member_takes_literal(ns, inner, literal, judged_by_value, depth) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => all_reject = false,
                    }
                }
                all_reject.then_some(false)
            }
            TypeExpr::Generic(..) => None,
        }
    }

    /// The record a constructor call builds: the type itself, or the payload
    /// of the enum variant it names (`Shape.Circle`). With its namespace and
    /// its name for messages.
    fn constructed_record<'t>(
        &'t self,
        callee_ns: &str,
        callee: &str,
        function: &Value,
        type_def: &'t TypeDef,
    ) -> Option<(String, &'t TypeDef, String)> {
        let payload = match function {
            Value::Ref(Ref::Var(var_ref)) => match &var_ref.var.deep_path {
                None => None,
                Some(DeepPath::Key(_)) => Some(variant_payload(function, type_def)?),
                Some(_) => return None,
            },
            _ => None,
        };
        let Some(payload) = payload else {
            return Some((callee_ns.to_string(), type_def, callee.to_string()));
        };
        let key = self.type_key(callee_ns, payload)?;
        let record = self.types.get(&key).copied()?;
        let record_ns = key.rsplit_once('/')?.0.to_string();
        let shown = payload.rsplit('/').next().unwrap_or(payload).to_string();
        Some((record_ns, record, shown))
    }

    /// Literal fields of a record built from a Map literal, against their
    /// field types, then the record's invariant when the fields it reads are
    /// literals. Nested Map literals are records' fields too.
    fn check_record_fields(
        &self,
        ns: &str,
        record: &TypeDef,
        entries: &ValIndexMap,
        site: &mut RecordSite,
        out: &mut ConstraintDiagnostics,
    ) {
        let Some(fields) = record.fields.as_ref() else {
            return;
        };
        // A one-argument custom constructor receives the Map and decides
        // what it means.
        let constructors = self
            .constructors
            .get(&format!("{ns}/{}", record.name.name()));
        if constructors.is_some_and(|ctors| ctors.iter().any(|c| c.args.args.len() == 1))
            || record
                .constructor_functions
                .iter()
                .flatten()
                .any(|c| c.args.args.len() == 1)
        {
            return;
        }
        let mut failed = false;
        for field in fields {
            let Some(value) = entries.get(&Val::from(field.name.name())) else {
                continue;
            };
            site.path.push(field.name.name().to_string());
            if let Some(literal) = scalar_literal(value) {
                if let Some(problem) = self.literal_problem(ns, &field.type_annotation, literal) {
                    failed |= !problem.warning;
                    problem.report(site.at(), site.location.clone(), out);
                }
            } else if let Some(inner) = map_literal(value)
                && let Some(TypeExpr::Named(name) | TypeExpr::Simple(name)) =
                    parse_type_annotation(&field.type_annotation)
                && let Some(key) = self.type_key(ns, &name)
                && let Some(inner_record) = self.types.get(&key).copied()
            {
                let inner_ns = key.rsplit_once('/').map_or(ns, |(n, _)| n);
                self.check_record_fields(inner_ns, inner_record, inner, site, out);
            }
            site.path.pop();
        }
        // A field that fails stops the constructor before its invariant.
        if failed || record.refinement.is_none() {
            return;
        }
        // The invariant reads the fields as the record holds them: `5` in a
        // `Dec` field is `5.0`. One whose value isn't known there leaves
        // the invariant to the runtime, like one that isn't a literal.
        let known: ValIndexMap = fields
            .iter()
            .filter_map(|field| {
                let key = Val::from(field.name.name());
                let literal = scalar_literal(entries.get(&key)?)?;
                let ty = parse_type_annotation(&field.type_annotation)?;
                Some((key, self.held_value(ns, &ty, literal, 0)?))
            })
            .collect();
        let candidate = Val::map(known.clone());
        if let Some(failed) = self.literal_fails(ns, record, &candidate, 0) {
            let fields = known
                .iter()
                .map(|(k, v)| match k {
                    Val::Str(k) => format!("{k}: {}", val_text(v)),
                    k => format!("{k}: {}", val_text(v)),
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.errors.push(diagnostic(
                "constraint-violation",
                format!(
                    "{{{fields}}} fails `{}` ({failed}){}",
                    record.name.name(),
                    site.at()
                ),
                None,
                false,
                site.location.clone(),
            ));
        }
    }

    /// The source of the refinement a literal fails, when bounded constant
    /// evaluation can tell.
    fn literal_fails(
        &self,
        ns: &str,
        type_def: &TypeDef,
        literal: &Val,
        depth: usize,
    ) -> Option<String> {
        if depth > 4 {
            return None;
        }
        // The boundary checks the base type first, converting an exact
        // number to it: `200.0` is the Int `200`.
        let converted = match &type_def.type_alias {
            Some(base) => Some(self.exact_base_value(ns, base, literal, depth)?),
            None => None,
        };
        let literal = converted.as_ref().unwrap_or(literal);
        // An alias of another refinement must satisfy that one too.
        if let Some(TypeExpr::Named(base) | TypeExpr::Simple(base)) = &type_def.type_alias
            && let Some(base_def) = self.type_def(ns, base)
            && let Some(failed) = self.literal_fails(ns, base_def, literal, depth + 1)
        {
            return Some(failed);
        }
        let refinement = type_def.refinement.as_ref()?;
        let (predicate_ns, defs) = self.predicate_defs(refinement)?;
        let def = defs.first()?;
        let parameter = def.args.args.first()?.var.sym.name();
        let mut evaluator = Evaluator {
            index: self,
            ns: predicate_ns.to_string(),
            locals: AHashMap::from_iter([(parameter.to_string(), literal.clone())]),
            fuel: 256,
            depth: 0,
        };
        match evaluator.eval(&def.body) {
            Some(Val::Bool(false)) => Some(refinement.source.clone()),
            _ => None,
        }
    }

    /// `literal` as a field declared `ty` holds it, a number converted to
    /// the field's type. `None` when that can't be told, as for a union
    /// that takes it more than one way, or the field doesn't take it.
    fn held_value(&self, ns: &str, ty: &TypeExpr, literal: &Val, depth: usize) -> Option<Val> {
        if !matches!(literal, Val::Int(_) | Val::Dec(_)) || depth > 4 {
            return Some(literal.clone());
        }
        match ty {
            TypeExpr::Optional(inner) => self.held_value(ns, inner, literal, depth + 1),
            TypeExpr::Union(members) => {
                let mut held = members
                    .iter()
                    .map(|member| self.held_value(ns, member, literal, depth + 1));
                let first = held.next()??;
                held.all(|value| value.as_ref() == Some(&first))
                    .then_some(first)
            }
            TypeExpr::Named(name) | TypeExpr::Simple(name)
                if let Some(alias) =
                    self.type_def(ns, name).and_then(|t| t.type_alias.as_ref())
                    && !matches!(name.as_str(), "Int" | "Dec") =>
            {
                self.held_value(ns, alias, literal, depth + 1)
            }
            _ => self.exact_base_value(ns, ty, literal, depth),
        }
    }

    /// `literal` as the boundary's base check of `base` leaves it: an
    /// integral Dec becomes an Int for an `Int` base, and an Int a Dec for a
    /// `Dec` base. `None` for a Dec an `Int` base rejects, so no predicate
    /// runs on it.
    fn exact_base_value(
        &self,
        ns: &str,
        base: &TypeExpr,
        literal: &Val,
        depth: usize,
    ) -> Option<Val> {
        let name = match base {
            TypeExpr::Builtin(BuiltinType::Int) => "Int",
            TypeExpr::Builtin(BuiltinType::Dec) => "Dec",
            TypeExpr::Named(name) | TypeExpr::Simple(name) => name.as_str(),
            _ => return Some(literal.clone()),
        };
        match (name, literal) {
            ("Int", Val::Dec(d)) => {
                if d.floor() == *d
                    && let Ok(n) = d.to_i64()
                {
                    Some(Val::Int(n))
                } else {
                    None
                }
            }
            ("Dec", Val::Int(n)) => Some(Val::Dec(fastnum::D256::from(*n))),
            ("Int" | "Dec", _) => Some(literal.clone()),
            _ => match self.type_def(ns, name).and_then(|t| t.type_alias.as_ref()) {
                Some(inner) if depth < 4 => self.exact_base_value(ns, inner, literal, depth + 1),
                _ => Some(literal.clone()),
            },
        }
    }

    fn warn_representation(
        &self,
        ns: &str,
        name: &str,
        warned: &mut AHashSet<String>,
        out: &mut ConstraintDiagnostics,
        location: Option<ErrorLocation>,
    ) {
        let Some(type_def) = self.type_def(ns, name) else {
            return;
        };
        let primitive = matches!(type_def.type_alias, Some(TypeExpr::Builtin(_)))
            || matches!(&type_def.type_alias, Some(TypeExpr::Named(n) | TypeExpr::Simple(n)) if matches!(n.as_str(), "Int" | "Dec" | "Str" | "Bool"));
        // One warning per type; one without a location can't be shown, so it
        // doesn't count.
        if !primitive
            || type_def.refinement.is_none()
            || location.is_none()
            || !warned.insert(name.to_string())
        {
            return;
        }
        out.warnings.push(diagnostic(
            "where-changes-representation",
            format!(
                "`{name}` has a `where` clause, so its values are plain base values without a type tag. `is-type` and `match` on `{name}` run its predicate"
            ),
            None,
            true,
            location,
        ));
    }

    /// `binding-shadows-function`: a binding written `name (…)` whose name is
    /// a function. A call never has a space before `(`, so `if (x) {…}` or
    /// `assert (…)` binds a local that hides the function instead of calling it.
    fn check_binding_shadows(&self, ns: &str, var: &Var, out: &mut ConstraintDiagnostics) {
        if !var
            .meta
            .as_ref()
            .is_some_and(crate::lang::ast::is_spaced_paren_binding_meta)
        {
            return;
        }
        let name = var.sym.name();
        let is_function = self.core.get(name).is_some_and(|info| {
            info.variable_type == crate::lang::compiler::core_registry::CoreVariableType::Function
        }) || matches!(
            self.vars.get(&(ns.to_string(), name.to_string())),
            Some((_, Value::Fn(_)))
        );
        if !is_function {
            return;
        }
        let help =
            format!("a call has no space before `(`: write `{name}(…)`, or rename the binding");
        out.warnings.push(diagnostic(
            "binding-shadows-function",
            format!("`{name} (…)` binds a local named `{name}`, which hides the `{name}` function"),
            Some(&help),
            true,
            var.src.as_ref().map(error_location),
        ));
    }

    /// `binding-shadows-function` at namespace level: `if (x) { … }` written
    /// as a statement of its own binds `if` to the lambda `(x) { … }`. A
    /// definition is written `name fn (x) { … }`, so a bare lambda bound to a
    /// core function's name is taken for a mistaken call.
    fn check_top_level_shadow(&self, var: &Var, value: &Value, out: &mut ConstraintDiagnostics) {
        if var.meta.is_some() || !matches!(value, Value::Lambda(_)) {
            return;
        }
        let name = var.sym.name();
        let is_core_function = self.core.get(name).is_some_and(|info| {
            info.variable_type == crate::lang::compiler::core_registry::CoreVariableType::Function
        });
        if !is_core_function {
            return;
        }
        let help = format!(
            "a call has no space before `(`: write `{name}(…)`. To define a function, write `{name} fn (…) {{ … }}`"
        );
        out.warnings.push(diagnostic(
            "binding-shadows-function",
            format!(
                "`{name} (…)` binds a variable named `{name}`, which hides the `{name}` function"
            ),
            Some(&help),
            true,
            var.src.as_ref().map(error_location),
        ));
    }

    fn check_representation_call(
        &self,
        ns: &str,
        call: &FnCall,
        warned: &mut AHashSet<String>,
        out: &mut ConstraintDiagnostics,
    ) {
        if self.core_call(ns, call) != Some("is-type") {
            return;
        }
        let Some(Value::Ref(Ref::Var(type_ref))) = call.args.get(1).map(|a| &a.value) else {
            return;
        };
        self.warn_representation(
            ns,
            type_ref.var.sym.name(),
            warned,
            out,
            call.src.as_ref().map(error_location),
        );
    }

    fn check_representation_arm(
        &self,
        ns: &str,
        arm: &crate::lang::ast::MatchArm,
        warned: &mut AHashSet<String>,
        out: &mut ConstraintDiagnostics,
    ) {
        let location = arm.src.as_ref().map(error_location);
        if let Some(type_name) = arm.type_name.as_deref()
            && arm.variant.is_none()
        {
            self.warn_representation(ns, type_name, warned, out, location.clone());
        }
        for alt in &arm.alternatives {
            if let Some(type_name) = alt.type_name.as_deref()
                && alt.variant.is_none()
            {
                self.warn_representation(ns, type_name, warned, out, location.clone());
            }
        }
    }
}

/// What a call's name is declared as.
enum Declared<'a> {
    Type,
    Function(&'a [FnDef]),
}

/// A read of a body's variable in a predicate, or in a function it calls.
struct BodyRead {
    name: String,
    /// Whether the name is called, as `length` in `gt(length(%), 0)`.
    called: bool,
}

/// The names a body's variables can be read under, and the search for the
/// first such read in an expression that binds names of its own.
struct FreeReads<'s> {
    /// The body's variables.
    enclosing: &'s AHashSet<String>,
    /// The names the expression has bound so far, innermost last. They are
    /// bound as a body binds them: a block's to the end of the body around
    /// it, a branch's to the end of the branch, and those of a `parallel`
    /// block for each of its bindings and after it.
    bound: &'s mut Vec<String>,
    /// Those of the body's variables that the expression doesn't read by
    /// calling them: called, each is the function its name is outside the
    /// body.
    functions: &'s AHashSet<String>,
}

/// The first read in `value` of a name in `enclosing` that `bound`, and the
/// names `value` binds on the way, don't hide. A call by a name in
/// `functions` isn't a read.
fn first_free_read(
    value: &Value,
    bound: &mut Vec<String>,
    enclosing: &AHashSet<String>,
    functions: &AHashSet<String>,
) -> Option<BodyRead> {
    FreeReads {
        enclosing,
        bound,
        functions,
    }
    .value(value)
}

/// Which of a type's own constructors a call of the type runs.
enum ConstructorCall {
    /// The one that takes a Map, before the default constructor: the call
    /// passes the type's fields.
    Fields,
    /// Any: the call spreads its arguments.
    Spread,
    /// Those that take this many arguments.
    Arity(usize),
}

impl ConstructorCall {
    /// A name for the constructors the call runs, among the type's.
    fn key(&self, callee: &str) -> String {
        match self {
            ConstructorCall::Fields => format!("{callee}/Map"),
            ConstructorCall::Spread => callee.to_string(),
            ConstructorCall::Arity(arity) => format!("{callee}/{arity}"),
        }
    }

    fn runs(&self, constructor: &FnDef) -> bool {
        let declared = constructor.args.args.len();
        match self {
            ConstructorCall::Fields => super::named_args::map_parameter(constructor).is_some(),
            ConstructorCall::Spread => true,
            ConstructorCall::Arity(arity) if constructor.args.variadic => {
                *arity >= declared.saturating_sub(1)
            }
            ConstructorCall::Arity(arity) => declared == *arity,
        }
    }
}

impl FreeReads<'_> {
    fn name(&self, name: &str) -> Option<BodyRead> {
        (!local_names::is_local_name(name)
            && self.enclosing.contains(name)
            && !self.bound.iter().any(|b| b == name))
        .then(|| BodyRead {
            name: name.to_string(),
            called: false,
        })
    }

    /// The dynamic indexes of a path: `i` in `xs[i]`.
    fn path(&self, path: &DeepPath) -> Option<BodyRead> {
        match path {
            DeepPath::DynamicIndex(name) => self.name(name),
            DeepPath::Chain(first, rest) => self.path(first).or_else(|| self.path(rest)),
            DeepPath::Index(_) | DeepPath::Key(_) | DeepPath::Append => None,
        }
    }

    fn var(&self, var: &Var) -> Option<BodyRead> {
        self.name(var.sym.name()).or_else(|| {
            [&var.deep_path, &var.deep_set]
                .into_iter()
                .flatten()
                .find_map(|path| self.path(path))
        })
    }

    /// Run `branch`, whose bindings end with it.
    fn scoped<T>(&mut self, branch: impl FnOnce(&mut Self) -> T) -> T {
        let mark = self.bound.len();
        let out = branch(self);
        self.bound.truncate(mark);
        out
    }

    /// A function, lambda or constructor body.
    fn body(&mut self, params: &[crate::lang::ast::FnArg], body: &Value) -> Option<BodyRead> {
        self.scoped(|reads| {
            reads
                .bound
                .extend(params.iter().map(|a| a.var.sym.name().to_string()));
            reads.value(body)
        })
    }

    fn call(&mut self, call: &FnCall) -> Option<BodyRead> {
        let names_function = matches!(call.function.as_ref(), Value::Ref(Ref::Var(function))
            if self.functions.contains(function.var.sym.name()));
        if !names_function {
            let callee = self.value(&call.function).map(|read| BodyRead {
                called: matches!(call.function.as_ref(), Value::Ref(Ref::Var(function))
                    if function.var.sym.name() == read.name),
                ..read
            });
            if callee.is_some() {
                return callee;
            }
        }
        for arg in &call.args {
            // A block passed as an argument is a branch: it may run where
            // it is forced.
            let found = if matches!(arg.value, Value::Flow(_)) {
                self.scoped(|reads| reads.value(&arg.value))
            } else {
                self.value(&arg.value)
            };
            if found.is_some() {
                return found;
            }
        }
        call.result_path.as_ref().and_then(|path| self.path(path))
    }

    fn val(&mut self, val: &Val) -> Option<BodyRead> {
        match val {
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any().downcast_ref::<AstNode>() {
                    self.value(&node.0)
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    self.call(call)
                } else {
                    None
                }
            }
            Val::Vec(items) => items.iter().find_map(|item| self.val(item)),
            Val::Map(entries) => entries.values().find_map(|item| self.val(item)),
            _ => None,
        }
    }

    /// A block. What it binds stays bound after it, as the caller ends the
    /// branch or body the block is in.
    fn flow(&mut self, flow: &Flow) -> Option<BodyRead> {
        if flow.flow_type == FlowType::Pipe {
            return flow.expressions.iter().find_map(|expr| self.value(expr));
        }
        let is_parallel = is_parallel(flow);
        if is_parallel {
            // The bindings of a `parallel` block read each other in any
            // order.
            let mut i = 0;
            while i < flow.expressions.len() {
                let (statement, next) = statement_at(&flow.expressions, i);
                if let Statement::Binding(target, _) = statement {
                    self.bound.push(target.var.sym.name().to_string());
                }
                i = next;
            }
        }
        let mut i = 0;
        while i < flow.expressions.len() {
            let (statement, next) = statement_at(&flow.expressions, i);
            i = next;
            let found = match statement {
                // Each binding's value is a body of its own.
                Statement::Binding(target, bound) if is_parallel => {
                    self.scoped(|reads| reads.binding(target, bound))
                }
                Statement::Binding(target, bound) => self.binding(target, bound),
                Statement::Other(expr) => self.value(expr),
            };
            if found.is_some() {
                return found;
            }
        }
        None
    }

    fn binding(&mut self, target: &VarRef, bound: &Value) -> Option<BodyRead> {
        let name = target.var.sym.name().to_string();
        // A function, a type and a lambda may name themselves.
        if target.var.deep_path.is_none()
            && target.var.deep_set.is_none()
            && matches!(bound, Value::Fn(_) | Value::TypeDef(_) | Value::Lambda(_))
        {
            self.bound.push(name);
            return self.value(bound);
        }
        let mut found = self.value(bound);
        if found.is_none() && (target.var.deep_path.is_some() || target.var.deep_set.is_some()) {
            // A deep set (`config.limit 1`) reads the variable it changes.
            found = self.var(&target.var);
        }
        self.bound.push(name);
        found
    }

    fn arm(&mut self, arm: &MatchArm) -> Option<BodyRead> {
        let literals = arm.value_literal.iter().chain(
            arm.alternatives
                .iter()
                .filter_map(|alt| alt.value_literal.as_ref()),
        );
        for literal in literals {
            let found = self.value(literal);
            if found.is_some() {
                return found;
            }
        }
        self.scoped(|reads| {
            reads.bound.extend(arm.binding.iter().cloned());
            reads.value(&arm.body)
        })
    }

    fn value(&mut self, value: &Value) -> Option<BodyRead> {
        match value {
            Value::Ref(Ref::Var(var_ref)) => self.var(&var_ref.var),
            // `[...allowed]`
            Value::VariadicExpansion(name) => self.name(name),
            Value::Ref(Ref::Ns(_)) | Value::Unbound(_) | Value::Placeholder(_) => None,
            Value::FnCall(call) => self.call(call),
            Value::Flow(flow) => self.flow(flow),
            Value::CondDefault(flow) => self.scoped(|reads| reads.flow(flow)),
            Value::Cond(_, condition, flow) => self
                .value(condition)
                .or_else(|| self.scoped(|reads| reads.flow(flow))),
            Value::Lambda(lambda) => self.body(&lambda.args.args, &lambda.body),
            Value::Fn(defs) => defs
                .iter()
                .find_map(|def| self.body(&def.args.args, &def.body)),
            Value::TypeDef(def) => def
                .constructor_functions
                .iter()
                .flatten()
                .find_map(|ctor| self.body(&ctor.args.args, &ctor.body))
                .or_else(|| {
                    def.implementations
                        .iter()
                        .flatten()
                        .find_map(|arrow| self.value(&arrow.implementation))
                }),
            Value::TypeImplementation(arrow) => self.value(&arrow.implementation),
            Value::MultipleValues(values) => match local_binding(values) {
                Some((target, bound)) => self.binding(target, bound),
                None => values.iter().find_map(|v| self.value(v)),
            },
            Value::TemplateLiteral(template) => template.parts.iter().find_map(|part| match part {
                TemplatePart::Expression(expr) => self.value(expr),
                TemplatePart::Text(_) => None,
            }),
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => self.value(inner),
            Value::Match(m) => self
                .value(&m.value)
                .or_else(|| m.arms.iter().find_map(|arm| self.arm(arm))),
            Value::MatchArm(arm) => self.arm(arm),
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => base_entries
                .values()
                .find_map(|v| self.val(v))
                .or_else(|| spread_entries.iter().find_map(|(_, v)| self.value(v))),
            Value::Val(val, _) => self.val(val),
        }
    }
}

/// The type names a value of `type_expr` is checked against as a whole:
/// those of its union members and optional inner type, but not those of
/// collection elements.
fn whole_value_names(type_expr: &TypeExpr, names: &mut Vec<String>) {
    match type_expr {
        TypeExpr::Simple(name) | TypeExpr::Named(name) => names.push(name.clone()),
        TypeExpr::Optional(inner) => whole_value_names(inner, names),
        TypeExpr::Union(members) => {
            for member in members {
                whole_value_names(member, names);
            }
        }
        _ => {}
    }
}

fn collect_names(type_expr: &TypeExpr, names: &mut Vec<String>) {
    match type_expr {
        TypeExpr::Simple(name) | TypeExpr::Named(name) => names.push(name.clone()),
        TypeExpr::Generic(_, params) => {
            for param in params {
                collect_names(param, names);
            }
        }
        TypeExpr::Optional(inner) => collect_names(inner, names),
        TypeExpr::Union(members) => {
            for member in members {
                collect_names(member, names);
            }
        }
        _ => {}
    }
}

/// Bounded constant evaluation of a predicate on a literal candidate. It
/// knows the canonical predicate functions and follows calls into the
/// program's own functions. It interprets rather than runs, and gives up
/// (`None`) on anything it doesn't know, so it can't report a literal that
/// would pass.
struct Evaluator<'i, 'a> {
    index: &'i Index<'a>,
    /// The namespace of the body being evaluated.
    ns: String,
    /// The parameters and local bindings in scope.
    locals: AHashMap<String, Val>,
    /// Evaluation steps left, shared by every call.
    fuel: usize,
    /// Calls into the program's functions in progress.
    depth: usize,
}

/// How deep the evaluator follows calls into the program's functions.
const MAX_CALL_DEPTH: usize = 8;

fn as_number(val: &Val) -> Option<fastnum::D256> {
    match val {
        Val::Int(n) => Some(fastnum::D256::from(*n)),
        Val::Dec(d) => Some(*d),
        _ => None,
    }
}

/// Whether a value certainly has the plain type an annotation names. Any
/// other annotation is unknown, so evaluation gives up.
fn admits(annotation: Option<&str>, value: &Val) -> bool {
    match annotation {
        None | Some("Any") => true,
        Some("Str") => matches!(value, Val::Str(_)),
        Some("Int") => matches!(value, Val::Int(_)),
        Some("Dec") => matches!(value, Val::Dec(_)),
        Some("Bool") => matches!(value, Val::Bool(_)),
        Some("Null") => matches!(value, Val::Null),
        Some(_) => false,
    }
}

impl Evaluator<'_, '_> {
    fn eval(&mut self, expr: &Value) -> Option<Val> {
        self.fuel = self.fuel.checked_sub(1)?;
        match expr {
            Value::Val(val, _) => match val {
                Val::Int(_) | Val::Dec(_) | Val::Str(_) | Val::Bool(_) | Val::Null => {
                    Some(val.clone())
                }
                Val::Vec(items) => Some(Val::vec(
                    items
                        .iter()
                        .map(|item| match item {
                            Val::Int(_) | Val::Dec(_) | Val::Str(_) | Val::Bool(_) | Val::Null => {
                                Some(item.clone())
                            }
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>()?,
                )),
                _ => None,
            },
            Value::Ref(Ref::Var(var_ref)) => self.lookup(&var_ref.var),
            Value::Flow(flow) => self.eval_flow(flow),
            Value::FnCall(call) => self.eval_call(call),
            _ => None,
        }
    }

    /// A local, or a top-level literal constant of the namespace. A record
    /// candidate is read only by field (`%.low`), since it holds just the
    /// fields given as literals.
    fn lookup(&self, var: &Var) -> Option<Val> {
        let name = var.sym.name();
        let value = match self.locals.get(name) {
            Some(value) => value.clone(),
            None => match self.index.vars.get(&(self.ns.clone(), name.to_string())) {
                Some((_, value)) => literal(value)?.clone(),
                None => return None,
            },
        };
        match (&var.deep_path, value) {
            (None, Val::Map(_)) => None,
            (None, value) => Some(value),
            (Some(DeepPath::Key(key)), Val::Map(entries)) => {
                scalar_literal(entries.get(&Val::from(key.as_str()))?).cloned()
            }
            _ => None,
        }
    }

    fn eval_flow(&mut self, flow: &Flow) -> Option<Val> {
        if !flow.aliases.is_empty() || flow.result_modifier.is_some() {
            return None;
        }
        match flow.flow_type {
            FlowType::Serial | FlowType::SerialShort => self.eval_serial(&flow.expressions),
            FlowType::Cond | FlowType::CondShort => self.eval_cond(&flow.expressions),
            _ => None,
        }
    }

    /// A body's bindings, in order, then its last expression.
    fn eval_serial(&mut self, expressions: &[Value]) -> Option<Val> {
        let saved = self.locals.clone();
        let result = self.eval_serial_scoped(expressions);
        self.locals = saved;
        result
    }

    fn eval_serial_scoped(&mut self, expressions: &[Value]) -> Option<Val> {
        let (last, bindings) = expressions.split_last()?;
        for binding in bindings {
            let Value::MultipleValues(values) = binding else {
                return None;
            };
            let (var_ref, value) = local_binding(values)?;
            let var = &var_ref.var;
            if var.type_annotation.is_some() || var.deep_set.is_some() || var.deep_path.is_some() {
                return None;
            }
            let value = self.eval(value)?;
            self.locals.insert(var.sym.name().to_string(), value);
        }
        // A body that ends in a binding has that binding's value.
        if matches!(last, Value::MultipleValues(values) if local_binding(values).is_some()) {
            return None;
        }
        self.eval(last)
    }

    /// The first arm whose condition is `true`. A non-Bool condition, or no
    /// arm matching, gives up.
    fn eval_cond(&mut self, arms: &[Value]) -> Option<Val> {
        for arm in arms {
            match arm {
                Value::Cond(_, condition, body) => match self.eval(condition)? {
                    Val::Bool(true) => return self.eval_flow_body(body),
                    Val::Bool(false) => {}
                    _ => return None,
                },
                Value::CondDefault(body) => return self.eval_flow_body(body),
                _ => return None,
            }
        }
        None
    }

    fn eval_flow_body(&mut self, body: &Flow) -> Option<Val> {
        if !body.aliases.is_empty() || body.result_modifier.is_some() {
            return None;
        }
        self.eval_serial(&body.expressions)
    }

    /// A call to one of the program's functions: its one definition for
    /// this many arguments, with plain parameter types and no constraints of
    /// its own, evaluated in its namespace.
    fn eval_user_call(&mut self, call: &FnCall) -> Option<Val> {
        if self.depth >= MAX_CALL_DEPTH
            || call
                .args
                .iter()
                .any(|a| a.lazy || a.spread || a.name.is_some())
        {
            return None;
        }
        let (callee_ns, callee) = self.index.resolve(&self.ns, &call.function)?;
        let defs = self.index.function_defs(&callee_ns, &callee)?;
        let mut matching = defs
            .iter()
            .filter(|d| !d.args.variadic && d.args.args.len() == call.args.len());
        let def = matching.next()?;
        if matching.next().is_some()
            || def.precondition.is_some()
            || def.args.args.iter().any(|a| a.lazy)
        {
            return None;
        }
        let mut locals = AHashMap::new();
        for (arg, param) in call.args.iter().zip(&def.args.args) {
            let value = self.eval(&arg.value)?;
            if !admits(param.type_annotation.as_deref(), &value) {
                return None;
            }
            locals.insert(param.var.sym.name().to_string(), value);
        }
        let saved_locals = std::mem::replace(&mut self.locals, locals);
        let saved_ns = std::mem::replace(&mut self.ns, callee_ns);
        self.depth += 1;
        let result = self.eval(&def.body);
        self.depth -= 1;
        self.locals = saved_locals;
        self.ns = saved_ns;
        let result = result?;
        admits(def.return_type.as_deref(), &result).then_some(result)
    }

    fn eval_call(&mut self, call: &FnCall) -> Option<Val> {
        if call.result_path.is_some() {
            return None;
        }
        // A parameter or local named like a function hides it.
        if let Value::Ref(Ref::Var(callee)) = call.function.as_ref()
            && (callee.var.deep_path.is_some() || self.locals.contains_key(callee.var.sym.name()))
        {
            return None;
        }
        let Some(name) = self.index.core_call(&self.ns, call) else {
            return self.eval_user_call(call);
        };
        let arg =
            |this: &mut Self, i: usize| -> Option<Val> { this.eval(&call.args.get(i)?.value) };
        let compare = |this: &mut Self| -> Option<std::cmp::Ordering> {
            let (a, b) = (arg(this, 0)?, arg(this, 1)?);
            as_number(&a)?.partial_cmp(&as_number(&b)?)
        };
        use std::cmp::Ordering::*;
        Some(match (name, call.args.len()) {
            ("gt", 2) => Val::Bool(compare(self)? == Greater),
            ("gte", 2) => Val::Bool(compare(self)? != Less),
            ("lt", 2) => Val::Bool(compare(self)? == Less),
            ("lte", 2) => Val::Bool(compare(self)? != Greater),
            ("eq", 2) => Val::Bool(arg(self, 0)? == arg(self, 1)?),
            ("ne", 2) => Val::Bool(arg(self, 0)? != arg(self, 1)?),
            ("between", 3) => {
                let x = as_number(&arg(self, 0)?)?;
                let low = as_number(&arg(self, 1)?)?;
                let high = as_number(&arg(self, 2)?)?;
                Val::Bool(low <= x && x <= high)
            }
            ("in", 2) => match arg(self, 1)? {
                Val::Vec(items) => Val::Bool(items.contains(&arg(self, 0)?)),
                _ => return None,
            },
            ("not", 1) => match arg(self, 0)? {
                Val::Bool(b) => Val::Bool(!b),
                _ => return None,
            },
            ("and", _) => {
                for i in 0..call.args.len() {
                    match arg(self, i)? {
                        Val::Bool(false) => return Some(Val::Bool(false)),
                        Val::Bool(true) => {}
                        _ => return None,
                    }
                }
                Val::Bool(true)
            }
            ("or", _) => {
                for i in 0..call.args.len() {
                    match arg(self, i)? {
                        Val::Bool(true) => return Some(Val::Bool(true)),
                        Val::Bool(false) => {}
                        _ => return None,
                    }
                }
                Val::Bool(false)
            }
            ("if", 2 | 3) => match arg(self, 0)? {
                Val::Bool(true) => arg(self, 1)?,
                Val::Bool(false) if call.args.len() == 3 => arg(self, 2)?,
                Val::Bool(false) => Val::Null,
                _ => return None,
            },
            ("is-null", 1) => Val::Bool(matches!(arg(self, 0)?, Val::Null)),
            ("length", 1) => match arg(self, 0)? {
                // Hot's `length` of a Str counts characters.
                Val::Str(s) => Val::Int(s.chars().count() as i64),
                Val::Vec(items) => Val::Int(items.len() as i64),
                _ => return None,
            },
            ("starts-with", 2) | ("ends-with", 2) | ("contains", 2) => {
                let (Val::Str(s), Val::Str(part)) = (arg(self, 0)?, arg(self, 1)?) else {
                    return None;
                };
                Val::Bool(match name {
                    "starts-with" => s.starts_with(part.as_ref()),
                    "ends-with" => s.ends_with(part.as_ref()),
                    _ => s.contains(part.as_ref()),
                })
            }
            _ => return None,
        })
    }
}
/// `unnamed-function`: a function at namespace level that no name, type or
/// arrow is above. `duplicate-overload`: overloads that take the same, so that
/// no call can reach the first, usually as the second one's name is missing.
/// Overloads that differ only in `lazy` take the same: the last one is called
/// for a literal, a name or a call alike.
fn check_overloads(var: &Var, value: &Value, out: &mut ConstraintDiagnostics) {
    // An arrow's variable has a made-up name and no place of its own.
    let (function, name, src) = match value {
        Value::TypeImplementation(arrow) => (
            &arrow.implementation,
            format!("{} -> {}", arrow.source_type, arrow.target_type),
            arrow.src.as_ref(),
        ),
        _ => (value, var.sym.name().to_string(), var.src.as_ref()),
    };
    let overloads = match function {
        Value::Fn(overloads) => overloads.as_slice(),
        Value::TypeDef(definition) => definition.constructor_functions.as_deref().unwrap_or(&[]),
        _ => return,
    };
    if name.starts_with("$var_") {
        out.warnings.push(diagnostic(
            "unnamed-function",
            "This function has no name, so nothing can call it".to_string(),
            Some("write its name before `fn`"),
            true,
            src.map(error_location),
        ));
        return;
    }
    let taken: Vec<_> = overloads.iter().map(parameter_types).collect();
    for (index, overload) in overloads.iter().enumerate() {
        let Some(types) = &taken[index] else {
            continue;
        };
        if !taken[..index]
            .iter()
            .flatten()
            .any(|earlier| earlier == types)
        {
            continue;
        }
        out.warnings.push(diagnostic(
            "duplicate-overload",
            format!(
                "`{name}` already has an overload that takes ({}), and only the last one is called",
                types.join(", ")
            ),
            Some("write this function's name before it, or remove one of the two"),
            true,
            overload.src.as_deref().or(src).map(error_location),
        ));
    }
}

/// What an overload is chosen by: the types of its parameters.
/// `None` for one with a `where`, which can be told apart by that.
fn parameter_types(overload: &FnDef) -> Option<Vec<String>> {
    if overload.precondition.is_some() {
        return None;
    }
    let mut types: Vec<String> = overload
        .args
        .args
        .iter()
        .map(|arg| arg.type_annotation.clone().unwrap_or_else(|| "Any".into()))
        .collect();
    if overload.args.variadic
        && let Some(last) = types.last_mut()
    {
        last.insert_str(0, "...");
    }
    Some(types)
}
