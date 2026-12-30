//! # Names of functions and types declared in a block
//!
//! A function or type declared in a function body has the visibility a
//! variable declared there has: from its declaration to the end of the body
//! around it, nested blocks, branches and closures included, and nowhere
//! else. Functions and types are known to the rest of the compiler, and to
//! the running program, by their namespace-qualified names, so a declaration
//! that kept its written name would share it with a namespace's function or
//! type, and with another body's.
//!
//! This pass gives each such declaration a name of its own before anything
//! is resolved, checked or compiled: `sq` declared in `f` is `sq@f`, and
//! `sq@g@f` when `g` is itself local to `f`. A second declaration of the same
//! name there is `sq#2@f`: the count belongs to the written name, so what
//! follows the first `@` is always the owner's own name, and two
//! declarations never share a name. Source names hold no `@`, so nothing
//! else can have such a name. Each reference the declaration is visible to is
//! renamed with it, so the later phases need no rule about where a name is
//! visible: an outer name and a local one are different names.
//!
//! A name is looked up as a variable's is. A reference before the declaration
//! is to whatever the name means outside the body; when it means nothing
//! there, it is to the declaration (a function can call one declared after
//! it).
//!
//! A declaration in a block that is in no function (`r { h fn … }`) makes a
//! name of its namespace, as a variable there does, and keeps the name it is
//! written with. Another block may bind the name again, so the compiler
//! registers such a function's signatures under a name of their own as well
//! (see [`block_function_name`]).
//!
//! The names appear in runtime messages, call traces and the tags of a local
//! type's values. Compile errors show a declaration by the name it is written
//! with (see [`display`]).

use crate::lang::ast::{
    AstNode, DeepPath, Flow, FlowType, FnCall, FnDef, MatchArm, Namespace, Program, Ref,
    Refinement, TemplatePart, TypeDef, TypeExpr, Value, Var, VarRef, WHERE_PREDICATE_PREFIX,
    WHERE_TYPE_PREFIX,
};
use crate::val::Val;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use std::sync::Arc;

/// Separates a declaration's written name from the name of the function it is
/// declared in. No source name holds it.
const SEPARATOR: char = '@';

/// Whether `name`, qualified or not, is one this pass gave a declaration.
pub fn is_local_name(name: &str) -> bool {
    name.contains(SEPARATOR)
}

/// The count that tells a later declaration of a name from an earlier one
/// in the same body (`sq#2@f`).
const COUNT: char = '#';

/// The name a local declaration is written with: `sq` for `sq@f`, `sq#2@f`
/// and `::ns/sq@f`. Any other name is as written already.
pub fn written_name(name: &str) -> &str {
    let Some((given, _)) = name.split_once(SEPARATOR) else {
        return name;
    };
    let short = given.rsplit('/').next().unwrap_or(given);
    short.split(COUNT).next().unwrap_or(short)
}

/// `name` with any local `@owner` segment removed while keeping a trailing
/// `.Variant` suffix (`::t/Kind@f.Small` -> `::t/Kind.Small`).
pub fn strip_local_owner(name: &str) -> std::borrow::Cow<'_, str> {
    let Some((written, rest)) = name.split_once(SEPARATOR) else {
        return std::borrow::Cow::Borrowed(name);
    };
    let written = written.split(COUNT).next().unwrap_or(written);
    match rest.find('.') {
        Some(dot) => std::borrow::Cow::Owned(format!("{written}{}", &rest[dot..])),
        None => std::borrow::Cow::Borrowed(written),
    }
}

/// Whether `name` (`sq@f`, `sq#2@g@f`, `Shape@f.Circle`) is declared somewhere
/// in the function or type `owner`.
pub(super) fn is_declared_in(name: &str, owner: &str) -> bool {
    name.rsplit_once(SEPARATOR)
        .is_some_and(|(_, outermost)| outermost.split('.').next() == Some(owner))
}

/// The name the signatures of the `count`th function declared as `written`
/// in blocks at the top of a namespace are registered under: `::ns/h@1`. A
/// count stands where a body's declaration has its owner, which no function
/// is named.
pub(super) fn block_function_name(written: &str, count: usize) -> String {
    format!("{written}{SEPARATOR}{count}")
}

/// The name a block function is written with, given the name its signatures
/// are registered under: `::ns/h` for `::ns/h@1`. `None` for any other name.
pub(super) fn block_function_written(name: &str) -> Option<&str> {
    let (written, count) = name.split_once(SEPARATOR)?;
    (!count.is_empty() && count.bytes().all(|digit| digit.is_ascii_digit())).then_some(written)
}

/// The written name and the count in a function's key, `::ns/h@2/1:Int`.
/// `None` for a key of any other function.
pub(super) fn block_function_count(key: &str) -> Option<(&str, usize)> {
    let (written, rest) = key.split_once(SEPARATOR)?;
    let count = rest.split('/').next()?;
    Some((written, count.parse().ok()?))
}

/// The length of the double-quoted string literal `s` starts with, both
/// quotes included: all of `s` when the literal doesn't end.
pub(super) fn quoted_literal_len(s: &str) -> usize {
    let mut chars = s.char_indices().skip(1);
    while let Some((index, c)) = chars.next() {
        if c == '\\' {
            let _ = chars.next();
        } else if c == '"' {
            return index + 1;
        }
    }
    s.len()
}

/// The length of the template literal `s` starts with, both backticks
/// included, or `None` when it doesn't end. An interpolation (`${...}`) may
/// hold string and template literals of its own.
fn template_literal_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'`' => return Some(index + 1),
            b'$' if bytes.get(index + 1) == Some(&b'{') => {
                index += 2;
                let mut open = 1;
                while open > 0 {
                    match bytes.get(index)? {
                        b'"' => index += quoted_literal_len(&s[index..]),
                        b'`' => index += template_literal_len(&s[index..])?,
                        b'{' => {
                            open += 1;
                            index += 1;
                        }
                        b'}' => {
                            open -= 1;
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
            }
            _ => index += 1,
        }
    }
    None
}

/// Whether `c` can be part of a declaration's name, given or written.
fn is_part_of_name(c: char) -> bool {
    is_name_char(c) || c == SEPARATOR || c == COUNT
}

/// Read `text` as a message, giving each local declaration's name in it
/// (`sq@f`, `P#2@f`) to `written`, and return the text with each name
/// replaced by what `written` returned for it, or `None` when nothing was
/// replaced. A name ends where its characters do, so one is found with a
/// namespace before it (`::ns/sq@f`) and a variant or field after it
/// (`Kind@f.small`), and never as a part of a longer name.
///
/// What a program wrote as text is never read for names:
///
/// - a string literal, `"..."`, wherever it stands;
/// - a template literal. A message quotes names and source with backticks
///   of its own, so a backtick opens a quote, and the next one closes it,
///   unless that one stands at the start of the quote or where the quote
///   has a bracket open (`(`, `[`, `{`): it starts a template literal then,
///   which runs to its own closing backtick. Quoted source is a whole
///   expression, so its brackets are closed where the quote ends.
///
/// Text that doesn't pair up (a literal with no end) is left as it is from
/// there on.
fn rewrite_names<'t>(
    text: &'t str,
    written: &mut dyn FnMut(&'t str) -> Option<&'t str>,
) -> Option<String> {
    let mut shown: Option<String> = None;
    // Up to where `text` has been copied to `shown`.
    let mut copied = 0;
    // The brackets open in the quote the scan is in.
    let mut quote: Option<usize> = None;
    let mut quote_start = 0;
    let mut index = 0;
    while let Some(c) = text[index..].chars().next() {
        let rest = &text[index..];
        match c {
            '"' => index += quoted_literal_len(rest),
            '`' => {
                let in_source = quote.is_some_and(|open| open > 0 || index == quote_start);
                let template = if in_source {
                    template_literal_len(rest)
                } else {
                    None
                };
                match template {
                    Some(len) => index += len,
                    None => {
                        index += 1;
                        quote = match quote {
                            None => {
                                quote_start = index;
                                Some(0)
                            }
                            Some(_) => None,
                        };
                    }
                }
            }
            '(' | '[' | '{' => {
                quote = quote.map(|open| open + 1);
                index += 1;
            }
            ')' | ']' | '}' => {
                quote = quote.map(|open| open.saturating_sub(1));
                index += 1;
            }
            c if is_part_of_name(c) => {
                let len = rest.find(|c| !is_part_of_name(c)).unwrap_or(rest.len());
                let name = &rest[..len];
                if is_local_name(name)
                    && let Some(written) = written(name)
                {
                    let shown = shown.get_or_insert_with(|| String::with_capacity(text.len()));
                    shown.push_str(&text[copied..index]);
                    shown.push_str(written);
                    copied = index + len;
                }
                index += len;
            }
            c => index += c.len_utf8(),
        }
    }
    shown.map(|mut shown| {
        shown.push_str(&text[copied..]);
        shown
    })
}

/// `text` with each of the given declarations shown by its written name
/// (see [`rewrite_names`] for what of the text is read).
pub(super) fn display(text: &mut String, names: &[String]) {
    if !text.contains(SEPARATOR) {
        return;
    }
    let shown = rewrite_names(text, &mut |name| {
        names
            .iter()
            .any(|declared| declared == name)
            .then(|| written_name(name))
    });
    if let Some(shown) = shown {
        *text = shown;
    }
}

/// `text` with the local declarations that `sources` name (a type tag, an
/// annotation, a function's name) shown by their written names. A source
/// holds names and literal types only, so a name with `@` outside a
/// literal is a local declaration's.
pub fn show_written(text: &mut String, sources: &[&str]) {
    if !text.contains(SEPARATOR) {
        return;
    }
    let mut names: Vec<&str> = Vec::new();
    for source in sources {
        rewrite_names(source, &mut |name| {
            names.push(name);
            None
        });
    }
    if names.is_empty() {
        return;
    }
    let shown = rewrite_names(text, &mut |name| {
        names.contains(&name).then(|| written_name(name))
    });
    if let Some(shown) = shown {
        *text = shown;
    }
}

/// Call `f` with each nested function and type declaration inside `value`.
pub(super) fn for_each_local<'a>(value: &'a Value, f: &mut dyn FnMut(&'a str, &'a Value)) {
    for_each_local_declaration(value, &mut |target, bound| f(target.var.sym.name(), bound));
}

/// [`for_each_local`], with the declaration's name as it is bound (including
/// functions and types declared in top-level `{ ... }` blocks).
pub(super) fn for_each_local_declaration<'a>(
    value: &'a Value,
    f: &mut dyn FnMut(&'a VarRef, &'a Value),
) {
    bindings(value, &mut |target, bound| {
        if declares(target, bound) {
            f(target, bound);
        }
    });
    children(value, &mut |child| for_each_local_declaration(child, f));
}

/// Rename every local declaration of `program`, and the references to it.
/// `is_core` says whether any namespace reads a name without importing it.
/// Returns the new names, for [`display`].
pub(super) fn rename(program: &mut Program, is_core: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut names = Vec::new();
    for namespace in program.namespaces.values_mut() {
        rename_namespace(namespace, is_core, &mut names);
    }
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    names
}

fn rename_namespace(
    namespace: &mut Namespace,
    is_core: &dyn Fn(&str) -> bool,
    names: &mut Vec<String>,
) {
    let declared: Vec<(usize, AHashSet<String>)> = namespace
        .scope
        .vars
        .values()
        .enumerate()
        .filter_map(|(index, value)| {
            let mut found = AHashSet::new();
            find_declarations(value, false, &mut found);
            (!found.is_empty()).then_some((index, found))
        })
        .collect();
    if declared.is_empty() {
        return;
    }
    let mut outside = AHashSet::new();
    for (var, value) in &namespace.scope.vars {
        outside.insert(var.sym.name().to_string());
        find_block_names(value, &mut outside);
    }
    let mut renamer = Renamer {
        outside,
        is_core,
        declared: AHashSet::new(),
        visible: Vec::new(),
        scopes: Vec::new(),
        owner: String::new(),
        used: AHashMap::new(),
        hidden: IndexMap::new(),
        names,
    };
    for (index, found) in declared {
        let Some((var, value)) = namespace.scope.vars.get_index_mut(index) else {
            continue;
        };
        renamer.declared = found;
        renamer.owner = owner_name(var.sym.name());
        renamer.value(value);
    }
    // `where` clauses in those bodies are declared at the top of the
    // namespace, and read the names of the body they are written in.
    let mut done = AHashSet::new();
    while let Some((name, visible)) = renamer.hidden.shift_remove_index(0) {
        if !done.insert(name.clone()) {
            continue;
        }
        let found = namespace
            .scope
            .vars
            .iter_mut()
            .find(|(var, _)| var.sym.name() == name);
        let Some((_, value)) = found else {
            continue;
        };
        renamer.declared = visible.iter().map(|entry| entry.written.clone()).collect();
        renamer.visible = visible;
        renamer.value(value);
        renamer.visible.clear();
    }
}

/// A declaration's name as part of the names of what it holds: an arrow's is
/// its source type, which may be qualified.
fn owner_name(name: &str) -> String {
    let short = name.rsplit('/').next().unwrap_or(name);
    short
        .chars()
        .map(|c| if is_name_char(c) { c } else { '-' })
        .collect()
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '$')
}

/// The name a flow's expression `i` binds the next one to, as the compiler
/// pairs them.
pub(super) fn bound_name(expressions: &[Value], i: usize) -> Option<&VarRef> {
    match expressions.get(i) {
        Some(Value::Ref(Ref::Var(target))) if i + 1 < expressions.len() => Some(target),
        _ => None,
    }
}

/// Whether binding `target` to `value` declares a function or type.
fn declares(target: &VarRef, value: &Value) -> bool {
    target.var.deep_path.is_none()
        && target.var.deep_set.is_none()
        && matches!(value, Value::Fn(_) | Value::TypeDef(_))
}

pub(super) fn is_parallel(flow: &Flow) -> bool {
    matches!(flow.flow_type, FlowType::Parallel | FlowType::ParallelShort)
}

/// Visit what `value` holds, but for the values it binds to names.
pub(super) fn children<'a>(value: &'a Value, f: &mut dyn FnMut(&'a Value)) {
    fn val<'a>(literal: &'a Val, f: &mut dyn FnMut(&'a Value)) {
        match literal {
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any().downcast_ref::<AstNode>() {
                    f(&node.0);
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    f(&call.function);
                    call.args.iter().for_each(|arg| f(&arg.value));
                }
            }
            Val::Map(map) => map.values().for_each(|item| val(item, f)),
            Val::Vec(items) => items.iter().for_each(|item| val(item, f)),
            _ => {}
        }
    }
    match value {
        Value::Val(literal, _) => val(literal, f),
        Value::FnCall(call) => {
            f(&call.function);
            call.args.iter().for_each(|arg| f(&arg.value));
        }
        Value::Flow(flow) => flow.expressions.iter().for_each(f),
        Value::Fn(defs) => defs.iter().for_each(|def| f(&def.body)),
        Value::TypeDef(def) => {
            for def in def.constructor_functions.iter().flatten() {
                f(&def.body);
            }
            for arrow in def.implementations.iter().flatten() {
                f(&arrow.implementation);
            }
        }
        Value::TypeImplementation(arrow) => f(&arrow.implementation),
        Value::Cond(_, condition, flow) => {
            f(condition);
            flow.expressions.iter().for_each(f);
        }
        Value::CondDefault(flow) => flow.expressions.iter().for_each(f),
        Value::TemplateLiteral(template) => {
            for part in &template.parts {
                if let TemplatePart::Expression(expression) = part {
                    f(expression);
                }
            }
        }
        Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => f(inner),
        Value::MultipleValues(values) => values.iter().for_each(f),
        Value::Lambda(lambda) => f(&lambda.body),
        Value::Match(expr) => {
            f(&expr.value);
            expr.arms.iter().for_each(|arm| match_arm_children(arm, f));
        }
        Value::MatchArm(arm) => match_arm_children(arm, f),
        Value::MapWithSpread {
            base_entries,
            spread_entries,
        } => {
            base_entries.values().for_each(|item| val(item, f));
            spread_entries.iter().for_each(|(_, spread)| f(spread));
        }
        Value::Ref(_) | Value::Unbound(_) | Value::VariadicExpansion(_) | Value::Placeholder(_) => {
        }
    }
}

/// What a match arm holds: the values its patterns compare with, and its
/// body.
fn match_arm_children<'a>(arm: &'a MatchArm, f: &mut dyn FnMut(&'a Value)) {
    if let Some(literal) = &arm.value_literal {
        f(literal);
    }
    for alternative in &arm.alternatives {
        if let Some(literal) = &alternative.value_literal {
            f(literal);
        }
    }
    f(&arm.body);
}

/// The bindings of a block: those `expressions` make, in order.
pub(super) fn bindings<'a>(value: &'a Value, f: &mut dyn FnMut(&'a VarRef, &'a Value)) {
    match value {
        Value::Flow(flow) => block_bindings(flow, f),
        Value::Cond(_, _, flow) | Value::CondDefault(flow) => block_bindings(flow, f),
        Value::MultipleValues(values) => {
            if let [Value::Ref(Ref::Var(target)), bound] = values.as_slice() {
                f(target, bound);
            }
        }
        _ => {}
    }
}

pub(super) fn block_bindings<'a>(flow: &'a Flow, f: &mut dyn FnMut(&'a VarRef, &'a Value)) {
    if flow.flow_type == FlowType::Pipe {
        return;
    }
    let mut i = 0;
    while i < flow.expressions.len() {
        match bound_name(&flow.expressions, i) {
            Some(target) => {
                f(target, &flow.expressions[i + 1]);
                i += 2;
            }
            None => i += 1,
        }
    }
}

/// Whether running `value` can bind a name in the flow around it: a plain
/// block does, and so can a pipe, which holds a lazily passed value under a
/// name. A body or any other flow binds in itself.
pub(super) fn binds_in_flow_around(value: &Value) -> bool {
    let mut binds = false;
    match value {
        Value::Fn(_) | Value::Lambda(_) | Value::TypeDef(_) | Value::TypeImplementation(_) => {
            return false;
        }
        Value::Match(expr) => return binds_in_flow_around(&expr.value),
        Value::Flow(flow) => match flow.flow_type {
            _ if flow.result_modifier.is_some() => return false,
            FlowType::Serial | FlowType::SerialShort => bindings(value, &mut |_, _| binds = true),
            FlowType::Pipe => return true,
            _ => return false,
        },
        Value::MultipleValues(_) => bindings(value, &mut |_, _| binds = true),
        _ => {}
    }
    children(value, &mut |child| binds |= binds_in_flow_around(child));
    binds
}

/// Whether what `value` holds is a body of its own rather than part of the
/// body around it.
fn opens_body(value: &Value) -> bool {
    match value {
        Value::Fn(_) | Value::Lambda(_) | Value::TypeDef(_) | Value::TypeImplementation(_) => true,
        Value::Flow(flow) => is_parallel(flow),
        _ => false,
    }
}

/// Add to `found` the name of each function and type declared in a body in
/// `value`; `in_body` when `value` is in one.
fn find_declarations(value: &Value, in_body: bool, found: &mut AHashSet<String>) {
    if in_body {
        bindings(value, &mut |target, bound| {
            if declares(target, bound) && !is_local_name(target.var.sym.name()) {
                found.insert(target.var.sym.name().to_string());
            }
        });
    }
    let in_body = in_body || opens_body(value);
    children(value, &mut |child| find_declarations(child, in_body, found));
}

/// Add to `names` those bound by blocks of `value` that are in no body: names
/// of the namespace. A parallel block's own bindings are; each of its
/// branches is a body.
pub(super) fn find_block_names(value: &Value, names: &mut AHashSet<String>) {
    bindings(value, &mut |target, _| {
        names.insert(target.var.sym.name().to_string());
    });
    if opens_body(value) {
        return;
    }
    children(value, &mut |child| find_block_names(child, names));
}

/// The functions and types declared in the body `value` itself, in order.
fn find_own_declarations(value: &Value, block: &mut usize, found: &mut Vec<OwnDeclaration>) {
    find_declarations_of_block(value, block, *block, found);
}

/// [`find_own_declarations`] for `value` in the block numbered `enclosing`.
/// A statement that binds a name is part of the block around it; a flow or
/// a branch is a block of its own.
fn find_declarations_of_block(
    value: &Value,
    block: &mut usize,
    enclosing: usize,
    found: &mut Vec<OwnDeclaration>,
) {
    let current = if matches!(value, Value::MultipleValues(_)) {
        enclosing
    } else {
        *block += 1;
        *block
    };
    bindings(value, &mut |target, bound| {
        if declares(target, bound) && !is_local_name(target.var.sym.name()) {
            found.push(OwnDeclaration {
                written: target.var.sym.name().to_string(),
                block: current,
                shape: match bound {
                    Value::TypeDef(def) => Some(
                        def.fields.is_some() || def.type_alias.is_some() || def.variants.is_some(),
                    ),
                    _ => None,
                },
            });
        }
    });
    if !opens_body(value) {
        children(value, &mut |child| {
            find_declarations_of_block(child, block, current, found)
        });
    }
}

/// A function or type declared in a body.
struct OwnDeclaration {
    written: String,
    /// The block it is declared in.
    block: usize,
    /// For a type, whether it says what the type holds: one that doesn't has
    /// constructors only.
    shape: Option<bool>,
}

impl OwnDeclaration {
    /// Whether this and `earlier` declare one type, one with what it holds
    /// and the other with its constructors.
    fn completes(&self, earlier: &Self) -> bool {
        self.written == earlier.written
            && self.block == earlier.block
            && matches!((self.shape, earlier.shape), (Some(a), Some(b)) if !(a && b))
    }
}

/// A name in scope: a local declaration's, with the name it is given, or a
/// variable's or parameter's, which keeps its own.
#[derive(Clone)]
struct Visible {
    written: String,
    given: Option<String>,
    is_type: bool,
}

/// A declaration of a body being renamed.
struct Declaration {
    written: String,
    given: String,
    is_type: bool,
    reached: bool,
}

struct Renamer<'a> {
    /// Names that mean something in the namespace outside any body.
    outside: AHashSet<String>,
    is_core: &'a dyn Fn(&str) -> bool,
    /// The names declared in some body of the value being renamed. Only these
    /// are looked up.
    declared: AHashSet<String>,
    /// Names in scope, innermost last.
    visible: Vec<Visible>,
    /// The declarations of each body being renamed, innermost last.
    scopes: Vec<Vec<Declaration>>,
    /// The function whose body is being renamed.
    owner: String,
    /// How many times each name has been given in the namespace.
    used: AHashMap<String, usize>,
    /// Hidden declarations of `where` clauses met in bodies, with the names
    /// in scope there.
    hidden: IndexMap<String, Vec<Visible>>,
    names: &'a mut Vec<String>,
}

impl Renamer<'_> {
    /// The name given to the declaration `name` refers to here, if it is a
    /// local declaration.
    fn given(&self, name: &str) -> Option<String> {
        if !self.declared.contains(name) {
            return None;
        }
        if let Some(entry) = self
            .visible
            .iter()
            .rev()
            .find(|entry| entry.written == name)
        {
            return entry.given.clone();
        }
        // Not declared yet: the outside's name if there is one.
        if self.outside.contains(name) || (self.is_core)(name) {
            return None;
        }
        self.scopes
            .iter()
            .rev()
            .flatten()
            .find(|declaration| !declaration.reached && declaration.written == name)
            .map(|declaration| declaration.given.clone())
    }

    /// The name given to a local type `name` in type/pattern position, where
    /// value variables and parameters do not shadow types.
    fn given_type(&self, name: &str) -> Option<String> {
        if !self.declared.contains(name) {
            return None;
        }
        if let Some(entry) = self
            .visible
            .iter()
            .rev()
            .find(|entry| entry.is_type && entry.written == name)
        {
            return entry.given.clone();
        }
        if self.outside.contains(name) || (self.is_core)(name) {
            return None;
        }
        self.scopes
            .iter()
            .rev()
            .flatten()
            .find(|declaration| {
                !declaration.reached && declaration.is_type && declaration.written == name
            })
            .map(|declaration| declaration.given.clone())
    }

    fn rename(&self, name: &mut String) {
        if let Some(given) = self.given(name) {
            *name = given;
        }
    }

    /// Rename the types an annotation names.
    fn annotation(&mut self, annotation: &mut String) {
        if let Some(renamed) = self.renamed_annotation(annotation) {
            *annotation = renamed;
        }
    }

    fn renamed_annotation(&mut self, annotation: &str) -> Option<String> {
        let mut out = String::new();
        let mut changed = false;
        let mut rest = annotation;
        let mut qualified = false;
        while let Some(c) = rest.chars().next() {
            let len = if c == '"' {
                // A literal type, with any escaped quotes skipped.
                quoted_literal_len(rest)
            } else if is_name_char(c) {
                rest.find(|c| !is_name_char(c)).unwrap_or(rest.len())
            } else {
                c.len_utf8()
            };
            let (token, after) = rest.split_at(len);
            if is_name_char(c) && !qualified && !after.starts_with("::") {
                if token.starts_with(WHERE_TYPE_PREFIX) {
                    self.hide(token);
                }
                match self.given_type(token) {
                    Some(given) => {
                        out.push_str(&given);
                        changed = true;
                    }
                    None => out.push_str(token),
                }
            } else {
                out.push_str(token);
            }
            // The name in `::ns/Name`, the variant in `Type.Variant`, and a
            // name already given (`sq@f`) are not names to look up.
            qualified = matches!(c, '/' | ':' | '.' | SEPARATOR | COUNT);
            rest = after;
        }
        changed.then_some(out)
    }

    /// Note a hidden declaration of a `where` clause written here, including
    /// local declarations further down in the enclosing body scopes.
    fn hide(&mut self, name: &str) {
        let short = name.rsplit('/').next().unwrap_or(name);
        if !(short.starts_with(WHERE_PREDICATE_PREFIX) || short.starts_with(WHERE_TYPE_PREFIX)) {
            return;
        }
        let has_local =
            !self.scopes.is_empty() || self.visible.iter().any(|entry| entry.given.is_some());
        if !has_local {
            return;
        }
        self.hidden.entry(short.to_string()).or_insert_with(|| {
            let mut snapshot = self.visible.clone();
            // Include unreached declarations from enclosing scopes, unless
            // shadowed by an outer namespace/core binding or already in
            // `snapshot`. A lookup reads the list from its end, and a
            // forward reference is to the innermost body's first declaration
            // of the name (see `given`): outer bodies come first, and each
            // body's declarations last to first.
            let mut forward: Vec<Visible> = Vec::new();
            for scope in &self.scopes {
                for decl in scope.iter().rev() {
                    if !decl.reached
                        && !self.outside.contains(&decl.written)
                        && !(self.is_core)(&decl.written)
                        && !snapshot.iter().any(|v| v.written == decl.written)
                    {
                        forward.push(Visible {
                            written: decl.written.clone(),
                            given: Some(decl.given.clone()),
                            is_type: decl.is_type,
                        });
                    }
                }
            }
            forward.extend(snapshot);
            snapshot = forward;
            snapshot
        });
    }

    fn refinement(&mut self, refinement: &Option<Refinement>) {
        if let Some(refinement) = refinement {
            self.hide(&refinement.predicate);
        }
    }

    fn type_expr(&mut self, expr: &mut TypeExpr) {
        match expr {
            TypeExpr::Simple(name) | TypeExpr::Named(name) => self.annotation(name),
            TypeExpr::Generic(name, params) => {
                self.annotation(name);
                params.iter_mut().for_each(|param| self.type_expr(param));
            }
            TypeExpr::Union(members) => {
                members.iter_mut().for_each(|member| self.type_expr(member));
            }
            TypeExpr::Optional(inner) => self.type_expr(inner),
            TypeExpr::Builtin(_) | TypeExpr::Literal(_) | TypeExpr::Any => {}
        }
    }

    /// Run `body` as a body of its own, whose own declarations are in
    /// `value`; its names end with it.
    fn scope(
        &mut self,
        params: impl IntoIterator<Item = String>,
        value: &mut Value,
        body: impl FnOnce(&mut Self, &mut Value),
    ) {
        let mark = self.visible.len();
        for param in params {
            self.bind(param);
        }
        let mut own = Vec::new();
        find_own_declarations(value, &mut 0, &mut own);
        let mut declarations: Vec<Declaration> = Vec::with_capacity(own.len());
        for (index, declaration) in own.iter().enumerate() {
            let earlier = own[..index]
                .iter()
                .rposition(|earlier| earlier.written == declaration.written)
                .filter(|&earlier| declaration.completes(&own[earlier]));
            declarations.push(Declaration {
                written: declaration.written.clone(),
                given: match earlier {
                    Some(earlier) => declarations[earlier].given.clone(),
                    None => self.give(&declaration.written),
                },
                is_type: declaration.shape.is_some(),
                reached: false,
            });
        }
        self.scopes.push(declarations);
        body(self, value);
        self.scopes.pop();
        self.visible.truncate(mark);
    }

    /// A name for the declaration of `written` in the current owner. The
    /// owner's name is its own, so the written name, its count and the owner
    /// tell every declaration of the namespace apart.
    fn give(&mut self, written: &str) -> String {
        let base = format!("{written}{SEPARATOR}{}", self.owner);
        let used = self.used.entry(base.clone()).or_default();
        *used += 1;
        let given = match *used {
            1 => base,
            n => format!("{written}{COUNT}{n}{SEPARATOR}{}", self.owner),
        };
        self.names.push(given.clone());
        given
    }

    /// Bring a variable or parameter into scope.
    fn bind(&mut self, name: String) {
        if self.declared.contains(&name) {
            self.visible.push(Visible {
                written: name,
                given: None,
                is_type: false,
            });
        }
    }

    /// Run a branch, whose variables end with it but whose functions and
    /// types don't.
    fn branch(&mut self, branch: impl FnOnce(&mut Self)) {
        let mark = self.visible.len();
        branch(self);
        let mut index = 0;
        self.visible.retain(|entry| {
            index += 1;
            index <= mark || entry.given.is_some()
        });
    }

    /// Bring the declaration of `target` into scope, and rename it.
    fn declare(&mut self, target: &mut Var, is_type: bool) {
        let written = target.sym.name().to_string();
        let given = self
            .scopes
            .last_mut()
            .into_iter()
            .flatten()
            .find(|declaration| !declaration.reached && declaration.written == written)
            .map(|declaration| {
                declaration.reached = true;
                declaration.given.clone()
            });
        if let Some(given) = given {
            target.sym = given.clone().into();
            self.visible.push(Visible {
                written,
                given: Some(given),
                is_type,
            });
        }
    }

    fn binding(&mut self, target: &mut VarRef, value: &mut Value, declared: bool) {
        if let Some(annotation) = &mut target.var.type_annotation {
            self.annotation(annotation);
        }
        if let Some(meta) = &mut target.var.meta {
            self.val(&mut meta.val);
        }
        if declares(target, value) {
            if !declared {
                self.declare(&mut target.var, matches!(value, Value::TypeDef(_)));
            }
            let owner = match target.var.sym.name() {
                name if self.scopes.is_empty() => owner_name(name),
                name => name.to_string(),
            };
            let owner = std::mem::replace(&mut self.owner, owner);
            match value {
                Value::TypeDef(def) => {
                    def.name = target.var.sym.clone();
                    self.type_def(def);
                }
                value => self.value(value),
            }
            self.owner = owner;
            return;
        }
        if target.var.deep_path.is_some() || target.var.deep_set.is_some() {
            self.value(value);
            self.var(&mut target.var);
            return;
        }
        // A lambda may call itself by the name being bound.
        let name = target.var.sym.name().to_string();
        if matches!(value, Value::Lambda(_)) {
            self.bind(name);
            self.value(value);
        } else {
            self.value(value);
            self.bind(name);
        }
    }

    fn var(&mut self, var: &mut Var) {
        if let Some(given) = self.given(var.sym.name()) {
            var.sym = given.into();
        }
        for path in [&mut var.deep_path, &mut var.deep_set]
            .into_iter()
            .flatten()
        {
            self.path(path);
        }
    }

    fn path(&mut self, path: &mut DeepPath) {
        match path {
            DeepPath::DynamicIndex(name) => self.rename(name),
            DeepPath::Chain(first, rest) => {
                self.path(first);
                self.path(rest);
            }
            DeepPath::Index(_) | DeepPath::Key(_) | DeepPath::Append => {}
        }
    }

    fn flow(&mut self, flow: &mut Flow) {
        if flow.flow_type == FlowType::Pipe {
            for expression in &mut flow.expressions {
                self.value(expression);
            }
            return;
        }
        let parallel = is_parallel(flow);
        if parallel {
            // Its bindings read each other in any order, and stay in scope
            // after it, as the variables it binds do.
            let mut i = 0;
            while i + 1 < flow.expressions.len() {
                let (head, tail) = flow.expressions.split_at_mut(i + 1);
                let Value::Ref(Ref::Var(target)) = &mut head[i] else {
                    i += 1;
                    continue;
                };
                if declares(target, &tail[0]) {
                    self.declare(&mut target.var, matches!(&tail[0], Value::TypeDef(_)));
                } else {
                    self.bind(target.var.sym.name().to_string());
                }
                i += 2;
            }
        }
        let mut i = 0;
        while i < flow.expressions.len() {
            let (head, tail) = flow.expressions.split_at_mut(i + 1);
            match (&mut head[i], tail.first_mut()) {
                (Value::Ref(Ref::Var(target)), Some(value)) => {
                    if parallel && !declares(target, value) {
                        if let Some(annotation) = &mut target.var.type_annotation {
                            self.annotation(annotation);
                        }
                        // Each branch is a body of its own.
                        self.scope([], value, |renamer, value| renamer.value(value));
                    } else if parallel {
                        if let Some(annotation) = &mut target.var.type_annotation {
                            self.annotation(annotation);
                        }
                        self.scope([], value, |renamer, value| {
                            renamer.binding(target, value, true);
                        });
                    } else {
                        self.binding(target, value, false);
                    }
                    i += 2;
                }
                (expression, _) => {
                    if parallel {
                        self.scope([], expression, |renamer, expr| renamer.value(expr));
                    } else {
                        self.value(expression);
                    }
                    i += 1;
                }
            }
        }
    }

    fn fn_def(&mut self, def: &mut FnDef) {
        for arg in &mut def.args.args {
            if let Some(annotation) = &mut arg.type_annotation {
                self.annotation(annotation);
            }
        }
        if let Some(annotation) = &mut def.return_type {
            self.annotation(annotation);
        }
        self.refinement(&def.precondition);
        let params = def
            .args
            .args
            .iter()
            .map(|arg| arg.var.sym.name().to_string());
        self.scope(params, &mut def.body, |renamer, body| renamer.value(body));
    }

    fn type_def(&mut self, def: &mut TypeDef) {
        for field in def.fields.iter_mut().flatten() {
            self.annotation(&mut field.type_annotation);
            self.type_expr(&mut field.type_expr);
        }
        if let Some(alias) = &mut def.type_alias {
            self.type_expr(alias);
        }
        for variant in def.variants.iter_mut().flatten() {
            if let Some(payload) = &mut variant.type_ref {
                self.annotation(payload);
            }
        }
        for constructor in def.constructor_functions.iter_mut().flatten() {
            self.fn_def(constructor);
        }
        for arrow in def.implementations.iter_mut().flatten() {
            self.value(&mut arrow.implementation);
        }
        self.refinement(&def.refinement);
    }

    /// A pattern of a match arm: `Type`, `Type.Variant` or a bare variant.
    fn pattern(&mut self, type_name: &mut Option<String>, variant: &mut Option<String>) {
        if let Some(name) = type_name {
            self.annotation(name);
        } else if let Some(name) = variant {
            self.annotation(name);
        }
    }

    fn match_arm(&mut self, arm: &mut MatchArm) {
        self.pattern(&mut arm.type_name, &mut arm.variant);
        if let Some(literal) = &mut arm.value_literal {
            self.value(literal);
        }
        for alternative in &mut arm.alternatives {
            self.pattern(&mut alternative.type_name, &mut alternative.variant);
            if let Some(literal) = &mut alternative.value_literal {
                self.value(literal);
            }
        }
        self.branch(|renamer| {
            if let Some(binding) = &arm.binding {
                renamer.bind(binding.clone());
            }
            renamer.value(&mut arm.body);
        });
    }

    fn call(&mut self, call: &mut FnCall) {
        self.value(&mut call.function);
        for arg in &mut call.args {
            // A block passed as an argument may run where it is forced.
            if matches!(arg.value, Value::Flow(_)) {
                self.branch(|renamer| renamer.value(&mut arg.value));
            } else {
                self.value(&mut arg.value);
            }
        }
        if let Some(path) = &mut call.result_path {
            self.path(path);
        }
    }

    fn val(&mut self, val: &mut Val) {
        match val {
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any_mut().downcast_mut::<AstNode>() {
                    self.value(&mut node.0);
                } else if let Some(call) = boxed.as_any_mut().downcast_mut::<FnCall>() {
                    self.call(call);
                }
            }
            Val::Map(map) => Arc::make_mut(map)
                .values_mut()
                .for_each(|item| self.val(item)),
            Val::Vec(items) => Arc::make_mut(items)
                .iter_mut()
                .for_each(|item| self.val(item)),
            _ => {}
        }
    }

    fn value(&mut self, value: &mut Value) {
        match value {
            Value::Val(literal, _) => self.val(literal),
            Value::Ref(Ref::Var(reference)) => self.var(&mut reference.var),
            Value::Ref(Ref::Ns(_)) | Value::Placeholder(_) | Value::Unbound(_) => {}
            Value::FnCall(call) => self.call(call),
            Value::Flow(flow) => self.flow(flow),
            Value::Fn(defs) => defs.iter_mut().for_each(|def| self.fn_def(def)),
            Value::TypeDef(def) => self.type_def(def),
            // An arrow is declared at the top of a namespace, or refused.
            Value::TypeImplementation(arrow) => self.value(&mut arrow.implementation),
            Value::Cond(_, condition, flow) => {
                self.value(condition);
                self.branch(|renamer| renamer.flow(flow));
            }
            Value::CondDefault(flow) => self.branch(|renamer| renamer.flow(flow)),
            Value::TemplateLiteral(template) => {
                for part in &mut template.parts {
                    if let TemplatePart::Expression(expression) = part {
                        self.value(expression);
                    }
                }
            }
            Value::Raw(inner) | Value::Do(inner) | Value::Spread(inner) => self.value(inner),
            Value::VariadicExpansion(name) => self.rename(name),
            Value::MultipleValues(values) => {
                if let [Value::Ref(Ref::Var(target)), bound] = values.as_mut_slice() {
                    self.binding(target, bound, false);
                } else {
                    values.iter_mut().for_each(|value| self.value(value));
                }
            }
            Value::Lambda(lambda) => {
                for arg in &mut lambda.args.args {
                    if let Some(annotation) = &mut arg.type_annotation {
                        self.annotation(annotation);
                    }
                }
                if let Some(annotation) = &mut lambda.return_type {
                    self.annotation(annotation);
                }
                let params = lambda
                    .args
                    .args
                    .iter()
                    .map(|arg| arg.var.sym.name().to_string());
                self.scope(params, &mut lambda.body, |renamer, body| {
                    renamer.value(body);
                });
            }
            Value::Match(expr) => {
                self.value(&mut expr.value);
                expr.arms.iter_mut().for_each(|arm| self.match_arm(arm));
            }
            Value::MatchArm(arm) => self.match_arm(arm),
            Value::MapWithSpread {
                base_entries,
                spread_entries,
            } => {
                base_entries.values_mut().for_each(|item| self.val(item));
                spread_entries
                    .iter_mut()
                    .for_each(|(_, spread)| self.value(spread));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str, names: &[&str]) -> String {
        let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let mut text = text.to_string();
        display(&mut text, &names);
        text
    }

    #[test]
    fn a_message_shows_a_local_declaration_as_written() {
        let names = ["sq@f", "P#2@f", "Kind@f", "user@host", "h@1"];
        for (message, expected) in [
            ("`P#2@f` and `::t/sq@f`", "`P` and `::t/sq`"),
            (
                "constructor of `Kind@f.small`",
                "constructor of `Kind.small`",
            ),
            (
                "Expected 'sq@f', got Vec<P#2@f>",
                "Expected 'sq', got Vec<P>",
            ),
            (
                "`::t/h@1` expects 2 arguments",
                "`::t/h` expects 2 arguments",
            ),
            // Never a part of a longer name.
            ("`xsq@f` `sq@f@g` `sq@fn`", "`xsq@f` `sq@f@g` `sq@fn`"),
        ] {
            assert_eq!(shown(message, &names), expected);
        }
    }

    #[test]
    fn a_message_keeps_what_the_program_wrote_as_text() {
        let names = ["user@host", "P#2@f", "a@f"];
        for (message, expected) in [
            // A string literal.
            (
                "constructor of `P#2@f` at `w` expected \"a@f.x\" | \"b\", got Str",
                "constructor of `P` at `w` expected \"a@f.x\" | \"b\", got Str",
            ),
            // An escaped quote doesn't end one.
            (
                "`P#2@f` got \"a\\\"user@host\" for `user@host`",
                "`P` got \"a\\\"user@host\" for `user`",
            ),
            // A template literal where the quoted source has a bracket open.
            (
                "parameter `s` of `::t/user@host` failed `ne(%, `user@host.com`)`",
                "parameter `s` of `::t/user` failed `ne(%, `user@host.com`)`",
            ),
            // One at the start of a quote.
            (
                "the predicate ``user@host`` of `user@host`",
                "the predicate ``user@host`` of `user`",
            ),
            // An interpolation holds literals of its own.
            (
                "`eq(%, `a ${f(`user@host`, \"}\")} user@host`)` in `user@host`",
                "`eq(%, `a ${f(`user@host`, \"}\")} user@host`)` in `user`",
            ),
            // A lambda's braces are brackets too.
            (
                "`(n) { ne(n, `user@host`) }` in `user@host`",
                "`(n) { ne(n, `user@host`) }` in `user`",
            ),
            // A literal with no end: the rest is left as it is.
            (
                "`user@host` got \"user@host and `user@host`",
                "`user` got \"user@host and `user@host`",
            ),
        ] {
            assert_eq!(shown(message, &names), expected, "{message}");
        }
    }

    #[test]
    fn a_runtime_message_takes_its_names_from_its_sources() {
        let mut message =
            "constructor of `P#2@f` at `w` expected \"a@f.x\" | \"b\", got Row@g".to_string();
        show_written(
            &mut message,
            &["\"a@f.x\" | \"b\"", "", "::t/Row@g", "::t/P#2@f"],
        );
        assert_eq!(
            message,
            "constructor of `P` at `w` expected \"a@f.x\" | \"b\", got Row"
        );
        // A name no source holds isn't a declaration's.
        let mut message = "`mail@f` of `P#2@f`".to_string();
        show_written(&mut message, &["::t/P#2@f"]);
        assert_eq!(message, "`mail@f` of `P`");
    }
}
