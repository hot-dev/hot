//! Leaves hot-std functions that a program doesn't name out of what is
//! compiled to run it. Most programs name a small part of hot-std, and
//! compiling the rest takes as long as compiling that part.
//!
//! Names are compared by their last segment alone (`split` for
//! `::hot::str/split`): every hot-std function of a name the program has
//! anywhere is compiled, whatever it refers to there. A name can still be
//! made while the program runs, since a Str that names a function is called as
//! the function. The program knows which names it was compiled without
//! ([`BytecodeProgram::left_out`]), and the VM compiles them when one is
//! looked up (`VirtualMachine::ready_to_look_up`).

use super::core_registry::CoreVariableRegistry;
use crate::lang::ast::{
    AstNode, DeepPath, FnCall, FnDef, HotAst, NsPath, Program, Ref, Refinement, SharedProgram,
    Value, Var,
};
use crate::lang::bytecode::{BytecodeProgram, FunctionId};
use crate::val::Val;
use ahash::{AHashMap, AHashSet};
use indexmap::IndexMap;
use std::sync::Arc;

/// Functions compiled code or the engine calls that no program has to name.
const CALLED_UNNAMED: &[&str] = &["get", "not", "is-truthy", "eq", "Str", "to-str", "concat"];

/// Natives that call a hot-std function which the one they stand for doesn't
/// name, by the last segments of both.
const CALLED_BY_NATIVES: &[(&str, &str)] = &[("update", "assoc"), ("in", "in-results")];

/// The last segment of a function's name, without its namespace, the variant
/// of an enum or an arity: what names are compared by.
pub(crate) fn last_segment(name: &str) -> &str {
    let name = match name.starts_with("::") {
        true => name.split_once('/').map_or(name, |(_, name)| name),
        false => name,
    };
    let name = name.split('/').next().unwrap_or(name);
    name.split('.').next().unwrap_or(name)
}

/// A function that was taken out of a namespace, and where it was there.
type Taken = (usize, Var, Value);

/// The functions taken out of a program, to put back once it is compiled.
#[derive(Default)]
pub(crate) struct LeftOut {
    /// By the index of their namespace.
    functions: Vec<(usize, Vec<Taken>)>,
    /// Their last segments. No other definition has one of these names.
    pub(crate) names: AHashSet<String>,
}

/// Take the functions of the namespaces `library` that nothing in `program`
/// names out of it.
pub(crate) fn leave_out_unnamed(program: &mut Program, library: &AHashSet<NsPath>) -> LeftOut {
    let is_library: Vec<bool> = program
        .namespaces
        .keys()
        .map(|path| library.contains(path))
        .collect();
    let mut left: AHashMap<&str, Vec<(usize, usize)>> = AHashMap::new();
    let mut names = Names(CALLED_UNNAMED.to_vec());
    for ((path, namespace), &is_library) in program.namespaces.iter().zip(&is_library) {
        let at = program.namespaces.get_index_of(path).unwrap_or_default();
        if let Some(meta) = &namespace.meta {
            names.val(&meta.val);
        }
        for (index, (var, value)) in namespace.scope.vars.iter().enumerate() {
            let name = last_segment(var.sym.name());
            if is_library && matches!(value, Value::Fn(_)) {
                left.entry(name).or_default().push((at, index));
                continue;
            }
            names.var(var);
            names.value(value);
        }
    }
    while let Some(name) = names.0.pop() {
        for &(native, called) in CALLED_BY_NATIVES {
            if native == name && left.contains_key(called) {
                names.name(called);
            }
        }
        for (namespace, index) in left.remove(name).unwrap_or_default() {
            let vars = &program.namespaces[namespace].scope.vars;
            if let Some((var, value)) = vars.get_index(index) {
                names.var(var);
                names.value(value);
            }
        }
    }

    let names: AHashSet<String> = left.keys().map(ToString::to_string).collect();
    let mut taken: Vec<AHashSet<usize>> = vec![AHashSet::new(); program.namespaces.len()];
    for (namespace, index) in left.into_values().flatten() {
        taken[namespace].insert(index);
    }
    let mut functions = Vec::new();
    for (at, (namespace, taken)) in program.namespaces.values_mut().zip(taken).enumerate() {
        if taken.is_empty() {
            continue;
        }
        let mut index = 0;
        let mut left_out = Vec::with_capacity(taken.len());
        let removed = namespace.scope.vars.extract_if(.., |_, _| {
            index += 1;
            taken.contains(&(index - 1))
        });
        let mut places: Vec<usize> = taken.iter().copied().collect();
        places.sort_unstable();
        for (place, (var, value)) in places.into_iter().zip(removed) {
            left_out.push((place, var, value));
        }
        functions.push((at, left_out));
    }
    tracing::debug!("Left {} hot-std function names out", names.len());
    LeftOut { functions, names }
}

impl LeftOut {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Put the functions back where they were in `program`: what reads its
    /// syntax tree finds all of hot-std.
    pub(crate) fn put_back(self, program: &mut Program) -> AHashSet<String> {
        for (at, functions) in self.functions {
            let Some((_, namespace)) = program.namespaces.get_index_mut(at) else {
                continue;
            };
            let vars = &mut namespace.scope.vars;
            for (place, var, value) in functions {
                vars.shift_insert(place.min(vars.len()), var, value);
            }
        }
        self.names
    }
}

/// The last segments of the names in what is visited.
struct Names<'a>(Vec<&'a str>);

impl<'a> Names<'a> {
    fn name(&mut self, name: &'a str) {
        self.0.push(last_segment(name));
    }

    fn path(&mut self, path: &'a Option<DeepPath>) {
        let mut paths: Vec<&DeepPath> = path.iter().collect();
        while let Some(path) = paths.pop() {
            match path {
                DeepPath::DynamicIndex(name) => self.name(name),
                DeepPath::Chain(first, rest) => paths.extend([&**first, &**rest]),
                DeepPath::Index(_) | DeepPath::Key(_) | DeepPath::Append => {}
            }
        }
    }

    fn var(&mut self, var: &'a Var) {
        self.name(var.sym.name());
        self.path(&var.deep_set);
        self.path(&var.deep_path);
        if let Some(meta) = &var.meta {
            self.val(&meta.val);
        }
    }

    fn val(&mut self, val: &'a Val) {
        match val {
            Val::Str(text) => self.name(text),
            Val::Map(map) => map.iter().for_each(|(key, item)| {
                self.val(key);
                self.val(item);
            }),
            Val::Vec(items) => items.iter().for_each(|item| self.val(item)),
            Val::Box(boxed) => {
                if let Some(node) = boxed.as_any().downcast_ref::<AstNode>() {
                    self.value(&node.0);
                } else if let Some(call) = boxed.as_any().downcast_ref::<FnCall>() {
                    self.path(&call.result_path);
                    self.value(&call.function);
                    call.args.iter().for_each(|arg| self.value(&arg.value));
                }
            }
            _ => {}
        }
    }

    fn refinement(&mut self, refinement: &'a Option<Refinement>) {
        if let Some(refinement) = refinement {
            self.name(&refinement.predicate);
        }
    }

    fn definitions(&mut self, definitions: &'a [FnDef]) {
        for definition in definitions {
            self.refinement(&definition.precondition);
        }
    }

    fn value(&mut self, value: &'a Value) {
        match value {
            Value::Val(val, _) => self.val(val),
            Value::Ref(Ref::Var(reference)) => self.var(&reference.var),
            Value::Ref(Ref::Ns(reference)) => {
                if let Some(name) = &reference.function_name {
                    self.name(name);
                }
            }
            Value::FnCall(call) => self.path(&call.result_path),
            Value::Unbound(unbound) => self.name(&unbound.name),
            Value::VariadicExpansion(name) => self.name(name),
            Value::Fn(definitions) => self.definitions(definitions),
            Value::TypeDef(definition) => {
                self.definitions(definition.constructor_functions.as_deref().unwrap_or(&[]));
                self.refinement(&definition.refinement);
            }
            Value::MapWithSpread { base_entries, .. } => {
                base_entries.iter().for_each(|(key, item)| {
                    self.val(key);
                    self.val(item);
                });
            }
            _ => {}
        }
        super::local_names::children(value, &mut |child| self.value(child));
    }
}

/// A program with all of hot-std, compiled from one that was compiled without
/// some of it. What that one has keeps its ids.
pub(crate) struct WholeProgram {
    pub(crate) program: Arc<BytecodeProgram>,
    pub(crate) function_mapping: Arc<IndexMap<String, FunctionId>>,
    pub(crate) core_functions: Arc<IndexMap<String, FunctionId>>,
    pub(crate) type_implementations: Arc<IndexMap<(String, String), String>>,
    pub(crate) core_variables: Arc<CoreVariableRegistry>,
    pub(crate) hot_ast: Arc<HotAst>,
}

/// Compile what `program` was compiled without, from the syntax tree it is
/// in, and add it to the program.
pub(crate) fn complete(
    program: &BytecodeProgram,
    function_mapping: &IndexMap<String, FunctionId>,
    core_functions: &IndexMap<String, FunctionId>,
    type_implementations: &IndexMap<(String, String), String>,
    hot_ast: &HotAst,
) -> Result<WholeProgram, String> {
    let names = &program.left_out;
    let mut whole: Program = (*hot_ast.program).clone();
    super::resolver::resolve_all_variable_references(&mut whole);
    let mut functions = Program {
        namespaces: IndexMap::new(),
        current_namespace: whole.current_namespace.clone(),
    };
    for (path, namespace) in &whole.namespaces {
        let mut missing = namespace.clone();
        missing.scope.vars.retain(|var, value| {
            matches!(value, Value::Fn(_)) && names.contains(last_segment(var.sym.name()))
        });
        if !missing.scope.vars.is_empty() {
            functions.namespaces.insert(path.clone(), missing);
        }
    }
    let mut incomplete = program.clone();
    incomplete.left_out = AHashSet::new();
    let entry_length = incomplete.entry_point.len();
    let entry_registers = incomplete.entry_register_count;
    let seed = super::Compiler::seed_from_compiled(
        incomplete,
        function_mapping.clone(),
        core_functions.clone(),
        type_implementations.clone(),
        super::core_registry::extract_core_variables_from_ast(&whole),
        &whole,
    );
    let mut compiler = super::Compiler::from_seed(seed);
    compiler
        .compile_extension(&mut whole, &functions)
        .map_err(|errors| errors.format_error(false))?;
    let mut parts = compiler.into_runtime_parts();
    // The run is past the start of the program, or in it. A function is found
    // without what its declaration would do there.
    if let Some(program) = Arc::get_mut(&mut parts.program) {
        program.entry_point.truncate(entry_length);
        program.entry_register_count = entry_registers;
    }
    Ok(WholeProgram {
        program: parts.program,
        function_mapping: parts.function_mapping,
        core_functions: parts.core_functions,
        type_implementations: parts.type_implementations,
        core_variables: parts.core_variables,
        hot_ast: Arc::new(HotAst::from_shared(SharedProgram::new(whole))),
    })
}
