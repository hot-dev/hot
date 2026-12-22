//! What an expression reads from outside itself.
//!
//! [`free_reads`] visits every name, qualified name and type a value refers
//! to, leaving out the names the value binds for its own use: parameters, a
//! `match` arm's binding, and the bindings of its blocks. The dependency
//! analysis of `parallel` flows, the order namespaces start in, and the call
//! graph all ask this question. Each used to answer it with a walk of its
//! own, and each walk missed different things.

use crate::lang::ast::{
    AstNode, FlowType, FnArgs, FnCall, FnDef, MatchArm, NsPath, Ref, Source, TemplatePart, TypeDef,
    Value, VarRef,
};
use crate::val::Val;

/// One thing an expression refers to.
pub(super) enum Read<'a> {
    /// A bare name that nothing around it in the expression binds, and where
    /// it is, if the parser kept that.
    Name(&'a str, Option<&'a Source>),
    /// `::ns/name`, with an alias declared in the flow it is in resolved.
    /// The name can go on into the value (`::ns/Shape.Circle`).
    Qualified(&'a NsPath, &'a str),
    /// The types an annotation or a pattern names, as written
    /// (`Vec<::geo/Point>?`). See [`type_names`].
    Types(&'a str),
    /// The function that checks a `where` clause, by its qualified name.
    Predicate(&'a str),
}

/// Visit what `value` reads from outside itself.
///
/// A type reads what building or checking one of its values does: its
/// constructors and arrows, the predicate of its `where` clause, and the
/// types it holds.
pub(super) fn free_reads<'a>(value: &'a Value, visit: &mut dyn FnMut(Read<'a>)) {
    Reader {
        visit,
        bound: Vec::new(),
        aliases: Vec::new(),
    }
    .value(value);
}

/// The names in a type annotation, qualified or not: `Vec` and `::geo/Point`
/// in `Vec<::geo/Point>?`. The text of a literal type (`"a | b"`) holds none.
pub(super) fn type_names(annotation: &str) -> impl Iterator<Item = &str> {
    let mut rest = annotation;
    std::iter::from_fn(move || {
        loop {
            let c = rest.chars().next()?;
            let len = if c == '"' {
                super::local_names::quoted_literal_len(rest)
            } else if is_part_of_type_name(c) {
                rest.find(|c| !is_part_of_type_name(c))
                    .unwrap_or(rest.len())
            } else {
                c.len_utf8()
            };
            let (token, after) = rest.split_at(len);
            rest = after;
            if is_part_of_type_name(c) {
                return Some(token);
            }
        }
    })
}

/// `:`, `/` and `.` join a qualified name's parts and a variant to its type;
/// `@` and `#` are part of a local declaration's given name.
fn is_part_of_type_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '$' | ':' | '/' | '.' | '@' | '#')
}

struct Reader<'a, 'v> {
    visit: &'v mut dyn FnMut(Read<'a>),
    /// The names bound where the walk is, innermost last.
    bound: Vec<&'a str>,
    /// Aliases the flows around it declare: `(alias, namespace)`.
    aliases: Vec<(&'a NsPath, &'a NsPath)>,
}

impl<'a> Reader<'a, '_> {
    /// Walk a scope: what it binds is unknown after it.
    fn scoped(&mut self, walk: impl FnOnce(&mut Self)) {
        let outer = self.bound.len();
        walk(self);
        self.bound.truncate(outer);
    }

    fn name(&mut self, name: &'a str, source: Option<&'a Source>) {
        if !self.bound.contains(&name) {
            (self.visit)(Read::Name(name, source));
        }
    }

    fn types(&mut self, annotation: Option<&'a str>) {
        if let Some(annotation) = annotation {
            (self.visit)(Read::Types(annotation));
        }
    }

    /// The variables that index a path: `i` in `items[i]`.
    fn path(&mut self, path: Option<&'a crate::lang::ast::DeepPath>) {
        if let Some(path) = path {
            let mut names = Vec::new();
            super::collect_dynamic_index_vars(path, &mut names);
            names.into_iter().for_each(|name| self.name(name, None));
        }
    }

    fn variable(&mut self, var_ref: &'a VarRef) {
        let var = &var_ref.var;
        self.name(var.sym.name(), var_ref.src.as_ref().or(var.src.as_ref()));
        self.path(var.deep_path.as_ref());
        self.path(var.deep_set.as_ref());
    }

    fn arguments(&mut self, args: &'a FnArgs) {
        for arg in &args.args {
            self.types(arg.type_annotation.as_deref());
            self.bound.push(arg.var.sym.name());
        }
    }

    fn functions(&mut self, defs: &'a [FnDef]) {
        for def in defs {
            self.scoped(|reader| {
                reader.arguments(&def.args);
                reader.types(def.return_type.as_deref());
                if let Some(precondition) = &def.precondition {
                    (reader.visit)(Read::Predicate(&precondition.predicate));
                }
                reader.value(&def.body);
            });
        }
    }

    fn type_def(&mut self, type_def: &'a TypeDef) {
        for field in type_def.fields.iter().flatten() {
            self.types(Some(&field.type_annotation));
        }
        if let Some(base) = &type_def.type_alias {
            self.type_expr(base);
        }
        for variant in type_def.variants.iter().flatten() {
            self.types(variant.type_ref.as_deref());
        }
        if let Some(refinement) = &type_def.refinement {
            (self.visit)(Read::Predicate(&refinement.predicate));
        }
        self.functions(type_def.constructor_functions.as_deref().unwrap_or(&[]));
        for arrow in type_def.implementations.iter().flatten() {
            self.scoped(|reader| reader.value(&arrow.implementation));
        }
    }

    fn type_expr(&mut self, expr: &'a crate::lang::ast::TypeExpr) {
        use crate::lang::ast::TypeExpr;
        match expr {
            TypeExpr::Simple(name) | TypeExpr::Named(name) => self.types(Some(name)),
            TypeExpr::Generic(name, params) => {
                self.types(Some(name));
                params.iter().for_each(|param| self.type_expr(param));
            }
            TypeExpr::Union(members) => members.iter().for_each(|member| self.type_expr(member)),
            TypeExpr::Optional(inner) => self.type_expr(inner),
            TypeExpr::Builtin(_) | TypeExpr::Literal(_) | TypeExpr::Any => {}
        }
    }

    /// `target value`. The value is read before the name is bound, and a
    /// deep write (`m.count 1`) reads what it writes into.
    fn binding(&mut self, target: &'a VarRef, values: &'a [Value]) {
        let var = &target.var;
        self.types(var.type_annotation.as_deref());
        if var.deep_set.is_some() || var.deep_path.is_some() {
            self.variable(target);
        }
        // A function may call itself by the name being bound.
        if matches!(
            values,
            [Value::Fn(_) | Value::Lambda(_) | Value::TypeDef(_)]
        ) {
            self.bound.push(var.sym.name());
        }
        values.iter().for_each(|value| self.value(value));
        self.bound.push(var.sym.name());
    }

    /// The expressions of a flow. What a plain block binds stays bound after
    /// it, as it does when the program runs.
    fn flow(&mut self, flow: &'a crate::lang::ast::Flow) {
        let outer_aliases = self.aliases.len();
        if flow.flow_type == FlowType::Pipe {
            flow.expressions.iter().for_each(|stage| self.value(stage));
            return;
        }
        // The bindings of a parallel flow see each other in any order.
        if super::local_names::is_parallel(flow) {
            super::local_names::block_bindings(flow, &mut |target, _| {
                self.bound.push(target.var.sym.name());
            });
        }
        let mut aliases = flow.aliases.iter().peekable();
        let mut i = 0;
        while i < flow.expressions.len() {
            while let Some((_, alias, source)) = aliases.next_if(|(at, _, _)| *at <= i) {
                self.aliases.push((alias, source));
            }
            match super::local_names::bound_name(&flow.expressions, i) {
                Some(target) => {
                    self.binding(target, &flow.expressions[i + 1..=i + 1]);
                    i += 2;
                }
                None => {
                    self.value(&flow.expressions[i]);
                    i += 1;
                }
            }
        }
        self.aliases.truncate(outer_aliases);
    }

    fn call(&mut self, call: &'a FnCall) {
        self.value(&call.function);
        for arg in &call.args {
            self.scoped(|reader| reader.value(&arg.value));
        }
        self.path(call.result_path.as_ref());
    }

    fn arm(&mut self, arm: &'a MatchArm) {
        self.types(arm.type_name.as_deref());
        if let Some(literal) = &arm.value_literal {
            self.value(literal);
        }
        for alternative in &arm.alternatives {
            self.types(alternative.type_name.as_deref());
            if let Some(literal) = &alternative.value_literal {
                self.value(literal);
            }
        }
        self.scoped(|reader| {
            if let Some(binding) = &arm.binding {
                reader.bound.push(binding);
            }
            reader.value(&arm.body);
        });
    }

    fn value(&mut self, value: &'a Value) {
        match value {
            Value::Val(literal, _) => self.literal(literal),
            Value::Ref(Ref::Var(var_ref)) => self.variable(var_ref),
            Value::Ref(Ref::Ns(ns_ref)) => {
                if let Some(name) = &ns_ref.function_name {
                    let ns = self
                        .aliases
                        .iter()
                        .rev()
                        .find(|(alias, _)| **alias == ns_ref.ns)
                        .map_or(&ns_ref.ns, |(_, source)| *source);
                    (self.visit)(Read::Qualified(ns, name));
                }
            }
            Value::FnCall(call) => self.call(call),
            Value::Flow(flow) => self.flow(flow),
            Value::Fn(defs) => self.functions(defs),
            Value::TypeDef(type_def) => self.type_def(type_def),
            Value::TypeImplementation(arrow) => {
                self.scoped(|reader| reader.value(&arrow.implementation));
            }
            Value::Cond(_, condition, flow) => {
                self.value(condition);
                self.scoped(|reader| reader.flow(flow));
            }
            Value::CondDefault(flow) => self.scoped(|reader| reader.flow(flow)),
            Value::Match(expr) => {
                self.value(&expr.value);
                expr.arms.iter().for_each(|arm| self.arm(arm));
            }
            Value::MatchArm(arm) => self.arm(arm),
            Value::TemplateLiteral(template) => {
                for part in &template.parts {
                    if let TemplatePart::Expression(expression) = part {
                        self.value(expression);
                    }
                }
            }
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => self.value(inner),
            // `...xs` reads `xs`.
            Value::VariadicExpansion(name) => self.name(name, None),
            Value::MultipleValues(values) => match values.as_slice() {
                [Value::Ref(Ref::Var(target)), bound @ ..] if !bound.is_empty() => {
                    self.binding(target, bound);
                }
                values => values.iter().for_each(|value| self.value(value)),
            },
            Value::Lambda(lambda) => self.scoped(|reader| {
                reader.arguments(&lambda.args);
                reader.types(lambda.return_type.as_deref());
                reader.value(&lambda.body);
            }),
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                base_entries.values().for_each(|entry| self.literal(entry));
                spread_entries
                    .iter()
                    .for_each(|(_, spread)| self.value(spread));
            }
            Value::Unbound(_) | Value::Placeholder(_) => {}
        }
    }

    /// A Map or Vec literal holds each entry that isn't itself a literal as
    /// a boxed expression, at any depth.
    fn literal(&mut self, literal: &'a Val) {
        match literal {
            Val::Box(boxed) => {
                if let Some(AstNode(node)) = boxed.as_any().downcast_ref::<AstNode>() {
                    self.value(node);
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    self.call(call);
                }
            }
            Val::Map(entries) => entries.values().for_each(|entry| self.literal(entry)),
            Val::Vec(items) => items.iter().for_each(|item| self.literal(item)),
            _ => {}
        }
    }
}
